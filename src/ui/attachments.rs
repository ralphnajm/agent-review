//! Files added to what's written, and how they show. The message box and a
//! ticket's texts (the new task dialog, its description and its comment box)
//! take them the same ways: picked with the + button, pasted (a screenshot on
//! the clipboard, or copied files) or dropped. Images show as images, other
//! files as chips that open with the system's app.
//!
//! A ticket's text embeds its files with links ([`ar_tasks::files`]): in an
//! editor each is a chip, and on the ticket's page each shows where it's
//! placed ([`task_text`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use gpui::{
    AnyElement, App, ClipboardEntry, Context, ElementId, ImageFormat, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, PathPromptOptions, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InlineToken, InlineTokenContext, InputContent, TextareaState};
use gpui_component::text::{MarkdownExtensions, TextView};
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::lightbox::{self, Picture};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::Image;
use ar_agents::transcript::pasted_paths;
use ar_tasks::TaskFile;
use ar_tasks::files::{self, Staged};

/// How wide and tall an image in a ticket's text shows, at most.
const IMAGE_WIDTH: f32 = 560.;
const IMAGE_HEIGHT: f32 = 420.;

/// What the clipboard holds to attach.
pub enum Clipped {
    /// An image, such as a screenshot.
    Image(Image),
    /// A file, copied, or pasted as its path.
    Path(PathBuf),
}

/// The images and files on the clipboard; nothing when it holds text to
/// paste as text.
pub fn clipboard(cx: &App) -> Vec<Clipped> {
    let Some(item) = cx.read_from_clipboard() else { return Vec::new() };
    let mut clipped = Vec::new();
    for entry in &item.entries {
        match entry {
            ClipboardEntry::Image(image) => {
                if let Some(media_type) = media_type(image.format) {
                    let data = Image { media_type, data: image.bytes.clone() };
                    clipped.push(Clipped::Image(data));
                }
            }
            ClipboardEntry::ExternalPaths(external) => {
                clipped.extend(external.paths().iter().cloned().map(Clipped::Path));
            }
            ClipboardEntry::String(text) => {
                clipped.extend(pasted_paths(text.text()).unwrap_or_default().into_iter().map(Clipped::Path));
            }
        }
    }
    clipped
}

/// Asks for files to attach, then hands them to `then`.
pub fn pick<T: 'static>(
    window: &mut Window,
    cx: &mut Context<T>,
    then: impl FnOnce(&mut T, Vec<PathBuf>, &mut Window, &mut Context<T>) + 'static,
) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: Some("Attach".into()),
    });
    cx.spawn_in(window, async move |this, cx| {
        let Ok(Ok(Some(paths))) = picked.await else { return };
        let _ = this.update_in(cx, |this, window, cx| then(this, paths, window, cx));
    })
    .detach();
}

/// Whether the file at `path` is an image the app shows, by its name.
pub fn is_image(path: &Path) -> bool {
    files::shows_as_image(files::media_type(&path.to_string_lossy()))
}

/// The media type agents know an image of `format` by, if they accept it.
pub fn media_type(format: ImageFormat) -> Option<&'static str> {
    let media_type = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::Webp => "image/webp",
        _ => return None,
    };
    debug_assert!(Image::MEDIA_TYPES.contains(&media_type));
    Some(media_type)
}

/// An image's tile, cut to `width` by `height`; clicking it opens it full size.
pub fn image_tile(
    id: impl Into<ElementId>,
    path: &Path,
    gallery: Arc<[Picture]>,
    width: f32,
    height: f32,
    cx: &App,
) -> impl IntoElement {
    let open = path.to_path_buf();
    div()
        .id(id)
        .flex_none()
        .cursor_pointer()
        .rounded_lg()
        .overflow_hidden()
        .border_1()
        .border_color(cx.theme().border)
        .on_click(move |_, window, cx| lightbox::open_file(&open, &gallery, window, cx))
        .child(img(path.to_path_buf()).w(px(width)).h(px(height)).object_fit(ObjectFit::Cover))
}

