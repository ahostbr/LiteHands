//! Actions (T3.3) + the ONE Auto/Confirm toggle (T3.5).
//!
//! Every action logs its `act` line BEFORE touching the backend, checks the
//! [`Safety`](crate::safety::Safety) halt flag, and — in Confirm mode — shows
//! the action on the [`Surface`] (the overlay), logs `act/confirm_wait`, and
//! blocks until an answer arrives or a halt drops it.
//!
//! An answer only counts while an action is waiting for it: a "yes" said
//! before anything is pending is refused, never saved for the next action.

use std::{
    sync::{Arc, Condvar, Mutex, RwLock},
    time::Duration,
};

use lh_log::{Log, Stage, events};
use serde_json::{Value, json};

use crate::{
    guard::{ProtectedWindows, WindowProbe},
    input::{Button, InputBackend, InputEvent, MouseEvent},
    risk::{self, RiskDesk},
    safety::Safety,
};

/// How long a step the risk check stopped waits for a yes in Auto mode
/// before it counts as a no (nobody may be there: a headless run).
pub const RISK_WAIT: Duration = Duration::from_secs(60);

/// What the risk check is told about a step, before anything is read.
#[derive(Clone, Copy)]
enum Risky<'a> {
    No,
    Click(i32, i32),
    Type(&'a str),
    Keys(&'a [u16]),
}

/// The one toggle (D6): Auto injects immediately; Confirm draws, waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Confirm,
}

/// An action waiting for a yes in Confirm mode.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAction {
    /// Counts up per runner, so an answer can name the action it is for.
    pub id: u64,
    /// click | type | scroll | key | run_command | open_app | open_url | write_file
    pub kind: String,
    /// One line for people: what happens on yes.
    pub summary: String,
    /// Where it lands on the virtual desktop, when it has a place.
    pub at: Option<(i32, i32)>,
}

impl PendingAction {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "kind": self.kind,
            "summary": self.summary,
            "at": self.at.map(|(x, y)| json!({ "x": x, "y": y })),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    Ring,
    Box,
    Arrow,
}

impl MarkKind {
    pub fn name(&self) -> &'static str {
        match self {
            MarkKind::Ring => "ring",
            MarkKind::Box => "box",
            MarkKind::Arrow => "arrow",
        }
    }
}

/// Something the model draws on the overlay to show the user (T3.1), in
/// virtual-desktop pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub kind: MarkKind,
    pub at: (i32, i32),
    /// Box: the opposite corner. Arrow: the tip. Ring: unused.
    pub to: Option<(i32, i32)>,
    pub label: Option<String>,
}

/// Where the user sees what LiteHands is doing: the overlay in the app, a
/// recorder in tests.
pub trait Surface: Send + Sync {
    /// The driving indicator: on while a task may send input. Off also
    /// removes the pointer ring and the marks.
    fn driving(&self, on: bool);
    /// The action waiting for a yes, or `None` once it is answered or dropped.
    fn pending(&self, action: Option<&PendingAction>);
    /// The pointer ring where the mouse was last sent.
    fn pointer(&self, _at: Option<(i32, i32)>) {}
    /// A mark the model drew; it stays until the task ends.
    fn mark(&self, _mark: &Mark) {}
    /// pccontrol's progress display (Ryan 2026-09-09: "the images are meant
    /// to be a 'progress' display"): the action's gold badge at `at` (beside
    /// the pointer when `None`); a click also flashes the gold marker there.
    fn action(&self, _badge: Badge, _at: Option<(i32, i32)>) {}
    /// The typing strip beside the pointer for `ms`, before text goes in.
    fn typing(&self, _ms: u64) {}
}

/// The gold action badges (assets/overlay/<name>-badge.png, pccontrol's set).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Click,
    DoubleClick,
    RightClick,
    Drag,
    Scroll,
    Select,
    Close,
    Launch,
    Inspect,
    Screenshot,
}

impl Badge {
    pub const ALL: [Badge; 10] = [
        Badge::Click,
        Badge::DoubleClick,
        Badge::RightClick,
        Badge::Drag,
        Badge::Scroll,
        Badge::Select,
        Badge::Close,
        Badge::Launch,
        Badge::Inspect,
        Badge::Screenshot,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Badge::Click => "click",
            Badge::DoubleClick => "doubleclick",
            Badge::RightClick => "rightclick",
            Badge::Drag => "drag",
            Badge::Scroll => "scroll",
            Badge::Select => "select",
            Badge::Close => "close",
            Badge::Launch => "launch",
            Badge::Inspect => "inspect",
            Badge::Screenshot => "screenshot",
        }
    }

    /// A click marker flashes with it (pccontrol: click, dblclick, rclick).
    pub fn is_click(self) -> bool {
        matches!(self, Badge::Click | Badge::DoubleClick | Badge::RightClick)
    }
}

/// How long the typing strip plays for `chars` characters: at least one
/// loop (1.5 s), longer for long text (pccontrol `_typing_ms`).
pub fn typing_ms(chars: usize) -> u64 {
    (400 + 15 * chars as u64).max(1500)
}

#[derive(Default)]
struct ConfirmSlot {
    pending: Option<PendingAction>,
    answer: Option<bool>,
    last_id: u64,
}

