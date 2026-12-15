//! The files kept with tasks: screenshots, documents and the like, each
//! copied into the app's data folder under its task
//! (`tasks/<task>/files/<file>/<name>`), so it stays when the original moves
//! or goes. A deleted task keeps them as it keeps its history: restoring it
//! brings them back.
//!
//! A task's description and comments embed its files with Markdown links
//! from the task's folder, usually each on a line of its own:
//! `![shot.png](<files/<file>/shot.png>)` for an image, `[notes.pdf](<…>)`
//! for anything else ([`embed`]). What's added while a text is written waits
//! in a draft's folder (`tasks/drafts/<draft>/files/…`) until the text is
//! saved, then moves to the task's ([`FileStore::adopt`]): the links read the
//! same in both. Agents read files by path, so the text they get links them
//! by their paths ([`absolute`]), and link files of their own by path, which
//! are copied in as they post the text ([`FileStore::upload`]).

use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::model::{Actor, TaskFile, TaskId};

/// The folder of a task's (or a draft's) files, in its own.
const FILES: &str = "files";
/// The folder of the drafts' folders.
const DRAFTS: &str = "drafts";

/// Where the tasks' files are kept: a folder for each task, named by its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStore {
    root: PathBuf,
}

impl FileStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The app's: `tasks` in its data folder, next to its database.
    pub fn app() -> Self {
        Self::new(ar_store::settings::tasks_dir())
    }

    /// The one next to the database of `hub`; the app's for a database in memory.
    pub fn of_hub(hub: &ar_data::Hub) -> Self {
        hub.path().and_then(Path::parent).map_or_else(Self::app, |dir| Self::new(dir.join("tasks")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folder task `id`'s text links its files from.
    pub fn task_dir(&self, id: TaskId) -> PathBuf {
        self.root.join(id.key())
    }

    /// The folder what's added to the draft `draft` waits in until its text
    /// is saved; the text links it from there.
    pub fn draft_dir(&self, draft: &str) -> PathBuf {
        self.root.join(DRAFTS).join(draft)
    }

    /// Where `file` of task `id` is kept.
    pub fn path(&self, id: TaskId, file: &TaskFile) -> PathBuf {
        resolve(&self.task_dir(id), &file.link())
    }

    /// Copies the file at `source` into the draft `draft`.
    pub fn stage_copy(&self, draft: &str, source: &Path) -> io::Result<Staged> {
        if !source.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} isn't a file", source.display())));
        }
        let name = source.file_name().map_or_else(|| "file".to_owned(), |name| name.to_string_lossy().into_owned());
        let (id, path) = new_place(&self.draft_dir(draft), &name)?;
        std::fs::copy(source, &path)?;
        Ok(Staged::at(id, path))
    }

    /// Writes `bytes`, such as a pasted image, into the draft `draft` as `name`.
    pub fn stage_bytes(&self, draft: &str, name: &str, bytes: &[u8]) -> io::Result<Staged> {
        let (id, path) = new_place(&self.draft_dir(draft), name)?;
        std::fs::write(&path, bytes)?;
        Ok(Staged::at(id, path))
    }

    /// The files waiting in the draft `draft` that `text` embeds, each once,
    /// as files of the task the text is saved to, added by `by` at `now`.
    pub fn staged(&self, draft: &str, text: &str, by: &Actor, now: i64) -> Vec<TaskFile> {
        let dir = self.draft_dir(draft);
        let mut files: Vec<TaskFile> = Vec::new();
        for embed in embeds(text) {
            let Some((id, name)) = split_link(&embed.link) else { continue };
            if files.iter().any(|file| file.id == id) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(resolve(&dir, &embed.link)) else { continue };
            if meta.is_file() {
                files.push(file_record(id, name, meta.len(), by, now));
            }
        }
        files
    }

    /// Moves `files` from the draft `draft` to task `id`, once the text that
    /// embeds them is saved there, and drops the rest of the draft's.
    pub fn adopt(&self, draft: &str, id: TaskId, files: &[TaskFile]) -> io::Result<()> {
        self.adopt_in(draft, &self.task_dir(id), files)
    }

    /// The folder the texts of review `id` link their files from: its ticket's
    /// own, which a review on a ticket shares with it, else one of the
    /// review's (`reviews/<review>`), kept next to the tasks'.
    pub fn review_home(&self, review: &crate::CodeReview) -> PathBuf {
        match review.ticket() {
            Some(ticket) => self.task_dir(ticket),
            None => self.root.join("reviews").join(review.id.key()),
        }
    }

    /// [`Self::adopt`] into `home`, a folder texts link their files from.
    pub fn adopt_in(&self, draft: &str, home: &Path, files: &[TaskFile]) -> io::Result<()> {
        let from = self.draft_dir(draft).join(FILES);
        let to = home.join(FILES);
        std::fs::create_dir_all(&to)?;
        for file in files {
            std::fs::rename(from.join(&file.id), to.join(&file.id))?;
        }
        self.discard(draft)
    }

    /// Drops what waits in the draft `draft`, such as when its text is thrown away.
    pub fn discard(&self, draft: &str) -> io::Result<()> {
        remove_dir(&self.draft_dir(draft))
    }

    /// Drops the files kept with a purged task, including its unsaved drafts.
    pub(crate) fn purge(&self, id: TaskId) -> io::Result<()> {
        remove_dir(&self.task_dir(id))?;
        for draft in ["description", "comment", "add"] {
            self.discard(&format!("{}-{draft}", id.key()))?;
        }
        Ok(())
    }

    /// Copies the file at `source` straight to task `id`, added by `by` at `now`.
    pub fn add(&self, id: TaskId, source: &Path, by: &Actor, now: i64) -> io::Result<TaskFile> {
        let staged = self.stage_copy(&format!("{}-add", id.key()), source)?;
        let file = file_record(&staged.id, &staged.name, std::fs::metadata(&staged.path)?.len(), by, now);
        self.adopt(&format!("{}-add", id.key()), id, std::slice::from_ref(&file))?;
        Ok(file)
    }

    /// Deletes the file `file` of task `id`.
    pub fn remove(&self, id: TaskId, file: &str) -> io::Result<()> {
        if file.is_empty() || !file.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{file} isn't a file's id")));
        }
        remove_dir(&self.task_dir(id).join(FILES).join(file))
    }
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// A file waiting in a draft, until the text it's added to is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
}

