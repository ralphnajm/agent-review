//! Recording the microphone with the system's own recorder: PipeWire's,
//! PulseAudio's or ALSA's command on Linux, or SoX's where it's installed.
//! Each writes a 16 kHz mono WAV file until it's stopped.

use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::{Audio, on_path};

/// The `{file}` in a recorder's arguments is where it writes.
const FILE: &str = "{file}";

/// How long a stopped recorder gets to finish its file before it's killed.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// How often the meter reads the end of the recording.
const METER_EVERY: Duration = Duration::from_millis(50);
/// What the meter listens to: the last 50 ms of 16 kHz 16-bit samples.
const METER_BYTES: u64 = 1600;
/// A WAV file's header, before its samples, for the recorders the app knows.
const HEADER: u64 = 44;
/// The level of a sound this quiet (dBFS) is 0; of full scale, 1.
const FLOOR_DB: f32 = -50.;

/// A command that records the microphone into a WAV file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorder {
    pub program: PathBuf,
    /// Its arguments, with [`FILE`] for the file.
    pub args: Vec<String>,
}

/// The recorders the app knows, in the order it tries them: name and arguments.
const KNOWN: [(&str, &[&str]); 4] = [
    ("pw-record", &["--rate", "16000", "--channels", "1", "--format", "s16", FILE]),
    ("parecord", &["--rate=16000", "--channels=1", "--format=s16le", "--file-format=wav", FILE]),
    ("arecord", &["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "wav", FILE]),
    ("rec", &["-q", "-r", "16000", "-c", "1", "-b", "16", FILE]),
];

impl Recorder {
    /// The first recorder on `PATH`, if there's one.
    pub fn find() -> Result<Self> {
        Self::find_with(on_path)
    }

    fn find_with(find: impl Fn(&str) -> Option<PathBuf>) -> Result<Self> {
        KNOWN
            .iter()
            .find_map(|(name, args)| {
                Some(Self { program: find(name)?, args: args.iter().map(|arg| (*arg).to_owned()).collect() })
            })
            .context(if cfg!(target_os = "linux") {
                "No audio recorder found. Install PipeWire's pw-record, PulseAudio's parecord or ALSA's arecord."
            } else {
                "No audio recorder found. Install SoX, whose rec command records the microphone."
            })
    }

    /// Starts recording into a new file in `dir`.
    pub fn start(&self, dir: &Path) -> Result<Recording> {
        let folder = tempfile::Builder::new()
            .prefix("voice-")
            .tempdir_in(dir)
            .context("Could not make room for the recording")?;
        let file = folder.path().join("recording.wav");
        let args = self.args.iter().map(|arg| if arg == FILE { file.as_os_str().to_owned() } else { arg.into() });
        let child = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Could not start {}", self.program.display()))?;
        let level = Arc::new(AtomicU32::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let meter = {
            let (file, level, stopped) = (file.clone(), level.clone(), stopped.clone());
            std::thread::spawn(move || meter(&file, &level, &stopped))
        };
        Ok(Recording { child, file, started: Instant::now(), level, stopped, meter: Some(meter), _folder: folder })
    }
}

/// The microphone being recorded, until [`Recording::stop`].
#[derive(Debug)]
pub struct Recording {
    child: Child,
    file: PathBuf,
    started: Instant,
    /// How loud it is now, 0 to 1, as `f32` bits: what the meter last heard.
    level: Arc<AtomicU32>,
    stopped: Arc<AtomicBool>,
    meter: Option<JoinHandle<()>>,
    /// Removed with the recording.
    _folder: tempfile::TempDir,
}

impl Recording {
    /// How long it's been recording.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// How loud the microphone is now: 0 for silence to 1 for full scale. Cheap to call.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    fn stop_meter(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(meter) = self.meter.take() {
            let _ = meter.join();
        }
    }

    /// Stops recording and returns what was recorded. Blocks while the recorder finishes.
    pub fn stop(mut self) -> Result<Audio> {
        self.stop_meter();
        if let Some(status) = self.child.try_wait()? {
            // It ended by itself: it couldn't open the microphone, most likely.
            let mut stderr = String::new();
            if let Some(mut pipe) = self.child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
            }
            let reason = stderr.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("").trim().to_owned();
            if !status.success() || std::fs::metadata(&self.file).map_or(true, |meta| meta.len() <= 44) {
                bail!(
                    "The microphone couldn't be recorded{}",
                    if reason.is_empty() { String::new() } else { format!(": {reason}") }
                );
            }
        } else {
            interrupt(&mut self.child);
            let deadline = Instant::now() + STOP_WAIT;
            while self.child.try_wait()?.is_none() {
                if Instant::now() > deadline {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let bytes = std::fs::read(&self.file).context("Nothing was recorded")?;
        Ok(Audio::from_wav(bytes))
    }

    /// Stops recording and throws it away.
    pub fn cancel(mut self) {
        self.stop_meter();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop_meter();
        // A recording dropped without being stopped mustn't keep the microphone.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Reads the end of `file` until `stopped`, keeping how loud it is in `level`.
fn meter(file: &Path, level: &AtomicU32, stopped: &AtomicBool) {
    let mut buffer = Vec::new();
    while !stopped.load(Ordering::Relaxed) {
        std::thread::sleep(METER_EVERY);
        buffer.clear();
        let heard = std::fs::File::open(file).and_then(|mut file| {
            let len = file.metadata()?.len();
            // Samples are two bytes from the header on.
            let from = len.saturating_sub(METER_BYTES).max(HEADER);
            let from = from - (from - HEADER) % 2;
            file.seek(SeekFrom::Start(from))?;
            file.take(METER_BYTES).read_to_end(&mut buffer)
        });
        if heard.is_ok() {
            level.store(level_of(&buffer).to_bits(), Ordering::Relaxed);
        }
    }
}

/// How loud 16-bit little-endian `samples` are: their RMS in dB from
/// [`FLOOR_DB`] (0) to full scale (1).
pub fn level_of(samples: &[u8]) -> f32 {
    let count = samples.len() / 2;
    if count == 0 {
        return 0.;
    }
    let sum: f64 = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| {
            let sample = f64::from(i16::from_le_bytes(pair)) / 32768.;
            sample * sample
        })
        .sum();
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let db = 20. * (sum / count as f64).sqrt().max(1e-6).log10() as f32;
    ((db - FLOOR_DB) / -FLOOR_DB).clamp(0., 1.)
}

/// Asks `child` to stop as a user would with Ctrl+C, so it finishes its file.
fn interrupt(child: &mut Child) {
    #[cfg(unix)]
    {
        let interrupted = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if interrupted {
            return;
        }
    }
    // Elsewhere it's ended; the file's sizes are set afterwards (see `Audio::from_wav`).
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_recorder_found_is_used() {
        let found = Recorder::find_with(|name| (name == "arecord").then(|| PathBuf::from("/usr/bin/arecord"))).unwrap();
        assert_eq!(found.program, PathBuf::from("/usr/bin/arecord"));
        assert!(found.args.contains(&FILE.to_owned()));
        let both = Recorder::find_with(|name| Some(PathBuf::from(format!("/bin/{name}")))).unwrap();
        assert_eq!(both.program, PathBuf::from("/bin/pw-record"));
        let none = Recorder::find_with(|_| None).unwrap_err().to_string();
        assert!(none.starts_with("No audio recorder found"), "{none}");
    }

    /// A recorder that writes a second of tone and waits to be stopped.
    #[cfg(unix)]
    fn fake(dir: &Path, script: &str) -> Recorder {
        let tone = dir.join("tone.wav");
        std::fs::write(&tone, Audio::tone(Duration::from_secs(1)).bytes).unwrap();
        Recorder {
            program: PathBuf::from("sh"),
            args: vec!["-c".into(), script.replace("TONE", &tone.display().to_string()), "fake".into(), FILE.into()],
        }
    }

    #[cfg(unix)]
    #[test]
    fn stopping_returns_what_was_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = fake(dir.path(), r#"cp "TONE" "$1"; trap 'exit 0' INT; while :; do sleep 0.02; done"#);
        let recording = recorder.start(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let audio = recording.stop().unwrap();
        assert!((audio.duration().unwrap().as_secs_f64() - 1.0).abs() < 0.001);
        assert_eq!(audio.check(), Ok(()));
        // The recording's folder goes with it.
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, ["tone.wav"]);
    }

    #[test]
    fn levels_follow_the_loudness() {
        assert!(level_of(&[]).abs() < f32::EPSILON);
        assert!(level_of(&[0; 3200]).abs() < f32::EPSILON);
        let loud: Vec<u8> =
            (0..800).flat_map(|i| (if i % 2 == 0 { 32767_i16 } else { -32768 }).to_le_bytes()).collect();
        assert!(level_of(&loud) > 0.99);
        let tone = Audio::tone(Duration::from_millis(100));
        let quiet = level_of(&tone.bytes[44..]);
        assert!(quiet > 0.3 && quiet < 0.9, "{quiet}");
    }

    #[cfg(unix)]
    #[test]
    fn the_level_rises_while_recording() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = fake(dir.path(), r#"cp "TONE" "$1"; trap 'exit 0' INT; while :; do sleep 0.02; done"#);
        let recording = recorder.start(dir.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while recording.level() == 0. && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(recording.level() > 0.3);
        recording.cancel();
    }

    #[cfg(unix)]
    #[test]
    fn a_recorder_that_fails_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = fake(dir.path(), "echo 'no default source' >&2; exit 1");
        let recording = recorder.start(dir.path()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let error = recording.stop().unwrap_err().to_string();
        assert_eq!(error, "The microphone couldn't be recorded: no default source");
    }
}
