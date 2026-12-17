//! Fixture tooling for lh-voice tests (committed per WS1's make-error-png
//! precedent: the generator lives in the repo, the outputs are fixtures).
//!
//!   make_fixtures probe <in.wav>            — per-frame energy + VAD verdicts
//!   make_fixtures build <in.wav> <out-dir>  — construct known-span fixtures
//!
//! `build` measures speech boundaries with an INDEPENDENT energy gate (RMS
//! threshold, not the WebRTC VAD), trims to [first speech - pad, last speech
//! + pad], and re-pads with exact known silence, so the committed fixture's
//! speech spans are known by construction and the ±100 ms VAD proof is not
//! circular. The input path is an argument: no machine-absolute path is
//! committed. Source used for the committed fixtures (2026-12-15):
//! %USERPROFILE%\.litesuite\ask\speech\dictation.wav (16 kHz mono s16le).

use std::path::Path;

use lh_voice::{vad, wav};

fn rms(frame: &[i16]) -> f64 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    (sum / frame.len() as f64).sqrt()
}

const ENERGY_GATE: f64 = 15.0; // RMS above this counts as "energized".
// Measured 2026-12-15 on the dictation source: room tone <= 6 RMS, speech
// onset frame 88, quiet tail frames 19-82. 15 splits them cleanly.

fn probe(samples: &[i16]) {
    let mut vad_q = vad::SpeechDetector::new(vad::VadMode::Quality, 300);
    let mut vad_a = vad::SpeechDetector::new(vad::VadMode::Aggressive, 300);
    println!("frame_ms  rms      quality voice  aggressive voice");
    for (i, chunk) in samples.chunks(vad::FRAME_SAMPLES).enumerate() {
        let q = vad_q.process(chunk);
        let a = vad_a.process(chunk);
        let in_q = vad_q.is_in_speech();
        let in_a = vad_a.is_in_speech();
        let mark = |ev: &[vad::VadEvent]| -> String {
            ev.iter()
                .map(|e| match e {
                    vad::VadEvent::SpeechStart { ms } => format!("START@{ms}"),
                    vad::VadEvent::SpeechEnd { ms } => format!("END@{ms}"),
                    vad::VadEvent::Pause { ms } => format!("PAUSE@{ms}"),
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        println!(
            "{:>5}  {:>8.1}  {:>5} {:>7}  {:>5} {:>7}",
            i * 30,
            rms(chunk),
            in_q,
            mark(&q),
            in_a,
            mark(&a)
        );
    }
}

fn build(input: &Path, out_dir: &Path) -> Result<(), String> {
    let bytes = std::fs::read(input).map_err(|e| format!("{input:?}: {e}"))?;
    let src = wav::read_wav(&bytes)?;
    if src.sample_rate != 16000 || src.channels != 1 {
        return Err(format!(
            "build needs 16 kHz mono, got {} Hz / {} ch",
            src.sample_rate, src.channels
        ));
    }
    let samples = &src.samples;

    // Energy-gate boundaries (independent of the WebRTC VAD).
    let mut first = None;
    let mut last = None;
    for (i, chunk) in samples.chunks(vad::FRAME_SAMPLES).enumerate() {
        if rms(chunk) > ENERGY_GATE {
            if first.is_none() {
                first = Some(i);
            }
            last = Some(i);
        }
    }
    let (first, last) = (first.ok_or("no energized frame found")?, last.unwrap());

    // Known silence padding around the trimmed speech. 14 frames = 420 ms
    // each side: longer than the 300 ms end-hangover, so SpeechEnd fires
    // inside the file instead of at flush.
    const PAD_FRAMES: usize = 14;
    const PAD_SAMPLE: i16 = 3; // near-digital silence, deterministic
    let pad_samples = PAD_FRAMES * vad::FRAME_SAMPLES;

    let start = first.saturating_sub(PAD_FRAMES) * vad::FRAME_SAMPLES;
    let end = ((last + 1 + PAD_FRAMES) * vad::FRAME_SAMPLES).min(samples.len());
    let mut speech = vec![PAD_SAMPLE; pad_samples];
    speech.extend_from_slice(&samples[start..end]);
    speech.extend(vec![PAD_SAMPLE; pad_samples]);

    // Known spans in the OUTPUT file:
    //   speech begins at PAD_FRAMES*30 ms, ends at (PAD_FRAMES + speech frames)*30.
    let speech_frames = (end - start) / vad::FRAME_SAMPLES;
    let out_speech = Path::new(out_dir).join("speech_known.wav");
    std::fs::write(&out_speech, wav::write_wav_16k_mono(&speech))
        .map_err(|e| format!("write {out_speech:?}: {e}"))?;

    // Negative fixture: 3 s of the same near-digital silence.
    let silence = vec![PAD_SAMPLE; 100 * vad::FRAME_SAMPLES];
    let out_silence = Path::new(out_dir).join("silence.wav");
    std::fs::write(&out_silence, wav::write_wav_16k_mono(&silence))
        .map_err(|e| format!("write {out_silence:?}: {e}"))?;

    println!(
        "source frames {first}..={last} (energy gate {ENERGY_GATE})",
    );
    println!(
        "wrote {} : speech span known = {} ms .. {} ms ({} speech frames + {} pad frames each side)",
        out_speech.display(),
        PAD_FRAMES as u64 * vad::FRAME_MS,
        (PAD_FRAMES + speech_frames) as u64 * vad::FRAME_MS,
        speech_frames,
        PAD_FRAMES
    );
    println!("wrote {} : 3000 ms silence, zero speech expected", out_silence.display());
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.as_slice() {
        [cmd, input] if cmd == "probe" => {
            let bytes = match std::fs::read(input) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("make_fixtures: {input}: {e}");
                    std::process::exit(1);
                }
            };
            match wav::read_wav(&bytes) {
                Ok(w) => {
                    println!(
                        "{}: {} Hz, {} ch, {} ms",
                        input,
                        w.sample_rate,
                        w.channels,
                        w.duration_ms()
                    );
                    probe(&w.to_mono());
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
        [cmd, input, out_dir] if cmd == "build" => build(Path::new(input), Path::new(out_dir)),
        _ => {
            eprintln!(
                "usage: make_fixtures probe <in.wav> | make_fixtures build <in.wav> <out-dir>"
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("make_fixtures: {e}");
        std::process::exit(1);
    }
}