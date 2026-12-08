//! What's attached to the message being written lives in its text: a pasted,
//! dropped or picked file becomes a chip at the cursor, which the text sends
//! as a reference to it. An image is `[Image 2]`, the second image sent along
//! with the message; another file is `@path`, which the agent reads itself
//! (see [`super::mention::path_chip`]). Deleting the chip takes the file off.
//!
//! Images are numbered as they're added. What's sent (and kept, in drafts and
//! the queue) numbers them from 1 in that order, with the images in it.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui_component::input::{InlineToken, InlineTokenSpan, InputContent};

/// Use the chat's image labels for pastes stored under content-hash filenames.
pub(super) fn gallery(paths: &[PathBuf], scratch: &Path) -> Vec<crate::ui::lightbox::Picture> {
    let pastes = scratch.join("attachments");
    paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let picture = crate::ui::lightbox::Picture::file(path);
            if path.starts_with(&pastes) { picture.named(format!("Image {}", index + 1)) } else { picture }
        })
        .collect()
}

/// How the id of an image's chip starts; its path follows.
pub(super) const IMAGE: &str = "image:";

/// The chip of the image at `path`, sent along with the message as its `number`th.
pub(super) fn image_token(path: &Path, number: usize) -> InlineToken {
    InlineToken::new(format!("{IMAGE}{}", path.display()), reference(number)).with_label(format!("Image {number}"))
}

/// How the text refers to the `number`th image sent along with it.
fn reference(number: usize) -> String {
    format!("[Image {number}]")
}

/// The image a chip stands for.
pub(super) fn image_path(span: &InlineTokenSpan) -> Option<PathBuf> {
    span.token().id().strip_prefix(IMAGE).map(PathBuf::from)
}

/// The number in an image reference: 2 for `[Image 2]`.
fn number_of(reference: &str) -> Option<usize> {
    reference.strip_prefix("[Image ")?.strip_suffix(']')?.parse().ok().filter(|number| *number > 0)
}

/// The image references in `text`, with their numbers.
pub(super) fn references(text: &str) -> Vec<(Range<usize>, usize)> {
    text.match_indices("[Image ")
        .filter_map(|(start, _)| {
            let end = start + text[start..].find(']')? + 1;
            number_of(&text[start..end]).map(|number| (start..end, number))
        })
        .collect()
}

/// The number for the image at `path` added to a text with `tokens`: its
/// own when it's there already, else one past the highest.
pub(super) fn number_for(path: &Path, tokens: &[InlineTokenSpan]) -> usize {
    let images = tokens.iter().filter_map(|span| Some((image_path(span)?, number_of(span.token().text())?)));
    let mut next = 1;
    for (image, number) in images {
        if image == path {
            return number;
        }
        next = next.max(number + 1);
    }
    next
}

/// The message as it goes: its text, with its images numbered from 1 in the
/// order they were added, and those images in that order.
pub(super) fn message(content: &InputContent) -> (String, Vec<PathBuf>) {
    let text = content.text();
    let mut images: Vec<(usize, PathBuf)> = Vec::new();
    for span in content.tokens() {
        let (Some(path), number) = (image_path(span), number_of(span.token().text()).unwrap_or(usize::MAX)) else {
            continue;
        };
        match images.iter_mut().find(|(_, image)| *image == path) {
            Some(known) => known.0 = known.0.min(number),
            None => images.push((number, path)),
        }
    }
    images.sort_by_key(|(number, _)| *number);
    let numbers: HashMap<&Path, usize> =
        images.iter().enumerate().map(|(index, (_, path))| (path.as_path(), index + 1)).collect();
    let mut sent = String::with_capacity(text.len());
    let mut at = 0;
    for span in content.tokens() {
        let Some(number) = image_path(span).and_then(|path| numbers.get(path.as_path()).copied()) else { continue };
        sent.push_str(&text[at..span.range().start]);
        sent.push_str(&reference(number));
        at = span.range().end;
    }
    sent.push_str(&text[at..]);
    (sent, images.into_iter().map(|(_, path)| path).collect())
}

/// `text`, as sent or kept, with its references to `images` as chips; the
/// images it doesn't refer to (from before references were written) go at its end.
pub(super) fn with_images(text: &str, images: &[PathBuf]) -> InputContent {
    let mut text = text.to_owned();
    let found = references(&text);
    for number in 1..=images.len() {
        if !found.iter().any(|(_, at)| *at == number) {
            if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                text.push(' ');
            }
            text.push_str(&reference(number));
        }
    }
    let mut content = InputContent::new(text.clone());
    for (range, number) in references(&text) {
        let Some(path) = images.get(number - 1) else { continue };
        content = match content.clone().with_token(range, image_token(path, number)) {
            Ok(with) => with,
            Err(_) => content,
        };
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn finds_image_references() {
        let text = "compare [Image 1] with [Image 12], not [Image] or [Image 0] or [Image x]";
        let found: Vec<_> = references(text).into_iter().map(|(range, number)| (&text[range], number)).collect();
        assert_eq!(found, [("[Image 1]", 1), ("[Image 12]", 12)]);
    }

    #[test]
    fn a_kept_message_gets_its_chips_back() {
        let content = with_images("compare [Image 2] with [Image 1]", &paths(&["/a.png", "/b.png"]));
        let ids: Vec<_> = content.tokens().iter().map(|span| span.token().id().to_string()).collect();
        assert_eq!(ids, ["image:/b.png", "image:/a.png"]);
        assert_eq!(message(&content), ("compare [Image 2] with [Image 1]".to_owned(), paths(&["/a.png", "/b.png"])));
    }

    #[test]
    fn images_the_text_doesnt_name_go_at_its_end() {
        let content = with_images("look", &paths(&["/a.png", "/b.png"]));
        assert_eq!(content.text().as_ref(), "look [Image 1] [Image 2]");
        assert_eq!(content.tokens().len(), 2);
        assert_eq!(with_images("", &paths(&["/a.png"])).text().as_ref(), "[Image 1]");
        // A number past the images stays text.
        assert!(with_images("see [Image 3]", &paths(&["/a.png"])).tokens()[0].range().start > 4);
    }

    #[test]
    fn sends_the_images_numbered_from_one_in_the_order_they_were_added() {
        // Image 1 was deleted; the one pasted third went before the second.
        let text = "[Image 3] then [Image 2] and [Image 2] again";
        let content = InputContent::new(text)
            .with_token(0..9, image_token(Path::new("/c.png"), 3))
            .and_then(|content| content.with_token(15..24, image_token(Path::new("/b.png"), 2)))
            .and_then(|content| content.with_token(29..38, image_token(Path::new("/b.png"), 2)))
            .unwrap();
        let (sent, images) = message(&content);
        assert_eq!(sent, "[Image 2] then [Image 1] and [Image 1] again");
        assert_eq!(images, paths(&["/b.png", "/c.png"]));
        assert_eq!(number_for(Path::new("/b.png"), content.tokens()), 2);
        assert_eq!(number_for(Path::new("/d.png"), content.tokens()), 4);
        assert_eq!(number_for(Path::new("/d.png"), &[]), 1);
    }

    #[test]
    fn text_written_like_a_reference_stays_text() {
        let (sent, images) = message(&InputContent::new("I typed [Image 1] myself"));
        assert_eq!((sent.as_str(), images.len()), ("I typed [Image 1] myself", 0));
    }
}
