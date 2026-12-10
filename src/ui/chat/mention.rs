//! The pickers of the message box. Typing `@` offers what a message can refer
//! to: the thread's files and folders, the project's other threads, and the
//! agent's subagents. Typing `/` at the start offers the agent's commands and
//! skills. What is picked becomes a chip in the text, sent to the agent as
//! `@relative/path`, `@agent-name` or `/command`.
//!
//! The picker groups what it finds by kind, so tasks and bots can join later.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    StyledText, Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::input::{
    Enter, Escape, IndentInline, InlineToken, InlineTokenContext, InlineTokenSpan, MoveDown, MoveUp,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::export::export_thread;
use super::{COMPOSER_RADIUS, ChatView};
use crate::ui::files::Folder;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::{Capabilities, SlashCommand, Source, Subagent};
use ar_repo::files::Entry;
use ar_repo::fuzzy;
use ar_store::thread_data;
use ar_store::threads::ThreadMeta;

/// The most of each kind the picker shows.
const MAX_FILES: usize = 8;
const MAX_FOLDERS: usize = 4;
const MAX_THREADS: usize = 4;
const MAX_SUBAGENTS: usize = 4;
const MAX_COMMANDS: usize = 8;
const MAX_SKILLS: usize = 6;
/// The threads offered before anything is typed.
const RECENT_THREADS: usize = 3;

/// What opens a picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    /// `@`, anywhere a word starts: a reference.
    At,
    /// `/` at the start of the message: a command.
    Slash,
}

/// What a suggestion is, in the order the picker groups them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    File,
    Folder,
    Thread,
    Subagent,
    Command,
    Skill,
}

impl Kind {
    fn heading(self) -> &'static str {
        match self {
            Self::File => "Files",
            Self::Folder => "Folders",
            Self::Thread => "Threads",
            Self::Subagent => "Agents",
            Self::Command => "Commands",
            Self::Skill => "Skills",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::File => IconName::File,
            Self::Folder => IconName::Folder,
            Self::Thread => IconName::MessagesSquare,
            Self::Subagent => IconName::Bot,
            Self::Command => IconName::SquareSlash,
            Self::Skill => IconName::Sparkles,
        }
    }

    /// How a chip's id starts, so the chip knows what it stands for.
    fn id_prefix(self) -> &'static str {
        match self {
            Self::File => "file:",
            Self::Folder => "folder:",
            Self::Thread => "thread:",
            Self::Subagent => "agent:",
            Self::Command => "command:",
            Self::Skill => "skill:",
        }
    }

    fn of_chip(id: &str) -> Option<Self> {
        [Self::File, Self::Folder, Self::Thread, Self::Subagent, Self::Command, Self::Skill]
            .into_iter()
            .find(|kind| id.starts_with(kind.id_prefix()))
    }
}

/// One thing a picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Suggestion {
    pub kind: Kind,
    /// What it's found and shown by: a path, a thread's title, a name.
    pub text: String,
    /// What to type after a command, such as `<pr>`.
    pub hint: Option<String>,
    /// Muted beside it: what a command or subagent does.
    pub detail: String,
    /// Where it comes from, when that isn't the agent itself.
    pub source: Option<Source>,
    /// The matched characters of `text`, as char indices.
    pub positions: Vec<usize>,
    /// The thread, for a thread.
    pub thread: Option<Box<ThreadMeta>>,
}

impl Suggestion {
    fn new(kind: Kind, text: &str) -> Self {
        Self {
            kind,
            text: text.to_owned(),
            hint: None,
            detail: String::new(),
            source: None,
            positions: Vec::new(),
            thread: None,
        }
    }

    fn name(&self) -> &str {
        self.text.rsplit('/').next().unwrap_or(&self.text)
    }

    /// The chip that stands for it in the message box: its id says what it
    /// is, its text is what the agent gets, its label what the user sees. A
    /// thread's chip needs the file it was written to; see [`export_thread`].
    fn chip(&self) -> InlineToken {
        let id = format!("{}{}", self.kind.id_prefix(), self.text);
        let (text, label) = match self.kind {
            Kind::File => (format!("@{}", self.text), self.name().to_owned()),
            Kind::Folder => (format!("@{}/", self.text), format!("{}/", self.name())),
            Kind::Thread => (format!("@{}", self.text), self.text.clone()),
            Kind::Subagent => (format!("@agent-{}", self.text), self.text.clone()),
            Kind::Command | Kind::Skill => (format!("/{}", self.text), format!("/{}", self.text)),
        };
        InlineToken::new(id, text).with_label(label)
    }
}