impl Staged {
    fn at(id: String, path: PathBuf) -> Self {
        let name = path.file_name().map_or_default(|name| name.to_string_lossy().into_owned());
        Self { id, name, path }
    }

    /// How a text embeds it.
    pub fn embed(&self) -> String {
        embed(&self.name, &link(&self.id, &self.name), shows_as_image(media_type(&self.name)))
    }
}

fn file_record(id: &str, name: &str, size: u64, by: &Actor, now: i64) -> TaskFile {
    TaskFile {
        id: id.to_owned(),
        name: name.to_owned(),
        size,
        media_type: media_type(name).to_owned(),
        added_by: by.clone(),
        added: now,
    }
}

/// A new folder for a file in `dir`'s files, and the file's path in it.
fn new_place(dir: &Path, name: &str) -> io::Result<(String, PathBuf)> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let files = dir.join(FILES);
    std::fs::create_dir_all(&files)?;
    loop {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = format!("{millis:x}{:x}{count:x}", std::process::id());
        let folder = files.join(&id);
        match std::fs::create_dir(&folder) {
            Ok(()) => return Ok((id, folder.join(clean_name(name)))),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}

/// `name` as a file's name that a link holds whole: no folders, brackets or
/// line breaks.
fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | '[' | ']') { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.');
    if cleaned.is_empty() { "file".to_owned() } else { cleaned.to_owned() }
}

/// The link from a task's folder to its file `id` named `name`.
pub fn link(id: &str, name: &str) -> String {
    format!("{FILES}/{id}/{name}")
}

/// The id and name of the file a link from a task's folder points at, if
/// it's one of the task's files (`files/<id>/<name>`).
pub fn split_link(link: &str) -> Option<(&str, &str)> {
    let (id, name) = link.strip_prefix(FILES)?.strip_prefix('/')?.split_once('/')?;
    let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()) && !name.is_empty();
    (valid && !name.contains(['/', '\\'])).then_some((id, name))
}

