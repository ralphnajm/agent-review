//! Voice input in the message box: the microphone button, and the shortcut
//! that works like it. Holding either records while the user talks, and
//! letting go transcribes it; a quick press starts recording and the next
//! one stops it. The text lands at the cursor, on one line.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AppContext as _, BoxShadow, ClickEvent, Context, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div, point, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex};

use super::ChatView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::voice::{self, Capture};
use ar_voice::Choice;

/// A press longer than this is held, and letting go stops the recording;
/// a shorter one leaves it recording until the next press.
const HOLD: Duration = Duration::from_millis(350);
/// How often the levels move while recording: about 20 frames a second, or 4 with reduced motion.
const FRAME: Duration = Duration::from_millis(50);
const FRAME_STILL: Duration = Duration::from_millis(250);
/// The bars the strip draws, newest last, and their width, gap and tallest height. Enough bars
/// to fill the strip in a wide window; a narrower one clips the oldest.
const BARS: usize = 320;
const BAR_WIDTH: f32 = 3.;
const BAR_GAP: f32 = 2.;
const BAR_MAX: f32 = 20.;
/// The strip's height: the same whatever the levels.
pub(super) const STRIP_HEIGHT: f32 = 36.;
/// Held keys repeat more often than this; a press of the shortcut this long
/// after the last is a new one, though its letting go went unseen.
const REPEAT_GAP: Duration = Duration::from_millis(700);

/// What started a press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Pointer,
    Key,
}

/// A press that's still down.
#[derive(Debug, Clone, Copy)]
struct Held {
    source: Source,
    since: Instant,
    /// When it last repeated, for the keys.
    last: Instant,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Recording {
        capture: Box<Capture>,
        started: Instant,
        /// The press that's still down.
        held: Option<Held>,
        /// Recent loudness, 0 to 1, the newest last: what the strip draws.
        levels: VecDeque<f32>,
        /// Reads the loudness and redraws, while recording.
        _ticker: Task<()>,
    },
    Transcribing {
        /// Dropped with the chat, which stops waiting.
        _task: Task<()>,
    },
}

/// What went wrong, for a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    message: String,
    /// Whether it's fixed in the settings, which it then offers to open.
    in_settings: bool,
}

/// Identifies voice input's notification: a new problem replaces the last.
struct VoiceProblem;

/// Voice input's state in one chat.
#[derive(Default)]
pub(super) struct VoiceInput {
    state: State,
}

impl ChatView {
    /// A press of the microphone button or the shortcut: starts recording,
    /// or stops a recording a quick press started.
    pub(crate) fn voice_press(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        match &mut self.voice.state {
            State::Idle => self.start_recording(Some(source), window, cx),
            State::Recording { held: None, .. } => self.stop_recording(window, cx),
            State::Recording { held: Some(held), .. } if held.source == Source::Key && source == Source::Key => {
                if held.last.elapsed() > REPEAT_GAP {
                    self.stop_recording(window, cx);
                } else {
                    // The keys repeating while they're held.
                    held.last = Instant::now();
                }
            }
            // The other source while one is down, or a press while the last
            // recording is transcribed.
            State::Recording { held: Some(_), .. } | State::Transcribing { .. } => {}
        }
    }

    /// The press of `source` let go: a held one stops the recording. The
    /// shortcut's keys count as let go once a modifier changes, as GPUI
    /// doesn't tell when the keys of a shortcut come up.
    pub(crate) fn voice_release(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        let State::Recording { held, .. } = &mut self.voice.state else { return };
        let Some(press) = *held else { return };
        if press.source != source {
            return;
        }
        *held = None;
        if press.since.elapsed() >= HOLD {
            self.stop_recording(window, cx);
        }
    }

