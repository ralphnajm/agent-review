//! File, ticket and review links inside conversation text.

mod references;

use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    App, ElementId, HighlightStyle, Hsla, InteractiveElement as _, InteractiveText, ParentElement as _, Rgba,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledText, UnderlineStyle, Window,
    prelude::FluentBuilder as _, px,
};
use gpui_component::ActiveTheme as _;
use gpui_component::text::{
    InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
    SelectionFormat, TextView,
};
use markdown::mdast;

use self::references::Reference;
use super::ChatView;
use crate::ui::hover_card::{self, HoverCardExt as _, Place, Target};
use crate::ui::workspace::WorkspaceView;
use crate::ui::{
    attachments,
    lightbox::{self, Picture},
};
use ar_repo::links;
use ar_tasks::hosted_keys::HostedKeys;

/// The scheme of the links the app makes to files: `ar-file:src/main.rs#L12`.
const SCHEME: &str = "ar-file:";
/// The scheme of links to files outside the workspace, which open with the system's app.
const FILE_SCHEME: &str = "file://";

/// A link found in conversation text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    /// Where it is in the text, in bytes.
    pub range: Range<usize>,
    url: String,
}

/// The references in `text` to files of the workspace at `folder`, which
/// `is_file` tells apart; absolute paths inside the folder count too.
pub(super) fn find(text: &str, folder: &Path, is_file: impl Fn(&str) -> bool) -> Vec<Link> {
    let prefix = format!("{}/", folder.to_string_lossy().trim_end_matches('/'));
    links::find(text)
        .into_iter()
        .filter_map(|found| {
            let path = found.path.strip_prefix(&prefix).unwrap_or(&found.path);
            is_file(path).then(|| {
                let url = match found.line {
                    Some(line) => format!("{SCHEME}{path}#L{line}"),
                    None => format!("{SCHEME}{path}"),
                };
                Link { range: found.range, url }
            })
        })
        .collect()
}

pub(super) fn find_message_links(
    text: &str,
    folder: &Path,
    is_file: impl Fn(&str) -> bool,
    keys: &HostedKeys,
) -> Vec<Link> {
    let mut links = find(text, folder, is_file);
    let references: Vec<_> = references::find(text, keys)
        .filter(|reference| !links.iter().any(|file| overlaps(&reference.range, &file.range)))
        .collect();
    links.extend(references);
    links.sort_by_key(|link| link.range.start);
    links
}

/// The references in a message's `text` to the `images` sent with it, `[Image 2]`
/// for the second, as links that open them.
pub(super) fn image_links(text: &str, images: &[PathBuf]) -> Vec<Link> {
    super::attached::references(text)
        .into_iter()
        .filter_map(|(range, number)| {
            let path = images.get(number - 1)?;
            Some(Link { range, url: format!("{FILE_SCHEME}{}", path.display()) })
        })
        .collect()
}

/// A pasted or dropped path outside the workspace (including older messages).
pub(super) fn outside_files(text: &str, folder: &Path) -> Vec<Link> {
    let mut links = Vec::new();
    for (at, _) in text.match_indices('@') {
        if text[..at].ends_with(|c: char| c.is_alphanumeric()) {
            continue;
        }
        let rest = text[at + 1..].lines().next().unwrap_or_default();
        let line = rest.split_once(" @").map_or(rest, |(path, _)| path);
        let first = line.find(char::is_whitespace).unwrap_or(line.len());
        let trim = |end: usize| line[..end].trim_end_matches(['.', '!', '?', ',', ';', ')', '`']);
        let word = trim(first);
        if !Path::new(word).is_absolute() || word.contains("://") {
            continue;
        }
        let path = std::iter::once(line.len())
            .chain(line.char_indices().rev().filter(|(_, c)| c.is_whitespace()).map(|(index, _)| index))
            .take_while(|end| *end > first)
            .map(trim)
            .find(|candidate| Path::new(candidate).is_file())
            .unwrap_or(word);
        if !Path::new(path).starts_with(folder) {
            links.push(Link { range: at..at + 1 + path.len(), url: format!("{FILE_SCHEME}{path}") });
        }
    }
    links
}