/// Where `link` (from a task's or a draft's folder) leads from `dir`.
pub fn resolve(dir: &Path, link: &str) -> PathBuf {
    // A text written before its files were kept links them by their own path.
    if Path::new(link).is_absolute() {
        return PathBuf::from(link);
    }
    link.split('/').fold(dir.to_path_buf(), |path, part| path.join(part))
}

/// How a text embeds the file `name` at `target`: as an image, shown where
/// it is, or as a link.
pub fn embed(name: &str, target: &str, image: bool) -> String {
    format!("{}[{name}](<{target}>)", if image { "!" } else { "" })
}

/// A task's file embedded in its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Embed {
    /// Where it is in the text, the `!` of an image included.
    pub range: Range<usize>,
    pub name: String,
    /// From the task's folder: `files/<id>/<name>`.
    pub link: String,
    pub image: bool,
}

impl Embed {
    /// The id of the file it embeds.
    pub fn file(&self) -> &str {
        split_link(&self.link).map_or("", |(id, _)| id)
    }
}

/// The task's files `text` embeds, in order: Markdown images and links to
/// `files/<id>/<name>`, written `<files/…>` or plain.
pub fn embeds(text: &str) -> Vec<Embed> {
    links(text).into_iter().filter(|link| split_link(&link.link).is_some()).collect()
}

/// [`embeds`] outside code blocks and inline code, which show as written.
pub fn shown_embeds(text: &str) -> Vec<Embed> {
    let code = code_ranges(text);
    embeds(text).into_iter().filter(|embed| !in_code(&code, embed.range.start)).collect()
}

/// [`shown_embeds`], and the images `text` shows outside code by the absolute
/// path of an existing image file on this machine, as texts written before
/// their files were kept link them.
pub fn shown_images(text: &str) -> Vec<Embed> {
    let code = code_ranges(text);
    links(text)
        .into_iter()
        .filter(|embed| !in_code(&code, embed.range.start))
        .filter(|embed| {
            split_link(&embed.link).is_some()
                || (embed.image
                    && is_local(&embed.link)
                    && shows_as_image(media_type(&embed.link))
                    && Path::new(&embed.link).is_absolute()
                    && Path::new(&embed.link).is_file())
        })
        .collect()
}

/// The Markdown images and links in `text`, in order, whatever they point
/// at (`link` is their target, without a title).
fn links(text: &str) -> Vec<Embed> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = text[at..].find('[') {
        let open = at + offset;
        at = open + 1;
        let Some(close) = text[open + 1..].find("](") else { break };
        let name = &text[open + 1..open + 1 + close];
        if name.contains(['\n', '[', ']']) {
            continue;
        }
        let target = open + 1 + close + 2;
        let after = &text[target..];
        let (link, length) = if let Some(inner) = after.strip_prefix('<') {
            let Some(end) = inner.find('>') else { continue };
            // A title may follow: `<a.png> "Before"`.
            let Some(close) = inner[end..].find(')') else { continue };
            let title = &inner[end + 1..end + close];
            let titled = title.starts_with(char::is_whitespace) && title.trim_start().starts_with(['"', '\'']);
            if !(title.is_empty() || titled) {
                continue;
            }
            (&inner[..end], end + close + 2)
        } else {
            let Some(end) = after.find(')') else { continue };
            (without_title(&after[..end]), end + 1)
        };
        if link.contains('\n') || link.is_empty() {
            continue;
        }
        let image = text[..open].ends_with('!');
        let end = target + length;
        found.push(Embed {
            range: if image { open - 1 } else { open }..end,
            name: name.to_owned(),
            link: link.to_owned(),
            image,
        });
        at = end;
    }
    found
}

/// A plain link target without its title: `a.png "Before"` is `a.png`.
fn without_title(target: &str) -> &str {
    let target = target.trim();
    match target.split_once(char::is_whitespace) {
        Some((path, title)) if title.trim_start().starts_with(['"', '\'']) => path,
        _ => target,
    }
}

