//! Minimal WAV reading/writing for 16 kHz mono PCM s16le fixtures.
//!
//! The mic path (cpal) delivers exactly this format; test fixtures are
//! generated to it too. Anything else is an error, not a silent conversion —
//! a fixture that quietly resamples would invalidate the ±100 ms VAD proof.

/// A decoded WAV: sample rate, channel count and interleaved s16 samples.
pub struct Wav {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

impl Wav {
    /// Mono downmix (channel average) when the fixture is stereo.
    pub fn to_mono(&self) -> Vec<i16> {
        if self.channels <= 1 {
            return self.samples.clone();
        }
        self.samples
            .chunks(self.channels as usize)
            .map(|frame| {
                let sum: i32 = frame.iter().map(|&s| s as i32).sum();
                (sum / self.channels as i32) as i16
            })
            .collect()
    }

    /// Duration in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        (self.samples.len() as u64 / self.channels as u64) * 1000 / self.sample_rate as u64
    }
}

/// Parse a RIFF/WAVE file. Supports PCM (format tag 1) and IEEE float (tag 3,
/// converted to s16) at any rate/channel count; the caller decides what it
/// accepts. Returns a clear error for anything else — fixtures must fail
/// loudly, not decode to garbage.
pub fn read_wav(bytes: &[u8]) -> Result<Wav, String> {
    if bytes.len() < 12 {
        return Err("wav: shorter than a RIFF header".into());
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("wav: not a RIFF/WAVE file".into());
    }

    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32)> = None; // (tag, channels, rate)
    let mut data: Option<&[u8]> = None;
    let mut bits = 16u16;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size =
            u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = pos + 8;
        if body + size > bytes.len() {
            return Err(format!("wav: chunk {id:?} overruns the file"));
        }
        match id {
            b"fmt " if size >= 16 => {
                let tag = u16::from_le_bytes(bytes[body..body + 2].try_into().unwrap());
                let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().unwrap());
                let rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().unwrap());
                bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().unwrap());
                fmt = Some((tag, channels, rate));
            }
            b"data" => data = Some(&bytes[body..body + size]),
            _ => {}
        }
        // Chunks are word-aligned.
        pos = body + size + (size % 2);
    }

    let (tag, channels, rate) = fmt.ok_or("wav: no fmt chunk")?;
    let data = data.ok_or("wav: no data chunk")?;
    if channels == 0 {
        return Err("wav: zero channels".into());
    }

    let samples = match (tag, bits) {
        (1, 16) => data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect(),
        (1, 8) => data.iter().map(|&b| ((b as i16) - 128) << 8).collect(),
        (3, 32) => data
            .chunks_exact(4)
            .map(|b| {
                let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                (f.clamp(-1.0, 1.0) * 32767.0) as i16
            })
            .collect(),
        (3, 16) => data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect(),
        (tag, bits) => {
            return Err(format!("wav: unsupported format tag {tag} / {bits} bits"))
        }
    };

    Ok(Wav { sample_rate: rate, channels, samples })
}

/// Encode mono s16 samples as a 16 kHz WAV (what the STT multipart upload and
/// the fixture generator use).
pub fn write_wav_16k_mono(samples: &[i16]) -> Vec<u8> {
    let data_bytes = samples.len() * 2;
    let mut out = Vec::with_capacity(44 + data_bytes);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + data_bytes as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt size
    out.extend_from_slice(&1u16.to_le_bytes()); // tag: PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // channels: mono
    out.extend_from_slice(&16000u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&32000u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_16k_mono() {
        let samples: Vec<i16> = (0..1600).map(|i| ((i % 1000) as i16) * 7 - 3000).collect();
        let bytes = write_wav_16k_mono(&samples);
        let wav = read_wav(&bytes).unwrap();
        assert_eq!(wav.sample_rate, 16000);
        assert_eq!(wav.channels, 1);
        assert_eq!(wav.samples, samples);
        assert_eq!(wav.duration_ms(), 100);
    }

    #[test]
    fn stereo_downmixes_to_mono() {
        // One stereo frame pair: L=+1000, R=-1000 -> mono 0.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(40u32).to_le_bytes()); // 36 + 4 data bytes
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes()); // stereo
        bytes.extend_from_slice(&16000u32.to_le_bytes());
        bytes.extend_from_slice(&64000u32.to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&4u32.to_le_bytes()); // one stereo frame: L+R = 4 bytes
        bytes.extend_from_slice(&1000i16.to_le_bytes());
        bytes.extend_from_slice(&(-1000i16).to_le_bytes());
        let wav = read_wav(&bytes).unwrap();
        assert_eq!(wav.to_mono(), vec![0]);
    }

    #[test]
    fn rejects_non_wav_loudly() {
        assert!(read_wav(b"NOT_A_WAV_FILE_AT_ALL").is_err());
        assert!(read_wav(&[]).is_err());
    }
}