/// An image's width and height in pixels, if it has them.
type ImageSize = Option<(f32, f32)>;

/// The size of the image at `path` in pixels, read once from its header.
fn image_size(path: &Path) -> ImageSize {
    static SIZES: LazyLock<Mutex<HashMap<PathBuf, ImageSize>>> = LazyLock::new(Mutex::default);
    let mut sizes = SIZES.lock().unwrap_or_else(PoisonError::into_inner);
    *sizes.entry(path.to_path_buf()).or_insert_with(|| {
        #[allow(clippy::cast_precision_loss)]
        imagesize::size(path).ok().map(|size| (size.width as f32, size.height as f32))
    })
}

/// How big an image of `size` shows in a text: as it is, or smaller to fit.
fn fit(size: Option<(f32, f32)>) -> (f32, f32) {
    let Some((width, height)) = size.filter(|(width, height)| *width > 0. && *height > 0.) else {
        return (IMAGE_WIDTH, IMAGE_HEIGHT / 2.);
    };
    let scale = (IMAGE_WIDTH / width).min(IMAGE_HEIGHT / height).min(1.);
    (width * scale, height * scale)
}

/// An image shown where it's placed in a text, as wide as it is up to a
/// limit; clicking it opens it full size.
pub(crate) fn inline_image(
    id: impl Into<ElementId>,
    path: &Path,
    name: &str,
    gallery: Arc<[Picture]>,
    cx: &App,
) -> AnyElement {
    if !path.is_file() {
        return file_chip(id, path, name, None, gallery, cx);
    }
    let (width, height) = fit(image_size(path));
    let open = path.to_path_buf();
    div()
        .id(id)
        .flex_none()
        .cursor_pointer()
        .rounded_lg()
        .overflow_hidden()
        .border_1()
        .border_color(cx.theme().border)
        .w(px(width))
        .h(px(height))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            lightbox::open_file(&open, &gallery, window, cx);
        })
        .child(img(path.to_path_buf()).size_full().object_fit(ObjectFit::Contain))
        .into_any_element()
}

/// A file's icon, name and size. Images preview in the gallery, and other
/// files open with the system's app. The folder button shows where it lives.
pub(crate) fn file_chip(
    id: impl Into<ElementId>,
    path: &Path,
    name: &str,
    size: Option<u64>,
    gallery: Arc<[Picture]>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let id = id.into();
    let present = path.is_file();
    let size = size.or_else(|| std::fs::metadata(path).ok().map(|meta| meta.len()));
    let open = path.to_path_buf();
    let reveal = path.to_path_buf();
    h_flex()
        .id(id.clone())
        .flex_none()
        .max_w(px(360.))
        .gap_2()
        .pl_2()
        .pr_1()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .text(Text::Sm, cx)
        .when(present, |chip| {
            chip.cursor_pointer().hover(|style| style.bg(theme.secondary_hover)).on_click(move |_, window, cx| {
                cx.stop_propagation();
                lightbox::open_attachment(&open, &gallery, window, cx);
            })
        })
        .child(icon(file_icon(path), IconSize::Md).flex_none().text_color(theme.muted_foreground))
        .child(div().min_w_0().truncate().text_color(theme.foreground).child(SharedString::from(name.to_owned())))
        .child(div().flex_none().text(Text::Xs, cx).text_color(theme.muted_foreground).child(match (present, size) {
            (false, _) => SharedString::from("missing"),
            (true, Some(size)) => files::size_label(size).into(),
            (true, None) => SharedString::default(),
        }))
        .when(present, |chip| {
            chip.child(
                Button::new(ElementId::NamedChild(Arc::new(id), "reveal".into()))
                    .icon(icon(IconName::FolderOpen, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Show in folder")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.reveal_path(&reveal);
                    }),
            )
        })
        .into_any_element()
}

/// The icon of a file like the one at `path`.
pub fn file_icon(path: &Path) -> IconName {
    let media_type = files::media_type(&path.to_string_lossy());
    if files::shows_as_image(media_type) {
        IconName::Image
    } else if media_type.starts_with("text/") || media_type == "application/pdf" {
        IconName::FileText
    } else {
        IconName::File
    }
}

