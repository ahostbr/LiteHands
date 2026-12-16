// Release builds get no console window (tray app); debug keeps one.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;
use std::time::Duration;

use tauri::Manager;

use litehands_app_lib::runtime::{AppSettings, Runtime};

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
    /// Force the window even when a LiteSuite bridge is detected.
    force_window: bool,
    port: Option<u16>,
    token_file: Option<std::path::PathBuf>,
    settings_file: Option<std::path::PathBuf>,
}

fn parse_args(argv: impl Iterator<Item = String>) -> Args {
    let mut args = Args {
        hosted: false,
        headless: false,
        force_window: false,
        port: None,
        token_file: None,
        settings_file: None,
    };
    let mut it = argv.peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--hosted" => args.hosted = true,
            "--headless" => args.headless = true,
            "--window" => args.force_window = true,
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
            _ => {}
        }
    }
    args
}

/// T5.5 detection: the LiteSuite bridge answers on 127.0.0.1:7423.
fn litesuite_bridge_open() -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 7423));
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn main() {
    // Before any window or monitor query, so every coordinate LiteHands
    // reads, draws and clicks is in physical pixels.
    let _ = lh_perceive::capture::set_dpi_awareness();
    let args = parse_args(std::env::args().skip(1));

    // -- logging (harness contract env honored by lh-log) -----------------
    let run_id = std::env::var("LITEHANDS_RUN_ID").unwrap_or_else(|_| "app".to_string());
    let log = Arc::new(Log::open(&run_id).expect("lh-log open"));
    let safety = Safety::new(log.clone(), None);

    // -- settings + runtime ------------------------------------------------
    let settings_path = args
        .settings_file
        .clone()
        .unwrap_or_else(AppSettings::path);
    let settings = AppSettings::load(&settings_path);
    let default_port = settings.control_port;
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

    // -- control API (T5.4) -------------------------------------------------
    let rt_task = rt.clone();
    let task_handler: TaskHandler = Arc::new(move |id, transcript| {
        rt_task.submit_spawn(id, transcript, "api");
        Ok(())
    });
    let rt_mode = rt.clone();
    let mode_setter: ModeSetter = Arc::new(move |body| rt_mode.apply_mode(body));
    let frames = rt.frames.clone();
    let port = args.port.unwrap_or(default_port);
    let (rt_confirm, rt_resume, rt_pending) = (rt.clone(), rt.clone(), rt.clone());
    let controls = Controls {
        confirm: Some(Arc::new(move |id, yes| {
            rt_confirm.runner.answer(id, yes).map(|p| p.to_json())
        })),
        resume: Some(Arc::new(move || rt_resume.resume("control-api"))),
        pending: Some(Arc::new(move || rt_pending.runner.pending().map(|p| p.to_json()))),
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
    let hosted = args.hosted || (!args.force_window && litesuite_bridge_open());
    let headless = args.headless;
    let token_for_ui = if headless {
        String::new()
    } else {
        api.token().to_string()
    };

    // -- runtime-only threads (never in headless: no mic, no screen) --------
    if !headless {
        match rt.start_voice(rt.clone()) {
            Ok(()) => {
                let _ = log.emit(lh_log::Stage::Voice, "voice_started", serde_json::json!({}));
            }
            Err(e) => {
                // No mic / no TTS: the app still runs typed + API turns.
                let _ = log.emit(
                    lh_log::Stage::Voice,
                    "voice_disabled",
                    serde_json::json!({ "error": e }),
                );
            }
        }
        if rt.snapshot().listen == "ptt" {
            // Install-on-start for a persisted PTT mode; failure degrades
            // to "PTT never fires", logged, not fatal.
            let _ = rt.apply_mode(serde_json::json!({ "listen": "ptt" }));
        }
        rt.start_capture_loop();
    }

    // -- Tauri ----------------------------------------------------------------
    tauri::Builder::default()
        .manage(rt.clone())
        .setup(move |app| {
            if headless {
                return Ok(());
            }
            if !hosted {
                let win = tauri::WebviewWindowBuilder::new(
                    app,
                    "main",
                    // The token rides in the URL FRAGMENT: fragments never
                    // reach the asset server, and the same bundle stays
                    // framework-free for LiteSuite hosting.
                    tauri::WebviewUrl::App(format!("index.html#t={token_for_ui}").into()),
                )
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
            }
            build_tray(app)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

// ---------------------------------------------------------------------------
// Tray (T5.3: the same toggles as the mode strip)
// ---------------------------------------------------------------------------

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let menu = build_tray_menu(app)?;
    let mut builder = tauri::tray::TrayIconBuilder::with_id("litehands").tooltip("LiteHands");
    // The window icon doubles as the tray icon (bundled via tauri.conf icons).
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let tray = builder
        .menu(&menu)
        .on_menu_event(|app, event| {
            let rt = app.state::<Arc<Runtime>>();
            match event.id.as_ref() {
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
    let quit = PredefinedMenuItem::quit(app, None)?;

    menu.append(&listen_always)?;
    menu.append(&listen_ptt)?;
    menu.append(&act_auto)?;
    menu.append(&act_confirm)?;
    menu.append(&halt)?;
    menu.append(&quit)?;
    Ok(menu)
}