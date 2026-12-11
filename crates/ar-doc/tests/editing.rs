//! The editing operations, driven the way keys drive them.

use ar_doc::{Editor, Mark, Pos, Selection, Unit};

fn typed(editor: &mut Editor, text: &str) {
    for c in text.chars() {
        match c {
            '\n' => editor.enter(),
            c => editor.insert_text(&c.to_string()),
        }
    }
}

fn editor(text: &str) -> Editor {
    let mut e = Editor::from_markdown("");
    typed(&mut e, text);
    e
}

#[test]
fn block_shortcuts_make_blocks() {
    assert_eq!(editor("# Title\nbody").markdown(), "# Title\n\nbody\n");
    assert_eq!(editor("### Three").markdown(), "### Three\n");
    assert_eq!(editor("- one\ntwo\n\nafter").markdown(), "- one\n- two\n\nafter\n");
    assert_eq!(editor("1. a\nb").markdown(), "1. a\n2. b\n");
    assert_eq!(editor("[] todo\nmore").markdown(), "- [ ] todo\n- [ ] more\n");
    assert_eq!(editor("> quoted").markdown(), "> quoted\n");
    assert_eq!(editor("```rust\nlet x = 1;").markdown(), "```rust\nlet x = 1;\n```\n");
    assert_eq!(editor("above\n---\nbelow").markdown(), "above\n\n---\n\nbelow\n");
}

#[test]
fn a_shortcut_needs_the_start_of_a_paragraph() {
    assert_eq!(editor("a # b").markdown(), "a # b\n");
    assert_eq!(editor("- # b").markdown(), "- \\# b\n");
    assert_eq!(editor("#nospace").markdown(), "#nospace\n");
}

#[test]
fn inline_shortcuts_make_marks_and_drop_the_delimiters() {
    assert_eq!(editor("a **bold** b").markdown(), "a **bold** b\n");
    assert_eq!(editor("an *it* b").markdown(), "an *it* b\n");
    assert_eq!(editor("a _it_ b").markdown(), "a *it* b\n");
    assert_eq!(editor("a `code` b").markdown(), "a `code` b\n");
    assert_eq!(editor("a ~~gone~~ b").markdown(), "a ~~gone~~ b\n");
    let e = editor("**bold**");
    assert_eq!(e.doc().blocks[0].text, "bold");
    // Text after a closed mark isn't part of it.
    assert_eq!(editor("**b**x").markdown(), "**b**x\n");
}

#[test]
fn shortcuts_leave_other_text_alone() {
    assert_eq!(editor("2 * 3 * 4").markdown(), "2 \\* 3 \\* 4\n");
    assert_eq!(editor("snake_case_name").markdown(), "snake_case_name\n");
    assert_eq!(editor("``` ").markdown().trim(), "\\`\\`\\`");
}

#[test]
fn enter_continues_lists_and_leaves_them() {
    assert_eq!(editor("- a\nb\n\nc").markdown(), "- a\n- b\n\nc\n");
    let mut e = editor("- a\n");
    e.indent();
    typed(&mut e, "nested\n\n");
    // Two Enters on an empty nested item: out one level, then out of the list.
    typed(&mut e, "top");
    assert_eq!(e.markdown(), "- a\n  - nested\n- top\n");
}

#[test]
fn tab_nests_under_the_item_above_and_shift_tab_unnests() {
    let mut e = editor("- a\nb\nc");
    assert!(e.indent());
    assert_eq!(e.markdown(), "- a\n- b\n  - c\n");
    e.move_doc_start(false);
    assert!(!e.outdent());
    e.move_vertical(false, false);
    assert!(e.indent(), "b nests under a, c with it");
    assert_eq!(e.markdown(), "- a\n  - b\n    - c\n");
    assert!(e.outdent());
    assert_eq!(e.markdown(), "- a\n- b\n  - c\n");
}

#[test]
fn backspace_steps_back_through_the_block() {
    let mut e = editor("# Title");
    e.move_block_start(false);
    e.backspace(Unit::Char);
    assert_eq!(e.markdown(), "Title\n", "a heading becomes a paragraph first");
    let mut e = editor("one\ntwo");
    e.move_block_start(false);
    e.backspace(Unit::Char);
    assert_eq!(e.markdown(), "onetwo\n");
    assert_eq!(e.selection().head, Pos::new(0, 3));
    let mut e = editor("héllo wörld");
    e.backspace(Unit::Word);
    assert_eq!(e.markdown(), "héllo \n");
    e.backspace(Unit::Char);
    assert_eq!(e.markdown(), "héllo\n");
}