/// Where `text` has code, which shows as written: its fenced code blocks
/// (` ``` ` or `~~~`) and inline code spans.
pub fn code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut fence: Option<(usize, &str)> = None;
    let mut prose = 0;
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|marker| trimmed.starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => {
                inline_code(text, prose..start, &mut ranges);
                fence = Some((start, marker));
            }
            (Some((from, open)), Some(marker)) if marker == open => {
                ranges.push(from..start + line.len());
                fence = None;
                prose = start + line.len();
            }
            _ => {}
        }
        start += line.len();
    }
    match fence {
        Some((from, _)) => ranges.push(from..text.len()),
        None => inline_code(text, prose..text.len(), &mut ranges),
    }
    ranges.sort_by_key(|range| range.start);
    ranges
}

/// The inline code spans of `text` in `within`: from a run of backticks to
/// the next run as long.
fn inline_code(text: &str, within: Range<usize>, ranges: &mut Vec<Range<usize>>) {
    let part = &text[within.clone()];
    let run_at = |at: usize| part[at..].bytes().take_while(|&byte| byte == b'`').count();
    let mut at = 0;
    while let Some(offset) = part[at..].find('`') {
        let open = at + offset;
        let length = run_at(open);
        let mut search = open + length;
        let mut close = None;
        while let Some(offset) = part[search..].find('`') {
            let candidate = search + offset;
            let run = run_at(candidate);
            if run == length {
                close = Some(candidate + run);
                break;
            }
            search = candidate + run;
        }
        match close {
            Some(end) => {
                ranges.push(within.start + open..within.start + end);
                at = end;
            }
            // Backticks with no match are plain text.
            None => at = open + length,
        }
    }
}

fn in_code(code: &[Range<usize>], at: usize) -> bool {
    code.iter().any(|range| range.contains(&at))
}

/// A text an agent wrote, with the local files it links kept in a draft of
/// their own until the text is saved ([`FileStore::upload`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    /// The text, linking the files it embeds as a task's text does.
    pub text: String,
    /// The files it embeds that weren't the task's yet.
    pub files: Vec<TaskFile>,
    draft: String,
}

impl Upload {
    /// Moves its files to task `id`, once the text is saved there.
    pub fn keep(&self, store: &FileStore, id: TaskId) -> io::Result<()> {
        store.adopt(&self.draft, id, &self.files)
    }

    /// Moves its files to the folder `home`, which texts link their files from.
    pub fn keep_in(&self, store: &FileStore, home: &Path) -> io::Result<()> {
        store.adopt_in(&self.draft, home, &self.files)
    }

    /// Drops its files, when the text isn't saved.
    pub fn discard(&self, store: &FileStore) {
        if let Err(err) = store.discard(&self.draft) {
            tracing::warn!("Could not drop the files of an unsaved text: {err}");
        }
    }
}

impl FileStore {
    /// `text` as an agent wrote it, for task `task` (`None` for one being
    /// made), with the local files its Markdown images and links point at
    /// (absolute paths, or relative to `from`) copied to be kept with the
    /// task, and linked as its files are; added by `by` at `now`. URLs,
    /// ticket references, the task's own files and code stay as they are.
    /// A link to a file that isn't there is an error, which copies nothing.
    pub fn upload(&self, text: &str, from: &Path, task: Option<TaskId>, by: &Actor, now: i64) -> io::Result<Upload> {
        self.upload_in(text, from, task.map(|id| self.task_dir(id)).as_deref(), by, now)
    }

    /// [`Self::upload`] for a text kept in `home`, the folder its links start from (`None` for a new one).
    pub fn upload_in(&self, text: &str, from: &Path, home: Option<&Path>, by: &Actor, now: i64) -> io::Result<Upload> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let draft = format!("agent-{:x}-{:x}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let mut upload = Upload { text: text.to_owned(), files: Vec::new(), draft };
        match self.copy_linked(&mut upload, from, home, by, now) {
            Ok(()) => Ok(upload),
            Err(err) => {
                upload.discard(self);
                Err(err)
            }
        }
    }

