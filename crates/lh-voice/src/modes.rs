//! T4.2 listen modes: always-listening (with barge-in) vs push-to-talk,
//! plus the optional wake phrase. Ryan 2026-12-14: "Always listening +
//! barge-in", "Push-to-talk hotkey", "Typed chat too", "Toggle always
//! listening or hotkey".
//!
//! The PTT key is matched from low-level keyboard hook data (virtual key +
//! the extended-key flag that tells left Ctrl from right Ctrl). Matching is
//! a pure function so tests never install a hook.

use crate::vad::VadMode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListenMode {
    /// Microphone always on; utterances become turns; barge-in stops TTS.
    #[default]
    Always,
    /// Microphone only collects while the PTT key is held.
    Ptt,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PttKey {
    /// Hold Right-Ctrl (Ryan's 2026-12-14 default).
    #[default]
    RightCtrl,
    LeftCtrl,
}

#[derive(Clone)]
pub struct VoiceSettings {
    pub mode: ListenMode,
    pub ptt_key: PttKey,
    /// Optional wake phrase (default off): when set, a transcript that does
    /// not contain the phrase (case-insensitive) does not become a turn.
    pub wake_phrase: Option<String>,
    pub vad_mode: VadMode,
    /// SpeechEnd fires after this much continuous silence (ms).
    pub end_hangover_ms: u64,
    /// User speech during TTS stops TTS and starts a new turn (T4.5).
    pub barge_in: bool,
    /// Early transcription (idea #4): start Whisper after this much silence
    /// instead of the whole hangover, and keep that take when the utterance
    /// ends there. 0 = off. Reference read on GitHub only: saadkamal/opensky
    /// docs/fast-voice.md (Whisper after 6 of the 13 quiet blocks).
    pub early_stt_ms: u64,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            mode: ListenMode::default(),
            ptt_key: PttKey::default(),
            wake_phrase: None,
            vad_mode: VadMode::default(),
            // Measured 2026-12-15 on the dictation fixture: Aggressive reads
            // room tone as silence; Quality false-starts on digital silence.
            end_hangover_ms: 300,
            barge_in: true,
            early_stt_ms: 150,
        }
    }
}

/// The generic Ctrl code. Low-level hooks report the sided codes below; the
/// generic one only arrives from software that injects it, where the
/// extended-key flag tells right from left.
const VK_CONTROL: u32 = 0x11;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;

impl VoiceSettings {
    /// Is this hook keystroke the configured PTT press? Pure: tests feed it
    /// (vk, extended) pairs; the real hook adapter lives in WS5.
    pub fn ptt_matches(&self, vk: u32, extended: bool) -> bool {
        if self.mode != ListenMode::Ptt {
            return false;
        }
        match self.ptt_key {
            PttKey::RightCtrl => vk == VK_RCONTROL || (vk == VK_CONTROL && extended),
            PttKey::LeftCtrl => vk == VK_LCONTROL || (vk == VK_CONTROL && !extended),
        }
    }

    /// Wake-phrase gate for a final transcript. No phrase configured = every
    /// transcript passes (the default: wake phrase is optional, off).
    pub fn wake_phrase_matches(&self, transcript: &str) -> bool {
        match self.wake_phrase.as_deref() {
            None => true,
            Some(phrase) => {
                let phrase = phrase.trim();
                if phrase.is_empty() {
                    return true;
                }
                transcript.to_lowercase().contains(&phrase.to_lowercase())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_sub_plan() {
        let s = VoiceSettings::default();
        assert_eq!(s.mode, ListenMode::Always);
        assert_eq!(s.ptt_key, PttKey::RightCtrl);
        assert_eq!(s.wake_phrase, None);
        assert!(s.barge_in);
        assert_eq!(s.end_hangover_ms, 300);
    }

    #[test]
    fn ptt_matches_only_in_ptt_mode_and_only_the_configured_ctrl() {
        let mut s = VoiceSettings::default();
        // Always mode: the key never matches (mic is on regardless).
        assert!(!s.ptt_matches(VK_CONTROL, true));

        s.mode = ListenMode::Ptt;
        assert!(s.ptt_matches(VK_RCONTROL, true), "what a low-level hook reports");
        assert!(!s.ptt_matches(VK_LCONTROL, false), "Left-Ctrl is not PTT");
        assert!(s.ptt_matches(VK_CONTROL, true), "generic code, extended = right");
        assert!(!s.ptt_matches(VK_CONTROL, false));
        assert!(!s.ptt_matches(0x1B, true), "Esc is not PTT");

        s.ptt_key = PttKey::LeftCtrl;
        assert!(s.ptt_matches(VK_LCONTROL, false));
        assert!(!s.ptt_matches(VK_RCONTROL, true));
        assert!(s.ptt_matches(VK_CONTROL, false));
        assert!(!s.ptt_matches(VK_CONTROL, true));
    }

    #[test]
    fn wake_phrase_gate() {
        let mut s = VoiceSettings::default();
        assert!(s.wake_phrase_matches("open explorer"), "off by default");
        s.wake_phrase = Some("hey hands".into());
        assert!(!s.wake_phrase_matches("open explorer"));
        assert!(s.wake_phrase_matches("Hey HANDS open explorer"), "case-insensitive");
        s.wake_phrase = Some("  ".into());
        assert!(s.wake_phrase_matches("anything"), "blank phrase = off");
    }
}