/// A ticket's text, its description or a comment: Markdown, with each file
/// it embeds on a line of its own shown there (an image as itself, another
/// file as its chip), found from `dir`, the ticket's folder. `files` are the
/// ticket's, for their sizes.
pub fn task_text(id: &str, text: &str, dir: &Path, files: &[TaskFile], cx: &App) -> AnyElement {
    let gallery = ticket_images(dir, files);
    let mut blocks = v_flex().gap_2().min_w_0();
    for (number, block) in blocks_of(text, false).into_iter().enumerate() {
        let block_id = SharedString::from(format!("{id}-{number}"));
        blocks = match block {
            Block::Text(text) => blocks.child(markdown(block_id, &text, dir, gallery.clone(), cx)),
            Block::Files(embeds) => blocks.child(h_flex().flex_wrap().items_start().gap_2().children(
                embeds.into_iter().enumerate().map(|(index, embed)| {
                    let path = files::resolve(dir, &embed.link);
                    let id = ElementId::NamedInteger(block_id.clone(), index as u64);
                    if embed.image {
                        inline_image(id, &path, &embed.name, gallery.clone(), cx)
                    } else {
                        let size = files.iter().find(|file| file.id == embed.file()).map(|file| file.size);
                        file_chip(id, &path, &embed.name, size, gallery.clone(), cx)
                    }
                }),
            )),
        };
    }
    blocks.into_any_element()
}

/// Images shared by the ticket's description, comments and Attachments section.
pub(super) fn ticket_images(dir: &Path, files: &[TaskFile]) -> Arc<[Picture]> {
    files
        .iter()
        .filter(|file| file.is_image())
        .filter_map(|file| {
            let path = files::resolve(dir, &file.link());
            path.is_file().then(|| Picture::file(&path))
        })
        .collect()
}

/// Markdown whose links and images to the ticket's files lead to them in `dir`,
/// and whose ticket and review references open them.
fn markdown(id: SharedString, text: &str, dir: &Path, gallery: Arc<[Picture]>, cx: &App) -> TextView {
    let images = dir.to_path_buf();
    let links = dir.to_path_buf();
    let text = crate::ui::chat::link_references(text, &crate::tasks::hosted_keys(cx));
    let mentions = super::mentions::MentionPlugin { id: id.clone().into() };
    let view = TextView::markdown(id, SharedString::from(text))
        .markdown_extensions(MarkdownExtensions::default().parser_revision(1).plugin(mentions));
    crate::ui::chat::task_text_links(view)
        .image_source(move |uri| match files::split_link(uri.as_ref()) {
            Some(_) => gpui::ImageSource::from(files::resolve(&images, uri.as_ref())),
            None => gpui::ImageSource::from(uri.clone()),
        })
        .on_link_click(move |url, _, window, cx| {
            if crate::ui::chat::open_internal(url, window, cx) {
                return;
            }
            match files::split_link(url) {
                Some(_) => lightbox::open_attachment(&files::resolve(&links, url), &gallery, window, cx),
                None => cx.open_url(url),
            }
        })
}

/// A part of a ticket's text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Block {
    Text(String),
    /// Lines that are each one embedded file, in a row.
    Files(Vec<files::Embed>),
}