    fn copy_linked(
        &self,
        upload: &mut Upload,
        from: &Path,
        home: Option<&Path>,
        by: &Actor,
        now: i64,
    ) -> io::Result<()> {
        let code = code_ranges(&upload.text);
        let found: Vec<Embed> = links(&upload.text)
            .into_iter()
            .filter(|link| !in_code(&code, link.range.start) && is_local(&link.link))
            .collect();
        // Each file once, however often it's linked.
        let mut copied: Vec<(PathBuf, String)> = Vec::new();
        let mut replaced = Vec::new();
        for link in found {
            let path = from.join(&link.link);
            let target = if let Some(own) = home.and_then(|home| own_link(home, &path)) {
                own
            } else if let Some((_, target)) = copied.iter().find(|(source, _)| *source == path) {
                target.clone()
            } else {
                if !path.is_file() {
                    let what = if path.exists() { "isn't a file" } else { "doesn't exist" };
                    let message = format!("{} ({}) {what}", link.link, path.display());
                    return Err(io::Error::new(io::ErrorKind::NotFound, message));
                }
                let staged = self.stage_copy(&upload.draft, &path)?;
                let size = std::fs::metadata(&staged.path)?.len();
                upload.files.push(file_record(&staged.id, &staged.name, size, by, now));
                let target = self::link(&staged.id, &staged.name);
                copied.push((path, target.clone()));
                target
            };
            let name = target.rsplit('/').next().unwrap_or_default();
            let shown = if link.name.trim().is_empty() { name } else { link.name.as_str() };
            let image = link.image && shows_as_image(media_type(name));
            replaced.push((link.range, embed(shown, &target, image)));
        }
        for (range, embed) in replaced.into_iter().rev() {
            upload.text.replace_range(range, &embed);
        }
        Ok(())
    }
}

/// The link from the folder `home` to `path`, when it's one of its
/// files, as agents read their tasks' texts ([`absolute`]).
fn own_link(home: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(home).ok()?;
    let rest: Vec<_> = rest.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
    let link = rest.join("/");
    split_link(&link).is_some().then_some(link)
}