/// What the pickers choose from.
#[derive(Debug, Clone, Default)]
pub(super) struct Sources {
    /// The workspace's files and folders; `None` while they're being read.
    pub entries: Option<Arc<[Entry]>>,
    /// The files changed in the workspace.
    pub changed: Vec<String>,
    /// The project's other threads, latest first.
    pub threads: Vec<ThreadMeta>,
    pub subagents: Vec<Subagent>,
    pub commands: Vec<SlashCommand>,
}

/// A picker while something is being typed.
pub(super) struct Mention {
    trigger: Trigger,
    /// Where the `@` or `/` is in the message, in bytes.
    start: usize,
    query: String,
    suggestions: Vec<Suggestion>,
    selected: usize,
    /// Whether the workspace's files are still being read.
    loading: bool,
    search: Option<Task<()>>,
}

/// What is being typed before `cursor` in `text` that opens a picker: what
/// opens it, where, and what follows. An `@` counts at the start or after a
/// space, so an email address doesn't open it; a `/` only at the very start;
/// neither inside a chip (`tokens`).
pub(super) fn query_at<'a>(text: &'a str, cursor: usize, tokens: &[Range<usize>]) -> Option<(Trigger, usize, &'a str)> {
    let before = text.get(..cursor)?;
    let (trigger, at) = match before.rfind('@') {
        Some(at) => (Trigger::At, at),
        None if before.starts_with('/') => (Trigger::Slash, 0),
        None => return None,
    };
    let query = &before[at + 1..];
    if query.chars().any(char::is_whitespace) || tokens.iter().any(|token| token.contains(&at)) {
        return None;
    }
    if before[..at].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    Some((trigger, at, query))
}

/// What a picker offers for `query`, best matches first in each kind.
pub(super) fn suggest(trigger: Trigger, query: &str, sources: &Sources) -> Vec<Suggestion> {
    match trigger {
        Trigger::At => {
            let mut found = match &sources.entries {
                Some(entries) if query.is_empty() => starters(entries, &sources.changed),
                Some(entries) => paths(entries, query),
                None => Vec::new(),
            };
            let threads = if query.is_empty() { RECENT_THREADS } else { MAX_THREADS };
            found.extend(ranked(
                query,
                &sources.threads,
                threads,
                |thread| &thread.title,
                |thread| Suggestion {
                    thread: Some(Box::new(thread.clone())),
                    ..Suggestion::new(Kind::Thread, &thread.title)
                },
            ));
            if !query.is_empty() {
                found.extend(ranked(
                    query,
                    &sources.subagents,
                    MAX_SUBAGENTS,
                    |agent| &agent.name,
                    |agent| Suggestion {
                        detail: agent.description.clone(),
                        source: offered_by(agent.source),
                        ..Suggestion::new(Kind::Subagent, &agent.name)
                    },
                ));
            }
            found
        }
        Trigger::Slash => {
            let mut commands: Vec<&SlashCommand> = sources.commands.iter().collect();
            // The project's own first, the agent's last.
            commands.sort_by_key(|command| source_order(command.source));
            let command = |command: &&SlashCommand| {
                let kind = if command.skill { Kind::Skill } else { Kind::Command };
                Suggestion {
                    hint: command.argument_hint.clone(),
                    detail: command.description.clone(),
                    source: offered_by(command.source),
                    ..Suggestion::new(kind, &command.name)
                }
            };
            let (skills, commands): (Vec<_>, Vec<_>) = commands.into_iter().partition(|command| command.skill);
            let mut found = ranked(query, &commands, MAX_COMMANDS, |command| &command.name, command);
            found.extend(ranked(query, &skills, MAX_SKILLS, |command| &command.name, command));
            found
        }
    }
}

/// The best `max` of `items` for `query`, by `text`, as suggestions.
fn ranked<T>(
    query: &str,
    items: &[T],
    max: usize,
    text: impl Fn(&T) -> &String,
    suggestion: impl Fn(&T) -> Suggestion,
) -> Vec<Suggestion> {
    let texts: Vec<&str> = items.iter().map(|item| text(item).as_str()).collect();
    fuzzy::rank(query, &texts, max)
        .into_iter()
        .map(|found| Suggestion { positions: found.positions, ..suggestion(&items[found.index]) })
        .collect()
}