#[test]
fn delete_removes_whole_characters() {
    let mut e = editor("a🎉b");
    e.move_doc_start(false);
    e.move_right(Unit::Char, false);
    e.delete_forward(Unit::Char);
    assert_eq!(e.markdown(), "ab\n");
}

#[test]
fn marks_toggle_on_a_selection_and_at_a_caret() {
    let mut e = editor("make bold now");
    e.set_selection(Selection { anchor: Pos::new(0, 5), head: Pos::new(0, 9) });
    e.toggle_mark(&Mark::Bold);
    assert_eq!(e.markdown(), "make **bold** now\n");
    assert!(e.has_mark(&Mark::Bold));
    e.toggle_mark(&Mark::Bold);
    assert_eq!(e.markdown(), "make bold now\n");

    let mut e = editor("a ");
    e.toggle_mark(&Mark::Italic);
    typed(&mut e, "word");
    e.toggle_mark(&Mark::Italic);
    typed(&mut e, " plain");
    assert_eq!(e.markdown(), "a *word* plain\n");
}

#[test]
fn marks_across_blocks() {
    let mut e = editor("one\ntwo");
    e.select_all();
    e.toggle_mark(&Mark::Bold);
    assert_eq!(e.markdown(), "**one**\n\n**two**\n");
}

#[test]
fn typing_at_the_end_of_a_mark_continues_it() {
    let mut e = editor("**bo**");
    e.move_left(Unit::Char, false);
    e.move_right(Unit::Char, false);
    typed(&mut e, "ld");
    assert_eq!(e.markdown(), "**bold**\n");
    // A link doesn't swallow what comes after it.
    let mut e = editor("go");
    e.select_all();
    e.set_link(Some("https://x.y"));
    e.move_doc_end(false);
    typed(&mut e, "!");
    assert_eq!(e.markdown(), "[go](https://x.y)!\n");
}

#[test]
fn links_set_edit_and_remove() {
    let mut e = editor("see the docs here");
    e.set_selection(Selection { anchor: Pos::new(0, 8), head: Pos::new(0, 12) });
    e.set_link(Some("https://d.c"));
    assert_eq!(e.markdown(), "see the [docs](https://d.c) here\n");
    assert_eq!(e.link_at_caret().as_deref(), Some("https://d.c"));
    e.set_selection(Selection::caret(Pos::new(0, 10)));
    e.set_link(Some("https://e.f"));
    assert_eq!(e.markdown(), "see the [docs](https://e.f) here\n");
    e.set_link(None);
    assert_eq!(e.markdown(), "see the docs here\n");
    // At a caret in a word with no link, the word is linked.
    e.set_selection(Selection::caret(Pos::new(0, 5)));
    e.set_link(Some("u"));
    assert_eq!(e.markdown(), "see [the](u) docs here\n");
}

#[test]
fn undo_and_redo() {
    let mut e = editor("one two");
    assert_eq!(e.markdown(), "one two\n");
    assert!(e.undo());
    assert_eq!(e.markdown(), "", "typing in one go is one step");
    assert!(e.redo());
    assert_eq!(e.markdown(), "one two\n");
    e.enter();
    typed(&mut e, "- x");
    e.break_history();
    e.backspace(Unit::Char);
    assert!(e.undo());
    assert_eq!(e.markdown(), "one two\n\n- x\n");
    assert!(e.undo());
    assert!(e.undo());
    assert_eq!(e.markdown(), "one two\n");
    assert!(e.redo());
    assert!(!editor("").undo());
}

#[test]
fn a_new_edit_drops_the_redo_steps() {
    let mut e = editor("a");
    e.undo();
    typed(&mut e, "b");
    assert!(!e.redo());
}

#[test]
fn copy_and_paste_markdown() {
    let mut e = Editor::from_markdown("# T\n\nsome **bold** text\n\n- x\n- y\n");
    e.select_all();
    let copied = e.copy_text();
    assert_eq!(copied, "# T\n\nsome **bold** text\n\n- x\n- y\n");
    let mut other = Editor::from_markdown("");
    other.paste(&copied);
    assert_eq!(other.markdown(), copied);

    // Inside one paragraph a copy is its text with marks, not a block.
    e.set_selection(Selection { anchor: Pos::new(1, 5), head: Pos::new(1, 9) });
    assert_eq!(e.copy_text(), "**bold**\n");
}