/// `text` in blocks: its Markdown, and the files it embeds outside code,
/// each where it is: an image anywhere, another file on a line of its own
/// (a link inside a sentence stays a link).
pub(crate) fn blocks_of(text: &str, loose: bool) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut at = 0;
    let push_text = |blocks: &mut Vec<Block>, part: &str| match blocks.last_mut() {
        // Space between files keeps them in a row.
        Some(Block::Files(_)) if part.trim().is_empty() => {}
        Some(Block::Text(text)) => text.push_str(part),
        // Text after files starts on its first line that isn't blank.
        _ => {
            let blank = &part[..part.len() - part.trim_start().len()];
            let from = blank.rfind('\n').map_or(0, |at| at + 1);
            blocks.push(Block::Text(part[from..].to_owned()));
        }
    };
    let embeds = if loose { files::shown_images(text) } else { files::shown_embeds(text) };
    for embed in embeds {
        let line_start = text[..embed.range.start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = text[embed.range.end..].find('\n').map_or(text.len(), |at| embed.range.end + at);
        let alone =
            text[line_start..embed.range.start].trim().is_empty() && text[embed.range.end..line_end].trim().is_empty();
        if !(alone || embed.image) {
            continue;
        }
        push_text(&mut blocks, &text[at..embed.range.start]);
        at = embed.range.end;
        match blocks.last_mut() {
            Some(Block::Files(row)) => row.push(embed),
            _ => blocks.push(Block::Files(vec![embed])),
        }
    }
    push_text(&mut blocks, &text[at..]);
    blocks.retain(|block| !matches!(block, Block::Text(text) if text.trim().is_empty()));
    blocks
}

/// The chip a file embedded in a text being written stands for, named
/// `file:<path>`: what the text holds is its link.
fn file_token(embed: &str, name: &str, path: &Path) -> InlineToken {
    InlineToken::new(format!("file:{}", path.display()), embed.to_owned()).with_label(name.to_owned())
}

/// `text` with the files it embeds as chips: each found in the first of
/// `dirs` that has it (a draft's folder, then the ticket's).
pub fn editor_content(text: &str, dirs: &[PathBuf]) -> InputContent {
    let mut content = InputContent::new(text.to_owned());
    // Its mentions, as the chips they were.
    for mention in ar_tasks::mentions::find(text) {
        let name = mention.label.trim_start_matches('@').to_owned();
        let token = super::mentions::token(&mention.party, &name);
        if let Ok(with) = content.clone().with_token(mention.range, token) {
            content = with;
        }
    }
    for embed in files::embeds(text) {
        let path = dirs
            .iter()
            .map(|dir| files::resolve(dir, &embed.link))
            .find(|path| path.exists())
            .unwrap_or_else(|| dirs.last().map_or_else(PathBuf::new, |dir| files::resolve(dir, &embed.link)));
        let token = file_token(&text[embed.range.clone()], &embed.name, &path);
        content = match content.clone().with_token(embed.range, token) {
            Ok(with) => with,
            Err(_) => content,
        };
    }
    content
}

/// Puts the cursor at the end of the text, as when going on with it.
pub fn cursor_to_end(input: &mut TextareaState, window: &mut Window, cx: &mut Context<TextareaState>) {
    let last_line = input.value().matches('\n').count();
    let position = gpui_component::input::Position::new(u32::try_from(last_line).unwrap_or(u32::MAX), u32::MAX);
    input.set_cursor_position(position, window, cx);
}

/// Puts `staged` files into the text at its cursor, each a chip on a line of its own.
pub fn insert_files(
    input: &mut TextareaState,
    staged: &[Staged],
    window: &mut Window,
    cx: &mut Context<TextareaState>,
) {
    for file in staged {
        let before = input.value();
        let cursor = input.cursor();
        if cursor > 0 && !before[..cursor].ends_with('\n') {
            input.insert("\n", window, cx);
        }
        let embed = file.embed();
        if let Err(err) = input.replace_with_token(file_token(&embed, &file.name, &file.path), window, cx) {
            tracing::warn!("Could not add {} to the text: {err:?}", file.name);
            input.insert(embed, window, cx);
        }
        let after = input.value();
        if !after[input.cursor()..].starts_with('\n') {
            input.insert("\n", window, cx);
        }
    }
}

/// A file's chip in a text being written: its thumbnail or icon, and its name.
pub fn render_file_token(token: &InlineTokenContext, _: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let path = PathBuf::from(token.token().id().strip_prefix("file:").unwrap_or_default());
    let mark = if is_image(&path) && path.is_file() {
        img(path.clone())
            .flex_none()
            .size(super::sizes::CHIP_THUMBNAIL)
            .rounded_sm()
            .object_fit(ObjectFit::Cover)
            .into_any_element()
    } else {
        icon(file_icon(&path), IconSize::Sm).flex_none().text_color(theme.muted_foreground).into_any_element()
    };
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
        .child(mark)
        .child(div().min_w_0().truncate().child(token.token().label().clone()))
}

