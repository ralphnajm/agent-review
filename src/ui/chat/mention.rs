//! References in the message box: typing `@` opens a picker over the thread's
//! workspace, and the file or folder picked becomes a chip in the text, sent
//! to the agent as `@relative/path`.
//!
//! The picker groups what it finds by kind: files and folders now, room for
//! threads, tasks and bots later.

use std::ops::Range;

use crate::ui::files::Folder;
use gpui::{
    App, AppContext as _, Context, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledText, Task, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::input::{
    Enter, Escape, IndentInline, InlineToken, InlineTokenContext, InlineTokenSpan, MoveDown, MoveUp,
};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::{COMPOSER_RADIUS, ChatView};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_repo::files::Entry;
use ar_repo::fuzzy;

/// The most files and folders the picker shows.
const MAX_FILES: usize = 8;
const MAX_FOLDERS: usize = 4;

/// What a reference points at, in the order the picker groups them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    File,
    Folder,
}

impl Kind {
    fn heading(self) -> &'static str {
        match self {
            Self::File => "Files",
            Self::Folder => "Folders",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::File => IconName::File,
            Self::Folder => IconName::Folder,
        }
    }
}

/// One thing the picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Suggestion {
    pub kind: Kind,
    /// Relative to the workspace folder, with `/` between parts.
    pub path: String,
    /// The matched characters of `path`, as char indices.
    pub positions: Vec<usize>,
}

impl Suggestion {
    /// The text the reference stands for in the message.
    fn reference(&self) -> String {
        match self.kind {
            Kind::File => format!("@{}", self.path),
            Kind::Folder => format!("@{}/", self.path),
        }
    }

    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    /// The chip that stands for it in the message box: its id is the path,
    /// its text the reference, its label the name.
    fn chip(&self) -> InlineToken {
        let label = match self.kind {
            Kind::File => self.name().to_owned(),
            Kind::Folder => format!("{}/", self.name()),
        };
        InlineToken::new(self.path.clone(), self.reference()).with_label(label)
    }
}

/// The picker while a reference is being typed.
pub(super) struct Mention {
    /// Where the `@` is in the message, in bytes.
    start: usize,
    query: String,
    suggestions: Vec<Suggestion>,
    selected: usize,
    /// Whether the workspace's files are still being read.
    loading: bool,
    search: Option<Task<()>>,
}

/// The reference being typed before `cursor` in `text`: where its `@` is and
/// what follows it. An `@` counts at the start or after a space, so an email
/// address doesn't open the picker, and not inside a chip (`tokens`).
pub(super) fn query_at<'a>(text: &'a str, cursor: usize, tokens: &[Range<usize>]) -> Option<(usize, &'a str)> {
    let before = text.get(..cursor)?;
    let at = before.rfind('@')?;
    let query = &before[at + 1..];
    if query.chars().any(char::is_whitespace) || tokens.iter().any(|token| token.contains(&at)) {
        return None;
    }
    if before[..at].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    Some((at, query))
}