    /// The microphone button activated from the keyboard: starts or stops.
    fn voice_toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.voice.state {
            State::Idle => self.start_recording(None, window, cx),
            State::Recording { .. } => self.stop_recording(window, cx),
            State::Transcribing { .. } => {}
        }
    }

    /// Stops a recording and throws it away; returns whether one ran.
    pub(crate) fn voice_cancel(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(self.voice.state, State::Recording { .. }) {
            return false;
        }
        if let State::Recording { capture, .. } = std::mem::take(&mut self.voice.state) {
            cx.background_spawn(async move { capture.cancel() }).detach();
        }
        cx.notify();
        true
    }

    /// The agent picked in the message box can't transcribe and there's no
    /// key: what to tell the user, if so.
    fn needs_key(&self, has_key: bool, cx: &gpui::App) -> Option<Problem> {
        let agent = self.agents.get(self.active(cx))?.kind;
        match ar_voice::choose(agent, has_key) {
            Choice::OpenAi => None,
            Choice::AddKey { hint } => Some(Problem { message: hint, in_settings: true }),
        }
    }

    fn start_recording(&mut self, held: Option<Source>, window: &mut Window, cx: &mut Context<Self>) {
        // Known to have no key: say so rather than record what can't be transcribed.
        if voice::has_key() == Some(false)
            && let Some(problem) = self.needs_key(false, cx)
        {
            self.report(problem, window, cx);
            return;
        }
        // Not known yet: find out while recording.
        voice::read_soon(cx);
        match Capture::start() {
            Ok(capture) => {
                let ticker = cx.spawn(async move |this, cx| {
                    loop {
                        let still = cx.update(|cx| cx.reduce_motion() || !crate::ui::settings::prefs(cx).animations);
                        cx.background_executor().timer(if still { FRAME_STILL } else { FRAME }).await;
                        let alive = this.update(cx, |this, cx| {
                            if let State::Recording { capture, levels, .. } = &mut this.voice.state {
                                push_level(levels, capture.level());
                            }
                            cx.notify();
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                });
                let now = Instant::now();
                self.voice.state = State::Recording {
                    capture: Box::new(capture),
                    started: now,
                    held: held.map(|source| Held { source, since: now, last: now }),
                    levels: VecDeque::from(vec![0.; BARS]),
                    _ticker: ticker,
                };
            }
            Err(err) => {
                tracing::warn!("Voice input couldn't record: {err:#}");
                self.report(Problem { message: format!("{err:#}"), in_settings: false }, window, cx);
            }
        }
        cx.notify();
    }

    /// Tells the user what went wrong in a notification, with Open Settings where that fixes it.
    fn report(&self, problem: Problem, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let note = if problem.in_settings {
            Notification::warning(problem.message).action(move |_, _, _| {
                let workspace = workspace.clone();
                Button::new("voice-settings").label("Open Settings").small().ghost().on_click(move |_, window, cx| {
                    window.remove_notification::<VoiceProblem>(cx);
                    if let Some(workspace) = workspace.as_ref().and_then(gpui::WeakEntity::upgrade) {
                        workspace.update(cx, |workspace, cx| {
                            workspace.open_setting("voice.openai_key", window, cx);
                        });
                    }
                })
            })
        } else {
            Notification::error(problem.message)
        };
        window.push_notification(note.id::<VoiceProblem>(), cx);
    }

    /// Stops recording, and transcribes it into the message box.
    fn stop_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let State::Recording { capture, .. } = std::mem::take(&mut self.voice.state) else { return };
        let task = cx.spawn_in(window, async move |this, cx| {
            let audio = cx.background_spawn(async move { capture.stop() }).await;
            let result: Result<String, Problem> = async {
                let problem = |message: String| Problem { message, in_settings: false };
                let audio = audio.map_err(|err| problem(format!("{err:#}")))?;
                // Without a key, what was recorded doesn't matter.
                let key = cx.update(|_, cx| voice::key(cx)).map_err(|err| problem(err.to_string()))?.await;
                let Some(key) = key else {
                    let missing = this.read_with(cx, |this, cx| this.needs_key(false, cx)).ok().flatten();
                    return Err(missing.unwrap_or_else(|| Problem {
                        message: "Add an OpenAI API key in Settings.".into(),
                        in_settings: true,
                    }));
                };
                audio.check().map_err(problem)?;
                let transcriber = voice::transcriber(&key);
                cx.background_spawn(async move { ar_voice::dictate(&*transcriber, &audio) }).await.map_err(|err| {
                    tracing::warn!("Voice input couldn't transcribe: {err:#}");
                    Problem { in_settings: err.to_string().contains("Settings"), message: format!("{err:#}") }
                })
            }
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.voice.state = State::Idle;
                match result {
                    Ok(text) => this.insert_dictation(&text, window, cx),
                    Err(problem) => this.report(problem, window, cx),
                }
                cx.notify();
            });
        });
        self.voice.state = State::Transcribing { _task: task };
        cx.notify();
    }

    /// Puts `text` at the cursor, a space apart from the words around it.
    fn insert_dictation(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        self.input.update(cx, |input, cx| {
            let value = input.value();
            let cursor = input.cursor().min(value.len());
            let before = if value[..cursor].ends_with(|c: char| !c.is_whitespace()) { " " } else { "" };
            let after = if value[cursor..].starts_with(|c: char| !c.is_whitespace()) { " " } else { "" };
            input.insert(format!("{before}{text}{after}"), window, cx);
            input.focus(window, cx);
        });
        self.draft_changed(cx);
    }

    /// The microphone button: what it shows follows what voice input is doing.
    pub(super) fn render_mic(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let shortcut = crate::ui::shortcuts(cx)
            .into_iter()
            .find_map(|(id, _, keys)| (id == "voice_input").then_some(keys).flatten());
        let base = Button::new("voice").ghost().rounded_full();
        let button = match &self.voice.state {
            State::Idle => base.icon(icon(IconName::Mic, IconSize::Md)).accessibility_label("Voice input").tooltip(
                match shortcut {
                    Some(keys) => SharedString::from(format!("Voice input: hold to talk ({})", key_label(&keys))),
                    None => SharedString::from("Voice input: hold to talk"),
                },
            ),
            State::Recording { held, .. } => base
                .icon(icon(IconName::Mic, IconSize::Md).text_color(theme.primary))
                .accessibility_label("Recording")
                .tooltip(if held.is_some() { "Let go to transcribe" } else { "Stop and transcribe" }),
            State::Transcribing { .. } => {
                base.loading(true).accessibility_label("Transcribing").tooltip("Transcribing")
            }
        };
        button
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.voice_press(Source::Pointer, window, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.voice_release(Source::Pointer, window, cx)),
            )
            // Let go of outside the button, after the pointer slipped off it.
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.voice_release(Source::Pointer, window, cx)),
            )
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if event.is_keyboard() {
                    this.voice_toggle(window, cx);
                }
            }))
            .into_any_element()
    }

    /// Whether the recording strip shows above the message box.
    pub(super) fn is_recording(&self) -> bool {
        matches!(self.voice.state, State::Recording { .. })
    }

    /// The glow around the message box while it records.
    pub(super) fn recording_glow(cx: &Context<Self>) -> Vec<BoxShadow> {
        vec![BoxShadow {
            color: cx.theme().primary.opacity(0.35),
            offset: point(px(0.), px(0.)),
            blur_radius: px(10.),
            spread_radius: px(0.),
            inset: false,
        }]
    }

    /// The strip attached to the top of the message box while recording: the
    /// microphone's levels as they move, the time, Stop and Cancel.
    pub(super) fn render_voice_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let State::Recording { started, levels, .. } = &self.voice.state else { return None };
        let theme = cx.theme().clone();
        let bars = levels.iter().map(|level| {
            div().w(px(BAR_WIDTH)).h(px((level * BAR_MAX).max(2.))).flex_none().rounded_full().bg(theme.primary)
        });
        Some(
            h_flex()
                .id("voice-strip")
                .role(gpui::Role::Status)
                .aria_label("Recording")
                .h(px(STRIP_HEIGHT))
                .flex_none()
                .gap_2()
                .px_3()
                .items_center()
                .rounded_t(px(super::COMPOSER_RADIUS))
                .border_1()
                .border_b_0()
                .border_color(theme.primary)
                .bg(theme.muted)
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .justify_end()
                        .items_center()
                        .gap(px(BAR_GAP))
                        .children(bars),
                )
                .child(
                    div()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(elapsed_label(started.elapsed()))),
                )
                .child(
                    Button::new("voice-stop")
                        .icon(icon(IconName::Square, IconSize::Sm))
                        .primary()
                        .small()
                        .rounded_full()
                        .accessibility_label("Stop recording")
                        .tooltip("Stop and transcribe")
                        .on_click(cx.listener(|this, _, window, cx| this.stop_recording(window, cx))),
                )
                .child(
                    Button::new("voice-cancel")
                        .icon(icon(IconName::X, IconSize::Sm))
                        .ghost()
                        .small()
                        .rounded_full()
                        .accessibility_label("Cancel recording")
                        .tooltip("Cancel (Esc)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.voice_cancel(cx);
                        })),
                )
                .into_any_element(),
        )
    }
}

