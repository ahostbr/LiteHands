//! T4.1 microphone capture behind a trait.
//!
//! Sentinel's WS4 rule: NO test opens the real microphone. Every test uses
//! [`WavStreamCapture`] (a recorded fixture played back as a sample stream)
//! or feeds [`crate::session::Session::feed`] directly. [`CpalCapture`] is
//! the runtime path and is constructed only by the WS5 app shell.

/// One 16 kHz mono s16le sample stream.
pub trait AudioCapture: Send {
    /// Fill `out` with the next samples; returns how many were read.
    /// `Ok(0)` means the source is exhausted. Errors are fatal for the
    /// session loop (device loss, etc.).
    fn read(&mut self, out: &mut [i16]) -> Result<usize, String>;
}

/// A recorded WAV played back as a stream: the test stand-in for a mic.
/// Exhausts at the end of the file (like a finished dictation take).
#[derive(Debug)]
pub struct WavStreamCapture {
    samples: Vec<i16>,
    pos: usize,
}

impl WavStreamCapture {
    /// From decoded 16 kHz mono samples (see [`crate::wav::read_wav`]).
    pub fn from_mono(samples: Vec<i16>) -> Self {
        Self { samples, pos: 0 }
    }

    /// From a WAV file on disk; errors unless it is 16 kHz mono.
    pub fn from_wav_file(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{path:?}: {e}"))?;
        let wav = crate::wav::read_wav(&bytes)?;
        if wav.sample_rate != 16000 || wav.channels != 1 {
            return Err(format!(
                "capture needs 16 kHz mono, got {} Hz / {} ch",
                wav.sample_rate, wav.channels
            ));
        }
        Ok(Self::from_mono(wav.samples))
    }
}

impl AudioCapture for WavStreamCapture {
    fn read(&mut self, out: &mut [i16]) -> Result<usize, String> {
        let n = out.len().min(self.samples.len() - self.pos);
        out[..n].copy_from_slice(&self.samples[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// cpal microphone capture: 16 kHz mono, f32 or i16 device format converted
/// to i16. Blocking reads off an mpsc fed by the device callback.
///
/// Constructing this OPENS THE MICROPHONE — tests must never do it
/// (Sentinel WS4 rule); they use [`WavStreamCapture`] or feed the session.
pub mod mic {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    use super::AudioCapture;

    pub struct CpalCapture {
        rx: Receiver<Vec<i16>>,
        /// Callback chunk remainder from a partial read.
        leftover: Vec<i16>,
        // Keeping the stream alive keeps the callback (and the mic) running.
        _stream: cpal::Stream,
    }

    impl CpalCapture {
        pub fn open() -> Result<Self, String> {
            let host = cpal::default_host();
            let device = host
                .default_input_device()
                .ok_or_else(|| "no default input device".to_string())?;

            // Find a supported config at 16 kHz mono, f32 or i16.
            let configs = device
                .supported_input_configs()
                .map_err(|e| format!("supported_input_configs: {e}"))?;
            let mut chosen: Option<(cpal::SupportedStreamConfig, cpal::SampleFormat)> = None;
            for range in configs {
                if range.channels() == 1
                    && range.min_sample_rate() <= 16000
                    && range.max_sample_rate() >= 16000
                {
                    let fmt = range.sample_format();
                    if fmt == cpal::SampleFormat::F32 || fmt == cpal::SampleFormat::I16 {
                        let config = range.with_sample_rate(16000);
                        chosen = Some((config, fmt));
                        break;
                    }
                }
            }
            let (config, fmt) = chosen.ok_or_else(|| {
                "no 16 kHz mono f32/i16 input config on the default device".to_string()
            })?;

            let (tx, rx): (Sender<Vec<i16>>, Receiver<Vec<i16>>) = channel();
            let stream = match fmt {
                cpal::SampleFormat::F32 => {
                    let stream = device.build_input_stream(
                        config.config(),
                        move |data: &[f32], _| {
                            let chunk: Vec<i16> = data
                                .iter()
                                .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
                                .collect();
                            let _ = tx.send(chunk); // callback side: device gone = fine to drop
                        },
                        |e| eprintln!("lh-voice mic error: {e}"),
                        None,
                    )
                    .map_err(|e| format!("build_input_stream: {e}"))?;
                    stream
                }
                _ => {
                    let stream = device.build_input_stream(
                        config.config(),
                        move |data: &[i16], _| {
                            let _ = tx.send(data.to_vec());
                        },
                        |e| eprintln!("lh-voice mic error: {e}"),
                        None,
                    )
                    .map_err(|e| format!("build_input_stream: {e}"))?;
                    stream
                }
            };
            stream
                .play()
                .map_err(|e| format!("mic play: {e}"))?;
            Ok(Self { rx, leftover: Vec::new(), _stream: stream })
        }
    }

    impl AudioCapture for CpalCapture {
        fn read(&mut self, out: &mut [i16]) -> Result<usize, String> {
            let mut filled = 0;
            // Serve the leftover first.
            if !self.leftover.is_empty() && !out.is_empty() {
                let n = self.leftover.len().min(out.len());
                out[..n].copy_from_slice(&self.leftover[..n]);
                self.leftover.drain(..n);
                filled = n;
            }
            while filled < out.len() {
                match self.rx.recv() {
                    Ok(chunk) => {
                        let n = chunk.len().min(out.len() - filled);
                        out[filled..filled + n].copy_from_slice(&chunk[..n]);
                        filled += n;
                        if n < chunk.len() {
                            self.leftover = chunk[n..].to_vec();
                            break;
                        }
                    }
                    Err(_) => break, // sender gone: stream died
                }
            }
            Ok(filled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_stream_reads_then_exhausts() {
        let mut cap = WavStreamCapture::from_mono(vec![1, 2, 3, 4, 5]);
        let mut buf = [0i16; 3];
        assert_eq!(cap.read(&mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3]);
        assert_eq!(cap.read(&mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], &[4, 5]);
        assert_eq!(cap.read(&mut buf).unwrap(), 0, "exhausted");
    }

    #[test]
    fn wav_stream_rejects_wrong_format_loudly() {
        // 44 kHz stereo header + payload: must refuse, not resample silently.
        let mut bytes = crate::wav::write_wav_16k_mono(&[0; 160]);
        // Patch the fmt chunk to 44100 Hz / 2 ch.
        bytes[22..24].copy_from_slice(&2u16.to_le_bytes());
        bytes[24..28].copy_from_slice(&44100u32.to_le_bytes());
        let dir = std::env::temp_dir().join("lh-voice-capture-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.wav");
        std::fs::write(&path, &bytes).unwrap();
        let err = WavStreamCapture::from_wav_file(&path).unwrap_err();
        assert!(err.contains("16 kHz mono"), "loud refusal: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}