/// What the picker offers for `query` among the workspace's `entries`: files
/// first, then folders, best matches first in each.
pub(super) fn suggest(entries: &[Entry], query: &str) -> Vec<Suggestion> {
    let paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    let ranked = fuzzy::rank(query, &paths, entries.len());
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    for found in ranked {
        let entry = &entries[found.index];
        let (kind, list, max) =
            if entry.is_dir { (Kind::Folder, &mut folders, MAX_FOLDERS) } else { (Kind::File, &mut files, MAX_FILES) };
        if list.len() < max {
            list.push(Suggestion { kind, path: entry.path.clone(), positions: found.positions });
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
    let suggestion = |kind, path: &str| Suggestion { kind, path: path.to_owned(), positions: Vec::new() };
    if !changed.is_empty() {
        return changed.iter().take(MAX_FILES).map(|path| suggestion(Kind::File, path)).collect();
    }
    let top = entries.iter().filter(|entry| !entry.path.contains('/'));
    let mut files: Vec<_> =
        top.clone().filter(|e| !e.is_dir).take(MAX_FILES).map(|e| suggestion(Kind::File, &e.path)).collect();
    files.extend(top.filter(|e| e.is_dir).take(MAX_FOLDERS).map(|e| suggestion(Kind::Folder, &e.path)));
    files
}

impl ChatView {
    /// Opens, follows or closes the picker as the message changes.
    pub(super) fn update_mention(&mut self, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let text = input.value();
        let tokens: Vec<Range<usize>> = input.tokens().iter().map(InlineTokenSpan::range).collect();
        let Some((start, query)) = query_at(&text, input.cursor(), &tokens) else {
            self.mention = None;
            self.mention_dismissed = None;
            return;
        };
        if self.mention_dismissed == Some(start) {
            return;
        }
        if self.mention.as_ref().is_some_and(|mention| mention.start == start && mention.query == query) {
            return;
        }
        let query = query.to_owned();
        self.mention = Some(Mention {
            start,
            query,
            suggestions: self.mention.take().map_or_default(|mention| mention.suggestions),
            selected: 0,
            loading: false,
            search: None,
        });
        self.search_mention(cx);
    }

    /// Finds what the picker offers for its query, in the background.
    pub(super) fn search_mention(&mut self, cx: &mut Context<Self>) {
        let Some(mention) = &mut self.mention else { return };
        let index = self.folder.update(cx, Folder::index);
        let Some(index) = index else {
            mention.loading = true;
            cx.notify();
            return;
        };
        mention.loading = false;
        let query = mention.query.clone();
        if query.is_empty() {
            let changed: Vec<String> =
                self.folder.read(cx).changes.files.iter().map(|file| file.path.clone()).collect();
            mention.suggestions = starters(&index, &changed);
            mention.selected = 0;
            mention.search = None;
            cx.notify();
            return;
        }
        let work = cx.background_spawn(async move { suggest(&index, &query) });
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
    }

    /// Searches again once the workspace's files have been read, if the picker waited for them.
    pub(super) fn folder_changed(&mut self, cx: &mut Context<Self>) {
        if self.mention.as_ref().is_some_and(|mention| mention.loading) {
            self.search_mention(cx);
        }
    }

    /// Puts the picked reference in place of what was typed, as a chip.
    fn accept_mention(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mention) = self.mention.take() else { return };
        let Some(suggestion) = mention.suggestions.get(index) else { return };
        let token = suggestion.chip();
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

    /// Starts the message as `message`, for screenshots, which can't type.
    /// With `AR_TEST_CHIPS` set, its `@path` words that name a file or folder
    /// in the workspace become chips.
    #[cfg(debug_assertions)]
    pub(super) fn test_message(&mut self, message: &str, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.folder.read(cx).path().to_path_buf();
        self.input.update(cx, |input, cx| {
            input.insert(message.to_owned(), window, cx);
            if std::env::var_os("AR_TEST_CHIPS").is_none() {
                return;
            }
            // From the end, so the earlier ranges stay put.
            let words: Vec<(usize, &str)> = message
                .split(' ')
                .scan(0, |at, word| {
                    let start = *at;
                    *at += word.len() + 1;
                    Some((start, word))
                })
                .collect();
            for (start, word) in words.into_iter().rev() {
                let Some(path) = word.strip_prefix('@').map(|path| path.trim_end_matches('/')) else { continue };
                let Ok(meta) = std::fs::metadata(folder.join(path)) else { continue };
                let kind = if meta.is_dir() { Kind::Folder } else { Kind::File };
                let chip = Suggestion { kind, path: path.to_owned(), positions: Vec::new() }.chip();
                let _ = input.replace_range_with_token(start..start + word.len(), chip, window, cx);
            }
        });
        self.update_mention(cx);
        cx.notify();
    }

    /// The picker above the message box, while a reference is being typed.
    pub(super) fn render_mention(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let mention = self.mention.as_ref()?;
        let theme = cx.theme().clone();
        let muted =
            |text: &'static str| div().px_2().py_1().text(Text::Sm, cx).text_color(theme.muted_foreground).child(text);
        let mut list = v_flex().gap_0p5();
        if mention.suggestions.is_empty() {
            list = list.child(muted(if mention.loading { "Reading files" } else { "No matches" }));
        }
        let mut group = None;
        for (index, suggestion) in mention.suggestions.iter().enumerate() {
            if group != Some(suggestion.kind) {
                group = Some(suggestion.kind);
                list = list.child(muted(suggestion.kind.heading()));
            }
            let selected = index == mention.selected;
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
                    .child(icon(suggestion.kind.icon(), IconSize::Sm).text_color(theme.muted_foreground))
                    .child(render_path(suggestion, cx)),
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

/// A suggestion's name, then its folder in muted text, with the matched letters marked.
fn render_path(suggestion: &Suggestion, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let path = &suggestion.path;
    let name_start = path.rfind('/').map_or(0, |slash| slash + 1);
    let mark =
        HighlightStyle { color: Some(theme.primary), font_weight: Some(FontWeight::SEMIBOLD), ..Default::default() };
    // The matched characters as byte ranges of `path`.
    let marked: Vec<Range<usize>> = path
        .char_indices()
        .enumerate()
        .filter(|(index, _)| suggestion.positions.contains(index))
        .map(|(_, (at, c))| at..at + c.len_utf8())
        .collect();
    let within = |range: Range<usize>| {
        marked
            .iter()
            .filter(|m| m.start >= range.start && m.end <= range.end)
            .map(|m| (m.start - range.start..m.end - range.start, mark))
            .collect::<Vec<_>>()
    };
    let name = SharedString::from(path[name_start..].to_owned());
    let folder = SharedString::from(path[..name_start.saturating_sub(1)].to_owned());
    h_flex()
        .min_w_0()
        .gap_2()
        .child(div().flex_none().child(StyledText::new(name).with_highlights(within(name_start..path.len()))))
        .when(!folder.is_empty(), |this| {
            this.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text(Text::Sm, cx)
                    .text_color(theme.muted_foreground)
                    .child(StyledText::new(folder).with_highlights(within(0..name_start.saturating_sub(1)))),
            )
        })
}

/// A reference in the message box: a chip with the file or folder's icon and name.
pub(super) fn render_chip(token: &InlineTokenContext, _: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let folder = token.token().text().ends_with('/');
    h_flex()
        .gap_1()
        .px_1()
        .h(token.line_height())
        .max_w(token.available_width())
        .rounded_md()
        .border_1()
        .border_color(if token.is_selected() { theme.ring } else { theme.border })
        .bg(if token.is_selected() { theme.selection } else { theme.secondary })
        .text_color(theme.foreground)
        .child(
            icon(if folder { IconName::Folder } else { IconName::File }, IconSize::Sm)
                .flex_none()
                .text_color(theme.muted_foreground),
        )
        .child(div().min_w_0().truncate().child(token.token().label().clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_reference_being_typed() {
        assert_eq!(query_at("@", 1, &[]), Some((0, "")));
        assert_eq!(query_at("look at @src/ch", 15, &[]), Some((8, "src/ch")));
        // Only up to the cursor.
        assert_eq!(query_at("@chat more", 5, &[]), Some((0, "chat")));
        assert_eq!(query_at("@chat more", 10, &[]), None);
        // Not in an email address, nor in a chip.
        assert_eq!(query_at("me@example.com", 14, &[]), None);
        let chip = 0..9;
        assert_eq!(query_at("@src/a.rs ", 4, std::slice::from_ref(&chip)), None);
        assert_eq!(query_at("é @x", 5, &[]), Some((3, "x")));
    }

    fn entry(path: &str, is_dir: bool) -> Entry {
        Entry { name: path.rsplit('/').next().unwrap().to_owned(), path: path.to_owned(), is_dir }
    }

    #[test]
    fn suggests_files_then_folders() {
        let entries = [
            entry("src", true),
            entry("src/ui", true),
            entry("src/ui/chat", true),
            entry("src/main.rs", false),
            entry("src/ui/chat/mod.rs", false),
            entry("src/ui/chat/composer.rs", false),
        ];
        let found = suggest(&entries, "chat");
        let paths: Vec<_> = found.iter().map(|s| (s.kind, s.path.as_str())).collect();
        assert_eq!(
            paths,
            [
                (Kind::File, "src/ui/chat/mod.rs"),
                (Kind::File, "src/ui/chat/composer.rs"),
                (Kind::Folder, "src/ui/chat")
            ]
        );
        assert_eq!(found[2].reference(), "@src/ui/chat/");
        assert_eq!(found[0].reference(), "@src/ui/chat/mod.rs");
    }

    #[test]
    fn starts_with_the_changed_files() {
        let entries = [entry("src", true), entry("README.md", false), entry("src/main.rs", false)];
        let paths = |found: Vec<Suggestion>| found.into_iter().map(|s| s.path).collect::<Vec<_>>();
        assert_eq!(paths(starters(&entries, &["src/main.rs".into()])), ["src/main.rs"]);
        assert_eq!(paths(starters(&entries, &[])), ["README.md", "src"]);
    }
}
