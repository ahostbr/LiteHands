//! Idea #4: a local command lane for voice. A few exact phrases never go to
//! the model: they act at once, through the same `ActionRunner` (so through
//! `Safety::act`, Confirm mode and the window guard) as any model action.
//!
//! The set follows opendive's choice, not opensky's: scrolling, tab
//! switching, zoom; "stop" is the voice session's own. Open, click, type and
//! arbitrary key chords stay with the model (a chord said wrong, like alt+f4,
//! should be judged, not just done).
//!
//! Reference read on GitHub only, not copied: saadkamal/opensky
//! `app/commands.js` (`local()`, "a little more" within 15 s of a scroll),
//! BOT-HARI-01/opendive `src/core/localLane.ts`.

use std::time::{Duration, Instant};

/// Notches for a spoken scroll, and for "a little more" after one.
pub const SCROLL_NOTCHES: i32 = 5;
pub const MORE_NOTCHES: i32 = 3;
/// "A little more" counts only this soon after a scroll.
pub const MORE_WITHIN: Duration = Duration::from_secs(15);

/// Virtual-key codes the lane presses.
const VK_CONTROL: u16 = 0x11;
const VK_SHIFT: u16 = 0x10;
const VK_TAB: u16 = 0x09;
const VK_PRIOR: u16 = 0x21;
const VK_NEXT: u16 = 0x22;
const VK_0: u16 = 0x30;
const VK_OEM_PLUS: u16 = 0xBB;
const VK_OEM_MINUS: u16 = 0xBD;

/// What a phrase does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Local {
    /// Mouse-wheel notches at the cursor: positive up, negative down.
    Scroll(i32),
    /// A key chord, pressed in order and released in reverse.
    Keys(Vec<u16>),
}

/// The phrase with case, punctuation and extra spaces removed: Whisper
/// writes "Scroll down." for "scroll down".
pub fn normalize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' { c.to_ascii_lowercase() } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The lane: remembers the last scroll, so "a little more" can follow it.
#[derive(Default)]
pub struct Lane {
    last_scroll: Option<(Instant, i32)>,
}

impl Lane {
    /// The action for `text`, when it is one of the lane's exact phrases.
    /// `None`: the text goes to the model as a turn.
    pub fn parse(&mut self, text: &str, now: Instant) -> Option<Local> {
        let local = match normalize(text).as_str() {
            "scroll down" => Local::Scroll(-SCROLL_NOTCHES),
            "scroll up" => Local::Scroll(SCROLL_NOTCHES),
            "page down" => Local::Keys(vec![VK_NEXT]),
            "page up" => Local::Keys(vec![VK_PRIOR]),
            "a little more" | "little more" | "a bit more" | "more" => {
                let (at, notches) = self.last_scroll?;
                if now.duration_since(at) > MORE_WITHIN {
                    return None;
                }
                Local::Scroll(notches.signum() * MORE_NOTCHES)
            }
            "next tab" => Local::Keys(vec![VK_CONTROL, VK_TAB]),
            "previous tab" | "last tab" => Local::Keys(vec![VK_CONTROL, VK_SHIFT, VK_TAB]),
            "zoom in" => Local::Keys(vec![VK_CONTROL, VK_OEM_PLUS]),
            "zoom out" => Local::Keys(vec![VK_CONTROL, VK_OEM_MINUS]),
            "reset zoom" | "actual size" => Local::Keys(vec![VK_CONTROL, VK_0]),
            _ => return None,
        };
        if let Local::Scroll(n) = local {
            self.last_scroll = Some((now, n));
        }
        Some(local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_phrases_act_and_everything_else_goes_to_the_model() {
        let mut lane = Lane::default();
        let t = Instant::now();
        assert_eq!(lane.parse("Scroll down.", t), Some(Local::Scroll(-5)));
        assert_eq!(lane.parse("  scroll   UP! ", t), Some(Local::Scroll(5)));
        assert_eq!(lane.parse("Next tab.", t), Some(Local::Keys(vec![0x11, 0x09])));
        assert_eq!(lane.parse("previous tab", t), Some(Local::Keys(vec![0x11, 0x10, 0x09])));
        assert_eq!(lane.parse("Zoom in", t), Some(Local::Keys(vec![0x11, 0xBB])));
        assert_eq!(lane.parse("page down", t), Some(Local::Keys(vec![0x22])));
        // Not exact: the model decides.
        assert_eq!(lane.parse("scroll down to the comments", t), None);
        assert_eq!(lane.parse("open notepad", t), None);
        assert_eq!(lane.parse("press alt f4", t), None, "no arbitrary chords");
    }

    #[test]
    fn a_little_more_follows_the_last_scroll_for_fifteen_seconds() {
        let mut lane = Lane::default();
        let t = Instant::now();
        assert_eq!(lane.parse("a little more", t), None, "nothing to continue");
        lane.parse("scroll down", t);
        assert_eq!(lane.parse("A little more.", t + Duration::from_secs(3)), Some(Local::Scroll(-3)));
        assert_eq!(lane.parse("more", t + Duration::from_secs(10)), Some(Local::Scroll(-3)), "counted from the last scroll");
        assert_eq!(lane.parse("more", t + Duration::from_secs(26)), None, "too late");
        lane.parse("scroll up", t + Duration::from_secs(30));
        assert_eq!(lane.parse("a bit more", t + Duration::from_secs(31)), Some(Local::Scroll(3)));
    }
}