/// Where something comes from, worth saying: not the agent's own.
fn offered_by(source: Source) -> Option<Source> {
    (!matches!(source, Source::Builtin | Source::Unknown)).then_some(source)
}

fn source_order(source: Source) -> u8 {
    match source {
        Source::Project => 0,
        Source::User => 1,
        Source::Plugin => 2,
        Source::Account => 3,
        Source::Builtin => 4,
        Source::Unknown => 5,
    }
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::Project => "Repo",
        Source::User => "User",
        Source::Plugin => "Plugin",
        Source::Account => "Account",
        Source::Builtin | Source::Unknown => "",
    }
}

/// The workspace's files and folders that match `query`: files first.
fn paths(entries: &[Entry], query: &str) -> Vec<Suggestion> {
    let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    for found in fuzzy::rank(query, &paths, entries.len()) {
        let entry = &entries[found.index];
        let (kind, list, max) =
            if entry.is_dir { (Kind::Folder, &mut folders, MAX_FOLDERS) } else { (Kind::File, &mut files, MAX_FILES) };
        if list.len() < max {
            list.push(Suggestion { positions: found.positions, ..Suggestion::new(kind, &entry.path) });
        }
        if files.len() == MAX_FILES && folders.len() == MAX_FOLDERS {
            break;
        }
    }
    files.extend(folders);
    files
}

/// Before anything is typed after `@`: the files changed in the workspace, or
/// else what's at its top level.
fn starters(entries: &[Entry], changed: &[String]) -> Vec<Suggestion> {
    if !changed.is_empty() {
        return changed.iter().take(MAX_FILES).map(|path| Suggestion::new(Kind::File, path)).collect();
    }
    let top = entries.iter().filter(|entry| !entry.path.contains('/'));
    let mut files: Vec<_> =
        top.clone().filter(|e| !e.is_dir).take(MAX_FILES).map(|e| Suggestion::new(Kind::File, &e.path)).collect();
    files.extend(top.filter(|e| e.is_dir).take(MAX_FOLDERS).map(|e| Suggestion::new(Kind::Folder, &e.path)));
    files
}

impl ChatView {
    /// What the thread's agent offers: its session's, or before that, what
    /// the agent offered in the project, or in another one (without that
    /// project's own).
    fn capabilities(&self, cx: &App) -> Capabilities {
        if let Some(capabilities) = &self.transcript(cx).capabilities {
            return capabilities.clone();
        }
        let Some(kind) = self.agent_kind(cx) else { return Capabilities::default() };
        let catalog = self.catalog.read(cx);
        if let Some(capabilities) = catalog.capabilities.get(&(kind, self.cwd.clone())) {
            return capabilities.clone();
        }
        let Some((_, other)) = catalog.capabilities.iter().find(|((agent, _), _)| *agent == kind) else {
            return Capabilities::default();
        };
        Capabilities {
            commands: other.commands.iter().filter(|c| c.source != Source::Project).cloned().collect(),
            subagents: other.subagents.iter().filter(|a| a.source != Source::Project).cloned().collect(),
            mcp_servers: Vec::new(),
        }
    }

    /// Opens, follows or closes the picker as the message changes.
    pub(super) fn update_mention(&mut self, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let text = input.value();
        let tokens: Vec<Range<usize>> = input.tokens().iter().map(InlineTokenSpan::range).collect();
        let Some((trigger, start, query)) = query_at(&text, input.cursor(), &tokens) else {
            self.mention = None;
            self.mention_dismissed = None;
            return;
        };
        if self.mention_dismissed == Some(start) {
            return;
        }
        if self.mention.as_ref().is_some_and(|m| m.trigger == trigger && m.start == start && m.query == query) {
            return;
        }
        let query = query.to_owned();
        let suggestions = self.mention.take().filter(|m| m.trigger == trigger).map_or_default(|m| m.suggestions);
        self.mention = Some(Mention { trigger, start, query, suggestions, selected: 0, loading: false, search: None });
        self.search_mention(cx);
    }