pub(super) fn add_links(links: &mut Vec<Link>, added: Vec<Link>) {
    links.retain(|link| !added.iter().any(|other| overlaps(&link.range, &other.range)));
    links.extend(added);
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Shared by Markdown replies, plain user messages and thread update cards.
/// Check links as they're drawn, even when a Markdown document was cached by
/// chat search. An explicit Markdown link must pass the same check as an ID.
pub(super) fn chat_links(text: TextView, view: &gpui::Entity<ChatView>) -> TextView {
    chat_links_with_images(text, view, Arc::default())
}

fn chat_links_with_images(text: TextView, view: &gpui::Entity<ChatView>, gallery: Arc<[Picture]>) -> TextView {
    let workspace = view.downgrade();
    let hovered = view.downgrade();
    let view = view.clone();
    text.link_tooltip(move |url, window, cx| {
        if let Some(path) = url.strip_prefix(FILE_SCHEME) {
            return gpui_component::tooltip::Tooltip::new(path.to_owned()).build(window, cx);
        }
        let keys = crate::tasks::hosted_keys(cx);
        let target = hovered.upgrade().and_then(|view| hover_target(url, view.read(cx).folder.read(cx).path(), &keys));
        hover_card::text_link_probe(target, cx)
    })
    .link(move |link, cx| {
        let url = &link.url;
        if Reference::is_internal(url) {
            let workspace = workspace.upgrade()?.read(cx).workspace.as_ref()?.upgrade()?;
            return is_live(url, workspace.read(cx), cx).then(|| link.clone());
        }
        Some(link.clone())
    })
    .on_link_click(move |url, _, window, cx| open_url(url, &view, &gallery, window, cx))
}

/// Opens what a link in the chat points at: a ticket or review, a file of
/// the workspace in the viewer, an image in the lightbox (with the others of
/// `gallery`), another file with the system's app, or a web page.
fn open_url(url: &str, view: &gpui::Entity<ChatView>, gallery: &[Picture], window: &mut Window, cx: &mut App) {
    if Reference::is_internal(url) {
        if let Some(reference) = Reference::from_url(url, &crate::tasks::hosted_keys(cx)) {
            open_reference(reference, view, window, cx);
        }
    } else if let Some((path, line)) = parse_url(url) {
        view.update(cx, |this, cx| this.open_link(path, line, window, cx));
    } else if let Some(path) = url.strip_prefix(FILE_SCHEME) {
        lightbox::open_attachment(Path::new(path), gallery, window, cx);
    } else {
        let folder = view.read(cx).folder.read(cx).path();
        let path = folder.join(url);
        if attachments::is_image(&path) && path.is_file() {
            lightbox::open_file(&path, gallery, window, cx);
        } else {
            cx.open_url(url);
        }
    }
}

impl Reference {
    /// What the card of this reference shows.
    fn target(self) -> Target {
        match self {
            Self::Ticket(id) => Target::Ticket(id),
            Self::Review(id) => Target::Review(id),
            Self::Document(key) => Target::Document(key),
        }
    }
}

/// What the link to `url` in a chat of the folder `folder` shows a card of.
fn hover_target(url: &str, folder: &Path, keys: &HostedKeys) -> Option<Target> {
    if Reference::is_internal(url) {
        return Some(Reference::from_url(url, keys)?.target());
    }
    let (path, line) = parse_url(url)?;
    Some(Target::File { folder: folder.to_path_buf(), path, line })
}

/// Whether the internal link to `url` points at a ticket, review or document there is.
fn is_live(url: &str, workspace: &WorkspaceView, cx: &App) -> bool {
    Reference::from_url(url, &crate::tasks::hosted_keys(cx))
        .is_some_and(|reference| reference.exists(workspace.tasks.tasks(), workspace.documents.read(cx)))
}

/// `markdown` (a ticket's text, say) with its ticket and review references made links.
pub(crate) fn link_references(markdown: &str, keys: &HostedKeys) -> String {
    link_markdown(markdown, Path::new("/"), |_| false, keys)
}

/// Ticket text's references, as [`link_references`] made them: links while
/// what they point at is there (plain text otherwise), with its hover card.
/// They open with [`open_internal`].
pub(crate) fn task_text_links(text: TextView) -> TextView {
    text.link_tooltip(|url, _, cx| {
        let target = Reference::from_url(url, &crate::tasks::hosted_keys(cx)).map(Reference::target);
        hover_card::text_link_probe(target, cx)
    })
    .link(|link, cx| {
        if !Reference::is_internal(&link.url) {
            return Some(link.clone());
        }
        let workspace = hover_card::workspace(cx)?;
        is_live(&link.url, workspace.read(cx), cx).then(|| link.clone())
    })
}

/// Opens the ticket, review or document an internal link points at; whether `url` is one.
pub(crate) fn open_internal(url: &str, window: &mut Window, cx: &mut App) -> bool {
    if !Reference::is_internal(url) {
        return false;
    }
    if let (Some(reference), Some(workspace)) =
        (Reference::from_url(url, &crate::tasks::hosted_keys(cx)), hover_card::workspace(cx))
        && is_live(url, workspace.read(cx), cx)
    {
        open_here(&workspace, reference, window, cx);
    }
    true
}

/// Opens what `target` points at where the user is: beside the chat on screen, else on its own page.
pub(crate) fn open_target_here(
    workspace: &gpui::Entity<WorkspaceView>,
    target: &Target,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let reference = match target {
        Target::Ticket(id) => Reference::Ticket(*id),
        Target::Review(name) => Reference::Review(*name),
        Target::Document(key) => Reference::Document(*key),
        Target::Thread(_) | Target::File { .. } => return false,
    };
    open_here(workspace, reference, window, cx);
    true
}

fn open_here(workspace: &gpui::Entity<WorkspaceView>, reference: Reference, window: &mut Window, cx: &mut App) {
    let chat = workspace.read(cx).visible_chat().cloned();
    open_in(workspace, chat.as_ref(), reference, window, cx);
}

/// Opens `reference` beside `chat` when there is one, else on its own page.
fn open_in(
    workspace: &gpui::Entity<WorkspaceView>,
    chat: Option<&gpui::Entity<ChatView>>,
    reference: Reference,
    window: &mut Window,
    cx: &mut App,
) {
    match (reference, chat) {
        (Reference::Ticket(id), Some(chat)) => {
            ChatView::open_ticket(chat, id, window, cx);
        }
        (Reference::Ticket(id), None) => workspace.update(cx, |workspace, cx| workspace.select_task(id, window, cx)),
        (Reference::Review(name), Some(chat)) => ChatView::open_review(chat, name, window, cx),
        (Reference::Review(name), None) => {
            workspace.update(cx, |workspace, cx| workspace.open_review(name, window, cx));
        }
        (Reference::Document(key), Some(chat)) => ChatView::open_document(chat, key, window, cx),
        (Reference::Document(key), None) => workspace.update(cx, |workspace, cx| workspace.show_document(key, cx)),
    }
}

/// A link clicked in a chat: opens beside that chat.
fn open_reference(reference: Reference, view: &gpui::Entity<ChatView>, window: &mut Window, cx: &mut App) {
    if let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade) {
        let exists = reference.exists(workspace.read(cx).tasks.tasks(), workspace.read(cx).documents.read(cx));
        if exists {
            open_in(&workspace, Some(view), reference, window, cx);
        }
    }
}

