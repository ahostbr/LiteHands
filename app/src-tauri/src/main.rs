// Release builds get no console window (tray app); debug keeps one.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::Manager;

use litehands_app_lib::runtime::{AppSettings, Runtime, parse_script};
use litehands_app_lib::window;

use lh_act::safety::Safety;
use lh_agent::control::{ControlApi, Controls, ModeSetter, TaskHandler};
use lh_log::Log;

/// Startup arguments (all optional).
struct Args {
    /// No window, tray only (T5.5: LiteSuite drives).
    hosted: bool,
    /// No window, no tray: control API + task loop only (smoke tests,
    /// headless operation).
    headless: bool,
    /// Never open the microphone and never speak in this start, whatever the
    /// settings say (tests of the window; also `LITEHANDS_NO_VOICE=1`).
    no_voice: bool,
    port: Option<u16>,
    token_file: Option<PathBuf>,
    settings_file: Option<PathBuf>,
    /// Run one harness task file to its end and exit (implies headless).
    script: Option<PathBuf>,
    /// `--probe change`: measure the screen checks on the real desktop
    /// against the fixture window, write a receipt, exit. Sends no input.
    probe: Option<String>,
    probe_seconds: u64,
    probe_clock: bool,
    /// Judge the whole monitor, not only the fixture window.
    probe_whole_monitor: bool,
    /// `--stream`: the change probe reads the active stream (DXGI
    /// duplication and its dirty rectangles) instead of BitBlt.
    probe_stream: bool,
    /// `--probe ab` / `--probe voice`: runs per arm per task, and the arms
    /// (each probe has its own default).
    probe_n: usize,
    probe_arms: Option<String>,
}

fn parse_args(argv: impl Iterator<Item = String>) -> Args {
    let mut args = Args {
        hosted: false,
        headless: false,
        no_voice: std::env::var_os("LITEHANDS_NO_VOICE").is_some_and(|v| !v.is_empty() && v != "0"),
        port: None,
        token_file: None,
        settings_file: None,
        script: None,
        probe: None,
        probe_seconds: 60,
        probe_clock: true,
        probe_whole_monitor: false,
        probe_stream: false,
        probe_n: 10,
        probe_arms: None,
    };
    let mut it = argv.peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--hosted" => args.hosted = true,
            "--headless" => args.headless = true,
            // Once needed to get a window while LiteSuite runs; now every start has one.
            "--window" => {}
            "--no-voice" => args.no_voice = true,
            "--port" => {
                if let Some(v) = it.next() {
                    args.port = v.parse().ok();
                }
            }
            "--token-file" => {
                if let Some(v) = it.next() {
                    args.token_file = Some(v.into());
                }
            }
            "--settings" => {
                if let Some(v) = it.next() {
                    args.settings_file = Some(v.into());
                }
            }
            "--probe" => args.probe = it.next(),
            "--seconds" => {
                if let Some(v) = it.next() {
                    args.probe_seconds = v.parse().unwrap_or(60);
                }
            }
            "--no-clock" => args.probe_clock = false,
            "--whole-monitor" => args.probe_whole_monitor = true,
            "--stream" => args.probe_stream = true,
            "--n" => {
                if let Some(v) = it.next() {
                    args.probe_n = v.parse().unwrap_or(10);
                }
            }
            "--arms" => {
                if let Some(v) = it.next() {
                    args.probe_arms = Some(v);
                }
            }
            "--script" => {
                if let Some(v) = it.next() {
                    args.script = Some(v.into());
                    args.headless = true;
                }
            }
            _ => {}
        }
    }
    args
}