    /// Finds what the picker offers for its query, in the background.
    pub(super) fn search_mention(&mut self, cx: &mut Context<Self>) {
        let Some(trigger) = self.mention.as_ref().map(|mention| mention.trigger) else { return };
        let capabilities = self.capabilities(cx);
        let mut sources = Sources { commands: capabilities.commands, ..Sources::default() };
        if trigger == Trigger::At {
            sources.entries = self.folder.update(cx, Folder::index);
            sources.changed = self.folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
            sources.subagents = capabilities.subagents;
        }
        let Some(mention) = &mut self.mention else { return };
        mention.loading = trigger == Trigger::At && sources.entries.is_none();
        let query = mention.query.clone();
        let (project, thread) = (self.cwd.clone(), self.id.clone());
        let hub = crate::data::database().clone();
        let work = cx.background_spawn(async move {
            if trigger == Trigger::At {
                let mut threads = hub.read(|read| thread_data::threads_of(read, &project)).unwrap_or_default();
                threads.retain(|other| other.id != thread);
                threads.sort_by_key(|other| std::cmp::Reverse(other.updated));
                sources.threads = threads;
            }
            suggest(trigger, &query, &sources)
        });
        mention.search = Some(cx.spawn(async move |this, cx| {
            let suggestions = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(mention) = &mut this.mention {
                    mention.suggestions = suggestions;
                    mention.selected = 0;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Searches again once the workspace's files have been read, if the picker waited for them.
    pub(super) fn files_read(&mut self, cx: &mut Context<Self>) {
        if self.mention.as_ref().is_some_and(|mention| mention.loading) {
            self.search_mention(cx);
        }
    }

    /// Searches again when what the agent offers changed while a picker is open.
    pub(super) fn offers_changed(&mut self, cx: &mut Context<Self>) {
        if self.mention.is_some() {
            self.search_mention(cx);
        }
    }

    /// Puts the picked suggestion in place of what was typed, as a chip.
    fn accept_mention(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mention) = self.mention.take() else { return };
        let Some(suggestion) = mention.suggestions.get(index) else { return };
        let token = match &suggestion.thread {
            // The other thread goes to the agent as a file it can read.
            Some(thread) => {
                let items = crate::data::database()
                    .read(|read| thread_data::transcript(read, &thread.id, 0..usize::MAX))
                    .unwrap_or_default();
                match export_thread(&self.scratch, thread, &items) {
                    Ok(path) => InlineToken::new(format!("thread:{}", thread.id), format!("@{}", path.display()))
                        .with_label(thread.title.clone()),
                    Err(err) => {
                        tracing::warn!("Couldn't write the thread {} for the agent: {err}", thread.id);
                        return;
                    }
                }
            }
            None => suggestion.chip(),
        };
        self.input.update(cx, |input, cx| {
            let range = mention.start..input.cursor();
            match input.replace_range_with_token(range, token, window, cx) {
                Ok(()) => input.insert(" ", window, cx),
                Err(err) => tracing::warn!("Couldn't add the reference: {err}"),
            }
        });
        cx.notify();
    }

    pub(super) fn mention_up(&mut self, _: &MoveUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, cx);
    }

    pub(super) fn mention_down(&mut self, _: &MoveDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, cx);
    }

    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(mention) = &mut self.mention else { return };
        let count = mention.suggestions.len();
        if count > 0 {
            mention.selected = mention.selected.saturating_add_signed(by).min(count - 1);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn mention_enter(&mut self, enter: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        // Shift-Enter still starts a new line.
        if !enter.shift {
            self.accept_selected(window, cx);
        }
    }

    pub(super) fn mention_tab(&mut self, _: &IndentInline, window: &mut Window, cx: &mut Context<Self>) {
        self.accept_selected(window, cx);
    }

    fn accept_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // With nothing to pick, the key does what it always does, such as sending.
        let Some(mention) = self.mention.as_ref().filter(|mention| !mention.suggestions.is_empty()) else { return };
        cx.stop_propagation();
        self.accept_mention(mention.selected, window, cx);
    }

    pub(super) fn mention_escape(&mut self, _: &Escape, _: &mut Window, cx: &mut Context<Self>) {
        let Some(mention) = self.mention.take() else { return };
        // It stays closed until another `@`.
        self.mention_dismissed = Some(mention.start);
        cx.stop_propagation();
        cx.notify();
    }

    /// What a click on a chip does: a file of the workspace opens in the
    /// viewer, an image in the lightbox and other files with the system's app.
    pub(super) fn chip_clicked(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = id.strip_prefix(super::attached::IMAGE) {
            let (_, images) = super::attached::message(&self.input.read(cx).content());
            let gallery = super::attached::gallery(&images, &self.thread(cx).scratch());
            crate::ui::lightbox::open_file(Path::new(path), &gallery, window, cx);
        } else if let Some(path) = id.strip_prefix(Kind::File.id_prefix()) {
            if Path::new(path).is_absolute() {
                crate::ui::lightbox::open_attachment(Path::new(path), &[], window, cx);
            } else {
                self.open_link(path.to_owned(), None, window, cx);
            }
        }
    }

    /// Starts the message as `message`, for screenshots, which can't type.
    /// With `AR_TEST_CHIPS` set, its `@path` words that name a file or folder
    /// in the workspace become chips.
    #[cfg(debug_assertions)]
    pub(super) fn test_message(&mut self, message: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.insert(message.to_owned(), window, cx));
        if std::env::var_os("AR_TEST_CHIPS").is_some() {
            self.chip_paths(window, cx);
        }
        self.update_mention(cx);
        cx.notify();
    }

    /// Turns the box's `@path` words that name a file or folder into chips,
    /// as when a message is put back in the box: a path in the workspace, or
    /// an absolute one.
    pub(super) fn chip_paths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx).path().to_path_buf();
        self.input.update(cx, |input, cx| {
            let message = input.value().to_string();
            let tokens: Vec<Range<usize>> = input.tokens().iter().map(InlineTokenSpan::range).collect();
            // From the end, so the earlier ranges stay put.
            for (start, word) in words(&message).into_iter().rev() {
                if tokens.iter().any(|token| token.contains(&start)) {
                    continue;
                }
                let Some(path) = word.strip_prefix('@').map(|path| path.trim_end_matches('/')) else { continue };
                if path.is_empty() {
                    continue;
                }
                let full = folder.join(path);
                if !full.exists() {
                    continue;
                }
                let chip = if Path::new(path).is_absolute() {
                    // Kept as written, which is how the agent got it.
                    let chip = path_chip(&folder, &full);
                    InlineToken::new(chip.id().clone(), word.to_owned()).with_label(chip.label().clone())
                } else {
                    path_chip(&folder, &full)
                };
                let _ = input.replace_range_with_token(start..start + word.len(), chip, window, cx);
            }
        });
        self.update_mention(cx);
        cx.notify();
    }

    /// The picker above the message box, while something is being typed.
    pub(super) fn render_mention(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let mention = self.mention.as_ref()?;
        let theme = cx.theme().clone();
        let muted =
            |text: &'static str| div().px_2().py_1().text(Text::Sm, cx).text_color(theme.muted_foreground).child(text);
        let mut list = v_flex().gap_0p5();
        if mention.suggestions.is_empty() {
            let empty = match mention.trigger {
                Trigger::At if mention.loading => "Reading files",
                Trigger::At => "No matches",
                Trigger::Slash => "No commands",
            };
            list = list.child(muted(empty));
        }
        let mut group = None;
        for (index, suggestion) in mention.suggestions.iter().enumerate() {
            if group != Some(suggestion.kind) {
                group = Some(suggestion.kind);
                list = list.child(muted(suggestion.kind.heading()));
            }
            let selected = index == mention.selected;
            let row = match suggestion.kind {
                Kind::File | Kind::Folder => render_path(suggestion, cx).into_any_element(),
                _ => render_named(suggestion, cx).into_any_element(),
            };
            list = list.child(
                h_flex()
                    .id(("mention", index))
                    .gap_2()
                    .px_2()
                    .h(px(28.))
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(theme.accent))
                    .hover(|style| style.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.accept_mention(index, window, cx)))
                    .child(icon(suggestion.kind.icon(), IconSize::Sm).flex_none().text_color(theme.muted_foreground))
                    .child(row),
            );
        }
        Some(
            div()
                .id("mention-picker")
                .max_h(px(360.))
                .overflow_y_scroll()
                .p_1()
                .rounded(px(COMPOSER_RADIUS))
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .text(Text::Base, cx)
                .child(list),
        )
    }
}