#[test]
fn paste_inline_and_plain_text() {
    let mut e = editor("ab");
    e.move_left(Unit::Char, false);
    e.paste("**X**");
    assert_eq!(e.markdown(), "a**X**b\n");
    let mut e = editor("");
    e.paste("line one\nline two");
    assert_eq!(e.markdown(), "line one\\\nline two\n");
    let mut e = editor("ab");
    e.move_left(Unit::Char, false);
    e.paste("- x\n- y");
    assert_eq!(e.markdown(), "a\n\n- x\n- yb\n");
}

#[test]
fn pasting_a_url_over_a_selection_links_it() {
    let mut e = editor("the docs");
    e.set_selection(Selection { anchor: Pos::new(0, 4), head: Pos::new(0, 8) });
    e.paste("https://example.com");
    assert_eq!(e.markdown(), "the [docs](https://example.com)\n");
}

#[test]
fn paste_in_code_stays_literal() {
    let mut e = editor("```\n");
    e.paste("# not a heading\n- nor a list");
    assert_eq!(e.markdown(), "```\n# not a heading\n- nor a list\n```\n");
}

#[test]
fn selections_across_blocks_delete_and_join() {
    let mut e = Editor::from_markdown("alpha\n\n- beta\n\ngamma\n");
    e.set_selection(Selection { anchor: Pos::new(0, 2), head: Pos::new(2, 2) });
    e.insert_text("X");
    assert_eq!(e.markdown(), "alXmma\n");
}

#[test]
fn rules_and_tables_are_selected_whole() {
    let mut e = Editor::from_markdown("a\n\n---\n\nb\n");
    e.set_selection(Selection::caret(Pos::new(1, 0)));
    e.backspace(Unit::Char);
    assert_eq!(e.markdown(), "a\n\nb\n");
    // Backspace at the start of the paragraph after a rule takes the rule out.
    let mut e = Editor::from_markdown("a\n\n---\n\nb\n");
    e.set_selection(Selection::caret(Pos::new(2, 0)));
    e.backspace(Unit::Char);
    assert_eq!(e.markdown(), "a\n\nb\n");
    let mut e = Editor::from_markdown("a\n\n| x | y |\n|---|---|\n| 1 | 2 |\n\nb\n");
    e.set_selection(Selection::caret(Pos::new(1, 0)));
    e.insert_text("typed");
    assert!(e.markdown().contains("| 1 | 2 |\n\ntyped\n\nb"), "{}", e.markdown());
}

#[test]
fn soft_break_and_exit() {
    let mut e = editor("one");
    e.soft_break();
    typed(&mut e, "two");
    assert_eq!(e.markdown(), "one\\\ntwo\n");
    let mut e = editor("```\ncode");
    e.exit_block();
    typed(&mut e, "after");
    assert_eq!(e.markdown(), "```\ncode\n```\n\nafter\n");
}

#[test]
fn toggling_a_task_checks_it() {
    let mut e = editor("[] a");
    e.toggle_task(0);
    assert_eq!(e.markdown(), "- [x] a\n");
}

#[test]
fn moving_past_the_end_of_code_makes_room() {
    let mut e = Editor::from_markdown("```\nx\n```\n");
    e.move_doc_end(false);
    e.move_right(Unit::Char, false);
    typed(&mut e, "after");
    assert_eq!(e.markdown(), "```\nx\n```\n\nafter\n");
}

#[test]
fn the_flat_text_maps_positions() {
    let e = Editor::from_markdown("ab\n\ncd\n");
    assert_eq!(e.flat_text(), "ab\ncd");
    assert_eq!(e.flat_offset(Pos::new(1, 1)), 4);
    assert_eq!(e.pos_from_flat(4), Pos::new(1, 1));
    assert_eq!(e.pos_from_flat(2), Pos::new(0, 2));
}

#[test]
fn word_selection() {
    let mut e = editor("hello big world");
    e.select_word(Pos::new(0, 7));
    assert_eq!(e.copy_text(), "big\n");
}