pub struct ActionRunner {
    backend: Arc<dyn InputBackend>,
    safety: Arc<Safety>,
    log: Arc<Log>,
    task_id: Option<String>,
    mode: Mutex<Mode>,
    slot: Mutex<ConfirmSlot>,
    answered: Condvar,
    surface: RwLock<Option<Arc<dyn Surface>>>,
    /// Harness runs only: windows open before the run, never to be touched.
    guard: RwLock<Option<Arc<ProtectedWindows>>>,
    /// The live desktop for focus_window (a fake in tests).
    desktop: RwLock<Option<Arc<dyn WindowProbe>>>,
    /// Idea #5: where the risk check reads the desktop. None: no check
    /// (tests and probes; the app sets the live one).
    risk_desk: RwLock<Option<Arc<dyn RiskDesk>>>,
    /// The running task's request, in the user's words.
    request: RwLock<String>,
    /// How long a risky step waits in Auto mode ([`RISK_WAIT`]).
    risk_wait: Mutex<Duration>,
    /// Live runs: the user's own input pauses the run.
    human: RwLock<Option<Arc<crate::human::HumanWatch>>>,
    /// The folder the user has named for LiteHands' own reading and writing.
    /// A file anywhere else asks first, in every mode. None: every file asks.
    work_folder: RwLock<Option<std::path::PathBuf>>,
    /// What this task has read that the user did not write (a file, a page):
    /// the first such thing, by name. While it is set, a command, a program
    /// start, a link and a file write ask for a yes in every mode.
    text_read: RwLock<Option<String>>,
}

