//! Idea #5: a risk check outside the model. In Auto mode a step goes
//! through at once, unless this check finds it risky: then it waits for the
//! user's yes, exactly like a step in Confirm mode. It only ever ADDS a
//! confirmation; the halt, the window guard and Confirm mode are untouched.
//!
//! A pure function of what is known before the step: the action, the text of
//! the control under a click (UI Automation), the typed text, the keys, the
//! foreground window, and the user's own request.
//!
//! The rules follow localdive `src/localdive/safety/policy.py` (read on
//! GitHub only, not copied): a risky word on the clicked control; typing or
//! keys in a terminal; a destructive command in typed text; a card number in
//! typed text (Luhn); Alt+F4 / Ctrl+W, worded more strongly when the title
//! shows unsaved changes. LiteHands additions: the Windows forms of the
//! destructive commands (format c:, rd /s, del /s, Remove-Item -Recurse),
//! and the word rule is waived when the user's own request says that word
//! ("submit it" asked for the Submit click; a page cannot say it for them).

use crate::guard::WindowFacts;

/// Words that make a click on a control risky (whole words, any case).
pub const RISKY_WORDS: [&str; 10] =
    ["send", "submit", "post", "delete", "pay", "buy", "transfer", "install", "publish", "checkout"];

/// What the step is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step<'a> {
    /// A click; `target` is the name of the control under it, when read.
    Click { target: Option<&'a str> },
    Type(&'a str),
    Keys(&'a [u16]),
}

/// What the check found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Why the step needs a yes, or `None` when it may go.
    pub confirm: Option<String>,
    /// A risky word that the user's request itself said, so it was let go.
    pub waived: Option<String>,
}

/// Where the risk check reads the desktop (a fake in tests).
pub trait RiskDesk: Send + Sync {
    /// The foreground window's top-level facts.
    fn foreground(&self) -> Option<WindowFacts>;
    /// The name of the control at a point (UI Automation).
    fn target_at(&self, x: i32, y: i32) -> Option<String>;
}

/// The live desktop.
#[cfg(windows)]
pub struct Win32RiskDesk;

#[cfg(windows)]
impl RiskDesk for Win32RiskDesk {
    fn foreground(&self) -> Option<WindowFacts> {
        crate::guard::foreground_facts()
    }
    fn target_at(&self, x: i32, y: i32) -> Option<String> {
        lh_perceive::uia::control_at(x, y).map(|(_, name)| name).filter(|n| !n.is_empty())
    }
}

const TERMINAL_PROCESSES: [&str; 12] = [
    "cmd.exe", "powershell.exe", "pwsh.exe", "windowsterminal.exe", "wt.exe", "openconsole.exe",
    "conhost.exe", "bash.exe", "wsl.exe", "mintty.exe", "alacritty.exe", "wezterm-gui.exe",
];
const TERMINAL_CLASSES: [&str; 3] = ["ConsoleWindowClass", "CASCADIA_HOSTING_WINDOW_CLASS", "mintty"];

fn is_terminal(w: &WindowFacts) -> bool {
    TERMINAL_PROCESSES.contains(&w.process.as_str()) || TERMINAL_CLASSES.contains(&w.class.as_str())
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// The check. `window`: the foreground window; `request`: the user's own
/// words for the running task ("" when there is none).
pub fn assess(step: Step, window: Option<&WindowFacts>, request: &str) -> Verdict {
    let mut v = Verdict::default();
    let terminal = window.is_some_and(is_terminal);
    let confirm = |why: String| Verdict { confirm: Some(why), waived: None };
    match step {
        Step::Click { target } => {
            let Some(target) = target else { return v };
            let said = words(request);
            for w in words(target) {
                if RISKY_WORDS.contains(&w.as_str()) {
                    if said.contains(&w) {
                        v.waived = Some(w);
                        continue;
                    }
                    return confirm(format!("the button says {target:?}"));
                }
            }
        }
        Step::Type(text) => {
            if terminal {
                return confirm("typing into a terminal".into());
            }
            if let Some(cmd) = destructive(text) {
                return confirm(format!("the text holds a destructive command ({cmd})"));
            }
            if has_card_number(text) {
                return confirm("the text holds a card number".into());
            }
        }
        Step::Keys(vks) => {
            if let Some(what) = closes(vks) {
                let unsaved = window.is_some_and(|w| shows_unsaved(&w.title));
                return confirm(if unsaved { format!("{what} with unsaved changes") } else { what.to_string() });
            }
            if terminal {
                return confirm("keys in a terminal".into());
            }
        }
    }
    v
}

/// A destructive command in typed text, by name.
pub fn destructive(text: &str) -> Option<&'static str> {
    let t: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    let next = |i: usize| t.get(i + 1).map(String::as_str).unwrap_or("");
    for (i, tok) in t.iter().enumerate() {
        let tok = tok.as_str();
        match tok {
            "sudo" => return Some("sudo"),
            "shutdown" => return Some("shutdown"),
            "rm" if next(i).starts_with('-') && next(i).contains('r') => return Some("rm -r"),
            "format" if next(i).len() == 2 && next(i).ends_with(':') => return Some("format"),
            "rd" | "rmdir" if next(i) == "/s" => return Some("rd /s"),
            "del" | "erase" if next(i) == "/s" => return Some("del /s"),
            "remove-item" if t.iter().any(|x| x.starts_with("-r")) => return Some("Remove-Item -Recurse"),
            _ if tok.starts_with("mkfs") => return Some("mkfs"),
            _ => {}
        }
    }
    None
}

/// 13 to 19 digits, single spaces or dashes between them allowed, that
/// pass the Luhn check.
pub fn has_card_number(text: &str) -> bool {
    let mut runs: Vec<Vec<u32>> = vec![Vec::new()];
    let chars: Vec<char> = text.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if let Some(d) = c.to_digit(10) {
            runs.last_mut().unwrap().push(d);
        } else {
            let joins = (*c == ' ' || *c == '-')
                && i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
            if !joins {
                runs.push(Vec::new());
            }
        }
    }
    runs.iter().any(|r| (13..=19).contains(&r.len()) && luhn(r))
}