/// `--script <task.toml>`, the harness contract (harness/src/runner.rs):
/// log `speech_end` at injection, run the task to its `task_end`, exit 0 on
/// pass and 1 otherwise. A `panic` line on stdin halts it like Shift+Esc.
/// No control API and no window: a running LiteHands may hold the port.
fn run_script(rt: &Arc<Runtime>, log: &Arc<Log>, path: &Path) -> i32 {
    let script = match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| parse_script(&t)) {
        Ok(script) => script,
        Err(e) => {
            eprintln!("LiteHands --script {}: {e}", path.display());
            let _ = log.emit(lh_log::Stage::Task, "script_error", serde_json::json!({ "path": path.display().to_string(), "error": e }));
            return 2;
        }
    };
    // Harness runs protect the windows that were open before the run.
    match lh_act::guard::ProtectedWindows::from_env() {
        Ok(Some(guard)) => {
            let _ = log.emit(lh_log::Stage::Task, "protected_windows", serde_json::json!({ "count": guard.len(), "only_area": guard.area() }));
            // A live run beside the user (Sentinel 7cef5b4e): their input
            // pauses it, and the windows it opens are moved onto its monitor.
            if let Some(area) = guard.area() {
                let watch = lh_act::human::HumanWatch::start();
                rt.runner.set_human_watch(watch.clone());
                litehands_app_lib::runtime::start_window_mover(log.clone(), area, watch);
            }
            rt.runner.set_guard(Arc::new(guard));
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("LiteHands --script: {e}");
            let _ = log.emit(lh_log::Stage::Task, "script_error", serde_json::json!({ "error": e }));
            return 2;
        }
    }
    let safety = rt.safety.clone();
    let runner = rt.runner.clone();
    let answer_log = log.clone();
    let _ = std::thread::Builder::new().name("lh-stdin".into()).spawn(move || {
        for line in std::io::stdin().lines() {
            match line.as_deref().map(str::trim) {
                Ok("panic") => {
                    let _ = safety.halt("panic (stdin)");
                }
                // The harness answers an action waiting for a yes.
                Ok(a @ ("yes" | "no")) => {
                    if let Err(e) = runner.answer(None, a == "yes") {
                        let _ = answer_log.emit(lh_log::Stage::Task, "answer_unused", serde_json::json!({ "error": e }));
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    if !script.audio.is_empty() {
        let root = std::env::current_dir().unwrap_or_default();
        return if litehands_app_lib::probe::run_audio_script(rt, log, &script.id, &root, &script.audio) { 0 } else { 1 };
    }
    let _ = log.speech_end(&script.spoken);
    // Headless has no thumbnail loop to wait for: take the screens now.
    match lh_perceive::capture::enumerate_run() {
        Ok(layout) => rt.frames.refresh_from_layout(&layout),
        Err(e) => {
            let _ = log.emit(lh_log::Stage::Perceive, "capture_error", serde_json::json!({ "error": e }));
        }
    }
    // Suite tasks name paths like harness/fixtures/form.html.
    let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    // A harness task reads and writes in the folder it is run from; that is
    // the named folder of a script run. Anything outside still asks.
    if let Ok(dir) = std::env::current_dir() {
        rt.runner.set_work_folder(Some(dir));
    }
    let transcript = format!("{}\n\n(Relative paths are relative to {cwd}.)", script.spoken);
    match rt.run_now(&script.id, &transcript, "script") {
        Ok(lh_agent::agent::TaskOutcome::Completed { .. }) => 0,
        Ok(_) => 1,
        Err(e) => {
            let _ = log.emit_task(&script.id, lh_log::Stage::Task, "task_rejected", serde_json::json!({ "error": e }));
            1
        }
    }
}

/// `--probe <name>`: a measurement run that prints its receipt path. Run
/// from the repository root (it finds `harness/` there).
fn run_probe(name: &str, args: &Args, log: &Arc<Log>) -> i32 {
    let root = std::env::current_dir().unwrap_or_default();
    let result = match name {
        "change" => litehands_app_lib::probe::run_change_probe(&root, args.probe_seconds, args.probe_clock, args.probe_whole_monitor, args.probe_stream, log),
        "stream" => litehands_app_lib::probe::run_stream_probe(&root, args.probe_seconds, log),
        "ab" => litehands_app_lib::probe::ab_arms(args.probe_arms.as_deref().unwrap_or("nostream,shots,video8,video16,video30"))
            .and_then(|arms| litehands_app_lib::probe::run_ab_probe(&root, args.probe_n, &arms, "http://127.0.0.1:8091", log)),
        "video" => litehands_app_lib::probe::run_video_probe(&root, args.probe_seconds, "http://127.0.0.1:8091", log),
        "controls" => litehands_app_lib::probe::run_controls_probe(&root, log),
        "voice" => {
            let arms = args.probe_arms.as_deref().unwrap_or("model,lane,lane_early");
            let arms: Vec<&str> = arms.split(',').map(str::trim).filter(|a| !a.is_empty()).collect();
            litehands_app_lib::probe::run_voice_probe(&root, args.probe_n, &arms, "http://127.0.0.1:8091", log)
        }
        "risk" => litehands_app_lib::probe::run_risk_probe(&root, log),
        other => Err(format!("unknown probe {other:?} (change, controls, stream, video, ab, voice, risk)")),
    };
    match result {
        Ok(path) => {
            println!("receipt: {}", path.display());
            0
        }
        Err(e) => {
            eprintln!("LiteHands --probe {name}: {e}");
            let _ = log.emit(lh_log::Stage::Task, "probe_error", serde_json::json!({ "probe": name, "error": e }));
            1
        }
    }
}

fn main() {
    // Before any window or monitor query, so every coordinate LiteHands
    // reads, draws and clicks is in physical pixels.
    let _ = lh_perceive::capture::set_dpi_awareness();
    let args = parse_args(std::env::args().skip(1));

    // -- the user's files: out of the program's own folder ------------------
    // Up to 2.0.1 settings, token, theme and memory lay beside the program.
    // Before anything is read or written: copy them once into the data root.
    // Nothing is written over and nothing in the old place is touched.
    let taken_over = match (lh_log::old_data_root(), lh_log::data_root()) {
        (Some(old), Some(new)) => lh_log::take_over_old_data(&old, &new),
        _ => Vec::new(),
    };

    // -- logging (harness contract env honored by lh-log) -----------------
    let run_id = std::env::var("LITEHANDS_RUN_ID").unwrap_or_else(|_| "app".to_string());
    let log = Arc::new(Log::open(&run_id).expect("lh-log open"));
    if !taken_over.is_empty() {
        let _ = log.emit(
            lh_log::Stage::Task,
            "data_taken_over",
            serde_json::json!({
                "from": lh_log::old_data_root().map(|p| p.display().to_string()),
                "to": lh_log::data_root().map(|p| p.display().to_string()),
                "files": taken_over,
            }),
        );
    }
    if let Some(probe) = args.probe.as_deref() {
        std::process::exit(run_probe(probe, &args, &log));
    }
    let safety = Safety::new(log.clone(), None);

    // -- settings + runtime ------------------------------------------------
    let settings_path = args
        .settings_file
        .clone()
        .unwrap_or_else(AppSettings::path);
    let settings = AppSettings::load(&settings_path);
    let default_port = settings.control_port;
    // Started a second time (the window was closed to the tray, or is behind
    // another one): the running LiteHands opens its window, this start ends.
    let token = args.token_file.clone().or_else(|| lh_log::data_root().map(|d| d.join("token")));
    let instance = token.filter(|_| !args.headless).map(|t| window::Instance::claim(&t));
    if let Some(running) = instance.as_ref().filter(|i| !i.first && !args.hosted) {
        running.show_first();
        let _ = log.emit(lh_log::Stage::Task, "already_running", serde_json::json!({}));
        return;
    }
    let rt = Runtime::new(log.clone(), safety.clone(), settings, settings_path)
        .expect("runtime builds");

    // Before anything can submit a task, in every mode including headless:
    // a harness run drives the real desktop too.
    if let Err(e) = rt.arm_panic_key() {
        eprintln!("LiteHands is halted: Shift+Esc could not be armed: {e}");
    }
    // In every mode: the overlay stays hidden until a task drives, and a
    // harness run drives the real desktop too.
    if let Err(e) = rt.start_overlay() {
        eprintln!("LiteHands overlay unavailable (no driving indicator): {e}");
        let _ = log.emit(lh_log::Stage::Task, "overlay_unavailable", serde_json::json!({ "error": e }));
    }
    if let Some(script) = args.script.clone() {
        std::process::exit(run_script(&rt, &log, &script));
    }

    // -- control API (T5.4) -------------------------------------------------
    let rt_task = rt.clone();
    let task_handler: TaskHandler = Arc::new(move |id, transcript| {
        rt_task.accepts_tasks()?;
        rt_task.submit_spawn(id, transcript, "api");
        Ok(())
    });
    let rt_mode = rt.clone();
    let mode_setter: ModeSetter = Arc::new(move |body| rt_mode.apply_mode(body));
    let frames = rt.frames.clone();
    // A port the user or a script named is taken as it is. Otherwise a port
    // held by another program is no reason not to start: the window is told
    // the real one.
    let port = match args.port {
        Some(p) => p,
        None if args.headless => default_port,
        None => window::port_to_use(default_port),
    };
    let (rt_confirm, rt_resume, rt_pending) = (rt.clone(), rt.clone(), rt.clone());
    let controls = Controls {
        confirm: Some(Arc::new(move |id, yes| {
            rt_confirm.runner.answer(id, yes).map(|p| p.to_json())
        })),
        resume: Some(Arc::new(move || rt_resume.resume("control-api"))),
        pending: Some(Arc::new(move || rt_pending.runner.pending().map(|p| p.to_json()))),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        extra: Some(litehands_app_lib::theme::routes(rt.clone())),
        // The window asks /state every five seconds: it must hear what the
        // tray changed, not what the API last set.
        modes: Some({
            let rt = rt.clone();
            Arc::new(move || rt.snapshot())
        }),
    };
    let api = ControlApi::start_full(
        log.clone(),
        safety.clone(),
        task_handler,
        Some(rt.snapshot()),
        Some(mode_setter),
        Some(frames),
        port,
        args.token_file.clone(),
        controls,
    )
    .expect("control api");
    let _ = log.emit(
        lh_log::Stage::Task,
        "control_api",
        serde_json::json!({ "port": api.port(), "token_path": api.token_path().display().to_string() }),
    );

    // -- mode: window vs hosted vs headless ----------------------------------
    // Hosted only when asked to be. It was also assumed whenever LiteSuite
    // answered on 7423; LiteSuite shows no LiteHands, so whoever had both got
    // no window at all.
    let hosted = args.hosted;
    let headless = args.headless;
    let token_for_ui = if headless {
        String::new()
    } else {
        api.token().to_string()
    };

    // -- runtime-only threads (never in headless: no mic, no screen) --------
    if !headless && !args.no_voice {
        // From here on a switch to "listen" may open the microphone.
        rt.allow_voice();
        if rt.snapshot().listen == "off" {
            // A new user's start: the microphone is not opened until they
            // switch listening on.
            let _ = log.emit(lh_log::Stage::Voice, "voice_off", serde_json::json!({ "listen": "off" }));
        } else {
            // No speech server or no microphone: the microphone stays closed,
            // the window says why, and typed and API turns still run. (It logs
            // voice_started or voice_disabled itself.)
            let _ = rt.open_microphone(&rt.snapshot().listen);
        }
        if rt.snapshot().listen == "ptt" {
            // A saved "Listen: PTT" needs its key at the start. (This went
            // through apply_mode, which installs the key only when the mode
            // CHANGES: a saved PTT had no key until the user switched to
            // Always and back.) A failure is logged, not fatal.
            let event = match rt.install_ptt_hook() {
                Ok(()) => ("ptt_key_ready", serde_json::json!({ "key": "Right-Ctrl" })),
                Err(e) => ("ptt_key_failed", serde_json::json!({ "error": e })),
            };
            let _ = log.emit(lh_log::Stage::Voice, event.0, event.1);
        }
    }
    // Every mode: headless API tasks need screens too.
    rt.start_capture_loop();

    // -- Tauri ----------------------------------------------------------------
    // The window is told where its app listens; without this it asked 7480
    // whatever `--port` or `control_port` said.
    // The token rides in the URL FRAGMENT: fragments never reach the asset
    // server, and the same bundle stays framework-free for LiteSuite hosting.
    let url = format!("index.html?api=http://127.0.0.1:{}#t={token_for_ui}", api.port());
    tauri::Builder::default()
        .manage(rt.clone())
        .setup(move |app| {
            if headless {
                return Ok(());
            }
            if !hosted {
                build_window(app.handle(), &url)?;
            }
            build_tray(app, &url)?;
            if let Some(first) = instance.as_ref().filter(|i| i.first) {
                let app = app.handle().clone();
                first.on_show(move || open_window(&app, &url));
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn build_window(app: &tauri::AppHandle, url: &str) -> tauri::Result<()> {
    let win = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App(url.into()))
        .title("LiteHands")
        .inner_size(1000.0, 700.0)
        .build()?;
    // Closing the window hides it; the tray (and the API) live on.
    let win2 = win.clone();
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = win2.hide();
        }
    });
    Ok(())
}

/// The window back in front, wherever it is: hidden, minimised, or (hosted)
/// not there yet.
fn open_window(app: &tauri::AppHandle, url: &str) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        return;
    }
    // Building a window inside an event handler locks up on Windows.
    let (app, url) = (app.clone(), url.to_string());
    std::thread::spawn(move || {
        let _ = build_window(&app, &url);
    });
}

// ---------------------------------------------------------------------------
// Tray (T5.3: the same toggles as the mode strip)
// ---------------------------------------------------------------------------

fn build_tray(app: &tauri::App, url: &str) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
    let menu = build_tray_menu(app)?;
    let (from_menu, from_icon) = (url.to_string(), url.to_string());
    let mut builder = tauri::tray::TrayIconBuilder::with_id("litehands").tooltip("LiteHands");
    // The window icon doubles as the tray icon (bundled via tauri.conf icons).
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let tray = builder
        .menu(&menu)
        // A left click opens the window, a right click the menu.
        .show_menu_on_left_click(false)
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                open_window(tray.app_handle(), &from_icon);
            }
        })
        .on_menu_event(move |app, event| {
            let rt = app.state::<Arc<Runtime>>();
            match event.id.as_ref() {
                "open" => open_window(app, &from_menu),
                "listen_off" => {
                    let _ = rt.apply_mode(serde_json::json!({ "listen": "off" }));
                }
                "listen_always" => {
                    let _ = rt.apply_mode(serde_json::json!({ "listen": "always" }));
                }
                "listen_ptt" => {
                    let _ = rt.apply_mode(serde_json::json!({ "listen": "ptt" }));
                }
                "act_auto" => {
                    let _ = rt.apply_mode(serde_json::json!({ "act": "auto" }));
                }
                "act_confirm" => {
                    let _ = rt.apply_mode(serde_json::json!({ "act": "confirm" }));
                }
                "halt" => {
                    let _ = rt.safety.halt("tray");
                }
                "resume" => {
                    if let Err(e) = rt.resume("tray") {
                        let _ = rt.log.emit(lh_log::Stage::Task, "resume_refused", serde_json::json!({ "error": e }));
                    }
                }
                _ => {}
            }
            // Refresh check states by replacing the menu content.
            if let Ok(menu) = build_tray_menu(app) {
                if let Some(tray) = app.try_state::<tauri::tray::TrayIcon>() {
                    let _ = tray.set_menu(Some(menu));
                }
            }
        })
        .build(app)?;
    // TrayIcon is reference-counted: keep a clone alive in managed state,
    // or the icon is removed when this local drops.
    app.manage(tray.clone());
    Ok(())
}