impl ActionRunner {
    pub fn new(
        backend: Arc<dyn InputBackend>,
        safety: Arc<Safety>,
        log: Arc<Log>,
        task_id: Option<String>,
        mode: Mode,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            safety,
            log,
            task_id,
            mode: Mutex::new(mode),
            slot: Mutex::new(ConfirmSlot::default()),
            answered: Condvar::new(),
            surface: RwLock::new(None),
            guard: RwLock::new(None),
            desktop: RwLock::new(default_desktop()),
            risk_desk: RwLock::new(None),
            request: RwLock::new(String::new()),
            risk_wait: Mutex::new(RISK_WAIT),
            human: RwLock::new(None),
            work_folder: RwLock::new(None),
            text_read: RwLock::new(None),
        })
    }

    /// The task has taken in text its user did not write (`what` names it:
    /// "the file C:\x.txt"). Text that is read is never an instruction, and
    /// the model cannot be trusted to know that, so from here to the end of
    /// the task the steps that reach beyond the screen ask first, see
    /// [`ActionRunner::text_read_risk`].
    pub fn note_text_read(&self, what: &str) {
        let mut slot = self.text_read.write().unwrap();
        if slot.is_none() {
            *slot = Some(what.to_string());
        }
    }

    /// Why a command, a program start, a link or a file write needs a yes
    /// now: this task has read text from outside. `None` before that.
    pub fn text_read_risk(&self) -> Option<String> {
        let read = self.text_read.read().unwrap().clone()?;
        Some(format!("LiteHands has read {read} in this task, and may be doing what that text says"))
    }

    /// Name (or un-name) the folder in which files are read and written
    /// without asking.
    pub fn set_work_folder(&self, folder: Option<std::path::PathBuf>) {
        *self.work_folder.write().unwrap() = folder;
    }

    /// Why touching `path` needs the user's yes: it lies outside the folder
    /// they named (or they named none). `None` inside that folder.
    ///
    /// The path is resolved first (`..`, links, short names), so a path that
    /// only looks as if it were inside does not pass. A file that does not
    /// exist yet is judged by the folder it would be made in.
    pub fn file_risk(&self, path: &std::path::Path) -> Option<String> {
        let folder = self.work_folder.read().unwrap().clone();
        let Some(folder) = folder.and_then(|f| f.canonicalize().ok()) else {
            return Some("no folder is named for LiteHands' own files".into());
        };
        let resolved = path.canonicalize().ok().or_else(|| {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
            Some(parent.canonicalize().ok()?.join(path.file_name()?))
        });
        match resolved {
            Some(p) if p.starts_with(&folder) => None,
            _ => Some(format!("the file is outside your folder {}", folder.display())),
        }
    }

    /// The gate for a tool step with a risk already found (a nasty command, a
    /// file outside the user's folder). With a reason it waits for a yes in
    /// EVERY mode, in Auto [`RISK_WAIT`] at most; without one it is
    /// [`ActionRunner::wait_for_confirm`].
    pub fn wait_for_confirm_because(&self, kind: &str, summary: &str, reason: Option<String>) -> Result<(), String> {
        let Some(reason) = reason else {
            return self.wait_for_confirm(kind, summary);
        };
        let data = json!({ "kind": kind, "reason": reason, "mode": format!("{:?}", self.mode()) });
        let _ = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Task, "risk_confirm", data),
            None => self.log.emit(Stage::Task, "risk_confirm", data),
        };
        let summary = format!("{summary} (needs your yes: {reason})");
        let within = match self.mode() {
            Mode::Confirm => None,
            Mode::Auto => Some(*self.risk_wait.lock().unwrap()),
        };
        self.confirm_wait(kind, summary, None, within)
    }

    /// Another wait for a risky step's yes in Auto mode (tests).
    pub fn set_risk_wait(&self, wait: Duration) {
        *self.risk_wait.lock().unwrap() = wait;
    }

    /// Turn the risk check on (idea #5) with where it reads the desktop.
    pub fn set_risk_desk(&self, desk: Arc<dyn RiskDesk>) {
        *self.risk_desk.write().unwrap() = Some(desk);
    }

    /// The running task's request (the agent loop sets it per task): a risky
    /// word the user said themselves does not ask again.
    pub fn set_request(&self, request: &str) {
        *self.request.write().unwrap() = request.to_string();
        // A new task (or its end): nothing has been read yet.
        *self.text_read.write().unwrap() = None;
    }

    /// Replace the desktop focus_window talks to (tests pass a fake).
    pub fn set_desktop(&self, desktop: Arc<dyn WindowProbe>) {
        *self.desktop.write().unwrap() = Some(desktop);
    }

    /// Bring one of the run's windows to the front by part of its title.
    /// Windows open before a guarded run are never chosen. Returns the title.
    pub fn focus_window(&self, needle: &str) -> Result<String, String> {
        let desk = self.desktop.read().unwrap().clone().ok_or("no desktop to focus windows on")?;
        let guard = self.guard.read().unwrap().clone();
        if guard.as_ref().is_some_and(|g| g.area().is_some()) {
            // A live run beside the user: the focus is never forced.
            let e = "refused: focus_window is off in this run (the user is working on the other monitors and the \
                     focus is never forced); click inside your own window on monitor 1 instead"
                .to_string();
            self.log_refusal(&e);
            return Err(e);
        }
        let all = desk.find(needle);
        let allowed = |h: isize| guard.as_ref().is_none_or(|g| !g.is_protected(h));
        let Some((hwnd, title)) = all.iter().find(|(h, _)| allowed(*h)).cloned() else {
            if all.is_empty() {
                return Err(format!("no open window has {needle:?} in its title"));
            }
            let e = format!(
                "refused: every window with {needle:?} in its title was open before this run; open your own"
            );
            self.log_refusal(&e);
            return Err(e);
        };
        self.approve("focus", format!("bring {title:?} to the front"), None)?;
        self.safety.act(|| {
            self.log_act(events::FOCUS, json!({ "hwnd": hwnd, "title": title }))?;
            desk.bring_forward(hwnd)
        })?;
        self.with_surface(|s| s.action(Badge::Select, None));
        Ok(title)
    }

    fn log_refusal(&self, reason: &str) {
        let data = json!({ "reason": reason });
        let _ = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Task, "guard_refused", data),
            None => self.log.emit(Stage::Task, "guard_refused", data),
        };
    }

    /// Protect windows that were open before a harness run (see `guard`).
    pub fn set_guard(&self, guard: Arc<ProtectedWindows>) {
        *self.guard.write().unwrap() = Some(guard);
    }

    fn guarded(&self, f: impl FnOnce(&ProtectedWindows) -> Result<(), String>) -> Result<(), String> {
        // The user's own input first: wait for them to stop (live runs).
        if let Some(h) = self.human.read().unwrap().clone() {
            h.wait_idle(&self.safety, &self.log, self.task_id.as_deref())?;
        }
        let guard = self.guard.read().unwrap().clone();
        let result = match guard.as_ref() {
            Some(g) => f(g),
            None => Ok(()),
        };
        if let Err(e) = &result {
            self.log_refusal(e);
        } else if let Some(g) = guard.as_ref().filter(|g| g.area().is_some()) {
            // Live runs: which window had the focus at every step.
            let data = json!({ "foreground": g.foreground_label() });
            let _ = match &self.task_id {
                Some(t) => self.log.emit_task(t, Stage::Task, "guard_ok", data),
                None => self.log.emit(Stage::Task, "guard_ok", data),
            };
        }
        result
    }

    /// Pause before each step while the user is using the mouse or keyboard
    /// (live runs beside the user).
    pub fn set_human_watch(&self, watch: Arc<crate::human::HumanWatch>) {
        *self.human.write().unwrap() = Some(watch);
    }

    /// For run_command: refused when it drives windows during a guarded run.
    pub fn check_command(&self, command: &str) -> Result<(), String> {
        self.guarded(|g| g.check_command(command))
    }

    /// For open_url: refused during a guarded run (it lands in an open window).
    pub fn check_open_url(&self) -> Result<(), String> {
        self.guarded(|g| g.check_open_url())
    }

    pub fn set_surface(&self, surface: Arc<dyn Surface>) {
        *self.surface.write().unwrap() = Some(surface);
    }

    /// Turn the driving indicator on or off (the agent loop does, per task).
    pub fn set_driving(&self, on: bool) {
        if let Some(s) = self.surface.read().unwrap().as_ref() {
            s.driving(on);
        }
    }

    fn show_pending(&self, action: Option<&PendingAction>) {
        if let Some(s) = self.surface.read().unwrap().as_ref() {
            s.pending(action);
        }
    }

    fn with_surface(&self, f: impl FnOnce(&dyn Surface)) {
        if let Some(s) = self.surface.read().unwrap().as_ref() {
            f(s.as_ref());
        }
    }

    pub fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    /// Answer the action that is waiting. `id`, when given, must be the
    /// waiting action's, so a late answer cannot land on the next one.
    /// Refused when nothing is waiting or it was already answered.
    pub fn answer(&self, id: Option<u64>, yes: bool) -> Result<PendingAction, String> {
        let mut slot = self.slot.lock().unwrap();
        let Some(pending) = slot.pending.clone() else {
            return Err("nothing is waiting for a yes".to_string());
        };
        if id.is_some_and(|id| id != pending.id) {
            return Err(format!("action {} is waiting, not {}", pending.id, id.unwrap_or_default()));
        }
        if slot.answer.is_some() {
            return Err(format!("action {} was already answered", pending.id));
        }
        slot.answer = Some(yes);
        self.answered.notify_all();
        Ok(pending)
    }

    /// Yes to whatever is waiting; false when nothing is.
    pub fn confirm(&self) -> bool {
        self.answer(None, true).is_ok()
    }

    /// The action waiting for a yes, if any.
    pub fn pending(&self) -> Option<PendingAction> {
        self.slot.lock().unwrap().pending.clone()
    }

    /// The gate for tools that are not input actions (run_command, open_app,
    /// open_url, write_file): in Confirm mode, wait for a yes.
    pub fn wait_for_confirm(&self, kind: &str, summary: &str) -> Result<(), String> {
        self.approve(kind, summary.to_string(), None)
    }

    fn log_act(&self, event: &str, data: serde_json::Value) -> Result<(), String> {
        let result = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Act, event, data),
            None => self.log.emit(Stage::Act, event, data),
        };
        result.map_err(|e| format!("log {event}: {e}"))
    }

    /// Confirm gate: publish the action, log confirm_wait, show it, then
    /// block until it is answered or a halt drops it.
    fn confirm_wait(&self, kind: &str, summary: String, at: Option<(i32, i32)>, within: Option<Duration>) -> Result<(), String> {
        let action = {
            let mut slot = self.slot.lock().unwrap();
            slot.last_id += 1;
            let action = PendingAction { id: slot.last_id, kind: kind.to_string(), summary, at };
            slot.pending = Some(action.clone());
            slot.answer = None;
            action
        };
        let result = self.wait_answer(&action, within);
        {
            let mut slot = self.slot.lock().unwrap();
            slot.pending = None;
            slot.answer = None;
        }
        self.show_pending(None);
        result
    }

    fn wait_answer(&self, action: &PendingAction, within: Option<Duration>) -> Result<(), String> {
        // Inside the gate: an act line is never written after a halt line.
        self.safety.act(|| self.log_act(events::CONFIRM_WAIT, action.to_json()))?;
        self.show_pending(Some(action));
        let until = within.map(|d| std::time::Instant::now() + d);
        let mut slot = self.slot.lock().unwrap();
        let answer = loop {
            if let Some(yes) = slot.answer {
                break Some(yes);
            }
            self.safety.check()?;
            if until.is_some_and(|u| std::time::Instant::now() >= u) {
                break None;
            }
            slot = self.answered.wait_timeout(slot, Duration::from_millis(50)).unwrap().0;
        };
        drop(slot);
        let yes = answer == Some(true);
        let data = json!({ "id": action.id, "answer": match answer { Some(true) => "yes", Some(false) => "no", None => "timeout" } });
        let _ = match &self.task_id {
            Some(task_id) => self.log.emit_task(task_id, Stage::Task, "confirm_answer", data),
            None => self.log.emit(Stage::Task, "confirm_answer", data),
        };
        match answer {
            _ if yes => Ok(()),
            None => Err(format!("no answer within {:?}, not done: {}", within.unwrap_or_default(), action.summary)),
            _ => Err(format!("declined: {}", action.summary)),
        }
    }

    fn inject(&self, ev: InputEvent) -> Result<(), String> {
        let human = self.human.read().unwrap().clone();
        if let Some(h) = &human {
            h.note_inject();
        }
        let r = self.backend.send(&ev);
        if let Some(h) = &human {
            h.note_inject();
        }
        r
    }

    /// Confirm mode waits for a yes; Auto passes straight through.
    fn approve(&self, kind: &str, summary: String, at: Option<(i32, i32)>) -> Result<(), String> {
        self.approve_step(kind, summary, at, Risky::No)
    }

    /// The same, after the risk check (idea #5): a risky step waits for a
    /// yes in Auto mode too ([`RISK_WAIT`] at most), and says why.
    fn approve_step(&self, kind: &str, summary: String, at: Option<(i32, i32)>, step: Risky) -> Result<(), String> {
        let reason = self.risk_of(kind, step);
        let summary = match &reason {
            Some(r) => format!("{summary} (needs your yes: {r})"),
            None => summary,
        };
        match (self.mode(), reason) {
            (Mode::Confirm, _) => self.confirm_wait(kind, summary, at, None),
            (Mode::Auto, Some(_)) => {
                let wait = *self.risk_wait.lock().unwrap();
                self.confirm_wait(kind, summary, at, Some(wait))
            }
            (Mode::Auto, None) => self.safety.check(),
        }
    }

    /// Why a step needs a yes, logged as `risk_confirm` (or `risk_waived`).
    fn risk_of(&self, kind: &str, step: Risky) -> Option<String> {
        let desk = self.risk_desk.read().unwrap().clone()?;
        let target;
        let step = match step {
            Risky::No => return None,
            Risky::Click(x, y) => {
                target = desk.target_at(x, y);
                risk::Step::Click { target: target.as_deref() }
            }
            Risky::Type(t) => risk::Step::Type(t),
            Risky::Keys(v) => risk::Step::Keys(v),
        };
        let window = desk.foreground();
        let request = self.request.read().unwrap().clone();
        let v = risk::assess(step, window.as_ref(), &request);
        let title = window.map(|w| w.title).unwrap_or_default();
        let log = |event: &str, data: Value| {
            let _ = match &self.task_id {
                Some(task_id) => self.log.emit_task(task_id, Stage::Task, event, data),
                None => self.log.emit(Stage::Task, event, data),
            };
        };
        if let Some(word) = &v.waived {
            log("risk_waived", json!({ "kind": kind, "word": word, "window": title }));
        }
        if let Some(reason) = &v.confirm {
            log("risk_confirm", json!({ "kind": kind, "reason": reason, "window": title, "mode": format!("{:?}", self.mode()) }));
        }
        v.confirm
    }

    pub fn point(&self, x: i32, y: i32) -> Result<(), String> {
        // Pointing touches nothing: only a limited run's area applies.
        self.guarded(|g| g.point_in_area(x, y))?;
        // Every action logs FIRST, then injects (T3.3), both inside
        // `Safety::act` so a halt cannot land between the two.
        self.safety.act(|| {
            self.log_act(events::POINT, json!({ "x": x, "y": y }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x, y }))
        })?;
        self.with_surface(|s| s.pointer(Some((x, y))));
        Ok(())
    }

    pub fn double_click(&self, x: i32, y: i32, button: Button) -> Result<(), String> {
        self.guarded(|g| g.check_at(x, y))?;
        self.approve_step("click", format!("{button:?} double click at {x}, {y}"), Some((x, y)), Risky::Click(x, y))?;
        self.safety.act(|| {
            self.log_act(events::CLICK, json!({ "x": x, "y": y, "button": format!("{button:?}"), "count": 2 }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x, y }))?;
            for _ in 0..2 {
                self.inject(InputEvent::Mouse(MouseEvent::Down { button }))?;
                self.inject(InputEvent::Mouse(MouseEvent::Up { button }))?;
            }
            Ok(())
        })?;
        self.show_click(Badge::DoubleClick, x, y);
        Ok(())
    }

    /// The pointer moves to a click, and the click's badge and marker show.
    fn show_click(&self, badge: Badge, x: i32, y: i32) {
        self.with_surface(|s| {
            s.pointer(Some((x, y)));
            s.action(badge, Some((x, y)));
        });
    }

    /// Press at `from`, move to `to` in steps (apps need to see motion to
    /// start a drag), release. Each step is its own gated action, so a halt
    /// mid-drag stops it and the halt hook lets go of the button.
    pub fn drag(&self, from: (i32, i32), to: (i32, i32), button: Button) -> Result<(), String> {
        const STEPS: i32 = 8;
        self.guarded(|g| g.check_at(from.0, from.1).and(g.check_at(to.0, to.1)))?;
        self.approve(
            "drag",
            format!("{button:?} drag from {}, {} to {}, {}", from.0, from.1, to.0, to.1),
            Some(from),
        )?;
        self.safety.act(|| {
            self.log_act(
                events::DRAG,
                json!({ "x": from.0, "y": from.1, "to_x": to.0, "to_y": to.1, "button": format!("{button:?}") }),
            )?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x: from.0, y: from.1 }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Down { button }))
        })?;
        let rest = (|| -> Result<(), String> {
            for i in 1..=STEPS {
                std::thread::sleep(Duration::from_millis(15));
                let x = from.0 + (to.0 - from.0) * i / STEPS;
                let y = from.1 + (to.1 - from.1) * i / STEPS;
                self.safety.act(|| self.inject(InputEvent::Mouse(MouseEvent::Move { x, y })))?;
            }
            self.safety.act(|| self.inject(InputEvent::Mouse(MouseEvent::Up { button })))
        })();
        if rest.is_err() && !self.safety.is_halted() {
            // Never leave the button down; a halt's own hook does this too.
            let _ = self.backend.release_held();
        }
        if rest.is_ok() {
            self.with_surface(|s| {
                s.pointer(Some(to));
                s.action(Badge::Drag, Some(to));
            });
        }
        rest
    }

    /// Show the user something on the overlay. Touches no input, so it
    /// never waits for a yes.
    pub fn draw(&self, mark: Mark) -> Result<(), String> {
        self.safety.act(|| {
            self.log_act(
                events::DRAW,
                json!({
                    "kind": mark.kind.name(),
                    "x": mark.at.0,
                    "y": mark.at.1,
                    "to": mark.to.map(|(x, y)| json!({ "x": x, "y": y })),
                    "label": mark.label,
                }),
            )
        })?;
        self.with_surface(|s| s.mark(&mark));
        Ok(())
    }

    pub fn click(&self, x: i32, y: i32, button: Button) -> Result<(), String> {
        self.guarded(|g| g.check_at(x, y))?;
        self.approve_step("click", format!("{button:?} click at {x}, {y}"), Some((x, y)), Risky::Click(x, y))?;
        self.safety.act(|| {
            self.log_act(events::CLICK, json!({ "x": x, "y": y, "button": format!("{button:?}") }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Move { x, y }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Down { button }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Up { button }))
        })?;
        // pccontrol maps a middle click to the right-click badge too.
        self.show_click(if button == Button::Left { Badge::Click } else { Badge::RightClick }, x, y);
        Ok(())
    }

    pub fn type_text(&self, text: &str) -> Result<(), String> {
        self.guarded(|g| g.check_foreground())?;
        self.approve_step("type", format!("type {text:?}"), None, Risky::Type(text))?;
        self.safety.act(|| self.log_act(events::TYPE, json!({ "text": text })))?;
        // pccontrol plays the typing strip before the text goes in.
        self.with_surface(|s| s.typing(typing_ms(text.chars().count())));
        // One gate per character: a halt stops the rest of a long text, and
        // focus moving to a protected window mid-text stops it too.
        for c in text.chars() {
            self.guarded(|g| g.check_foreground())?;
            self.safety.act(|| self.inject(InputEvent::Char(c)))?;
        }
        Ok(())
    }

    pub fn scroll(&self, amount: i32) -> Result<(), String> {
        // A limited run: the wheel lands under the cursor, which the user may
        // have left on their own monitor; over the run's focused window first.
        let to = self.guard.read().unwrap().as_ref().and_then(|g| g.scroll_point());
        if let Some((x, y)) = to {
            self.point(x, y)?;
        }
        self.guarded(|g| g.check_cursor())?;
        self.approve("scroll", format!("scroll {amount}"), None)?;
        self.safety.act(|| {
            self.log_act(events::SCROLL, json!({ "amount": amount }))?;
            self.inject(InputEvent::Mouse(MouseEvent::Scroll { amount }))
        })?;
        self.with_surface(|s| s.action(Badge::Scroll, to));
        Ok(())
    }

    /// Key chord: pressed together in order, released in reverse.
    pub fn chord(&self, vks: &[u16]) -> Result<(), String> {
        let names: Vec<String> = vks.iter().map(|vk| format!("0x{vk:02X}")).collect();
        self.guarded(|g| g.check_foreground())?;
        self.approve_step("key", format!("press keys {}", names.join("+")), None, Risky::Keys(vks))?;
        // pccontrol plays the typing strip for a keypress too.
        self.with_surface(|s| s.typing(typing_ms(0)));
        self.safety.act(|| {
            self.log_act(events::KEY, json!({ "vks": vks }))?;
            let pressed: Result<(), String> =
                vks.iter().try_for_each(|vk| self.inject(InputEvent::Key { vk: *vk, down: true }));
            if let Err(e) = pressed {
                // Never leave Ctrl or Alt stuck down after a half chord.
                let _ = self.backend.release_held();
                return Err(e);
            }
            vks.iter().rev().try_for_each(|vk| self.inject(InputEvent::Key { vk: *vk, down: false }))
        })
    }
}

