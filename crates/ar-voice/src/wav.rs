//! Recorded audio, as a WAV file's bytes: its sizes set right after the
//! recorder was stopped, and how long and how loud it is.

use std::time::Duration;

/// A recording: a WAV file's bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audio {
    pub bytes: Vec<u8>,
}

/// Recordings shorter than this are a slip of the button, not speech.
const SHORTEST: Duration = Duration::from_millis(300);
/// The loudest sample of a recording that's only silence (of 32767).
const SILENCE: u16 = 200;

/// The format of a WAV file's samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Format {
    pcm: bool,
    channels: u16,
    rate: u32,
    bits: u16,
}

impl Audio {
    /// The WAV file `bytes`, with its sizes fixed: a recorder that was
    /// stopped, rather than ending by itself, may leave them unwritten.
    pub fn from_wav(mut bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        if len >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
            put_u32(&mut bytes, 4, len - 8);
            let data = chunks(&bytes).find(|(_, id)| id == b"data").map(|(at, _)| at);
            if let Some(at) = data {
                put_u32(&mut bytes, at + 4, len - (at + 8));
            }
        }
        Self { bytes }
    }

    /// `duration` of a quiet 440 Hz tone, 16 kHz mono: what the app's test
    /// hooks record in place of the microphone.
    pub fn tone(duration: Duration) -> Self {
        let rate = 16_000_u32;
        let count = (duration.as_secs_f64() * f64::from(rate)).round();
        let mut samples = Vec::new();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        for index in 0..count as u32 {
            let t = f64::from(index) / f64::from(rate);
            let sample = (f64::sin(t * 440. * std::f64::consts::TAU) * 4000.).round() as i16;
            samples.extend_from_slice(&sample.to_le_bytes());
        }
        let mut bytes = Vec::with_capacity(44 + samples.len());
        bytes.extend_from_slice(b"RIFF\0\0\0\0WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&1_u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes()); // bytes a second
        bytes.extend_from_slice(&2_u16.to_le_bytes()); // bytes a frame
        bytes.extend_from_slice(&16_u16.to_le_bytes()); // bits a sample
        bytes.extend_from_slice(b"data\0\0\0\0");
        bytes.extend_from_slice(&samples);
        Self::from_wav(bytes)
    }

    fn format(&self) -> Option<Format> {
        let (at, _) = chunks(&self.bytes).find(|(_, id)| id == b"fmt ")?;
        let fmt = self.bytes.get(at + 8..at + 24)?;
        let u16_at = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
        Some(Format {
            // PCM, or WAVE_FORMAT_EXTENSIBLE (as PipeWire writes more than two channels).
            pcm: matches!(u16_at(0), 1 | 0xFFFE),
            channels: u16_at(2),
            rate: u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]),
            bits: u16_at(14),
        })
    }

    /// The samples' bytes.
    fn data(&self) -> Option<&[u8]> {
        let (at, _) = chunks(&self.bytes).find(|(_, id)| id == b"data")?;
        self.bytes.get(at + 8..)
    }

    /// How long it lasts, if it's a WAV file of samples.
    pub fn duration(&self) -> Option<Duration> {
        let format = self.format()?;
        let frame = u64::from(format.channels) * u64::from(format.bits.div_ceil(8));
        let per_second = frame * u64::from(format.rate);
        if per_second == 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        Some(Duration::from_secs_f64(self.data()?.len() as f64 / per_second as f64))
    }

    /// The loudest sample, for 16-bit samples.
    fn peak(&self) -> Option<u16> {
        let format = self.format()?;
        if !format.pcm || format.bits != 16 {
            return None;
        }
        Some(
            self.data()?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
                .max()
                .unwrap_or(0),
        )
    }

    /// Whether there's anything to transcribe, and why not if there isn't.
    pub fn check(&self) -> Result<(), String> {
        if self.duration().is_none_or(|duration| duration < SHORTEST) {
            return Err("Too short to transcribe. Hold the microphone while you talk.".into());
        }
        if self.peak().is_some_and(|peak| peak <= SILENCE) {
            return Err("No sound reached the microphone. Check that it's on and not muted.".into());
        }
        Ok(())
    }
}

/// Where each chunk of a WAV file starts, and its id.
fn chunks(bytes: &[u8]) -> impl Iterator<Item = (usize, [u8; 4])> + '_ {
    let mut at = 12;
    std::iter::from_fn(move || {
        let header = bytes.get(at..at + 8)?;
        let id = [header[0], header[1], header[2], header[3]];
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let start = at;
        // The data chunk is the last; its size may not be written yet.
        at = if &id == b"data" { usize::MAX - 8 } else { at.saturating_add(8 + size + size % 2) };
        Some((start, id))
    })
}

fn put_u32(bytes: &mut [u8], at: usize, value: usize) {
    let value = u32::try_from(value).unwrap_or(u32::MAX);
    if let Some(slot) = bytes.get_mut(at..at + 4) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_lasts_as_long_as_asked_and_is_heard() {
        let tone = Audio::tone(Duration::from_millis(1500));
        let duration = tone.duration().unwrap();
        assert!((duration.as_secs_f64() - 1.5).abs() < 0.001, "{duration:?}");
        assert_eq!(tone.check(), Ok(()));
    }

    #[test]
    fn a_stopped_recorders_sizes_are_set() {
        let mut bytes = Audio::tone(Duration::from_secs(1)).bytes;
        // What a recorder that was killed leaves: placeholder sizes.
        bytes[4..8].copy_from_slice(&0_u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let fixed = Audio::from_wav(bytes.clone());
        assert_eq!(u32::from_le_bytes(fixed.bytes[4..8].try_into().unwrap()) as usize, bytes.len() - 8);
        assert_eq!(u32::from_le_bytes(fixed.bytes[40..44].try_into().unwrap()) as usize, bytes.len() - 44);
        assert!((fixed.duration().unwrap().as_secs_f64() - 1.0).abs() < 0.001);
    }

    #[test]
    fn short_or_silent_recordings_say_why_they_arent_sent() {
        let short = Audio::tone(Duration::from_millis(100));
        assert!(short.check().unwrap_err().starts_with("Too short"));
        let mut silent = Audio::tone(Duration::from_secs(1));
        for byte in &mut silent.bytes[44..] {
            *byte = 0;
        }
        assert!(silent.check().unwrap_err().starts_with("No sound"));
        assert!(Audio::default().check().is_err());
        assert!(Audio::from_wav(b"not a wav file".to_vec()).check().is_err());
    }
}