/// Keeps the user's own formatting and makes references clickable inside selectable text.
pub(super) fn selectable_links(
    id: impl Into<ElementId>,
    text: &str,
    links: &[Link],
    marks: &[(Range<usize>, Hsla)],
    gallery: Arc<[Picture]>,
    view: &gpui::Entity<ChatView>,
) -> TextView {
    let id = id.into();
    let (markdown, chips) = message_markdown(text, links, marks);
    let chips = ChipPlugin { id: id.clone(), chips: chips.into(), view: view.clone(), gallery: gallery.clone() };
    let text = TextView::markdown(id, markdown)
        .markdown_extensions(extensions().plugin(chips))
        .selectable(true)
        .selection_format(SelectionFormat::Plain);
    chat_links_with_images(text, view, gallery)
}

/// The Markdown extensions of chat text: its ticket and review links drawn
/// by [`ReferencePlugin`]. Add a message's own plugins to them.
pub(super) fn extensions() -> MarkdownExtensions {
    MarkdownExtensions::default().parser_revision(2).plugin(ReferencePlugin)
}

/// Draws each link to a ticket, review or document as an object of its own, named as it
/// reads (`Review CR-1`, `AH-1`) so assistive tools find it, with the face,
/// click and hover card of the other links; plain text while what it points
/// at isn't there. Only a link of plain text: one with a find mark or code
/// inside stays a link of the text.
struct ReferencePlugin;

