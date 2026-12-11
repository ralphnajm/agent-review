//! Markdown to the editor's document and back keeps the content.

use ar_doc::{parse, serialize};
use markdown::mdast::Node;
use markdown::{ParseOptions, to_mdast};

fn texts(node: &Node, out: &mut String) {
    match node {
        Node::Text(t) => out.push_str(&t.value),
        Node::InlineCode(t) => out.push_str(&t.value),
        Node::Code(t) => out.push_str(&t.value),
        Node::Html(t) => out.push_str(&t.value),
        Node::Link(l) => {
            out.push_str(&l.url);
            for c in &l.children {
                texts(c, out);
            }
        }
        Node::Image(i) => {
            out.push_str(&i.alt);
            out.push_str(&i.url);
        }
        other => {
            if let Some(children) = other.children() {
                for child in children {
                    texts(child, out);
                }
            }
        }
    }
}

/// Everything a reader would read, with whitespace gone: what has to survive.
fn content(source: &str) -> String {
    let mut out = String::new();
    texts(&to_mdast(source, &ParseOptions::gfm()).unwrap(), &mut out);
    out.retain(|c| !c.is_whitespace());
    out
}

fn check(name: &str, source: &str) {
    let doc = parse(source);
    let once = serialize(&doc);
    let again = parse(&once);
    for (i, (a, b)) in doc.blocks.iter().zip(&again.blocks).enumerate() {
        assert!(a.same_as(b), "{name}: block {i} changed:\n{a:?}\n{b:?}");
    }
    assert_eq!(doc.blocks.len(), again.blocks.len(), "{name}: the block count changed");
    assert_eq!(once, serialize(&again), "{name}: writing twice differs");
    assert_eq!(content(source), content(&once), "{name}: the content changed\n{once}");
}

#[test]
fn fixtures_round_trip() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    let mut seen = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            check(&path.display().to_string(), &std::fs::read_to_string(&path).unwrap());
            seen += 1;
        }
    }
    assert!(seen >= 4);
}

#[test]
fn the_task_system_plan_round_trips() {
    let plan = include_str!("../../../docs/plans/task-system.md");
    check("docs/plans/task-system.md", plan);
}

fn round(source: &str) -> String {
    serialize(&parse(source))
}

#[test]
fn inline_marks_are_written_as_markdown() {
    let source = "A **bold**, *italic*, `code`, ~~strike~~ and [link](https://x.y \"T\") line.\n";
    assert_eq!(round(source), source);
    assert_eq!(round("__bold__ and _it_"), "**bold** and *it*\n");
    assert_eq!(round("***both***"), "***both***\n");
    assert_eq!(round("**a `b` c**"), "**a `b` c**\n");
}

#[test]
fn lists_nest_and_number() {
    let source = "- a\n  - b\n    - c\n- d\n\n1. x\n   1. y\n2. z\n\n- [ ] t\n- [x] u\n";
    assert_eq!(round(source), source);
    assert_eq!(round("- a\n\n- b\n"), "- a\n- b\n", "a loose list is written tight");
    assert_eq!(round("3. a\n4. b\n"), "3. a\n4. b\n");
}

#[test]
fn quotes_and_code_and_rules() {
    assert_eq!(round("> a\n> b\n>\n> c"), "> a b\n>\n> c\n");
    assert_eq!(round("~~~py\nx = 1\n~~~"), "```py\nx = 1\n```\n");
    assert_eq!(round("````\n```\nin\n```\n````"), "````\n```\nin\n```\n````\n");
    assert_eq!(round("***"), "---\n");
}

#[test]
fn what_isnt_edited_stays_as_written() {
    let table = "| a | b |\n|---|:-:|\n| 1 | 2 |\n";
    assert_eq!(round(table), table);
    let source = "text\n\n#### deep\n\n<div>x</div>\n\n- a\n  > quote in item\n";
    assert_eq!(round(source), source);
    assert_eq!(round("an ![img](a.png) here"), "an ![img](a.png) here\n");
}

#[test]
fn text_is_escaped_so_it_reads_back_the_same() {
    for text in
        ["a * b", "snake_case", "_x_", "# not", "1. not", "- not", "a [b] c", "<b>", "a\\b", "x ~~ y", "&amp; & &x"]
    {
        let mut editor = ar_doc::Editor::from_markdown("");
        editor.insert_text(text);
        let written = editor.markdown();
        let back = parse(&written);
        assert_eq!(back.blocks[0].text, text, "{text:?} was written as {written:?}");
    }
}

#[test]
fn an_empty_document_is_empty() {
    assert_eq!(round(""), "");
    assert_eq!(round("\n\n"), "");
}