fn build_tray_menu<R: tauri::Runtime, M: tauri::Manager<R>>(
    app: &M,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{CheckMenuItemBuilder, Menu, MenuItemBuilder, PredefinedMenuItem};

    let rt = app.state::<Arc<Runtime>>();
    let snap = rt.snapshot();

    let menu = Menu::new(app)?;
    let open = MenuItemBuilder::with_id("open", "Open LiteHands").build(app)?;
    let listen_off =
        CheckMenuItemBuilder::with_id("listen_off", "Listen: Off (microphone closed)").build(app)?;
    listen_off.set_checked(snap.listen == "off")?;
    let listen_always =
        CheckMenuItemBuilder::with_id("listen_always", "Listen: Always").build(app)?;
    let listen_ptt = CheckMenuItemBuilder::with_id("listen_ptt", "Listen: PTT").build(app)?;
    listen_always.set_checked(snap.listen == "always")?;
    listen_ptt.set_checked(snap.listen == "ptt")?;
    let act_auto = CheckMenuItemBuilder::with_id("act_auto", "Act: Auto").build(app)?;
    let act_confirm = CheckMenuItemBuilder::with_id("act_confirm", "Act: Confirm").build(app)?;
    act_auto.set_checked(snap.act == "auto")?;
    act_confirm.set_checked(snap.act == "confirm")?;
    let halt = MenuItemBuilder::with_id("halt", "Halt").build(app)?;
    let resume = MenuItemBuilder::with_id("resume", "Resume").enabled(rt.safety.is_halted()).build(app)?;
    let quit = PredefinedMenuItem::quit(app, None)?;

    menu.append(&open)?;
    menu.append(&listen_off)?;
    menu.append(&listen_always)?;
    menu.append(&listen_ptt)?;
    menu.append(&act_auto)?;
    menu.append(&act_confirm)?;
    menu.append(&halt)?;
    menu.append(&resume)?;
    menu.append(&quit)?;
    Ok(menu)
}