impl MarkdownPlugin for ReferencePlugin {
    fn name(&self) -> &'static str {
        "reference"
    }

    fn parse(&self, node: &mdast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Link(link) = node else { return None };
        // Whether it still names something is checked as it's drawn, where the app's data is at hand.
        if !Reference::is_internal(&link.url) {
            return None;
        }
        let [mdast::Node::Text(shown)] = link.children.as_slice() else { return None };
        Some(MarkdownNode::new("reference", link.url.clone()).text(shown.value.clone()))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let url = node.data::<String>()?.clone();
        let target = hover_target(&url, Path::new(""), &crate::tasks::hosted_keys(cx))?;
        let shown = SharedString::from(node.as_text().to_owned());
        let style = context.text_style();
        let live = hover_card::workspace(cx).is_some_and(|workspace| is_live(&url, workspace.read(cx), cx));
        if !live {
            return Some(InlineElement::new(StyledText::new(shown).with_default_highlights(style, [])));
        }
        let link = cx.theme().link;
        let face = HighlightStyle {
            color: Some(link),
            underline: Some(UnderlineStyle { thickness: px(1.), color: Some(link.opacity(0.4)), wavy: false }),
            ..Default::default()
        };
        let text = StyledText::new(shown.clone()).with_default_highlights(style, [(0..shown.len(), face)]);
        let element = gpui::div()
            .id("reference")
            .role(gpui::Role::Link)
            .aria_label(shown.clone())
            .cursor_pointer()
            .child(text)
            .hover_card(target)
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                hover_card::dismiss(cx);
                open_internal(&url, window, cx);
            });
        Some(InlineElement::new(element))
    }
}

/// The link scheme of a chip in a sent message's Markdown, its number following.
const CHIP_SCHEME: &str = "ar-chip:";

/// A reference in a sent message that shows as the chip it was in the message
/// box: what it stands for (the composer's chip id), its name, and the link
/// it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SentChip {
    id: String,
    label: SharedString,
    url: String,
    /// The whole path, for a file's chip.
    tooltip: Option<SharedString>,
}

/// The chip the link to `url`, shown as `shown`, was in the message box:
/// `[Image 2]` and `@path`; `None` for other links.
fn sent_chip(shown: &str, url: &str) -> Option<SentChip> {
    let name = |path: &str| {
        Path::new(path).file_name().map_or_else(|| path.to_owned(), |name| name.to_string_lossy().into_owned())
    };
    if let Some(path) = url.strip_prefix(FILE_SCHEME) {
        if let Some(label) = shown.strip_prefix('[').and_then(|shown| shown.strip_suffix(']')) {
            return Some(SentChip {
                id: format!("{}{path}", super::attached::IMAGE),
                label: label.to_owned().into(),
                url: url.to_owned(),
                tooltip: None,
            });
        }
        return shown.starts_with('@').then(|| SentChip {
            id: format!("file:{path}"),
            label: name(path).into(),
            url: url.to_owned(),
            tooltip: Some(path.to_owned().into()),
        });
    }
    let (path, line) = parse_url(url)?;
    shown.starts_with('@').then(|| SentChip {
        id: format!("file:{path}"),
        label: line.map_or_else(|| name(&path), |line| format!("{}:{line}", name(&path))).into(),
        url: url.to_owned(),
        tooltip: Some(path.into()),
    })
}