/// The live desktop on Windows; none elsewhere.
fn default_desktop() -> Option<Arc<dyn WindowProbe>> {
    #[cfg(windows)]
    {
        Some(Arc::new(crate::guard::Win32Probe))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::RecordingBackend;

    fn runner(tag: &str, mode: Mode) -> (Arc<ActionRunner>, Arc<RecordingBackend>, Arc<Log>) {
        let dir = std::env::temp_dir().join(format!("lh-act-actions-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), Some("t1".into()));
        let runner = ActionRunner::new(backend.clone(), safety, log.clone(), Some("t1".into()), mode);
        (runner, backend, log)
    }

    #[test]
    fn auto_mode_injects_and_logs_in_order() {
        let (runner, backend, log) = runner("auto", Mode::Auto);
        runner.point(100, 200).unwrap();
        runner.click(100, 200, Button::Left).unwrap();
        runner.type_text("hi").unwrap();
        assert_eq!(
            backend.names(),
            vec!["mouse_move", "mouse_move", "mouse_down", "mouse_up", "char", "char"]
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        for event in ["point", "click", "type"] {
            assert!(text.contains(&format!("\"{event}\"")), "missing {event} line");
        }
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-auto"));
    }

    struct FakeRiskDesk {
        window: crate::guard::WindowFacts,
        target: Option<String>,
    }
    impl RiskDesk for FakeRiskDesk {
        fn foreground(&self) -> Option<crate::guard::WindowFacts> {
            Some(self.window.clone())
        }
        fn target_at(&self, _x: i32, _y: i32) -> Option<String> {
            self.target.clone()
        }
    }
    fn fake_desk(process: &str, target: Option<&str>) -> Arc<FakeRiskDesk> {
        let window = crate::guard::WindowFacts { hwnd: 7, title: "w".into(), class: "c".into(), process: process.into(), root_owner: 7, pid: 1 };
        Arc::new(FakeRiskDesk { window, target: target.map(str::to_string) })
    }

    /// Idea #5: in Auto mode a risky step waits for a yes and says why; a
    /// safe one does not; a no or no answer at all sends nothing.
    #[test]
    fn auto_mode_asks_only_for_risky_steps() {
        let (runner, backend, log) = runner("risk", Mode::Auto);
        runner.set_risk_desk(fake_desk("notepad.exe", Some("Send now")));
        runner.set_request("write a note");
        runner.type_text("hi").unwrap();
        assert_eq!(backend.names().len(), 2, "safe: typed at once");
        // A click on "Send now": waits, the yes lets it through.
        let r2 = runner.clone();
        let answer = std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while r2.pending().is_none() {
                assert!(std::time::Instant::now() < until, "nothing waited");
                std::thread::sleep(Duration::from_millis(5));
            }
            let p = r2.pending().unwrap();
            r2.answer(Some(p.id), true).unwrap();
            p.summary
        });
        runner.click(5, 5, Button::Left).unwrap();
        let summary = answer.join().unwrap();
        assert!(summary.contains("needs your yes: the button says \"Send now\""), "{summary}");
        assert_eq!(backend.names().len(), 5, "clicked after the yes");
        // The user said "send": no question.
        runner.set_request("send the email");
        runner.click(5, 5, Button::Left).unwrap();
        assert_eq!(backend.names().len(), 8);
        // Keys in a terminal, nobody answers: not done after the wait.
        runner.set_risk_desk(fake_desk("windowsterminal.exe", None));
        runner.set_risk_wait(Duration::from_millis(100));
        let err = runner.chord(&[0x11, 0x43]).unwrap_err();
        assert!(err.starts_with("no answer within 100ms, not done") && err.contains("keys in a terminal"), "{err}");
        assert_eq!(backend.names().len(), 8, "nothing sent");
        assert!(runner.pending().is_none());
        let text = std::fs::read_to_string(log.path()).unwrap();
        for ev in ["risk_confirm", "risk_waived", "\"answer\":\"timeout\""] {
            assert!(text.contains(ev), "{ev} logged: {text}");
        }
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-risk"));
    }

    #[test]
    fn protected_windows_get_no_input_and_no_act_line() {
        let (runner, backend, log) = runner("guard", Mode::Auto);
        let (guard, desk) = crate::guard::tests::guard();
        runner.set_guard(Arc::new(guard));
        assert!(runner.click(500, 500, Button::Left).is_err(), "click on a protected window");
        assert!(runner.drag((1500, 500), (500, 500), Button::Left).is_err(), "drop onto one");
        *desk.foreground.lock().unwrap() = 1;
        assert!(runner.type_text("hi").is_err(), "typing into one");
        assert!(runner.chord(&[0x12, 0x73]).is_err(), "Alt+F4 on one");
        assert!(backend.names().is_empty(), "nothing was sent: {:?}", backend.names());
        let text = std::fs::read_to_string(log.path()).unwrap_or_default();
        assert!(!text.contains("\"act\""), "no act line for a refused action: {text}");
        // The run's own window is fine.
        *desk.foreground.lock().unwrap() = 2;
        runner.click(1500, 500, Button::Left).unwrap();
        runner.type_text("ok").unwrap();
        assert!(runner.check_command("Stop-Process -Id 1").is_err());
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("guard_refused"), "refusals are logged: {text}");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-guard"));
    }

    #[test]
    fn focus_window_brings_only_the_runs_own_windows_forward() {
        let (runner, backend, log) = runner("focus", Mode::Auto);
        let (guard, desk) = crate::guard::tests::guard();
        runner.set_desktop(desk.clone());
        runner.set_guard(Arc::new(guard));
        *desk.foreground.lock().unwrap() = 1;
        // Both titles contain "form"; window 1 is protected, so 2 is chosen.
        assert_eq!(runner.focus_window("FORM").unwrap(), "my form - Browser");
        assert_eq!(*desk.foreground.lock().unwrap(), 2);
        let err = runner.focus_window("Ryan's").unwrap_err();
        assert!(err.starts_with("refused"), "{err}");
        assert_eq!(*desk.foreground.lock().unwrap(), 2, "a protected window is never brought forward");
        assert!(runner.focus_window("nothing like it").unwrap_err().contains("no open window"));
        assert!(backend.names().is_empty(), "focusing sends no input");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"focus\""), "the focus is an act line: {text}");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-focus"));
    }

    #[test]
    fn confirm_mode_waits_then_proceeds_after_yes() {
        let (runner, backend, log) = runner("confirm", Mode::Confirm);
        let runner2 = runner.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            assert!(runner2.confirm(), "the click is waiting by now");
        });
        runner.click(10, 20, Button::Left).unwrap();
        assert_eq!(backend.names(), vec!["mouse_move", "mouse_down", "mouse_up"]);
        assert!(runner.pending().is_none(), "the slot is empty again");
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("confirm_wait"), "confirm_wait logged");
        assert!(text.contains("\"answer\":\"yes\""), "the answer is logged: {text}");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-confirm"));
    }

    /// Answer `yes` once something is waiting; returns what it answered.
    fn answer_when_pending(runner: &Arc<ActionRunner>, yes: bool) -> PendingAction {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(p) = runner.pending() {
                return runner.answer(Some(p.id), yes).unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "nothing became pending");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The old 1-slot channel kept a "yes" said while nothing waited and
    /// spent it on the next action. Now that yes is refused.
    #[test]
    fn a_yes_with_nothing_waiting_approves_nothing() {
        let (runner, backend, _log) = runner("early-yes", Mode::Confirm);
        assert!(!runner.confirm(), "nothing is waiting");
        assert!(runner.answer(None, true).unwrap_err().contains("nothing is waiting"));
        let runner2 = runner.clone();
        let click = std::thread::spawn(move || runner2.click(3, 4, Button::Left));
        std::thread::sleep(Duration::from_millis(150));
        assert!(backend.recorded().is_empty(), "the early yes did not approve the click");
        let answered = answer_when_pending(&runner, true);
        assert_eq!((answered.kind.as_str(), answered.at), ("click", Some((3, 4))));
        click.join().unwrap().unwrap();
        assert_eq!(backend.names(), vec!["mouse_move", "mouse_down", "mouse_up"]);
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-early-yes"));
    }

    #[test]
    fn a_no_drops_the_action_and_a_stale_id_is_refused() {
        let (runner, backend, _log) = runner("decline", Mode::Confirm);
        let runner2 = runner.clone();
        let typing = std::thread::spawn(move || runner2.type_text("secret"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pending = loop {
            if let Some(p) = runner.pending() {
                break p;
            }
            assert!(std::time::Instant::now() < deadline, "nothing became pending");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(runner.answer(Some(pending.id + 1), true).is_err(), "an answer for another action");
        runner.answer(Some(pending.id), false).unwrap();
        assert!(runner.answer(Some(pending.id), true).is_err(), "answered once only");
        let err = typing.join().unwrap().unwrap_err();
        assert!(err.contains("declined"), "{err}");
        assert!(backend.recorded().is_empty(), "nothing typed");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-decline"));
    }

    #[test]
    fn double_click_drag_and_draw() {
        let (runner, backend, log) = runner("more-actions", Mode::Auto);
        let surface = Arc::new(RecordingSurface::default());
        runner.set_surface(surface.clone());
        runner.double_click(5, 6, Button::Left).unwrap();
        assert_eq!(
            backend.names(),
            vec!["mouse_move", "mouse_down", "mouse_up", "mouse_down", "mouse_up"]
        );
        runner.drag((0, 0), (80, 40), Button::Left).unwrap();
        let rec = backend.recorded();
        assert_eq!(rec[5], InputEvent::Mouse(MouseEvent::Move { x: 0, y: 0 }));
        assert_eq!(rec[6], InputEvent::Mouse(MouseEvent::Down { button: Button::Left }));
        assert_eq!(rec[rec.len() - 2], InputEvent::Mouse(MouseEvent::Move { x: 80, y: 40 }), "ends at the target");
        assert_eq!(rec[rec.len() - 1], InputEvent::Mouse(MouseEvent::Up { button: Button::Left }));
        assert!(backend.held().is_empty());
        let before = backend.recorded().len();
        runner
            .draw(Mark { kind: MarkKind::Arrow, at: (1, 2), to: Some((3, 4)), label: Some("here".into()) })
            .unwrap();
        runner.point(9, 9).unwrap();
        assert_eq!(backend.recorded().len(), before + 1, "draw sends no input; point moves once");
        assert_eq!(
            *surface.seen.lock().unwrap(),
            vec![
                "pointer 5,6",
                "badge doubleclick Some((5, 6))",
                "pointer 80,40",
                "badge drag Some((80, 40))",
                "mark arrow here",
                "pointer 9,9",
            ],
            "pccontrol's progress display: the pointer follows, each action shows its badge"
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        for event in ["\"drag\"", "\"draw\"", "\"count\":2"] {
            assert!(text.contains(event), "missing {event}");
        }
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-more-actions"));
    }

    #[derive(Default)]
    struct RecordingSurface {
        seen: Mutex<Vec<String>>,
    }

    impl Surface for RecordingSurface {
        fn driving(&self, on: bool) {
            self.seen.lock().unwrap().push(format!("driving {on}"));
        }
        fn pending(&self, action: Option<&PendingAction>) {
            let line = match action {
                Some(a) => format!("pending {}", a.summary),
                None => "pending none".to_string(),
            };
            self.seen.lock().unwrap().push(line);
        }
        fn pointer(&self, at: Option<(i32, i32)>) {
            if let Some((x, y)) = at {
                self.seen.lock().unwrap().push(format!("pointer {x},{y}"));
            }
        }
        fn mark(&self, mark: &Mark) {
            let label = mark.label.clone().unwrap_or_default();
            self.seen.lock().unwrap().push(format!("mark {} {label}", mark.kind.name()));
        }
        fn action(&self, badge: Badge, at: Option<(i32, i32)>) {
            self.seen.lock().unwrap().push(format!("badge {} {at:?}", badge.name()));
        }
        fn typing(&self, ms: u64) {
            self.seen.lock().unwrap().push(format!("typing {ms}"));
        }
    }

    #[test]
    fn typing_plays_the_strip_and_a_scroll_shows_its_badge() {
        let (runner, _backend, _log) = runner("typing-badges", Mode::Auto);
        let surface = Arc::new(RecordingSurface::default());
        runner.set_surface(surface.clone());
        runner.type_text("hi").unwrap();
        runner.chord(&[0x11, 0x41]).unwrap();
        runner.scroll(-3).unwrap();
        assert_eq!(*surface.seen.lock().unwrap(), vec!["typing 1500", "typing 1500", "badge scroll None"]);
    }

    #[test]
    fn the_surface_shows_the_waiting_action_and_clears_it() {
        let (runner, _backend, _log) = runner("surface", Mode::Confirm);
        let surface = Arc::new(RecordingSurface::default());
        runner.set_surface(surface.clone());
        runner.set_driving(true);
        let runner2 = runner.clone();
        let click = std::thread::spawn(move || runner2.click(7, 8, Button::Left));
        answer_when_pending(&runner, true);
        click.join().unwrap().unwrap();
        runner.set_driving(false);
        assert_eq!(
            *surface.seen.lock().unwrap(),
            vec![
                "driving true",
                "pending Left click at 7, 8",
                "pending none",
                "pointer 7,8",
                "badge click Some((7, 8))",
                "driving false",
            ]
        );
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-surface"));
    }

    #[test]
    fn halt_drops_a_queued_confirm_wait() {
        let dir = std::env::temp_dir().join("lh-act-actions3");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test3", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), None);
        let runner = ActionRunner::new(backend.clone(), safety.clone(), log, None, Mode::Confirm);
        // Confirm mode with no "yes" coming: the wait blocks...
        let runner2 = runner.clone();
        let handle = std::thread::spawn(move || runner2.click(1, 2, Button::Left));
        std::thread::sleep(Duration::from_millis(100));
        // ...until halt drops it: the queued action dies, nothing injected.
        safety.halt("shift+esc").unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert!(backend.recorded().is_empty(), "halt dropped the queued click");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn halted_safety_refuses_every_action() {
        let dir = std::env::temp_dir().join("lh-act-actions2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("actions-test2", &dir).unwrap());
        let backend = Arc::new(RecordingBackend::new());
        let safety = Safety::new(log.clone(), None);
        let runner = ActionRunner::new(backend.clone(), safety.clone(), log, None, Mode::Auto);
        safety.halt("shift+esc").unwrap();
        assert!(runner.point(1, 1).is_err());
        assert!(runner.click(1, 1, Button::Left).is_err());
        assert!(runner.type_text("x").is_err());
        assert!(backend.recorded().is_empty(), "no injection after halt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A backend that halts while the third character is being typed.
    struct HaltOnThird {
        inner: RecordingBackend,
        safety: std::sync::OnceLock<Arc<Safety>>,
    }

    impl InputBackend for HaltOnThird {
        fn name(&self) -> &'static str {
            "halt-on-third"
        }
        fn send(&self, ev: &InputEvent) -> Result<(), String> {
            self.inner.send(ev)?;
            if self.inner.recorded().len() == 3 {
                // Another thread, as the panic key would be: it has to wait
                // for the gate this action holds.
                let safety = self.safety.get().unwrap().clone();
                std::thread::spawn(move || safety.halt("mid-typing"));
                let safety = self.safety.get().unwrap();
                while !safety.is_halted() {
                    std::thread::yield_now();
                }
            }
            Ok(())
        }
        fn release_held(&self) -> Result<(), String> {
            self.inner.release_held()
        }
        fn held(&self) -> Vec<String> {
            self.inner.held()
        }
    }

    #[test]
    fn halt_stops_the_rest_of_a_long_text() {
        let dir = std::env::temp_dir().join("lh-act-actions-midtype");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(Log::open_at("midtype", &dir).unwrap());
        let safety = Safety::new(log.clone(), None);
        let backend = Arc::new(HaltOnThird {
            inner: RecordingBackend::new(),
            safety: std::sync::OnceLock::new(),
        });
        let _ = backend.safety.set(safety.clone());
        let runner = ActionRunner::new(backend.clone(), safety, log, None, Mode::Auto);
        let err = runner.type_text("a long sentence").unwrap_err();
        assert!(err.contains("halted"), "{err}");
        assert_eq!(backend.inner.recorded().len(), 3, "nothing typed after the halt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chord_holds_its_keys_together_and_scroll_and_key_are_logged() {
        let (runner, backend, log) = runner("chord", Mode::Auto);
        runner.chord(&[0x11, 0x53]).unwrap(); // Ctrl+S
        runner.scroll(-3).unwrap();
        assert_eq!(
            backend.recorded(),
            vec![
                InputEvent::Key { vk: 0x11, down: true },
                InputEvent::Key { vk: 0x53, down: true },
                InputEvent::Key { vk: 0x53, down: false },
                InputEvent::Key { vk: 0x11, down: false },
                InputEvent::Mouse(MouseEvent::Scroll { amount: -3 }),
            ]
        );
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("\"key\"") && text.contains("\"scroll\""), "{text}");
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("lh-act-actions-chord"));
    }
}