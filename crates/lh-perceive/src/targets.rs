//! The controls of the foreground window as the model is told about them
//! (idea #1 in docs/ideas-from-skydive-clones.md; Ryan picked it 2026-12-16):
//! role, name, value, state and place, read from Windows UI Automation
//! (`uia`). This part is pure: which controls are kept and how their text is
//! cleaned.
//!
//! Reference read on GitHub only, not copied: EschatiaLabs/localdive
//! `src/localdive/a11y/uia.py` and `a11y/base.py` (cached properties, a node
//! and time budget, the role table), saadkamal/opensky `app/controls/map.js`
//! (`cleanName`: names that look like secrets are dropped).

/// One control, in virtual-desktop pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub role: &'static str,
    pub name: String,
    /// What a text box or combo box holds (never a password's).
    pub value: Option<String>,
    /// A check box, radio button or switch: on or off.
    pub checked: Option<bool>,
    pub focused: bool,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Control {
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
}

/// The foreground window's controls.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Controls {
    pub window: String,
    pub items: Vec<Control>,
    /// UI Automation nodes read.
    pub visited: usize,
    /// Why the list may be short ("stopped at the 600-node budget").
    pub note: String,
    pub ms: u64,
}

/// UI Automation control types worth naming to the model, by id.
pub fn role_of(control_type: i32) -> Option<&'static str> {
    Some(match control_type {
        50000 | 50031 => "button", // Button, SplitButton
        50002 => "checkbox",
        50003 => "combobox",
        50004 | 50030 => "textbox", // Edit, Document
        50005 => "link",
        50007 | 50029 => "listitem", // ListItem, DataItem
        50011 => "menuitem",
        50013 => "radio",
        50015 => "slider",
        50016 => "spinner",
        50019 => "tab",
        50024 => "treeitem",
        _ => return None,
    })
}

/// A role whose value the model should see.
pub fn has_value(role: &str) -> bool {
    matches!(role, "textbox" | "combobox")
}

/// One line, trimmed, at most `max` characters. A name that looks like a
/// secret (a token, a key, a long digit run) comes back empty: a control's
/// name goes into the model's context and the log.
pub fn clean(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = one.to_lowercase();
    let secret = ["sk-", "ghp_", "gho_", "xoxb-", "xoxp-", "bearer "].iter().any(|p| lower.contains(p))
        || one.chars().filter(|c| c.is_ascii_digit()).count() >= 12;
    if secret {
        return String::new();
    }
    if one.chars().count() > max {
        let cut: String = one.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    } else {
        one
    }
}

/// Keep a control: a role we name, a real box, on screen, usable, and
/// something to call it by (a text box may be unnamed when focused).
pub fn keep(role: Option<&str>, name: &str, rect: (i32, i32, i32, i32), enabled: bool, focused: bool, offscreen: bool) -> bool {
    let Some(role) = role else { return false };
    let (l, t, r, b) = rect;
    r - l >= 3 && b - t >= 3 && !offscreen && (enabled || focused) && (!name.is_empty() || (role == "textbox" && focused))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_cover_the_clickable_types() {
        assert_eq!(role_of(50000), Some("button"));
        assert_eq!(role_of(50004), Some("textbox"));
        assert_eq!(role_of(50030), Some("textbox"), "Notepad's editor is a Document");
        assert_eq!(role_of(50029), Some("listitem"), "Explorer's details rows are DataItems");
        assert_eq!(role_of(50033), None, "a Pane is not named");
    }

    #[test]
    fn names_are_one_short_line_and_secrets_are_dropped() {
        assert_eq!(clean("  Save\n  As  ", 40), "Save As");
        assert_eq!(clean("abcdefghij", 5), "abcd…");
        assert_eq!(clean("token sk-abc123", 80), "");
        assert_eq!(clean("4111 1111 1111 1111", 80), "", "a card number");
        assert_eq!(clean("Page 2 of 10", 80), "Page 2 of 10");
    }

    #[test]
    fn only_usable_named_controls_on_screen_are_kept() {
        let r = (0, 0, 40, 20);
        assert!(keep(Some("button"), "OK", r, true, false, false));
        assert!(!keep(None, "Pane", r, true, false, false));
        assert!(!keep(Some("button"), "OK", r, true, false, true), "offscreen");
        assert!(!keep(Some("button"), "OK", r, false, false, false), "disabled");
        assert!(!keep(Some("button"), "", r, true, false, false), "nothing to call it");
        assert!(keep(Some("textbox"), "", r, true, true, false), "the focused unnamed text box");
        assert!(!keep(Some("button"), "OK", (0, 0, 2, 20), true, false, false), "no real box");
    }
}
