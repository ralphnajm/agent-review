//! Voice input: the microphone recorded while the user talks ([`recorder`]),
//! and what they said turned into a message's text by a [`Transcriber`].
//!
//! Which transcriber depends on the agent picked in the message box and on
//! whether the user gave an OpenAI API key ([`choose`]). With a key, OpenAI
//! transcribes and then tidies the text ([`openai`]). Without one, the agent
//! would transcribe, if its CLI let another app use its speech-to-text; for
//! now neither does (see [`agent_transcribes`]), so the user is told to add a key.

pub mod openai;
pub mod recorder;
pub mod wav;

use std::path::PathBuf;
use std::time::Duration;

use ar_agents::AgentKind;

pub use recorder::{Recorder, Recording};
pub use wav::Audio;

/// Turns recorded speech into text.
pub trait Transcriber: Send + Sync {
    /// What `audio` (a WAV file's bytes) says, as written text.
    fn transcribe(&self, audio: &Audio) -> anyhow::Result<String>;
}

/// How voice input transcribes for the agent picked in the message box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// OpenAI, with the user's key, then a cleanup pass.
    OpenAi,
    /// Nothing can: the user is told to add a key, in `hint`.
    AddKey { hint: String },
}

/// Whether `agent`'s CLI offers speech-to-text another app can use.
///
/// Claude Code has dictation only in its own terminal UI: it streams the
/// microphone to a private endpoint with the login it keeps, and has no
/// command or stream-json message that takes audio. Codex's app-server has no
/// transcription method; its experimental realtime API is a spoken
/// conversation with the agent, which would act on what's said. Neither can
/// transcribe a message for the app, so voice input needs an OpenAI key.
pub fn agent_transcribes(agent: AgentKind) -> bool {
    match agent {
        AgentKind::Claude | AgentKind::Codex => false,
    }
}

/// How voice input transcribes for `agent`, given whether there's an OpenAI key.
pub fn choose(agent: AgentKind, has_key: bool) -> Choice {
    if has_key || agent_transcribes(agent) {
        return Choice::OpenAi;
    }
    Choice::AddKey { hint: format!("{} can't transcribe; add an OpenAI API key in Settings.", agent.name()) }
}

/// `text` as the message box takes it: plain text on one line, its line
/// breaks and runs of spaces turned into single spaces.
pub fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Transcribes `audio` with `transcriber`, as the message box takes it.
pub fn dictate(transcriber: &dyn Transcriber, audio: &Audio) -> anyhow::Result<String> {
    Ok(plain(&transcriber.transcribe(audio)?))
}

/// A transcriber that says the same text every time, after `delay`: for
/// tests and the app's test hooks, which have no microphone or network.
#[derive(Debug, Clone)]
pub struct FakeTranscriber {
    pub text: String,
    pub delay: Duration,
}

impl Transcriber for FakeTranscriber {
    fn transcribe(&self, audio: &Audio) -> anyhow::Result<String> {
        anyhow::ensure!(!audio.bytes.is_empty(), "nothing was recorded");
        std::thread::sleep(self.delay);
        Ok(self.text.clone())
    }
}

/// The program `name` where `PATH` has it.
pub fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: Vec<String> =
        if cfg!(windows) { vec![format!("{name}.exe"), name.to_owned()] } else { vec![name.to_owned()] };
    std::env::split_paths(&path)
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_agent_transcribes_so_a_key_is_needed() {
        for agent in AgentKind::ALL {
            assert_eq!(choose(agent, true), Choice::OpenAi, "{agent:?} with a key");
            let Choice::AddKey { hint } = choose(agent, false) else { panic!("{agent:?} transcribes without a key") };
            assert!(hint.starts_with(agent.name()), "{hint}");
            assert!(hint.ends_with("add an OpenAI API key in Settings."), "{hint}");
        }
    }

    #[test]
    fn dictated_text_is_one_plain_line() {
        assert_eq!(plain("  Fix the\nbug,\r\n  then   run the tests.\n"), "Fix the bug, then run the tests.");
        assert_eq!(plain("\n \t"), "");
    }

    #[test]
    fn dictating_flattens_what_the_transcriber_says() {
        let fake = FakeTranscriber { text: "Rename it.\nThen commit.".into(), delay: Duration::ZERO };
        let audio = Audio::tone(Duration::from_millis(500));
        assert_eq!(dictate(&fake, &audio).unwrap(), "Rename it. Then commit.");
        assert!(dictate(&fake, &Audio { bytes: Vec::new() }).is_err());
    }
}