fn luhn(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| if i % 2 == 1 { if d * 2 > 9 { d * 2 - 9 } else { d * 2 } } else { d })
        .sum();
    sum % 10 == 0
}

/// Alt+F4 or Ctrl+W (left, right or either modifier).
fn closes(vks: &[u16]) -> Option<&'static str> {
    let alt = vks.iter().any(|v| matches!(v, 0x12 | 0xA4 | 0xA5));
    let ctrl = vks.iter().any(|v| matches!(v, 0x11 | 0xA2 | 0xA3));
    if alt && vks.contains(&0x73) {
        Some("Alt+F4 closes the window")
    } else if ctrl && vks.contains(&0x57) {
        Some("Ctrl+W closes the tab or window")
    } else {
        None
    }
}

/// Editors mark unsaved work in the title: a leading or trailing "*", a
/// dot, or the word itself.
fn shows_unsaved(title: &str) -> bool {
    let t = title.trim();
    t.starts_with('*') || t.ends_with('*') || t.contains('●') || t.contains('•') || t.to_lowercase().contains("unsaved")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(title: &str, process: &str, class: &str) -> WindowFacts {
        WindowFacts { hwnd: 1, title: title.into(), class: class.into(), process: process.into(), root_owner: 1, pid: 1 }
    }

    #[test]
    fn a_risky_word_on_the_clicked_control_needs_a_yes_unless_the_user_said_it() {
        let w = win("Shop", "msedge.exe", "Chrome_WidgetWin_1");
        let v = assess(Step::Click { target: Some("Place order and pay") }, Some(&w), "find me a lamp");
        assert_eq!(v.confirm.as_deref(), Some("the button says \"Place order and pay\""));
        assert!(assess(Step::Click { target: Some("Postal code") }, Some(&w), "").confirm.is_none(), "whole words only");
        assert!(assess(Step::Click { target: None }, Some(&w), "").confirm.is_none(), "no target read");
        let v = assess(Step::Click { target: Some("Submit") }, Some(&w), "fill the form and submit it");
        assert_eq!((v.confirm, v.waived.as_deref()), (None, Some("submit")), "the user asked for it");
        let v = assess(Step::Click { target: Some("Delete account") }, Some(&w), "submit the form");
        assert!(v.confirm.is_some(), "a different word is not waived");
    }

    #[test]
    fn terminals_destructive_text_and_card_numbers_need_a_yes() {
        let term = win("Windows PowerShell", "windowsterminal.exe", "CASCADIA_HOSTING_WINDOW_CLASS");
        let note = win("notes - Notepad", "notepad.exe", "Notepad");
        assert_eq!(assess(Step::Type("dir"), Some(&term), "").confirm.as_deref(), Some("typing into a terminal"));
        assert_eq!(assess(Step::Keys(&[0x0D]), Some(&win("x", "cmd.exe", "ConsoleWindowClass")), "").confirm.as_deref(), Some("keys in a terminal"));
        assert!(assess(Step::Type("hello world"), Some(&note), "").confirm.is_none());
        for (text, name) in [
            ("sudo apt remove x", "sudo"),
            ("rm -rf /tmp/x", "rm -r"),
            ("Format C: /q", "format"),
            ("rd /s /q build", "rd /s"),
            ("Remove-Item .\\x -Recurse -Force", "Remove-Item -Recurse"),
            ("mkfs.ext4 /dev/sdb1", "mkfs"),
        ] {
            assert_eq!(destructive(text), Some(name), "{text}");
        }
        assert_eq!(destructive("rm notes.txt"), None);
        assert_eq!(destructive("format the table"), None);
        assert!(has_card_number("card 4111 1111 1111 1111 exp 12/29"));
        assert!(has_card_number("4111-1111-1111-1111"));
        assert!(!has_card_number("4111 1111 1111 1112"), "fails Luhn");
        assert!(!has_card_number("call 555 123 4567"), "too short");
        assert_eq!(assess(Step::Type("4111111111111111"), Some(&note), "").confirm.as_deref(), Some("the text holds a card number"));
    }

    #[test]
    fn closing_keys_need_a_yes_and_say_so_when_work_is_unsaved() {
        let saved = win("notes - Notepad", "notepad.exe", "Notepad");
        let unsaved = win("*notes - Notepad", "notepad.exe", "Notepad");
        assert_eq!(assess(Step::Keys(&[0x12, 0x73]), Some(&saved), "").confirm.as_deref(), Some("Alt+F4 closes the window"));
        assert_eq!(
            assess(Step::Keys(&[0x11, 0x57]), Some(&unsaved), "").confirm.as_deref(),
            Some("Ctrl+W closes the tab or window with unsaved changes")
        );
        assert!(assess(Step::Keys(&[0x11, 0x09]), Some(&saved), "").confirm.is_none(), "ctrl+tab is fine");
        assert!(assess(Step::Keys(&[0x11, 0x57]), None, "").confirm.is_some(), "no window facts still counts");
    }
}