/// A sent message's `text` as Markdown that shows it as written, with its
/// `links`, the find `marks` over it, and the chips its references were in
/// the message box as links to [`CHIP_SCHEME`] and their number.
fn message_markdown(text: &str, links: &[Link], marks: &[(Range<usize>, Hsla)]) -> (String, Vec<SentChip>) {
    let mut markdown = String::with_capacity(text.len() * 2);
    let mut chips = Vec::new();
    let mut start = 0;
    for link in links {
        marked_markdown(&mut markdown, text, start..link.range.start, marks);
        let shown = &text[link.range.clone()];
        markdown.push('[');
        if let Some(chip) = sent_chip(shown, &link.url) {
            escape_markdown(&mut markdown, text, link.range.clone());
            let _ = write!(markdown, "]({CHIP_SCHEME}{})", chips.len());
            chips.push(chip);
        } else {
            marked_markdown(&mut markdown, text, link.range.clone(), marks);
            markdown.push_str("](<");
            for character in link.url.chars() {
                if matches!(character, '<' | '>' | '\\') {
                    markdown.push('\\');
                }
                markdown.push(character);
            }
            markdown.push_str(">)");
        }
        start = link.range.end;
    }
    marked_markdown(&mut markdown, text, start..text.len(), marks);
    (markdown, chips)
}

fn marked_markdown(output: &mut String, text: &str, visible: Range<usize>, marks: &[(Range<usize>, Hsla)]) {
    let mut start = visible.start;
    for (range, color) in marks {
        let left = visible.start.max(range.start);
        let right = visible.end.min(range.end);
        if left < right {
            escape_markdown(output, text, start..left);
            let color = u32::from(Rgba::from(*color));
            let _ = write!(output, "<mark color=\"#{color:08x}\">");
            escape_markdown(output, text, left..right);
            output.push_str("</mark>");
            start = right;
        }
    }
    escape_markdown(output, text, start..visible.end);
}

/// `text[visible]` as Markdown that shows it as it is: its punctuation
/// escaped, its line breaks kept and the spaces that start a line too.
fn escape_markdown(output: &mut String, text: &str, visible: Range<usize>) {
    for (at, character) in text[visible.clone()].char_indices() {
        let at = visible.start + at;
        match character {
            // A break that only trailing blank lines follow would show a backslash.
            '\n' if text[at..].trim().is_empty() => {}
            '\n' => output.push_str("\\\n"),
            ' ' | '\t' if text[..at].rsplit('\n').next().is_some_and(|line| line.trim().is_empty()) => {
                let _ = write!(output, "&#{};", u32::from(character));
            }
            _ if character.is_ascii_punctuation() => {
                output.push('\\');
                output.push(character);
            }
            _ => output.push(character),
        }
    }
}

/// Draws the chips of a sent message (see [`message_markdown`]) with the
/// message box's chip face; a click opens what they stand for.
struct ChipPlugin {
    /// The message's text's id, which the chips' own start with.
    id: ElementId,
    chips: Arc<[SentChip]>,
    view: gpui::Entity<ChatView>,
    gallery: Arc<[Picture]>,
}

impl MarkdownPlugin for ChipPlugin {
    fn name(&self) -> &'static str {
        "chip"
    }

    fn parse(&self, node: &mdast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Link(link) = node else { return None };
        let number: usize = link.url.strip_prefix(CHIP_SCHEME)?.parse().ok()?;
        let shown: String = link
            .children
            .iter()
            .filter_map(|child| match child {
                mdast::Node::Text(text) => Some(text.value.as_str()),
                _ => None,
            })
            .collect();
        Some(MarkdownNode::new("chip", number).text(shown))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let number = *node.data::<usize>()?;
        let chip = self.chips.get(number)?.clone();
        let (view, gallery) = (self.view.clone(), self.gallery.clone());
        let face = super::mention::chip_face(&chip.id, chip.label.clone(), context.line_height(), false, cx)
            .id(ElementId::NamedChild(Arc::new(self.id.clone()), format!("chip-{number}").into()))
            .role(gpui::Role::Link)
            .aria_label(chip.label.clone())
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().secondary_hover))
            .when_some(chip.tooltip.clone(), |face, tooltip| {
                face.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx))
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                open_url(&chip.url, &view, &gallery, window, cx);
            });
        Some(InlineElement::new(face))
    }
}