/// `text` with the characters at `positions` (char indices) marked.
fn marked(text: &str, positions: &[usize], cx: &App) -> StyledText {
    let theme = cx.theme();
    let mark =
        HighlightStyle { color: Some(theme.primary), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
    let ranges: Vec<_> = text
        .char_indices()
        .enumerate()
        .filter(|(index, _)| positions.contains(index))
        .map(|(_, (at, c))| (at..at + c.len_utf8(), mark))
        .collect();
    StyledText::new(text.to_owned()).with_highlights(ranges)
}

/// A file or folder: its name, then its folder in muted text, the matched letters marked.
fn render_path(suggestion: &Suggestion, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let path = &suggestion.text;
    let name_start = path.rfind('/').map_or(0, |slash| slash + 1);
    let name_chars = path[..name_start].chars().count();
    let shifted: Vec<usize> =
        suggestion.positions.iter().filter(|at| **at >= name_chars).map(|at| at - name_chars).collect();
    let folder = path[..name_start.saturating_sub(1)].to_owned();
    h_flex().min_w_0().gap_2().child(div().flex_none().child(marked(&path[name_start..], &shifted, cx))).when(
        !folder.is_empty(),
        |this| {
            this.child(div().min_w_0().truncate().text(Text::Sm, cx).text_color(theme.muted_foreground).child(marked(
                &folder,
                &suggestion.positions,
                cx,
            )))
        },
    )
}

/// A thread, subagent, command or skill: its name, what it does, and where it comes from.
fn render_named(suggestion: &Suggestion, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let command = matches!(suggestion.kind, Kind::Command | Kind::Skill);
    let name = h_flex().flex_none().when(command, |this| this.child("/")).child(marked(
        &suggestion.text,
        &suggestion.positions,
        cx,
    ));
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .child(name)
        .when_some(suggestion.hint.clone(), |this, hint| {
            this.child(
                div()
                    .flex_none()
                    .font_family(theme.mono_font_family.clone())
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(hint)),
            )
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text(Text::Sm, cx)
                .text_color(theme.muted_foreground)
                .child(SharedString::from(suggestion.detail.clone())),
        )
        .when_some(suggestion.source.map(source_label), |this, source| {
            this.child(div().flex_none().text(Text::Xs, cx).text_color(theme.muted_foreground).child(source))
        })
}

/// The chip of the file or folder at `path`, attached to the message:
/// `@relative/path` in the workspace at `folder`, as when picked with `@`,
/// and `@/absolute/path` elsewhere.
pub(super) fn path_chip(folder: &Path, path: &Path) -> InlineToken {
    let kind = if path.is_dir() { Kind::Folder } else { Kind::File };
    if let Ok(relative) = path.strip_prefix(folder)
        && !relative.as_os_str().is_empty()
    {
        return Suggestion::new(kind, &relative.to_string_lossy()).chip();
    }
    let shown = path.display().to_string();
    let name = path.file_name().map_or_else(|| shown.clone(), |name| name.to_string_lossy().into_owned());
    let (text, label) = match kind {
        Kind::Folder => (format!("@{}/", shown.trim_end_matches('/')), format!("{name}/")),
        _ => (format!("@{shown}"), name),
    };
    InlineToken::new(format!("{}{shown}", kind.id_prefix()), text).with_label(label)
}

/// The words of `text`, split at whitespace, with where each starts.
fn words(text: &str) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let mut start = None;
    for (at, character) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        match (character.is_whitespace(), start) {
            (true, Some(from)) => {
                words.push((from, &text[from..at]));
                start = None;
            }
            (false, None) => start = Some(at),
            _ => {}
        }
    }
    words
}

