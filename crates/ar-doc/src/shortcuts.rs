//! Markdown typed as it comes: `# ` makes a heading, `**word**` makes bold.

use crate::editor::{Editor, Pos, Selection};
use crate::marks;
use crate::model::{Kind, Mark};

/// Runs after `typed` went in at the caret.
pub(crate) fn after_typed(editor: &mut Editor, typed: char) {
    let Pos { block, offset } = editor.sel.head;
    let b = &editor.doc.blocks[block];
    if b.kind.is_code() || b.kind.is_void() {
        return;
    }
    let before = b.text[..offset].to_string();
    if typed == ' ' {
        if b.kind == Kind::Paragraph
            && let Some(prefix) = before.strip_suffix(' ')
            && let Some(kind) = block_prefix(prefix)
        {
            editor.delete_text(block, 0..offset);
            editor.doc.blocks[block].kind = kind;
            editor.split_step();
        }
        return;
    }
    let pair = match typed {
        '*' => Some(("**", Mark::Bold)),
        '~' => Some(("~~", Mark::Strike)),
        _ => None,
    };
    if let Some((delim, mark)) = pair
        && before.ends_with(delim)
        && inline_pair(editor, block, &before, delim, mark)
    {
        return;
    }
    match typed {
        '*' if !before.ends_with("**") => {
            inline_pair(editor, block, &before, "*", Mark::Italic);
        }
        '_' => {
            inline_pair(editor, block, &before, "_", Mark::Italic);
        }
        '`' => {
            inline_pair(editor, block, &before, "`", Mark::Code);
        }
        _ => {}
    }
}

fn block_prefix(prefix: &str) -> Option<Kind> {
    Some(match prefix {
        "#" => Kind::Heading(1),
        "##" => Kind::Heading(2),
        "###" => Kind::Heading(3),
        "-" | "*" | "+" => Kind::Bullet,
        "[]" | "[ ]" => Kind::Task(false),
        "[x]" | "[X]" => Kind::Task(true),
        ">" => Kind::Quote,
        _ => {
            let number = prefix.strip_suffix('.')?;
            if number.is_empty() || number.len() > 9 || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Kind::Numbered(number.parse().ok()?)
        }
    })
}

/// If the text before the caret now ends a `delim … delim` pair, turns it into `mark` over what's
/// between, without the delimiters.
fn inline_pair(editor: &mut Editor, block: usize, before: &str, delim: &str, mark: Mark) -> bool {
    let end = before.len() - delim.len();
    let Some(open) = before[..end].rfind(delim) else { return false };
    let content = &before[open + delim.len()..end];
    let flanked =
        !content.is_empty() && !content.starts_with(char::is_whitespace) && !content.ends_with(char::is_whitespace);
    if !flanked || content.chars().any(|c| delim.contains(c)) {
        return false;
    }
    let outer = before[..open].chars().next_back();
    if (delim == "_" && outer.is_some_and(char::is_alphanumeric)) || (delim == "*" && outer == Some('*')) {
        return false;
    }
    let len = content.len();
    editor.delete_text(block, end..before.len());
    editor.delete_text(block, open..open + delim.len());
    marks::add(&mut editor.doc.blocks[block].marks, open..open + len, mark.clone());
    editor.sel = Selection::caret(Pos::new(block, open + len));
    editor.set_pending_off(mark);
    editor.split_step();
    true
}