/// The file and line a link the app made points at; `None` for other links.
pub(super) fn parse_url(url: &str) -> Option<(String, Option<u32>)> {
    let target = url.strip_prefix(SCHEME)?;
    Some(match target.split_once("#L") {
        Some((path, line)) => (path.to_owned(), line.parse().ok()),
        None => (target.to_owned(), None),
    })
}

/// `markdown` with its file, ticket and review references made links. Code
/// blocks stay as they are; a code span that is only a reference becomes a
/// link around it; text that already has links is left alone.
pub(super) fn link_markdown(
    markdown: &str,
    folder: &Path,
    is_file: impl Fn(&str) -> bool,
    keys: &HostedKeys,
) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<&str> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|marker| trimmed.starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => fence = Some(marker),
            (Some(open), Some(marker)) if open == marker => fence = None,
            (None, None) => {
                out.push_str(&link_line(line, folder, &is_file, keys));
                continue;
            }
            _ => {}
        }
        out.push_str(line);
    }
    out
}

/// One line of markdown outside code blocks, with its references made links.
fn link_line(text: &str, folder: &Path, is_file: &impl Fn(&str) -> bool, keys: &HostedKeys) -> String {
    // Links already there, with their text and target, stay as written.
    let kept = existing_links(text);
    let free = |range: Range<usize>| !kept.iter().any(|kept| overlaps(kept, &range));
    let mut out = String::with_capacity(text.len());
    // Between backticks is code: the parts alternate, text first. With an
    // odd number of backticks the last one opens nothing, and stays.
    let parts: Vec<&str> = text.split('`').collect();
    let closed = parts.len() % 2 == 1;
    let mut offset = 0;
    for (index, part) in parts.iter().enumerate() {
        let at = offset;
        offset += part.len() + 1;
        let code = index % 2 == 1 && (closed || index + 1 < parts.len());
        if index % 2 == 1 && !code {
            out.push('`');
        }
        if code {
            let found = find_message_links(part, folder, is_file, keys);
            match found.as_slice() {
                [link] if link.range == (0..part.len()) && free(at - 1..offset) => {
                    let _ = write!(out, "[`{part}`]({})", link.url);
                }
                _ => {
                    let _ = write!(out, "`{part}`");
                }
            }
            continue;
        }
        let mut last = 0;
        for link in find_message_links(part, folder, is_file, keys) {
            if !free(at + link.range.start..at + link.range.end) {
                continue;
            }
            out.push_str(&part[last..link.range.start]);
            let _ = write!(out, "[{}]({})", &part[link.range.clone()], link.url);
            last = link.range.end;
        }
        out.push_str(&part[last..]);
    }
    out
}

/// Where `text` has links already: `[text](target)` and `<scheme://…>`.
fn existing_links(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(middle) = text[from..].find("](").map(|at| from + at) {
        let start = text[..middle].rfind('[').unwrap_or(middle);
        let end = text[middle..].find(')').map_or(text.len(), |at| middle + at + 1);
        found.push(start..end);
        from = end.max(middle + 2);
    }
    from = 0;
    while let Some(start) = text[from..].find('<').map(|at| from + at) {
        let Some(end) = text[start..].find('>').map(|at| start + at + 1) else { break };
        if text[start..end].contains("://") {
            found.push(start..end);
        }
        from = end;
    }
    found
}