/// A chip in the message box, with the icon of what it stands for and its name.
pub(super) fn render_chip(
    token: &InlineTokenContext,
    view: gpui::WeakEntity<ChatView>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let id = token.token().id();
    let image = id.strip_prefix(super::attached::IMAGE);
    chip_face(id, token.token().label().clone(), token.line_height(), token.is_selected(), cx)
        .max_w(token.available_width())
        .when(image.is_some() && !token.is_readonly() && !token.is_disabled(), |chip| {
            let range = token.range();
            chip.cursor_pointer().child(
                div()
                    .id(("remove-image-chip", range.start))
                    .role(gpui::Role::Button)
                    .aria_label("Remove image")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(crate::ui::sizes::CHIP_THUMBNAIL)
                    .rounded_sm()
                    .hover(|style| style.bg(theme.secondary_hover))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = view.update(cx, |this, cx| {
                            this.input.update(cx, |input, cx| {
                                input.set_selected_range(range.clone(), cx);
                                input.replace("", window, cx);
                                input.focus(window, cx);
                            });
                            this.draft_changed(cx);
                            cx.notify();
                        });
                    })
                    .child(icon(IconName::X, IconSize::Sm).text_color(theme.muted_foreground)),
            )
        })
}

/// A chip's face, the same in the message box and in a sent message: an
/// image's thumbnail or the icon of what the chip (with `id`) stands for, and
/// its `label`, on a line `height` tall.
pub(super) fn chip_face(id: &str, label: SharedString, height: Pixels, selected: bool, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    let mark = match id.strip_prefix(super::attached::IMAGE) {
        Some(path) => gpui::img(std::path::PathBuf::from(path))
            .flex_none()
            .size(crate::ui::sizes::CHIP_THUMBNAIL)
            .rounded_sm()
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element(),
        None => icon(Kind::of_chip(id).unwrap_or(Kind::File).icon(), IconSize::Sm)
            .flex_none()
            .text_color(theme.muted_foreground)
            .into_any_element(),
    };
    h_flex()
        .gap_1()
        .px_1()
        .h(height)
        .rounded_md()
        .border_1()
        .border_color(if selected { theme.ring } else { theme.border })
        .bg(if selected { theme.selection } else { theme.secondary })
        .text_color(theme.foreground)
        .child(mark)
        .child(div().min_w_0().truncate().child(label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::AgentKind;
    use ar_store::threads::ThreadState;

    #[test]
    fn splits_words_at_whitespace() {
        assert_eq!(words("look at\n@a.rs  @b/\t"), [(0, "look"), (5, "at"), (8, "@a.rs"), (15, "@b/")]);
        assert_eq!(words(" "), []);
    }

    #[test]
    fn chips_attached_paths_inside_the_workspace_and_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/board.rs"), "").unwrap();
        let chip = path_chip(dir.path(), &dir.path().join("src/board.rs"));
        assert_eq!(
            (chip.id().as_ref(), chip.text().as_ref(), chip.label().as_ref()),
            ("file:src/board.rs", "@src/board.rs", "board.rs")
        );
        let chip = path_chip(dir.path(), &dir.path().join("src"));
        assert_eq!((chip.text().as_ref(), chip.label().as_ref()), ("@src/", "src/"));
        let outside = tempfile::tempdir().unwrap();
        let notes = outside.path().join("notes.txt");
        std::fs::write(&notes, "").unwrap();
        let chip = path_chip(dir.path(), &notes);
        assert_eq!(chip.id().as_ref(), format!("file:{}", notes.display()));
        assert_eq!(
            (chip.text().as_ref(), chip.label().as_ref()),
            (format!("@{}", notes.display()).as_str(), "notes.txt")
        );
    }

    #[test]
    fn finds_what_is_being_typed() {
        assert_eq!(query_at("@", 1, &[]), Some((Trigger::At, 0, "")));
        assert_eq!(query_at("look at @src/ch", 15, &[]), Some((Trigger::At, 8, "src/ch")));
        // Only up to the cursor.
        assert_eq!(query_at("@chat more", 5, &[]), Some((Trigger::At, 0, "chat")));
        assert_eq!(query_at("@chat more", 10, &[]), None);
        // Not in an email address, nor in a chip.
        assert_eq!(query_at("me@example.com", 14, &[]), None);
        let chip = 0..9;
        assert_eq!(query_at("@src/a.rs ", 4, std::slice::from_ref(&chip)), None);
        assert_eq!(query_at("é @x", 5, &[]), Some((Trigger::At, 3, "x")));
        // A command only at the start.
        assert_eq!(query_at("/rev", 4, &[]), Some((Trigger::Slash, 0, "rev")));
        assert_eq!(query_at("/review now", 11, &[]), None);
        assert_eq!(query_at("a /rev", 6, &[]), None);
        assert_eq!(query_at("/review @src", 12, &[]), Some((Trigger::At, 8, "src")));
    }

    fn entry(path: &str, is_dir: bool) -> Entry {
        Entry { name: path.rsplit('/').next().unwrap().to_owned(), path: path.to_owned(), is_dir }
    }

    fn thread(id: &str, title: &str) -> ThreadMeta {
        ThreadMeta {
            id: id.into(),
            agent: AgentKind::Claude,
            title: title.into(),
            created: 0,
            updated: 0,
            finished_at: None,
            session_id: None,
            model: None,
            effort: None,
            workspace: None,
            session_folder: None,
            branch: None,
            state: ThreadState::Idle,
            plan: Vec::new(),
            checkpoint: None,
            resume_on_start: false,
            paused: None,
            participants: ar_store::threads::Participants::default(),
            first_start: None,
        }
    }

    fn kinds(found: &[Suggestion]) -> Vec<(Kind, &str)> {
        found.iter().map(|s| (s.kind, s.text.as_str())).collect()
    }

    #[test]
    fn groups_files_folders_threads_and_agents() {
        let sources = Sources {
            entries: Some(
                vec![
                    entry("src", true),
                    entry("src/ui", true),
                    entry("src/ui/chat", true),
                    entry("src/main.rs", false),
                    entry("src/ui/chat/mod.rs", false),
                    entry("src/ui/chat/composer.rs", false),
                ]
                .into(),
            ),
            threads: vec![thread("t1", "Chat layout"), thread("t2", "Release notes")],
            subagents: vec![Subagent {
                name: "chat-reviewer".into(),
                description: "Reviews".into(),
                source: Source::Project,
            }],
            ..Sources::default()
        };
        let found = suggest(Trigger::At, "chat", &sources);
        assert_eq!(
            kinds(&found),
            [
                (Kind::File, "src/ui/chat/mod.rs"),
                (Kind::File, "src/ui/chat/composer.rs"),
                (Kind::Folder, "src/ui/chat"),
                (Kind::Thread, "Chat layout"),
                (Kind::Subagent, "chat-reviewer"),
            ]
        );
        assert_eq!(found[2].chip().text().as_ref(), "@src/ui/chat/");
        assert_eq!(found[0].chip().text().as_ref(), "@src/ui/chat/mod.rs");
        assert_eq!(found[4].chip().text().as_ref(), "@agent-chat-reviewer");
        assert_eq!(found[4].source, Some(Source::Project));
    }

    #[test]
    fn starts_with_the_changed_files_and_recent_threads() {
        let sources = Sources {
            entries: Some(vec![entry("src", true), entry("README.md", false), entry("src/main.rs", false)].into()),
            threads: vec![thread("t1", "One"), thread("t2", "Two"), thread("t3", "Three"), thread("t4", "Four")],
            ..Sources::default()
        };
        let texts = |found: Vec<Suggestion>| found.into_iter().map(|s| s.text).collect::<Vec<_>>();
        assert_eq!(texts(suggest(Trigger::At, "", &sources)), ["README.md", "src", "One", "Two", "Three"]);
        let changed = Sources { changed: vec!["src/main.rs".into()], threads: Vec::new(), ..sources };
        assert_eq!(texts(suggest(Trigger::At, "", &changed)), ["src/main.rs"]);
    }

    #[test]
    fn offers_commands_then_skills() {
        let command = |name: &str, skill, source, hint: Option<&str>| SlashCommand {
            name: name.into(),
            description: format!("About {name}"),
            argument_hint: hint.map(str::to_owned),
            skill,
            source,
        };
        let sources = Sources {
            commands: vec![
                command("compact", false, Source::Builtin, None),
                command("review", false, Source::Project, Some("<pr>")),
                command("release-notes", true, Source::User, None),
            ],
            ..Sources::default()
        };
        let found = suggest(Trigger::Slash, "", &sources);
        assert_eq!(
            kinds(&found),
            [(Kind::Command, "review"), (Kind::Command, "compact"), (Kind::Skill, "release-notes")]
        );
        assert_eq!((found[0].hint.as_deref(), found[0].detail.as_str()), (Some("<pr>"), "About review"));
        assert_eq!(found[0].chip().text().as_ref(), "/review");
        assert_eq!(found[1].source, None);
        assert_eq!(kinds(&suggest(Trigger::Slash, "rel", &sources)), [(Kind::Skill, "release-notes")]);
    }
}