/// Whether a link's target `target` is a path on this machine, rather than
/// a URL (`https:`, `mailto:`, a ticket's `agent-hub:`), an anchor, a ticket
/// or review (`AH-12`, `CR-3`, or `t12` as before keys) or a task's file (`files/<id>/<name>`).
fn is_local(target: &str) -> bool {
    let scheme = target.split_once(':').is_some_and(|(scheme, _)| {
        // `C:\` is a drive.
        scheme.len() > 1
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let ticket = TaskId::named(target).is_some()
        || crate::model::strip_key(target, crate::ReviewId::PREFIX).and_then(crate::model::number).is_some();
    !(scheme || ticket || target.starts_with(['#', '?']) || split_link(target).is_some())
}

/// `text` with the task's files it embeds linked by their paths from `dir`,
/// the task's folder: what agents read, as they open files by path.
pub fn absolute(text: &str, dir: &Path) -> String {
    let mut text = text.to_owned();
    for embed in embeds(&text).into_iter().rev() {
        let path = resolve(dir, &embed.link).display().to_string();
        text.replace_range(embed.range, &self::embed(&embed.name, &path, embed.image));
    }
    text
}

/// `text` without its embeds of the file `file`, and the lines they leave empty.
pub fn without(text: &str, file: &str) -> String {
    let mut text = text.to_owned();
    for embed in embeds(&text).into_iter().rev().filter(|embed| embed.file() == file) {
        let start = text[..embed.range.start].rfind('\n').map_or(0, |at| at + 1);
        let end = text[embed.range.end..].find('\n').map_or(text.len(), |at| embed.range.end + at);
        let blank = text[start..embed.range.start].trim().is_empty() && text[embed.range.end..end].trim().is_empty();
        if blank {
            // The line, with its line break.
            let end = if end < text.len() { end + 1 } else { end };
            let start = if end == text.len() && start > 0 { start - 1 } else { start };
            text.replace_range(start..end, "");
        } else {
            text.replace_range(embed.range, "");
        }
    }
    text
}

/// The name of an image of `media_type` pasted at `now` (Unix seconds), as
/// screenshots are named: `Screenshot 2026-12-04 at 10.32.15.png`.
pub fn pasted_name(media_type: &str, now: i64) -> String {
    let extension = match media_type {
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        other => other.strip_prefix("image/").unwrap_or("png"),
    };
    let when = jiff::Timestamp::from_second(now).map_or_else(
        |_| now.to_string(),
        |at| at.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d at %H.%M.%S").to_string(),
    );
    format!("Screenshot {when}.{extension}")
}

/// The media type of a file named `name`, by its extension.
pub fn media_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or_default(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "json" => "application/json",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

/// Whether the app shows a file of `media_type` as an image.
pub fn shows_as_image(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/svg+xml")
}

/// A file's size for people: `512 B`, `14 KB`, `2.4 MB`.
pub fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[allow(clippy::cast_precision_loss)]
    let mut size = bytes as f64 / 1024.;
    let mut unit = 0;
    while size >= 1024. && unit < UNITS.len() - 1 {
        size /= 1024.;
        unit += 1;
    }
    if size < 10. { format!("{size:.1} {}", UNITS[unit]) } else { format!("{size:.0} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_by_an_existing_absolute_path_show_with_the_stored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.png");
        std::fs::write(&old, b"png").unwrap();
        let text = format!(
            "![a](<files/1/a.png>) ![o]({}) ![gone]({}) [doc]({}) `![c]({})`",
            old.display(),
            dir.path().join("gone.png").display(),
            old.display(),
            old.display()
        );
        let shown = shown_images(&text);
        let links: Vec<&str> = shown.iter().map(|embed| embed.link.as_str()).collect();
        assert_eq!(links, ["files/1/a.png", old.to_str().unwrap()]);
        assert_eq!(resolve(Path::new("/x"), &shown[1].link), old);
    }

    #[test]
    fn a_pasted_image_waits_in_its_draft_then_moves_to_its_task() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("tasks"));
        let shot = store.stage_bytes("new", "Screenshot 1.png", b"png").unwrap();
        let notes = dir.path().join("notes.pdf");
        std::fs::write(&notes, b"%PDF").unwrap();
        let pdf = store.stage_copy("new", &notes).unwrap();
        let dropped = store.stage_bytes("new", "dropped.txt", b"x").unwrap();
        assert!(shot.embed().starts_with("![Screenshot 1.png](<files/"), "{}", shot.embed());
        assert!(pdf.embed().starts_with("[notes.pdf](<files/"), "{}", pdf.embed());

        // The text keeps the image and the PDF; the third was taken out again.
        let text = format!("Look:\n{}\n\n{}", shot.embed(), pdf.embed());
        let files = store.staged("new", &text, &Actor::Operator, 7);
        assert_eq!(files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(), ["Screenshot 1.png", "notes.pdf"]);
        assert_eq!((files[0].size, files[0].media_type.as_str()), (3, "image/png"));
        assert_eq!((files[1].media_type.as_str(), files[1].added), ("application/pdf", 7));
        assert!(files[0].is_image() && !files[1].is_image());

        store.adopt("new", TaskId(4), &files).unwrap();
        // The same link leads to it from the task's folder; the draft is gone.
        let kept = resolve(&store.task_dir(TaskId(4)), &embeds(&text)[0].link);
        assert_eq!(std::fs::read(&kept).unwrap(), b"png");
        assert_eq!(kept, store.path(TaskId(4), &files[0]));
        assert!(!store.draft_dir("new").exists());
        assert!(!dropped.path.exists());
        // It stays when the original goes.
        std::fs::remove_file(&notes).unwrap();
        assert!(store.path(TaskId(4), &files[1]).exists());

        store.remove(TaskId(4), &files[1].id).unwrap();
        assert!(!store.path(TaskId(4), &files[1]).exists());
        assert!(store.remove(TaskId(4), "../x").is_err());
    }

    #[test]
    fn adds_a_file_straight_to_a_task() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path().join("tasks"));
        let source = dir.path().join("check.png");
        std::fs::write(&source, b"image").unwrap();
        let by = Actor::Bot { id: "hubie".into() };
        let file = store.add(TaskId(2), &source, &by, 9).unwrap();
        assert_eq!((file.name.as_str(), file.size, &file.added_by), ("check.png", 5, &by));
        assert_eq!(std::fs::read(store.path(TaskId(2), &file)).unwrap(), b"image");
        assert!(store.add(TaskId(2), dir.path(), &by, 9).is_err());
        assert!(!store.draft_dir("t2-add").exists());
    }

    #[test]
    fn names_stay_whole_in_a_link() {
        assert_eq!(clean_name("a/b\\c<d>[e].png"), "a_b_c_d__e_.png");
        assert_eq!(clean_name("  "), "file");
        assert_eq!(clean_name(".hidden"), "hidden");
    }

    #[test]
    fn finds_the_files_a_text_embeds() {
        let text = "See ![a b.png](<files/1f/a b.png>) and [n.pdf](files/2e/n.pdf).\n\
                    [site](https://example.com) ![x](files/../x.png) [y](<files/3/y/z>)";
        let found = embeds(text);
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].name.as_str(), found[0].file(), found[0].image), ("a b.png", "1f", true));
        assert_eq!(&text[found[0].range.clone()], "![a b.png](<files/1f/a b.png>)");
        assert_eq!((found[1].link.as_str(), found[1].image), ("files/2e/n.pdf", false));
        assert_eq!(&text[found[1].range.clone()], "[n.pdf](files/2e/n.pdf)");
    }

    #[test]
    fn agents_read_the_links_as_paths() {
        let text = "Before\n![a.png](<files/1f/a.png>)\nAfter";
        let dir = Path::new("/data/tasks/t3");
        let expected = format!("Before\n![a.png](<{}>)\nAfter", resolve(dir, "files/1f/a.png").display());
        assert_eq!(absolute(text, dir), expected);
    }

    #[test]
    fn takes_a_removed_files_embeds_out() {
        let text = "Top\n![a.png](<files/1f/a.png>)\nMiddle [b.pdf](<files/2e/b.pdf>) end\n![a.png](<files/1f/a.png>)";
        assert_eq!(without(text, "1f"), "Top\nMiddle [b.pdf](<files/2e/b.pdf>) end");
        assert_eq!(without(text, "2e"), "Top\n![a.png](<files/1f/a.png>)\nMiddle  end\n![a.png](<files/1f/a.png>)");
        assert_eq!(without("![a.png](<files/1f/a.png>)", "1f"), "");
    }

    /// A folder with `before.png`, `after.png` and `notes.pdf` for agents to link.
    fn agent_folder() -> (tempfile::TempDir, FileStore, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join("shots")).unwrap();
        std::fs::write(work.join("shots/before.png"), b"before").unwrap();
        std::fs::write(work.join("shots/after.png"), b"after").unwrap();
        std::fs::write(work.join("notes.pdf"), b"%PDF").unwrap();
        let store = FileStore::new(dir.path().join("tasks"));
        (dir, store, work)
    }

    #[test]
    fn an_agents_text_keeps_the_local_files_it_links() {
        let (_dir, store, work) = agent_folder();
        let notes = work.join("notes.pdf");
        let text = format!(
            "Before:\n\n![](shots/before.png)\n\nAfter: ![The fix](<shots/after.png> \"title\") and again ![](shots/after.png)\n\
             Read [the notes]({}).",
            notes.display()
        );
        let by = Actor::Bot { id: "hubie".into() };
        let upload = store.upload(&text, &work, Some(TaskId(3)), &by, 5).unwrap();
        // Three files, each once, in the order the text has them.
        let names: Vec<_> = upload.files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["before.png", "after.png", "notes.pdf"]);
        assert_eq!((&upload.files[0].added_by, upload.files[0].added, upload.files[2].size), (&by, 5, 4));
        let found = embeds(&upload.text);
        assert_eq!(found.len(), 4, "{}", upload.text);
        assert_eq!((found[0].name.as_str(), found[0].image), ("before.png", true));
        assert_eq!((found[1].name.as_str(), found[1].image), ("The fix", true));
        assert_eq!(found[1].link, found[2].link);
        assert_eq!((found[3].name.as_str(), found[3].image), ("the notes", false));
        assert!(upload.text.starts_with("Before:\n\n![before.png](<files/"), "{}", upload.text);
        assert!(upload.text.ends_with(">)."), "{}", upload.text);

        upload.keep(&store, TaskId(3)).unwrap();
        assert_eq!(std::fs::read(store.path(TaskId(3), &upload.files[1])).unwrap(), b"after");
        assert_eq!(resolve(&store.task_dir(TaskId(3)), &found[0].link), store.path(TaskId(3), &upload.files[0]));

        // Its own files, as agents read them, stay its files rather than being copied again.
        let read = absolute(&upload.text, &store.task_dir(TaskId(3)));
        let again = store.upload(&read, &work, Some(TaskId(3)), &by, 6).unwrap();
        assert_eq!((again.text.as_str(), again.files.len()), (upload.text.as_str(), 0));
        // Another task gets copies.
        assert_eq!(store.upload(&read, &work, Some(TaskId(4)), &by, 6).unwrap().files.len(), 3);
    }

    #[test]
    fn urls_references_and_code_stay_as_written() {
        let (_dir, store, work) = agent_folder();
        let text = "See [the site](https://example.com/a.png), ![badge](http://x/b.svg), [t12](t12), \
                    [review](agent-hub://review/t3), [mail](mailto:a@b.c), [top](#top), \
                    ![kept](<files/1f/a.png>).\n\
                    `![inline](shots/before.png)` and ``[two](`missing.png`)``\n\
                    ```md\n![fenced](missing.png)\n```\n\
                    ~~~\n[tilde](gone.txt)\n~~~\n";
        let upload = store.upload(text, &work, Some(TaskId(1)), &Actor::Operator, 0).unwrap();
        assert_eq!(upload.text, text);
        assert_eq!(upload.files, []);
        assert!(
            !store.root().join(DRAFTS).exists() || std::fs::read_dir(store.root().join(DRAFTS)).unwrap().count() == 0
        );
    }

    #[test]
    fn a_missing_file_copies_nothing() {
        let (_dir, store, work) = agent_folder();
        let text = "![a](shots/before.png)\n![b](shots/nope.png)\n[c](shots)";
        let err = store.upload(text, &work, None, &Actor::Operator, 0).unwrap_err();
        assert!(err.to_string().contains("shots/nope.png"), "{err}");
        // What was copied before it is dropped again.
        let drafts = store.root().join(DRAFTS);
        assert!(!drafts.exists() || std::fs::read_dir(&drafts).unwrap().count() == 0);
        let folder = store.upload("[c](shots)", &work, None, &Actor::Operator, 0).unwrap_err();
        assert!(folder.to_string().contains("isn't a file"), "{folder}");
    }

    #[test]
    fn finds_code_in_a_text() {
        let text = "a `b` c ``d ` e`` f\n```\ng `h\n```\ni ` j";
        let code: Vec<_> = code_ranges(text).into_iter().map(|range| &text[range]).collect();
        assert_eq!(code, ["`b`", "``d ` e``", "```\ng `h\n```\n"]);
        assert_eq!(code_ranges("x\n~~~\nopen"), vec![2..10]);
    }

    #[test]
    fn says_what_a_file_is_and_how_big() {
        assert_eq!(media_type("Shot.PNG"), "image/png");
        assert_eq!(media_type("report.pdf"), "application/pdf");
        assert_eq!(media_type("Makefile"), "application/octet-stream");
        assert!(shows_as_image("image/webp") && !shows_as_image("application/pdf"));
        assert_eq!(size_label(512), "512 B");
        assert_eq!(size_label(14 * 1024 + 100), "14 KB");
        assert_eq!(size_label(2_500_000), "2.4 MB");
        let pasted = pasted_name("image/jpeg", 1_700_000_000);
        assert!(pasted.starts_with("Screenshot 2023-11-1"), "{pasted}");
        assert_eq!(media_type(&pasted), "image/jpeg", "{pasted}");
    }
}