/// `text` with its references to files drawn as links that open them.
pub(super) fn linked_text(
    id: impl Into<ElementId>,
    text: &str,
    links: Vec<Link>,
    view: &gpui::Entity<ChatView>,
    cx: &App,
) -> InteractiveText {
    let theme = cx.theme();
    let style = HighlightStyle {
        color: Some(theme.link),
        underline: Some(UnderlineStyle { thickness: px(1.), color: Some(theme.link.opacity(0.5)), wavy: false }),
        ..Default::default()
    };
    let ranges: Vec<Range<usize>> = links.iter().map(|link| link.range.clone()).collect();
    let styled = StyledText::new(text.to_owned()).with_highlights(ranges.iter().map(|range| (range.clone(), style)));
    let folder = view.read(cx).folder.read(cx).path().to_path_buf();
    let targets: Vec<(Range<usize>, Target)> = links
        .iter()
        .filter_map(|link| {
            let (path, line) = parse_url(&link.url)?;
            Some((link.range.clone(), Target::File { folder: folder.clone(), path, line }))
        })
        .collect();
    let hovered: std::rc::Rc<std::cell::RefCell<Option<Target>>> = std::rc::Rc::default();
    let view = view.clone();
    InteractiveText::new(id, styled)
        .on_click(ranges, move |index, window, cx| {
            if let Some((path, line)) = parse_url(&links[index].url) {
                view.update(cx, |this, cx| this.open_link(path, line, window, cx));
            }
        })
        .on_hover(move |index, event, window, cx| {
            let target = index.and_then(|at| targets.iter().find(|(range, _)| range.contains(&at))).map(|(_, t)| t);
            let before = hovered.replace(target.cloned());
            if let Some(before) = before.filter(|before| Some(before) != target) {
                hover_card::leave(&before, window, cx);
            }
            if let Some(target) = target {
                hover_card::enter(target.clone(), Place::Pointer(event.position), window, cx);
            }
        })
}

#[cfg(test)]
mod tests {
    use ar_tasks::hosted_keys::HostedTarget;
    use ar_tasks::{ReviewId, TaskId};

    use super::*;

    fn is_file(path: &str) -> bool {
        ["src/main.rs", "README.md", "src/ui/chat/mod.rs"].contains(&path)
    }

