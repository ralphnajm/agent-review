//! Which language a text is in: from a file's name, a code fence's info
//! string, a shebang or the command that printed it.

use std::sync::LazyLock;

use syntect::parsing::{SyntaxReference, SyntaxSet};

/// The syntaxes, deserialized once (it takes tens of milliseconds) on the
/// first use. Their regexes compile lazily, per syntax, as they're used.
pub(crate) static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Loads the syntaxes (tens of milliseconds), so that the first use doesn't
/// wait for them: call it off the UI thread as the app starts.
pub fn preload() {
    LazyLock::force(&SYNTAXES);
}

/// A language the highlighter knows. Plain text is no language: where none
/// is found, the text shows as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Language(u16);

impl Language {
    /// The language syntect calls `name` (`Rust`, `TypeScriptReact`), or the
    /// one a fence token such as `rs` or `typescript` names.
    pub fn named(name: &str) -> Option<Self> {
        SYNTAXES
            .syntaxes()
            .iter()
            .position(|syntax| syntax.name == name)
            .and_then(Self::at)
            .or_else(|| Self::for_fence(name))
    }

    /// Its name, which [`Language::named`] takes back.
    pub fn name(self) -> &'static str {
        &self.syntax().name
    }

    pub(crate) fn syntax(self) -> &'static SyntaxReference {
        &SYNTAXES.syntaxes()[usize::from(self.0)]
    }

    fn at(index: usize) -> Option<Self> {
        let language = Self(u16::try_from(index).ok()?);
        (language.syntax().name != "Plain Text").then_some(language)
    }

    fn of(syntax: &SyntaxReference) -> Option<Self> {
        SYNTAXES.syntaxes().iter().position(|known| std::ptr::eq(known, syntax)).and_then(Self::at)
    }

    fn by_extension(extension: &str) -> Option<Self> {
        SYNTAXES.find_syntax_by_extension(extension).and_then(Self::of)
    }

    fn by_token(token: &str) -> Option<Self> {
        SYNTAXES.find_syntax_by_token(token).and_then(Self::of)
    }

    /// The language of a file at `path` (a name or a path, `/` or `\`
    /// separated), from its name or its extension.
    pub fn for_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let lower = name.to_ascii_lowercase();
        let special = match lower.as_str() {
            "dockerfile" | "containerfile" => Some("Dockerfile"),
            "makefile" | "gnumakefile" | "bsdmakefile" => Some("Makefile"),
            "cmakelists.txt" => Some("CMakeLists.txt"),
            "pkgbuild" | "apkbuild" => Some("sh"),
            _ if lower.starts_with("dockerfile.")
                || lower.starts_with("containerfile.")
                || lower.ends_with(".dockerfile") =>
            {
                Some("Dockerfile")
            }
            _ => None,
        };
        if let Some(language) = special.and_then(Self::by_extension) {
            return Some(language);
        }
        // Whole names syntect knows, such as `.bashrc`, `Gemfile` or `Cargo.lock`.
        if let Some(language) = Self::by_extension(name) {
            return Some(language);
        }
        let (_, extension) = lower.rsplit_once('.')?;
        let extension = match extension {
            // JSX is TSX's grammar's subset; there's no JSX grammar of its own.
            "jsx" => "tsx",
            "mjs" | "cjs" => "js",
            "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" => "json",
            "mdx" => "md",
            "h" => "c",
            "htm" => "html",
            "bats" => "sh",
            other => other,
        };
        Self::by_extension(extension)
    }

    /// The language a code fence's info string names: ```` ```rust ````,
    /// ```` ```ts title="a.ts" ````, ```` ```rust,ignore ```` or a file's path.
    pub fn for_fence(info: &str) -> Option<Self> {
        let token = info.trim().trim_start_matches('{').split([' ', ',', '}', '\t']).next().unwrap_or_default();
        let token = token.strip_prefix('.').unwrap_or(token);
        let lower = token.to_ascii_lowercase();
        let alias = match lower.as_str() {
            // Plain text, and PowerShell, which has no syntax here.
            "" | "text" | "txt" | "plain" | "plaintext" | "output" | "log" | "ps1" | "powershell" | "pwsh" => {
                return None;
            }
            "shell" | "console" | "shellsession" | "shell-session" | "terminal" | "zsh" | "bash" | "sh" => "sh",
            "golang" => "go",
            "c++" | "cxx" => "cpp",
            "csharp" | "c#" => "cs",
            "jsx" => "tsx",
            "javascript" | "node" | "mjs" | "cjs" => "js",
            "typescript" => "ts",
            "python" | "python3" | "py3" => "py",
            "ruby" => "rb",
            "rust" => "rs",
            "kotlin" => "kt",
            "markdown" | "mdx" => "md",
            "patch" | "udiff" => "diff",
            "docker" | "dockerfile" | "containerfile" => "Dockerfile",
            "make" | "makefile" => "Makefile",
            "jsonc" | "json5" | "jsonl" => "json",
            "yml" => "yaml",
            "objc" | "objective-c" => "m",
            other => other,
        };
        if let Some(language) = Self::by_token(alias) {
            return Some(language);
        }
        // A fence that names a file, such as ```src/main.rs.
        (token.contains('.') || token.contains('/')).then(|| Self::for_path(token)).flatten()
    }

    /// The language a script's first line names: a shebang (`#!/usr/bin/env
    /// python3`), or an opening only one language has (`<?php`, `<?xml`).
    pub fn for_first_line(line: &str) -> Option<Self> {
        let line = line.trim_end();
        if line.starts_with("<?php") {
            return Self::by_extension("php");
        }
        if line.starts_with("<?xml") {
            return Self::by_extension("xml");
        }
        let command = line.strip_prefix("#!")?.trim();
        let mut words = command.split_whitespace();
        let mut program = words.next()?.rsplit('/').next()?;
        if program == "env" {
            program = words.find(|word| !word.starts_with('-') && !word.contains('='))?;
        }
        let program = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        let extension = match program {
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" => "sh",
            "python" | "pypy" => "py",
            "node" | "nodejs" | "bun" => "js",
            "deno" | "ts-node" | "tsx" => "ts",
            "ruby" => "rb",
            "perl" => "pl",
            "php" => "php",
            "fish" => "fish",
            "lua" | "luajit" => "lua",
            "make" => "Makefile",
            _ => return None,
        };
        Self::by_extension(extension)
    }

    /// The language of a file at `path` that starts with `first_line`: by
    /// its name, else by its shebang.
    pub fn detect(path: &str, first_line: &str) -> Option<Self> {
        Self::for_path(path).or_else(|| Self::for_first_line(first_line))
    }

    /// The language of what `command` prints, when it's known: a diff from
    /// `git diff`, `git show` or `diff -u`, a file from `cat`.
    pub fn for_command(command: &str) -> Option<Self> {
        let words: Vec<&str> = command.split_whitespace().collect();
        match words.as_slice() {
            ["git", "diff" | "show", ..] | ["diff", "-u" | "-ru" | "-Nru" | "-urN", ..] => Self::by_extension("diff"),
            ["git", "log", rest @ ..] if rest.iter().any(|word| *word == "-p" || *word == "--patch") => {
                Self::by_extension("diff")
            }
            ["cat" | "bat" | "head" | "tail", files @ ..] => {
                // Neither options nor their counts (`-n 20`) are files.
                let mut files =
                    files.iter().filter(|word| !word.starts_with('-') && !word.chars().all(|c| c.is_ascii_digit()));
                match (files.next(), files.next()) {
                    (Some(file), None) if !file.contains(['|', '>', '<', ';', '&', '*']) => {
                        Self::for_path(file.trim_matches(['"', '\'']))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(language: Option<Language>) -> Option<&'static str> {
        language.map(Language::name)
    }

    #[test]
    fn common_files_find_their_language() {
        for (path, expected) in [
            ("src/main.rs", "Rust"),
            ("web/app.ts", "TypeScript"),
            ("web/App.tsx", "TypeScriptReact"),
            ("web/App.jsx", "TypeScriptReact"),
            ("web/index.js", "JavaScript"),
            ("web/index.mjs", "JavaScript"),
            ("tool.py", "Python"),
            ("main.go", "Go"),
            ("Main.java", "Java"),
            ("lib.c", "C"),
            ("lib.h", "C"),
            ("lib.cpp", "C++"),
            ("Program.cs", "C#"),
            ("app.rb", "Ruby"),
            ("index.php", "PHP"),
            ("App.swift", "Swift"),
            ("Main.kt", "Kotlin"),
            ("package.json", "JSON"),
            ("tsconfig.jsonc", "JSON"),
            ("Cargo.toml", "TOML"),
            ("Cargo.lock", "TOML"),
            (".github/ci.yml", "YAML"),
            ("README.md", "Markdown"),
            ("index.html", "HTML"),
            ("style.css", "CSS"),
            ("schema.sql", "SQL"),
            ("scripts/build.sh", "Bourne Again Shell (bash)"),
            (".bashrc", "Bourne Again Shell (bash)"),
            ("Dockerfile", "Dockerfile"),
            ("docker/Dockerfile.dev", "Dockerfile"),
            ("Containerfile", "Dockerfile"),
            ("Makefile", "Makefile"),
            ("rules.mk", "Makefile"),
            ("fix.patch", "Diff"),
            ("changes.diff", "Diff"),
            ("C:\\work\\main.rs", "Rust"),
        ] {
            assert_eq!(name(Language::for_path(path)), Some(expected), "{path}");
        }
        assert_eq!(Language::for_path("notes.txt"), None);
        assert_eq!(Language::for_path("LICENSE"), None);
        assert_eq!(Language::for_path("data.unknownext"), None);
    }

    #[test]
    fn fences_name_their_language() {
        for (info, expected) in [
            ("rust", "Rust"),
            ("rs", "Rust"),
            ("rust,ignore", "Rust"),
            ("  ts title=\"a.ts\"", "TypeScript"),
            ("typescript", "TypeScript"),
            ("tsx", "TypeScriptReact"),
            ("jsx", "TypeScriptReact"),
            ("javascript", "JavaScript"),
            ("Python", "Python"),
            ("go", "Go"),
            ("golang", "Go"),
            ("java", "Java"),
            ("c", "C"),
            ("cpp", "C++"),
            ("c++", "C++"),
            ("csharp", "C#"),
            ("ruby", "Ruby"),
            ("php", "PHP"),
            ("swift", "Swift"),
            ("kotlin", "Kotlin"),
            ("json", "JSON"),
            ("jsonc", "JSON"),
            ("toml", "TOML"),
            ("yaml", "YAML"),
            ("yml", "YAML"),
            ("markdown", "Markdown"),
            ("html", "HTML"),
            ("css", "CSS"),
            ("sql", "SQL"),
            ("bash", "Bourne Again Shell (bash)"),
            ("shell", "Bourne Again Shell (bash)"),
            ("console", "Bourne Again Shell (bash)"),
            ("dockerfile", "Dockerfile"),
            ("makefile", "Makefile"),
            ("diff", "Diff"),
            ("patch", "Diff"),
            ("src/main.rs", "Rust"),
            ("{.rust}", "Rust"),
        ] {
            assert_eq!(name(Language::for_fence(info)), Some(expected), "{info}");
        }
        for plain in ["", "text", "plaintext", "output", "no-such-language"] {
            assert_eq!(Language::for_fence(plain), None, "{plain}");
        }
    }

    #[test]
    fn shebangs_and_openings_name_their_language() {
        for (line, expected) in [
            ("#!/bin/bash", "Bourne Again Shell (bash)"),
            ("#!/bin/sh -e", "Bourne Again Shell (bash)"),
            ("#!/usr/bin/env python3", "Python"),
            ("#!/usr/bin/env -S node --no-warnings", "JavaScript"),
            ("#!/usr/bin/env ruby", "Ruby"),
            ("<?php echo 1;", "PHP"),
            ("<?xml version=\"1.0\"?>", "XML"),
        ] {
            assert_eq!(name(Language::for_first_line(line)), Some(expected), "{line}");
        }
        assert_eq!(Language::for_first_line("#!/usr/bin/env unknown-thing"), None);
        // A first line that reads like a Dockerfile's isn't taken for one.
        assert_eq!(Language::for_first_line("From here on"), None);
        assert_eq!(name(Language::detect("scripts/run", "#!/usr/bin/env bash")), Some("Bourne Again Shell (bash)"));
        assert_eq!(name(Language::detect("tool.py", "#!/bin/sh")), Some("Python"));
    }

    #[test]
    fn commands_name_what_they_print() {
        assert_eq!(name(Language::for_command("git diff --stat HEAD~1")), Some("Diff"));
        assert_eq!(name(Language::for_command("git show HEAD")), Some("Diff"));
        assert_eq!(name(Language::for_command("git log -p -3")), Some("Diff"));
        assert_eq!(name(Language::for_command("cat src/main.rs")), Some("Rust"));
        assert_eq!(name(Language::for_command("head -n 20 'Cargo.toml'")), Some("TOML"));
        assert_eq!(Language::for_command("cat a.rs b.rs"), None);
        assert_eq!(Language::for_command("cat *.rs"), None);
        assert_eq!(Language::for_command("git log"), None);
        assert_eq!(Language::for_command("cargo test"), None);
    }

    #[test]
    fn names_round_trip() {
        let rust = Language::for_path("a.rs").unwrap();
        assert_eq!(Language::named(rust.name()), Some(rust));
        assert_eq!(Language::named("rust"), Some(rust));
        assert_eq!(Language::named("Plain Text"), None);
        assert_eq!(Language::named("text"), None);
    }
}

/// The fenced code blocks of plain text such as a message: each one's
/// language and the byte range of its code, for the fences whose info string
/// names a known language. A fence left open runs to the end.
pub fn fenced_blocks(text: &str) -> Vec<(Language, std::ops::Range<usize>)> {
    let mut blocks = Vec::new();
    let mut open: Option<(Option<Language>, usize, &str)> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let fence = trimmed.trim_end();
        let marker = if fence.starts_with("```") {
            "```"
        } else if fence.starts_with("~~~") {
            "~~~"
        } else {
            continue;
        };
        if indent > 3 {
            continue;
        }
        match open {
            Some((language, code, opened))
                if opened == marker && fence.trim_start_matches(marker.as_bytes()[0] as char).is_empty() =>
            {
                if let Some(language) = language {
                    blocks.push((language, code..start));
                }
                open = None;
            }
            Some(_) => {}
            None => {
                let info = fence.trim_start_matches(marker.as_bytes()[0] as char);
                open = Some((Language::for_fence(info), at, marker));
            }
        }
    }
    if let Some((Some(language), code, _)) = open {
        blocks.push((language, code..text.len()));
    }
    blocks
}

#[cfg(test)]
mod fence_tests {
    use super::*;

    #[test]
    fn finds_the_fenced_blocks_of_a_message() {
        let text = "Look:\n```rust\nfn a() {}\n```\nand\n~~~py\nx = 1\n~~~\n```\nplain\n```\n```go\nfunc f()";
        let blocks: Vec<_> =
            fenced_blocks(text).into_iter().map(|(language, range)| (language.name(), &text[range])).collect();
        assert_eq!(blocks, [("Rust", "fn a() {}\n"), ("Python", "x = 1\n"), ("Go", "func f()")]);
        assert_eq!(fenced_blocks("no fences here").len(), 0);
    }
}