/// Opens the file a chip in a text being written stands for.
pub fn open_file_token(id: &str, window: &mut Window, cx: &mut App) {
    if let Some(path) = id.strip_prefix("file:") {
        lightbox::open_attachment(Path::new(path), &[], window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_shows_its_files_where_they_are() {
        let text = "Broken here:\n\n![a.png](<files/1/a.png>)\n\n[b.pdf](<files/2/b.pdf>)\nAfter, see [b.pdf](<files/2/b.pdf>).\n\
                    ```\n![c.png](<files/3/c.png>)\n```\n";
        let blocks = blocks_of(text, false);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0], Block::Text("Broken here:\n\n".into()));
        let Block::Files(row) = &blocks[1] else { panic!("{blocks:?}") };
        assert_eq!(
            row.iter().map(|embed| (embed.name.as_str(), embed.image)).collect::<Vec<_>>(),
            [("a.png", true), ("b.pdf", false)]
        );
        // A link inside a sentence, and one in a code block, stay text.
        let Block::Text(rest) = &blocks[2] else { panic!("{blocks:?}") };
        assert!(rest.starts_with("After, see [b.pdf]") && rest.contains("```\n![c.png]"), "{rest}");
    }

    #[test]
    fn an_image_inside_a_sentence_shows_there() {
        let text = "Before: ![a.png](<files/1/a.png>) after: ![b.png](<files/2/b.png>) ![c.png](files/3/c.png)\n\
                    and `![d.png](<files/4/d.png>)` in code.\n";
        let blocks = blocks_of(text, false);
        assert_eq!(blocks.len(), 5, "{blocks:?}");
        assert_eq!(blocks[4], Block::Text("and `![d.png](<files/4/d.png>)` in code.\n".into()));
        assert_eq!(blocks[0], Block::Text("Before: ".into()));
        assert!(matches!(&blocks[1], Block::Files(row) if row.len() == 1 && row[0].name == "a.png"), "{blocks:?}");
        assert_eq!(blocks[2], Block::Text(" after: ".into()));
        let Block::Files(row) = &blocks[3] else { panic!("{blocks:?}") };
        assert_eq!(row.iter().map(|embed| embed.name.as_str()).collect::<Vec<_>>(), ["b.png", "c.png"]);
        // What follows on the next line is text again; code shows as written.
        let blocks = blocks_of("![a.png](<files/1/a.png>) x\nNext `![d.png](<files/4/d.png>)`\n", false);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[1], Block::Text(" x\nNext `![d.png](<files/4/d.png>)`\n".into()));
    }

    #[test]
    fn images_fit_the_text() {
        assert_eq!(fit(Some((200., 100.))), (200., 100.));
        assert_eq!(fit(Some((1120., 400.))), (560., 200.));
        assert_eq!(fit(Some((400., 1680.))), (100., 420.));
        assert_eq!(fit(None), (IMAGE_WIDTH, IMAGE_HEIGHT / 2.));
    }

    #[test]
    fn a_draft_shows_its_files_as_chips() {
        let dir = tempfile::tempdir().unwrap();
        let store = ar_tasks::FileStore::new(dir.path());
        let staged = store.stage_bytes("new", "shot.png", b"png").unwrap();
        let text = format!("Look:\n{}\n", staged.embed());
        let content = editor_content(&text, &[store.draft_dir("new"), store.task_dir(ar_tasks::TaskId(1))]);
        assert_eq!(content.tokens().len(), 1);
        let token = content.tokens()[0].token();
        assert_eq!(token.label().as_ref(), "shot.png");
        assert_eq!(token.id().as_ref(), format!("file:{}", staged.path.display()));
        assert_eq!(token.text().as_ref(), staged.embed());
    }
}
