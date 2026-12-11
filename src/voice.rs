//! Voice input in the app: the OpenAI API key it transcribes with, kept in
//! the system's keyring under the app's own name (or, without a keyring, in
//! a file only the user reads), never in the settings file; and the
//! recorder and transcriber the message box uses (`ar_voice`).

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{App, AppContext as _, Entity, Global, Task};

use ar_store::settings;
use ar_voice::{Audio, Recorder, Recording, Transcriber};

use crate::keyring;

/// The keyring's entry for the key.
const KEYRING: keyring::Item = keyring::Item {
    label: "Agent Hub: OpenAI API key (voice input)",
    kind: "openai-api-key",
    url: "agent-hub://openai-api-key",
};

/// Set (in debug builds) to the text voice input should "hear": it records
/// nothing and transcribes to that text, slowly enough to be seen, for the
/// UI checks, which have no microphone or network.
const TEST_HOOK: &str = "AR_TEST_VOICE";

/// What the app knows of the key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Known {
    /// Not read yet: the keyring is only asked once voice input or its setting is used.
    #[default]
    Unread,
    /// Being read for [`read_soon`].
    Reading,
    Read(Option<String>),
}

#[derive(Default)]
struct State {
    key: Known,
    /// Whether it's kept in the file rather than the keyring.
    in_file: bool,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Told when the key is read, saved or cleared.
pub struct Changed;

struct Notifier(Entity<Changed>);

impl Global for Notifier {}

/// What to observe to hear of [`Changed`].
pub fn changes(cx: &mut App) -> Entity<Changed> {
    if let Some(notifier) = cx.try_global::<Notifier>() {
        return notifier.0.clone();
    }
    let entity = cx.new(|_| Changed);
    cx.set_global(Notifier(entity.clone()));
    entity
}

fn changed(cx: &mut App) {
    changes(cx).update(cx, |_, cx| cx.notify());
}

/// The file the key is in without a keyring.
fn key_file() -> PathBuf {
    settings::data_dir().join("openai-api-key")
}

/// Whether the key is to be kept in the file even where there's a keyring
/// (a headless run, where a keyring would ask to be unlocked).
fn file_only() -> bool {
    std::env::var_os(crate::mcp::KEEP_IN).is_some_and(|keep| keep == "file")
}

/// Whether there's a key, once it's been read.
pub fn has_key() -> Option<bool> {
    match &state().key {
        Known::Unread | Known::Reading => None,
        Known::Read(key) => Some(key.is_some()),
    }
}

/// Reads the key if it hasn't been yet, for [`has_key`] to know; [`changes`] tells when it's read.
pub fn read_soon(cx: &mut App) {
    {
        let mut state = state();
        if state.key != Known::Unread {
            return;
        }
        state.key = Known::Reading;
    }
    key(cx).detach();
}

/// The key, read from the keyring the first time.
pub fn key(cx: &mut App) -> Task<Option<String>> {
    if let Known::Read(key) = &state().key {
        return Task::ready(key.clone());
    }
    let read_file = || std::fs::read_to_string(key_file()).ok().map(|key| key.trim().to_owned());
    let read = if file_only() { None } else { Some(keyring::read(KEYRING, cx)) };
    cx.spawn(async move |cx| {
        let (key, in_file) = match read {
            None => (read_file(), true),
            Some(read) => match read.await {
                Ok(bytes) => (bytes.and_then(|bytes| String::from_utf8(bytes).ok()), false),
                Err(err) => {
                    tracing::warn!("No keyring to keep the OpenAI API key in ({err:#}): it's kept in a file");
                    (read_file(), true)
                }
            },
        };
        let key = key.filter(|key| !key.is_empty());
        let key = {
            let mut state = state();
            // A key saved or cleared while this read was under way is the one.
            if let Known::Read(known) = &state.key {
                known.clone()
            } else {
                *state = State { key: Known::Read(key.clone()), in_file };
                key
            }
        };
        cx.update(changed);
        key
    })
}

/// Keeps `key` as the key, in place of any other.
pub fn save(key: &str, cx: &mut App) -> Task<Result<()>> {
    let key = key.trim().to_owned();
    if let Err(err) = ar_voice::openai::check_key(&key) {
        return Task::ready(Err(err));
    }
    if file_only() || state().in_file {
        let saved = write_file(&key);
        if saved.is_ok() {
            *state() = State { key: Known::Read(Some(key)), in_file: true };
            changed(cx);
        }
        return Task::ready(saved);
    }
    let write = keyring::write(KEYRING, key.as_bytes(), cx);
    cx.spawn(async move |cx| {
        let in_file = match write.await {
            Ok(()) => false,
            Err(err) => {
                tracing::warn!("Could not write to the keyring ({err:#}): the OpenAI API key is kept in a file");
                write_file(&key)?;
                true
            }
        };
        *state() = State { key: Known::Read(Some(key)), in_file };
        cx.update(changed);
        Ok(())
    })
}

/// Forgets the key.
pub fn clear(cx: &mut App) -> Task<Result<()>> {
    let removed: Result<()> = match std::fs::remove_file(key_file()) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    };
    let delete = (!file_only()).then(|| keyring::delete(KEYRING, cx));
    cx.spawn(async move |cx| {
        if let Some(delete) = delete
            && let Err(err) = delete.await
        {
            tracing::warn!("Could not remove the OpenAI API key from the keyring: {err:#}");
        }
        removed?;
        state().key = Known::Read(None);
        cx.update(changed);
        Ok(())
    })
}

/// Writes the key to its file, which only the user can read.
fn write_file(key: &str) -> Result<()> {
    use std::io::Write as _;

    let file = key_file();
    let dir = file.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    // A temporary file is the user's alone from the start.
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(key.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(&file)?;
    Ok(())
}

/// The text the test hook hears, in debug builds.
fn test_text() -> Option<String> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(TEST_HOOK).ok()
}

/// The microphone being recorded.
#[derive(Debug)]
pub enum Capture {
    Microphone(Recording),
    /// The test hook's: a tone as long as it ran.
    Fake(Instant),
}

impl Capture {
    /// Starts recording with the system's recorder.
    pub fn start() -> Result<Self> {
        if test_text().is_some() {
            return Ok(Self::Fake(Instant::now()));
        }
        let recorder = Recorder::find()?;
        Ok(Self::Microphone(recorder.start(&std::env::temp_dir())?))
    }

    /// How loud it is now, 0 to 1. The test hook's is a gentle wobble.
    pub fn level(&self) -> f32 {
        match self {
            Self::Microphone(recording) => recording.level(),
            Self::Fake(started) => {
                let t = started.elapsed().as_secs_f32();
                (0.45 + 0.3 * (t * 7.).sin() + 0.2 * (t * 17.).sin()).clamp(0., 1.)
            }
        }
    }

    /// Stops recording and returns what was recorded. Blocks.
    pub fn stop(self) -> Result<Audio> {
        match self {
            Self::Microphone(recording) => recording.stop(),
            // Long enough to transcribe, however quick the test was.
            Self::Fake(started) => Ok(Audio::tone(started.elapsed().max(Duration::from_secs(1)))),
        }
    }

    /// Stops recording and throws it away.
    pub fn cancel(self) {
        if let Self::Microphone(recording) = self {
            recording.cancel();
        }
    }
}

/// What transcribes with the OpenAI API key `key`.
pub fn transcriber(key: &str) -> Box<dyn Transcriber> {
    match test_text() {
        Some(text) => Box::new(ar_voice::FakeTranscriber { text, delay: Duration::from_secs(2) }),
        None => Box::new(ar_voice::openai::OpenAi::new(key)),
    }
}