/// Adds `level` to the bars, rising quickly and falling slowly so they read as a voice.
fn push_level(levels: &mut VecDeque<f32>, level: f32) {
    let last = levels.back().copied().unwrap_or(0.);
    let smoothed = if level > last { level } else { last * 0.7 + level * 0.3 };
    if levels.len() >= BARS {
        levels.pop_front();
    }
    levels.push_back(smoothed);
}

/// `elapsed` as minutes and seconds: `0:07`.
fn elapsed_label(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Keys as a tooltip names them: `ctrl-shift-space` as `Ctrl+Shift+Space`.
fn key_label(keys: &str) -> String {
    keys.split('-')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
        })
        .collect::<Vec<_>>()
        .join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_recorded_reads_as_minutes_and_seconds() {
        assert_eq!(elapsed_label(Duration::from_millis(7400)), "0:07");
        assert_eq!(elapsed_label(Duration::from_secs(75)), "1:15");
    }

    #[test]
    fn levels_rise_at_once_and_fall_slowly() {
        let mut levels = VecDeque::from(vec![0.; BARS]);
        push_level(&mut levels, 0.8);
        assert!((levels[BARS - 1] - 0.8).abs() < 1e-6);
        push_level(&mut levels, 0.);
        assert!(levels[BARS - 1] > 0.5 && levels[BARS - 1] < 0.8);
        assert_eq!(levels.len(), BARS);
    }

    #[test]
    fn shortcuts_read_as_keys() {
        assert_eq!(key_label("ctrl-shift-space"), "Ctrl+Shift+Space");
    }
}