    #[test]
    fn sent_outside_files_keep_their_full_target_and_original_range() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("repo");
        let notes = temp.path().join("meeting notes.txt");
        std::fs::write(&notes, "notes").unwrap();
        let text = format!("see @{} and @{}/README.md", notes.display(), folder.display());
        let links = outside_files(&text, &folder);
        assert_eq!(links.len(), 1);
        assert_eq!(&text[links[0].range.clone()], format!("@{}", notes.display()));
        assert_eq!(links[0].url, format!("{FILE_SCHEME}{}", notes.display()));
    }

    #[test]
    fn sent_references_show_as_the_chips_they_were() {
        let text = "see [Image 1] and @src/main.rs, @/tmp/in box/notes.txt or src/main.rs";
        let link = |shown: &str, url: &str| {
            let start = text.find(shown).unwrap();
            Link { range: start..start + shown.len(), url: url.to_owned() }
        };
        let links = [
            link("[Image 1]", "file:///scratch/a.png"),
            link("@src/main.rs", "ar-file:src/main.rs"),
            link("@/tmp/in box/notes.txt", "file:///tmp/in box/notes.txt"),
            Link { range: text.len() - 11..text.len(), url: "ar-file:src/main.rs".to_owned() },
        ];
        let (markdown, chips) = message_markdown(text, &links, &[]);
        assert_eq!(
            markdown,
            "see [\\[Image 1\\]](ar-chip:0) and [\\@src\\/main\\.rs](ar-chip:1)\\, \
             [\\@\\/tmp\\/in box\\/notes\\.txt](ar-chip:2) or [src\\/main\\.rs](<ar-file:src/main.rs>)"
        );
        let shown: Vec<_> = chips.iter().map(|chip| (chip.id.as_str(), chip.label.as_ref())).collect();
        assert_eq!(
            shown,
            [
                ("image:/scratch/a.png", "Image 1"),
                ("file:src/main.rs", "main.rs"),
                ("file:/tmp/in box/notes.txt", "notes.txt"),
            ]
        );
        assert_eq!(chips[2].tooltip.as_deref(), Some("/tmp/in box/notes.txt"));
    }

    #[test]
    fn sent_text_keeps_its_lines_and_leading_spaces() {
        let mut markdown = String::new();
        let text = "# not a heading\n\n    indented *x*\n";
        escape_markdown(&mut markdown, text, 0..text.len());
        assert_eq!(markdown, "\\# not a heading\\\n\\\n&#32;&#32;&#32;&#32;indented \\*x\\*");
    }

    #[test]
    fn finds_the_workspaces_files_only() {
        let folder = Path::new("/home/user/demo");
        let found = find("See /home/user/demo/src/main.rs:3, src/gone.rs and README.md", folder, is_file);
        let found: Vec<_> = found.into_iter().filter_map(|link| parse_url(&link.url)).collect();
        assert_eq!(found, [("src/main.rs".into(), Some(3)), ("README.md".into(), None)]);
    }

    #[test]
    fn makes_references_links_outside_code_blocks() {
        let folder = Path::new("/w");
        let markdown = "Changed src/main.rs:12 and `src/ui/chat/mod.rs`, not `cargo test`.\n\
                        ```\nsrc/main.rs\n```\nSee [README.md](README.md) and README.md.\n";
        assert_eq!(
            link_markdown(markdown, folder, is_file, &HostedKeys::default()),
            "Changed [src/main.rs:12](ar-file:src/main.rs#L12) and \
             [`src/ui/chat/mod.rs`](ar-file:src/ui/chat/mod.rs), not `cargo test`.\n\
             ```\nsrc/main.rs\n```\nSee [README.md](README.md) and [README.md](ar-file:README.md).\n"
        );
        // A link's own text stays, code or not; the rest of its line doesn't.
        assert_eq!(
            link_markdown("[`src/main.rs`](x) (README.md:2)", folder, is_file, &HostedKeys::default()),
            "[`src/main.rs`](x) ([README.md:2](ar-file:README.md#L2))"
        );
        // An unclosed backtick stays.
        assert_eq!(
            link_markdown("a ` README.md", folder, is_file, &HostedKeys::default()),
            "a ` [README.md](ar-file:README.md)"
        );
    }

    #[test]
    fn reads_the_links_back() {
        assert_eq!(parse_url("ar-file:src/main.rs#L12"), Some(("src/main.rs".into(), Some(12))));
        assert_eq!(parse_url("ar-file:README.md"), Some(("README.md".into(), None)));
        assert_eq!(parse_url("https://example.com"), None);
    }

    #[test]
    fn markdown_keeps_explicit_links_and_combines_ticket_review_and_file_references() {
        assert_eq!(
            link_markdown(
                "See `t59` and **Review t12**, README.md or [Review details](agent-hub://review/t12).",
                Path::new("/w"),
                is_file,
                &HostedKeys::default(),
            ),
            "See [`t59`](agent-hub://ticket/AH-59) and **[Review t12](agent-hub://review/t12)**, \
             [README.md](ar-file:README.md) or [Review details](agent-hub://review/t12)."
        );
        // Another tracker's key links only where Agent Hub has what it names.
        let text = "See `AH-59`, CR-3, `WW-9512`, agent-review#123, [WW-9512](x) and ISO-9001.";
        assert_eq!(
            link_markdown(text, Path::new("/w"), is_file, &HostedKeys::default()),
            "See [`AH-59`](agent-hub://ticket/AH-59), [CR-3](agent-hub://review/CR-3), `WW-9512`, \
             agent-review#123, [WW-9512](x) and ISO-9001."
        );
        let keys = HostedKeys::of([
            ("WW-9512", HostedTarget::Ticket(TaskId::hosted(1))),
            ("agent-review#123", HostedTarget::Review(ReviewId::hosted(1))),
        ]);
        assert_eq!(
            link_markdown(text, Path::new("/w"), is_file, &keys),
            "See [`AH-59`](agent-hub://ticket/AH-59), [CR-3](agent-hub://review/CR-3), \
             [`WW-9512`](agent-hub://ticket/WW-9512), [agent-review#123](agent-hub://review/agent-review#123), \
             [WW-9512](x) and ISO-9001."
        );
    }
}
