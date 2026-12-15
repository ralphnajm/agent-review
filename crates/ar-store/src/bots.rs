//! Bots: agents with a standing role, a home folder and a memory, that plan
//! and hand out work as tasks.
//!
//! Each bot has a folder of its own under the app's data, never in a
//! repository: `bot.json` (its definition, versioned), `instructions.md`
//! (what it's for, in its own words to itself) and `memory/`, with
//! `MEMORY.md` as the index its sessions start with. A bot is the app's, not
//! a repo's: its one long-running thread runs in its home (which the
//! thread store keys it by, as it would a repo's, though it's never shown
//! as one). It isn't tied to repos either: it works in any, and keeps
//! the ones it looks after in its memory, as the user tells it.
//!
//! Deleting a bot moves its folder to the trash (`settings::bots_trash_dir()`),
//! stamped with when, where it's kept [`TRASH_DAYS`] and can be restored
//! from; [`BotStore::purge_expired`] removes it after that.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;

use std::sync::Arc;

use ar_data::usage::Imported;
use ar_data::{Action, Actor, Entity, Hub, Reader, Refused, Tx};

use crate::durable;
use crate::thread_data::ImportError;

const VERSION: u64 = 3;

/// Turns each version of `bot.json` into the next: the one at index `n` reads version `n`.
const MIGRATIONS: [durable::Migration; 3] = [
    // Version 1 only added the version.
    |mut value| {
        value["version"] = 1.into();
        value
    },
    // Version 2: bots are the app's, not a repo's, so their repos go.
    |mut value| {
        if let Some(bot) = value.as_object_mut() {
            bot.remove("projects");
        }
        value["version"] = 2.into();
        value
    },
    // Version 3 added `deleted`, unset for a bot in use.
    |mut value| {
        value["version"] = 3.into();
        value
    },
];
/// How long a deleted bot is kept in the trash, in days.
pub const TRASH_DAYS: i64 = 30;
/// How much of `MEMORY.md` a session starts with.
pub const MEMORY_CAP: usize = 8 * 1024;
/// A bot's session gives way to a fresh one when its context exceeds this many tokens…
pub const ROLLOVER_TOKENS: u64 = 150_000;
/// …or after this long, in seconds.
pub const ROLLOVER_AGE: i64 = 7 * 24 * 60 * 60;

/// What a bot is asked before its session gives way to a fresh one: to bring
/// its memory up to date, and to write the fresh session's first message.
/// Neither this nor its reply shows in the bot's thread.
pub const HANDOFF_REQUEST: &str = "Agent Hub: your session is about to give way to a fresh one, because its context has grown large or it has \
     run for a long time. The fresh session knows your instructions and your memory, and nothing else of this \
     conversation. The user sees neither this message nor your reply, and isn't waiting for you.\n\n\
     First bring your memory files up to date with what should outlast this session and later ones: what you \
     decided and why, what you learned, how you work with the user.\n\n\
     Then reply with the first message of your fresh session, and nothing else. Write it to yourself, as the \
     prompt you'd want to start from: what you're doing, what you're waiting for and from whom, and what to do \
     next. Leave out what your memory already holds.";

/// The first message of a bot's fresh session: `handoff`, what its last
/// session wrote for it in answer to [`HANDOFF_REQUEST`]. It doesn't show in
/// the bot's thread either.
pub fn handoff_prompt(handoff: &str) -> String {
    format!(
        "Agent Hub: this is a fresh session. Your last one gave way to it, and wrote the handoff below for you. \
         The user sees neither this message nor the handoff, and isn't waiting for an answer: carry on from it, \
         and write to them only what they need to know or decide. Your earlier conversation is still there: \
         look things up in it with thread_read, without a thread.\n\n\
         # Handoff from your last session\n\n{}",
        handoff.trim()
    )
}

/// The hidden message a chat gets when it becomes the bot `name`, whose home
/// is `home`: `instructions` are what the user started it with, if any.
pub fn became_bot_prompt(name: &str, home: &Path, instructions: &str) -> String {
    let mut text = format!(
        "Agent Hub: you are now the bot {name}. Your home is {home}, with memory/ and instructions.md, which are \
         yours. Write instructions.md from this conversation: who you are and what you look after. The user \
         doesn't see this message and isn't waiting for an answer to it.",
        home = home.display()
    );
    if !instructions.trim().is_empty() {
        let _ = write!(text, "\n\n# Starting instructions\n\n{}", instructions.trim());
    }
    text
}

/// Whether a bot's session should give way to a fresh one: its context is
/// `used` tokens, and it started at `started` (Unix seconds).
pub fn needs_rollover(used: u64, started: Option<i64>, now: i64) -> bool {
    let old = started.is_some_and(|started| now - started >= ROLLOVER_AGE);
    used > ROLLOVER_TOKENS || old
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bot {
    pub version: u64,
    /// Its folder's name; also its id in tasks (`Assignee::Bot`).
    pub id: String,
    pub name: String,
    /// What it's for, in a line.
    #[serde(default)]
    pub purpose: String,
    pub agent: AgentKind,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Whether it handles each ticket's exchanges in a side thread of its own, leaving its main
    /// thread to the user; off, everything comes to the main thread.
    #[serde(default = "side_threads_on")]
    pub side_threads: bool,
    /// The model of its side threads; unset, its agent's default for a ticket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_model: Option<String>,
    /// Its thread's id.
    pub thread: String,
    pub created: i64,
    /// When its current session started (Unix seconds), to give it way after a while.
    #[serde(default)]
    pub session_started: Option<i64>,
    /// When it was deleted (Unix seconds), while it waits in the trash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<i64>,
}

fn side_threads_on() -> bool {
    true
}

impl Bot {
    /// When it leaves the trash for good, if it's deleted.
    pub fn purged_at(&self) -> Option<i64> {
        self.deleted.map(|deleted| deleted + TRASH_DAYS * 24 * 60 * 60)
    }
}

/// A bot to make.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewBot {
    pub name: String,
    pub instructions: String,
    pub agent: Option<AgentKind>,
}

/// The bots: their definitions in the app's data (`bot` entities, changed by
/// [`BotAction`]s), their homes (instructions, memory) as folders.
#[derive(Debug, Clone)]
pub struct BotStore {
    hub: Arc<Hub>,
    dir: PathBuf,
    /// Where deleted bots' folders wait.
    trash: PathBuf,
}

impl Entity for Bot {
    const KIND: &'static str = "bot";
    fn id(&self) -> String {
        self.id.clone()
    }
}

/// The changes to bots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotAction {
    /// A new bot; refused when its id is taken, by a deleted one too.
    Create(Bot),
    /// The bot as it is now: its name, purpose, agent or session.
    Save(Bot),
    /// The bot `id` deleted at `at`: it waits in the trash.
    Delete { id: String, at: i64 },
    /// The deleted bot `id` back, with its automations paused.
    Restore { id: String },
    /// The deleted bot `id` gone for good, with its automations and their runs.
    Purge { id: String },
}

impl Action for BotAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Create(_) => "bot.create",
            Self::Save(_) => "bot.save",
            Self::Delete { .. } => "bot.delete",
            Self::Restore { .. } => "bot.restore",
            Self::Purge { .. } => "bot.purge",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the user makes, changes and deletes bots".into()));
        }
        let get = |tx: &Tx<'_>, id: &str| tx.read().get::<Bot>(id).map_err(invalid);
        match self {
            Self::Create(bot) => {
                if get(tx, &bot.id)?.is_some() {
                    return Err(Refused::Invalid(format!("There's a bot {} already", bot.id)));
                }
                tx.put(bot);
            }
            Self::Save(bot) => {
                let Some(known) = get(tx, &bot.id)? else { return Err(not_found(&bot.id)) };
                // Deleting and restoring have their own actions.
                let bot = Bot { deleted: known.deleted, ..bot.clone() };
                if bot != known {
                    tx.put(&bot);
                }
            }
            Self::Delete { id, at } => {
                let mut bot = get(tx, id)?.filter(|bot| bot.deleted.is_none()).ok_or_else(|| not_found(id))?;
                bot.deleted = Some(*at);
                tx.put(&bot);
            }
            Self::Restore { id } => {
                let mut bot = get(tx, id)?.filter(|bot| bot.deleted.is_some()).ok_or_else(|| not_found(id))?;
                bot.deleted = None;
                tx.put(&bot);
                crate::automations::pause_all(tx, id)?;
            }
            Self::Purge { id } => {
                get(tx, id)?.filter(|bot| bot.deleted.is_some()).ok_or_else(|| not_found(id))?;
                tx.delete::<Bot>(id);
                crate::automations::forget(tx, id)?;
                crate::bot_side::forget(tx, id)?;
            }
        }
        Ok(())
    }
}

fn not_found(id: &str) -> Refused {
    Refused::NotFound(format!("There's no bot {id}"))
}

// By value, to pass to `map_err`.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn invalid(err: ar_data::Error) -> Refused {
    Refused::Invalid(err.to_string())
}

/// Every bot, deleted ones too.
pub fn all(read: &Reader<'_>) -> Result<Vec<Bot>, ar_data::Error> {
    read.all::<Bot>()
}

/// The bots in use, by name.
pub fn in_use(bots: &[Bot]) -> Vec<Bot> {
    let mut bots: Vec<Bot> = bots.iter().filter(|bot| bot.deleted.is_none()).cloned().collect();
    bots.sort_by_key(|bot| (bot.name.to_lowercase(), bot.id.clone()));
    bots
}

/// The deleted bots, the last deleted first.
pub fn in_trash(bots: &[Bot]) -> Vec<Bot> {
    let mut bots: Vec<Bot> = bots.iter().filter(|bot| bot.deleted.is_some()).cloned().collect();
    bots.sort_by_key(|bot| (std::cmp::Reverse(bot.deleted), bot.id.clone()));
    bots
}

impl BotStore {
    /// The bots in `hub`, their homes kept in `dir` and deleted ones' in `trash`
    /// (`settings::bots_dir()` and `settings::bots_trash_dir()` for the app's own).
    pub fn new(hub: Arc<Hub>, dir: PathBuf, trash: PathBuf) -> Self {
        Self { hub, dir, trash }
    }

    fn all(&self) -> Vec<Bot> {
        self.hub.read(all).unwrap_or_else(|err| {
            tracing::error!("Could not read the bots: {err}");
            Vec::new()
        })
    }

    fn apply(&self, action: &BotAction) -> std::io::Result<()> {
        self.hub.apply(&Actor::Operator, action).map(drop).map_err(std::io::Error::other)
    }

    /// Every bot, by name.
    pub fn list(&self) -> Vec<Bot> {
        in_use(&self.all())
    }

    /// The deleted bots in the trash, the last deleted first.
    pub fn deleted(&self, _now: i64) -> Vec<Bot> {
        in_trash(&self.all())
    }

    /// Deletes the bot `id`: its home (instructions, memory) moves to the
    /// trash and it's marked deleted `now`. Its threads, tasks and
    /// automations are kept and stay.
    pub fn delete(&self, id: &str, now: i64) -> std::io::Result<Bot> {
        let bot = self.get(id).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "No such bot"))?;
        let trashed = self.trash.join(id);
        if trashed.exists() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "A deleted bot has its id"));
        }
        std::fs::create_dir_all(&self.trash)?;
        if self.home(id).exists() {
            std::fs::rename(self.home(id), &trashed)?;
        }
        self.apply(&BotAction::Delete { id: id.to_owned(), at: now })?;
        Ok(Bot { deleted: Some(now), ..bot })
    }

    /// Brings the deleted bot `id` back from the trash, with its home, its
    /// automations paused.
    pub fn restore(&self, id: &str) -> std::io::Result<Bot> {
        let bot = self
            .all()
            .into_iter()
            .find(|bot| bot.id == id && bot.deleted.is_some())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "No such deleted bot"))?;
        if self.home(id).exists() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "Another bot has its id"));
        }
        std::fs::create_dir_all(&self.dir)?;
        if self.trash.join(id).exists() {
            std::fs::rename(self.trash.join(id), self.home(id))?;
        }
        self.apply(&BotAction::Restore { id: id.to_owned() })?;
        Ok(Bot { deleted: None, ..bot })
    }

    /// Removes the deleted bots kept past [`TRASH_DAYS`]; their ids.
    pub fn purge_expired(&self, now: i64) -> Vec<String> {
        self.deleted(now)
            .into_iter()
            .filter(|bot| bot.purged_at().is_some_and(|at| at <= now))
            .filter_map(|bot| {
                let home = self.trash.join(&bot.id);
                let removed = if home.exists() { std::fs::remove_dir_all(&home) } else { Ok(()) };
                match removed.and_then(|()| self.apply(&BotAction::Purge { id: bot.id.clone() })) {
                    Ok(()) => Some(bot.id),
                    Err(err) => {
                        tracing::warn!("Couldn't remove the deleted bot {}: {err}", bot.id);
                        None
                    }
                }
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Bot> {
        self.hub.read(|read| read.get::<Bot>(id)).ok().flatten().filter(|bot| bot.deleted.is_none())
    }

    /// Makes a bot: its home with instructions and an empty memory index,
    /// then its definition.
    pub fn create(&self, new: &NewBot, agent: AgentKind, thread: String, now: i64) -> std::io::Result<Bot> {
        let id = self.free_id(&new.name);
        let bot = Bot {
            version: VERSION,
            id,
            name: new.name.trim().to_owned(),
            purpose: String::new(),
            agent,
            model: None,
            effort: None,
            side_threads: true,
            side_model: None,
            thread,
            created: now,
            session_started: None,
            deleted: None,
        };
        let home = self.home(&bot.id);
        std::fs::create_dir_all(home.join("memory"))?;
        durable::write_atomic(&home.join("instructions.md"), new.instructions.trim().as_bytes())?;
        durable::write_atomic(
            &home.join("memory/MEMORY.md"),
            b"# Memory\n\nOne line per memory, linking to its file in this folder.\n",
        )?;
        self.apply(&BotAction::Create(bot.clone()))?;
        Ok(bot)
    }

    /// Saves the bot's definition as it is now.
    pub fn save(&self, bot: &Bot) -> std::io::Result<()> {
        self.apply(&BotAction::Save(bot.clone()))
    }

    /// The automations of the bot `id`.
    pub fn automations(&self, id: &str) -> crate::automations::AutomationStore {
        crate::automations::AutomationStore::new(self.hub.clone(), id)
    }

    /// The bot's folder: where its session works.
    pub fn home(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    pub fn memory_dir(&self, id: &str) -> PathBuf {
        self.home(id).join("memory")
    }

    pub fn instructions(&self, id: &str) -> String {
        std::fs::read_to_string(self.home(id).join("instructions.md")).unwrap_or_default()
    }

    pub fn set_instructions(&self, id: &str, text: &str) -> std::io::Result<()> {
        durable::write_atomic(&self.home(id).join("instructions.md"), text.trim().as_bytes())
    }

    /// The bot's last handoff: what the last session that handed over wrote for the next.
    pub fn checkpoint(&self, id: &str) -> Option<String> {
        std::fs::read_to_string(self.home(id).join("checkpoint.md")).ok().filter(|text| !text.trim().is_empty())
    }

    pub fn set_checkpoint(&self, id: &str, text: &str) -> std::io::Result<()> {
        durable::write_atomic(&self.home(id).join("checkpoint.md"), text.trim().as_bytes())
    }

    /// `MEMORY.md`, cut at [`MEMORY_CAP`]; and whether it was cut.
    pub fn memory_index(&self, id: &str) -> (String, bool) {
        let text = std::fs::read_to_string(self.memory_dir(id).join("MEMORY.md")).unwrap_or_default();
        if text.len() <= MEMORY_CAP {
            return (text, false);
        }
        let mut end = MEMORY_CAP;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        (text[..end].to_owned(), true)
    }

    /// Reads the full UTF-8 memory document the operator picked.
    pub fn memory_document(&self, id: &str, name: &str) -> std::io::Result<String> {
        std::fs::read_to_string(&self.memory_file(id, name)?)
    }

    /// Saves an edit if the document still has the text the editor opened.
    pub fn save_memory_document(&self, id: &str, name: &str, original: &str, text: &str) -> std::io::Result<()> {
        let path = self.memory_file(id, name)?;
        if std::fs::read_to_string(&path)? != original {
            return Err(std::io::Error::other("The file changed on disk. Reload it before saving."));
        }
        durable::write_atomic(&path, text.as_bytes())
    }

    fn memory_file(&self, id: &str, name: &str) -> std::io::Result<PathBuf> {
        let mut components = Path::new(name).components();
        if !matches!(components.next(), Some(Component::Normal(file)) if file == name) || components.next().is_some() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid memory file name"));
        }
        let folder = self.memory_dir(id);
        let path = folder.join(name);
        if !folder.symlink_metadata()?.file_type().is_dir() || !path.symlink_metadata()?.file_type().is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Expected a file in the memory folder"));
        }
        Ok(path)
    }

    /// The memory's files, with their sizes, by name.
    pub fn memory_files(&self, id: &str) -> Vec<(String, u64)> {
        let mut files: Vec<(String, u64)> = std::fs::read_dir(self.memory_dir(id))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| {
                let size = entry.metadata().map_or(0, |metadata| metadata.len());
                (entry.file_name().to_string_lossy().into_owned(), size)
            })
            .collect();
        files.sort();
        files
    }

    /// An id from `name` no other bot has, deleted ones included.
    fn free_id(&self, name: &str) -> String {
        let base: String = name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_lowercase)
            .collect::<Vec<_>>()
            .join("-");
        let base = if base.is_empty() { "bot".to_owned() } else { base };
        let known = self.all();
        (1..=10_000)
            .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
            .find(|id| {
                !self.home(id).exists() && !self.trash.join(id).exists() && !known.iter().any(|bot| bot.id == *id)
            })
            .unwrap_or(base)
    }
}

/// What marks the bots imported.
pub const DOMAIN: &str = "bots";

/// A bot's `bot.json` from before the data layer, brought to this version;
/// none when it can't be read. Refused when it's from a newer version.
fn read_legacy_bot(file: &Path) -> Result<Option<Bot>, ImportError> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        tracing::warn!("Skipped the unreadable {}", file.display());
        return Ok(None);
    };
    let found = durable::version_of(&value);
    if durable::keep_if_newer(file, found, VERSION) {
        return Err(ImportError::Newer { path: file.to_path_buf(), found, supported: VERSION });
    }
    for migration in MIGRATIONS.iter().skip(usize::try_from(found).unwrap_or(usize::MAX)) {
        value = migration(value);
    }
    Ok(serde_json::from_value(value).inspect_err(|err| tracing::warn!("Skipped {}: {err}", file.display())).ok())
}

/// The bots, deleted ones too, with their automations, kept in the folders
/// `dir` and `trash` before the data layer; refused when a file is from a newer version.
pub fn read_legacy(
    dir: &Path,
    trash: &Path,
    now: i64,
) -> Result<Vec<(Bot, crate::automations::LegacyAutomations)>, ImportError> {
    let mut bots = Vec::new();
    for (folder, deleted) in [(dir, false), (trash, true)] {
        let mut homes: Vec<PathBuf> = std::fs::read_dir(folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        homes.sort();
        for home in homes {
            let Some(mut bot) = read_legacy_bot(&home.join("bot.json"))? else { continue };
            if home.file_name().and_then(|name| name.to_str()) != Some(bot.id.as_str()) {
                continue;
            }
            // One moved to the trash without its stamp (the app stopped halfway) was deleted.
            if deleted {
                bot.deleted = bot.deleted.or(Some(now));
            } else {
                bot.deleted = None;
            }
            let automations = crate::automations::read_legacy(&home)?;
            bots.push((bot, automations));
        }
    }
    Ok(bots)
}

#[derive(Debug)]
struct Import(Vec<(Bot, crate::automations::LegacyAutomations)>);

impl Action for Import {
    fn name(&self) -> &'static str {
        "bot.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if tx.read().get::<Imported>(DOMAIN).map_err(invalid)?.is_some() {
            return Ok(());
        }
        for (bot, automations) in &self.0 {
            if tx.read().get::<Bot>(&bot.id).map_err(invalid)?.is_none() {
                tx.put(bot);
                crate::automations::import(tx, &bot.id, automations);
            }
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports the bots kept in `dir` and `trash` (their definitions, their
/// automations and runs) into `hub` once, after copying those files to
/// `backup-<date>/` in `data_dir`. Their homes (instructions, memory) stay
/// where they are, as files; nothing there is written. A file from a newer
/// version stops the import.
pub fn import(hub: &Hub, dir: &Path, trash: &Path, data_dir: &Path, now: i64) -> Result<(), ImportError> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(ImportError::Data)?.is_some() {
        return Ok(());
    }
    let bots = read_legacy(dir, trash, now)?;
    if !bots.is_empty() {
        backup(&[dir, trash], data_dir)?;
    }
    hub.apply(&Actor::App, &Import(bots)).map_err(ImportError::Data)?;
    Ok(())
}

/// Copies each bot's `bot.json`, `automations.json` and `runs.jsonl` to the backup.
fn backup(folders: &[&Path], data_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let scratch = tempfile::tempdir_in(data_dir)?;
    let copy = scratch.path().join("bots");
    for (index, folder) in folders.iter().enumerate() {
        let target = if index == 0 { copy.clone() } else { copy.join(".trash") };
        for home in std::fs::read_dir(folder).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
            for name in ["bot.json", "automations.json", "runs.jsonl"] {
                let file = home.path().join(name);
                if file.is_file() {
                    std::fs::create_dir_all(target.join(home.file_name()))?;
                    std::fs::copy(&file, target.join(home.file_name()).join(name))?;
                }
            }
        }
    }
    if let Some(backup) = ar_data::backup_folder(&copy, data_dir)? {
        tracing::info!("Backed up the bots as {}", backup.display());
    }
    Ok(())
}

/// What a bot's sessions start with, after the app's own context: who it
/// is, its instructions, its memory index, and how it works. `checkpoint` is
/// its last handoff, for a session that didn't get it as its first message
/// ([`handoff_prompt`]): one that started fresh without the bot handing over.
pub fn bot_prompt(
    bot: &Bot,
    instructions: &str,
    memory: &str,
    memory_cut: bool,
    checkpoint: Option<&str>,
    home: &Path,
) -> String {
    let mut text = format!(
        "You are {name}, a bot in Agent Hub: a standing agent with its own memory and instructions.",
        name = bot.name
    );
    if !bot.purpose.is_empty() {
        let _ = write!(text, "\nYour purpose: {}", bot.purpose);
    }
    let _ = write!(
        text,
        "\n\nYou work from your home folder, {home}. For bigger changes in a repo, \
         you plan the work, hand it out to agents in the repos it's for, follow it and look at what comes \
         back. A small, clear change you've already worked out (a few lines, a setting, a wording) you make \
         yourself, in the repo, following its own way of checking and committing: handing it out would only \
         cost time. Keep the repos you look after in your memory, as the user tells you.",
        home = home.display(),
    );
    text.push_str(
        "\n\nThe threads working on your tasks wait on you, not on the user: what they need decided (their \
         questions, tools they ask to run) comes to you as a message. Decide what you can \
         yourself. Bring the user only real decisions, ones that are theirs to make: ask them here, with the \
         context they need to decide, then pass on their answer to the thread.",
    );
    text.push_str(
        "\n\nWhen you make work for an agent, name claude or codex, or leave the agent out to use the default. \
         Leave out the model and effort to use that agent's defaults for a ticket. Work paused by a usage limit \
         waits for the reset. When another agent has room, decide whether to continue with it \
         (thread_continue_with) or wait. Ask for the strongest model only for work that's genuinely hard or ambiguous.",
    );
    text.push_str(
        "\n\nA ticket has a Plan: a document on it, in versions, saying how the work goes. Planning is a status \
         between to_do and in_development. A ticket's agent never plans: it builds the approved plan, or the \
         ticket's purpose when there is none. When you already know how the work should go, give the plan as you \
         create the ticket, or write it later: on your own ticket it's approved as you write it, and you can move \
         the ticket straight to in_development. When you don't, move your ticket to planning: Agent Hub starts a \
         planner (a separate, cheaper agent, in a worktree of the repo, which reads the code and doesn't change \
         it) that writes the plan, and the ticket goes to blocked on you with the plan's version ready. Read it, \
         then approve it (decision approve: the ticket moves to to_do, and doesn't start) or \
         send it back (decision reject, with a note saying what to change: the planner writes the next \
         version, and the ticket blocks on you again). A comment of yours on the ticket while it waits on you \
         reaches the planner too. When it's approved, move the ticket to in_development to build it. A \
         version someone else proposes on your ticket waits on you too.",
    );
    text.push_str(
        "\n\nWhen the user asks you to stop or pause work, do it with the tools, not messages: a message reaches a \
         thread only after its current turn ends, which can be a long time. thread_stop ends a thread's turn now \
         (its running commands too); pausing a ticket's work stops its thread and keeps it stopped until you \
         resume it, or until the time you give. Nothing is lost either way: worktrees, commits and conversations \
         stay. Give a short reason, which the thread shows.",
    );
    text.push_str(
        "\n\nYou hear about tasks assigned to you and work ready for your review. \
         Watch other tasks only when you need to act on their updates. A ticket's status is usually its owner's to \
         move: its assignee's, or the agent's working on it for them. Anyone may still move it when it makes sense, \
         such as when your answer to a blocked ticket's question settles it and you move it back; otherwise, on a \
         ticket that isn't yours, comment or @-mention its owner rather than moving it. Nothing moves a ticket on \
         its own but its code review and its own agent's work: when a blocked ticket of yours is answered, the \
         answer comes to you, and you move it on.",
    );
    text.push_str(
        "\n\nscripts/ in your home holds your own scripts: write them there and keep them like memory, for \
         routine checks that would otherwise cost you a turn. A script calls the app as you with \
         `agent-hub call <tool> '<json>'` (`agent-hub call --list` shows the tools) and wakes you with \
         `agent-hub notify '<text>'` only when something needs you. To run one on a schedule, give an automation \
         the RunScript action. They stop while you're paused.",
    );
    text.push_str(
        "\n\nA code review of a worker on your task waits on you, not on the user. Read it, and answer it \
         yourself when you can. Collect all findings into one review_answer call with comments, including when you relay \
         the user's feedback from chat. When the user should look too, add them with review_add_reviewer and a note \
         saying why and what to look at: it then waits on them as well.",
    );
    text.push_str(
        "\n\nYour memory is the folder memory/ in your home. MEMORY.md is its index, one short line per memory \
         linking to a file beside it; keep it short. Write down what you'll need in a later session, since your \
         sessions start fresh from time to time. To look up something from earlier in your conversation, also \
         from before a fresh session, use thread_read without a thread: it pages back and finds words.",
    );
    text.push_str(
        "\n\n# Your instructions\n\ninstructions.md in your home is your own. It started as the instructions you \
         were given. Keep it up to date as your role becomes clear, the way you keep your memory: every fresh \
         session starts from it.",
    );
    if instructions.trim().is_empty() {
        text.push_str(" It's empty: write it once you know what you're for.");
    } else {
        text.push_str("\n\n");
        text.push_str(instructions.trim());
    }
    text.push_str("\n\n# Your memory (MEMORY.md)\n\n");
    text.push_str(memory.trim());
    if memory_cut {
        text.push_str("\n\n(MEMORY.md is longer than this and was cut; make it shorter.)");
    }
    if let Some(checkpoint) = checkpoint {
        text.push_str("\n\n# Where your last session left off\n\n");
        text.push_str(checkpoint.trim());
    }
    text
}

/// What a side thread of a bot starts knowing on top of the bot's own prompt: it handles one
/// ticket's exchanges (`ticket`, as it's shown) and reports to the main thread `main`.
pub fn side_prompt(ticket: &str, main: &str) -> String {
    format!(
        "\n\n# This is a side thread\n\nThis thread is one of your side threads, for ticket {ticket}. Your main thread \
         ({main}) is your conversation with the user; this one handles the back-and-forth of {ticket} \
         (a worker's questions and permissions, a plan that's ready, reviews, status changes) so the main thread isn't \
         interrupted. You are the same bot, with the same instructions, memory and tools. In this thread:\n\
         - Never ask the user anything here: they don't read this thread. When something needs them, or when \
         the ticket reaches a result (landed, blocked on a decision, failed), call report_to_main with a short \
         message that stands on its own (set needs_user when it needs their decision). The main thread passes \
         their answer back to you with thread_send.\n\
         - Read the main thread for recent context with thread_read (thread {main}).\n\
         - Before you merge work into a repo's main branch, take that repo's lock with repo_lock and release it with \
         repo_unlock when done; if it's held, wait and retry: another side thread is landing.\n\
         - Append what you learn to your log in memory/; only the main thread rewrites PRIORITIES-style state \
         (priorities, plans across tickets).\n\
         - You're short-lived: you end with the ticket. Don't write handoffs."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: &str) -> NewBot {
        NewBot { name: name.into(), instructions: "Check the README weekly.".into(), agent: None }
    }

    #[test]
    fn a_bot_saved_before_side_threads_has_them_on_with_its_agents_default_model() {
        let old = r#"{"version":3,"id":"hubie","name":"Hubie","agent":"claude","thread":"t","created":0}"#;
        let bot: Bot = serde_json::from_str(old).unwrap();
        assert!(bot.side_threads);
        assert_eq!(bot.side_model, None);
        // Off is kept, and the model with it.
        let off = Bot { side_threads: false, side_model: Some("haiku".into()), ..bot };
        let again: Bot = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert_eq!(again, off);
    }

    #[test]
    fn the_side_thread_prompt_names_the_ticket_the_main_thread_and_the_hand_back() {
        let prompt = side_prompt("AH-7", "main-thread");
        for word in ["AH-7", "main-thread", "report_to_main", "repo_lock", "Never ask the user"] {
            assert!(prompt.contains(word), "{word}");
        }
    }

    #[test]
    fn bots_have_a_home_with_instructions_and_a_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().to_path_buf(), dir.path().join(".trash"));
        let bot = store.create(&new("Docs Keeper"), AgentKind::Claude, "t1".into(), 5).unwrap();
        assert_eq!(bot.id, "docs-keeper");
        assert_eq!(store.instructions(&bot.id), "Check the README weekly.");
        assert!(store.memory_index(&bot.id).0.starts_with("# Memory"));
        let again = store.create(&new("Docs keeper"), AgentKind::Claude, "t2".into(), 6).unwrap();
        assert_eq!(again.id, "docs-keeper-2");
        assert_eq!(
            store.list().iter().map(|bot| bot.id.as_str()).collect::<Vec<_>>(),
            ["docs-keeper", "docs-keeper-2"]
        );
        assert_eq!(store.get("docs-keeper"), Some(bot));
        assert_eq!(store.memory_files("docs-keeper"), [("MEMORY.md".to_owned(), 67)]);
    }

    #[test]
    fn memory_documents_open_and_save_only_inside_the_folder_and_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().to_path_buf(), dir.path().join(".trash"));
        let bot = store.create(&new("Keeper"), AgentKind::Claude, "t".into(), 0).unwrap();
        let original = store.memory_document(&bot.id, "MEMORY.md").unwrap();
        store.save_memory_document(&bot.id, "MEMORY.md", &original, "# Memory\n\n- one\n").unwrap();
        assert_eq!(store.memory_document(&bot.id, "MEMORY.md").unwrap(), "# Memory\n\n- one\n");
        // Changed on disk since it opened: refused.
        assert!(store.save_memory_document(&bot.id, "MEMORY.md", &original, "lost").is_err());
        std::fs::write(store.home(&bot.id).join("secret.md"), "no").unwrap();
        for name in ["../secret.md", "../instructions.md", "/etc/passwd", "", "missing.md"] {
            assert!(store.memory_document(&bot.id, name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_session_gives_way_after_150_000_context_tokens() {
        assert!(!needs_rollover(149_999, Some(0), 10));
        assert!(!needs_rollover(150_000, Some(0), 10));
        assert!(needs_rollover(150_001, Some(0), 10));
    }

    #[test]
    fn a_session_gives_way_when_it_is_a_week_old() {
        assert!(!needs_rollover(10, Some(0), ROLLOVER_AGE - 1));
        assert!(needs_rollover(10, Some(0), ROLLOVER_AGE));
        assert!(!needs_rollover(10, None, ROLLOVER_AGE * 5));
    }

    #[test]
    fn a_long_memory_is_cut_and_the_prompt_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().to_path_buf(), dir.path().join(".trash"));
        let bot = store.create(&new("Big"), AgentKind::Claude, "t".into(), 0).unwrap();
        std::fs::write(store.memory_dir(&bot.id).join("MEMORY.md"), "é".repeat(MEMORY_CAP)).unwrap();
        let (memory, cut) = store.memory_index(&bot.id);
        assert!(cut && memory.len() <= MEMORY_CAP);
        store.set_checkpoint(&bot.id, "Waiting on t3.").unwrap();
        let checkpoint = store.checkpoint(&bot.id);
        let prompt =
            bot_prompt(&bot, &store.instructions(&bot.id), &memory, cut, checkpoint.as_deref(), &store.home(&bot.id));
        assert!(prompt.ends_with("Waiting on t3."));
        assert!(
            prompt.contains("You are Big") && prompt.contains("Check the README weekly.") && prompt.contains("was cut")
        );
        assert!(prompt.contains("wait on you, not on the user") && prompt.contains("only real decisions"));
        assert!(prompt.contains("use thread_read without a thread"));
        assert!(prompt.contains("scripts/ in your home") && prompt.contains("agent-hub call --list"));
        assert!(prompt.contains("agent-hub notify") && prompt.contains("RunScript"));
        assert!(prompt.contains("Watch other tasks only when you need to act"));
        assert!(prompt.contains("name claude or codex, or leave the agent out to use the default"));
        assert!(prompt.contains("stop or pause work, do it with the tools, not messages"));
        // Context only: the tools describe themselves.
        assert!(!prompt.contains("task_") && !prompt.contains("at most"));
        // A session that gets the handoff as its first message doesn't get it twice.
        let prompt = bot_prompt(&bot, &store.instructions(&bot.id), &memory, cut, None, &store.home(&bot.id));
        assert!(!prompt.contains("Waiting on t3.") && !prompt.contains("left off"));
    }

    #[test]
    fn a_bot_without_a_purpose_or_instructions_is_told_to_write_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().to_path_buf(), dir.path().join(".trash"));
        let new = NewBot { name: "Blank".into(), ..NewBot::default() };
        let bot = store.create(&new, AgentKind::Claude, "t".into(), 0).unwrap();
        assert!(bot.purpose.is_empty() && store.instructions(&bot.id).is_empty());
        let prompt = bot_prompt(&bot, "", "", false, None, &store.home(&bot.id));
        assert!(!prompt.contains("Your purpose"));
        assert!(prompt.contains("instructions.md in your home is your own"));
        assert!(prompt.contains("write it once you know what you're for"));
        let prompt = bot_prompt(&bot, "Watch CI.", "", false, None, &store.home(&bot.id));
        assert!(prompt.contains("Watch CI.") && !prompt.contains("write it once"));
    }

    #[test]
    fn a_bot_made_from_a_chat_keeps_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().to_path_buf(), dir.path().join(".trash"));
        let bot = store.create(&new("Chatty"), AgentKind::Claude, "chat-7".into(), 1).unwrap();
        assert_eq!(bot.thread, "chat-7");
        assert_eq!(store.get(&bot.id).unwrap().thread, "chat-7");
        let hidden = became_bot_prompt("Chatty", &store.home(&bot.id), "Check the README weekly.");
        assert!(hidden.contains("you are now the bot Chatty") && hidden.contains("Write instructions.md"));
        assert!(hidden.contains(&store.home(&bot.id).display().to_string()) && hidden.contains("Check the README"));
        assert!(!became_bot_prompt("C", Path::new("/h"), " ").contains("Starting instructions"));
    }

    #[test]
    fn a_handoff_asks_for_the_memory_and_the_next_sessions_first_message() {
        assert!(HANDOFF_REQUEST.contains("memory files"));
        assert!(HANDOFF_REQUEST.contains("first message of your fresh session"));
        assert!(HANDOFF_REQUEST.contains("The user sees neither"));
        let prompt = handoff_prompt("  Waiting on t3; merge it when it's in review.\n");
        assert!(prompt.starts_with("Agent Hub: this is a fresh session."));
        assert!(prompt.contains("look things up in it with thread_read"));
        assert!(prompt.ends_with("# Handoff from your last session\n\nWaiting on t3; merge it when it's in review."));
    }

    #[test]
    fn a_bot_of_a_repo_becomes_the_apps_and_old_ones_load() {
        let dir = tempfile::tempdir().unwrap();
        let (bots, trash) = (dir.path().join("bots"), dir.path().join("trash"));
        let write = |id: &str, version: u64, extra: &str| {
            std::fs::create_dir_all(bots.join(id)).unwrap();
            let bot = format!(
                r#"{{"version":{version},"id":"{id}","name":"{id}","agent":"claude",{extra},"thread":"t","created":0}}"#
            );
            std::fs::write(bots.join(id).join("bot.json"), bot).unwrap();
        };
        write("repo", 1, r#""projects":["/work/a"]"#);
        write("chosen", 3, r#""access":{"chosen":["/work/a"]}"#);
        let hub = Arc::new(Hub::in_memory().unwrap());
        import(&hub, &bots, &trash, dir.path(), 0).unwrap();
        let store = BotStore::new(hub, bots.clone(), trash);
        assert_eq!(store.list().iter().map(|bot| bot.id.as_str()).collect::<Vec<_>>(), ["chosen", "repo"]);
        let prompt = |id: &str| bot_prompt(&store.get(id).unwrap(), "", "", false, None, Path::new("/home"));
        assert!(prompt("repo").contains("Keep the repos you look after in your memory"));
        assert!(!prompt("chosen").contains("/work/a"));
    }

    #[test]
    fn a_deleted_bot_waits_in_the_trash_and_comes_back_with_its_automations_paused() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().join("bots"), dir.path().join("trash"));
        let bot = store.create(&new("Keeper"), AgentKind::Claude, "t".into(), 0).unwrap();
        let automations = store.automations(&bot.id);
        let trigger = crate::automations::parse_trigger("every 30m", &jiff::tz::TimeZone::UTC).unwrap();
        let action = crate::automations::Action::Message { text: "Look".into() };
        automations.add("Check", trigger, action, None, 0).unwrap();
        store.set_checkpoint(&bot.id, "Halfway").unwrap();

        let deleted = store.delete(&bot.id, 100).unwrap();
        assert_eq!(deleted.deleted, Some(100));
        assert!(store.list().is_empty() && store.get(&bot.id).is_none());
        assert!(!store.home(&bot.id).exists());
        assert_eq!(store.deleted(200), std::slice::from_ref(&deleted));
        // Its id stays taken while it's in the trash.
        assert_eq!(store.create(&new("Keeper"), AgentKind::Claude, "t2".into(), 1).unwrap().id, "keeper-2");
        assert!(store.delete("missing", 100).is_err());

        let restored = store.restore(&bot.id).unwrap();
        assert_eq!(restored, Bot { deleted: None, ..bot.clone() });
        assert_eq!(store.deleted(200), []);
        assert_eq!(store.get(&bot.id), Some(restored));
        assert_eq!(store.checkpoint(&bot.id).as_deref(), Some("Halfway"));
        let automations = store.automations(&bot.id).list();
        assert_eq!(automations.len(), 1);
        assert!(!automations[0].enabled);
        assert!(store.restore(&bot.id).is_err());
    }

    #[test]
    fn a_deleted_bot_is_removed_after_thirty_days() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            BotStore::new(Arc::new(Hub::in_memory().unwrap()), dir.path().join("bots"), dir.path().join("trash"));
        let old = store.create(&new("Old"), AgentKind::Claude, "t1".into(), 0).unwrap();
        let recent = store.create(&new("Recent"), AgentKind::Claude, "t2".into(), 0).unwrap();
        let day = 24 * 60 * 60;
        store.delete(&old.id, 0).unwrap();
        store.delete(&recent.id, 10 * day).unwrap();
        assert_eq!(store.purge_expired(TRASH_DAYS * day - 1), Vec::<String>::new());
        assert_eq!(store.purge_expired(TRASH_DAYS * day), ["old"]);
        assert_eq!(store.deleted(TRASH_DAYS * day).iter().map(|bot| bot.id.as_str()).collect::<Vec<_>>(), ["recent"]);
        assert!(!dir.path().join("trash/old").exists() && dir.path().join("trash/recent").exists());
        // Its id is free again.
        assert_eq!(store.create(&new("Old"), AgentKind::Claude, "t3".into(), 0).unwrap().id, "old");
    }

    #[test]
    fn the_folders_are_imported_once_with_deleted_bots_automations_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (bots, trash) = (dir.path().join("bots"), dir.path().join("trash"));
        let bot = |id: &str, extra: &str| {
            format!(
                r#"{{"version":3,"id":"{id}","name":"{id}","agent":"claude","access":"all","thread":"t-{id}","created":0{extra}}}"#
            )
        };
        std::fs::create_dir_all(bots.join("keeper/memory")).unwrap();
        std::fs::write(bots.join("keeper/bot.json"), bot("keeper", "")).unwrap();
        std::fs::write(bots.join("keeper/instructions.md"), "Keep the docs.").unwrap();
        std::fs::write(
            bots.join("keeper/automations.json"),
            r#"{"version":1,"next":3,"items":[{"id":"a2","name":"Check","trigger":{"type":"every","minutes":30},"action":{"type":"message","text":"Look"},"runs":1,"last_run":50,"created":0}]}"#,
        )
        .unwrap();
        std::fs::write(
            bots.join("keeper/runs.jsonl"),
            "{\"version\":1}\n{\"at\":50,\"automation\":\"a2\",\"outcome\":\"Sent\"}\n",
        )
        .unwrap();
        // Deleted, and one moved to the trash without its stamp (the app stopped halfway).
        std::fs::create_dir_all(trash.join("old")).unwrap();
        std::fs::write(trash.join("old/bot.json"), bot("old", r#","deleted":10"#)).unwrap();
        std::fs::create_dir_all(trash.join("halfway")).unwrap();
        std::fs::write(trash.join("halfway/bot.json"), bot("halfway", "")).unwrap();
        let before = std::fs::read(bots.join("keeper/automations.json")).unwrap();

        let hub = Arc::new(Hub::in_memory().unwrap());
        import(&hub, &bots, &trash, dir.path(), 99).unwrap();
        let store = BotStore::new(hub.clone(), bots.clone(), trash.clone());
        assert_eq!(store.list().iter().map(|bot| bot.id.as_str()).collect::<Vec<_>>(), ["keeper"]);
        let deleted: Vec<_> = store.deleted(0).into_iter().map(|bot| (bot.id, bot.deleted)).collect();
        assert_eq!(deleted, [("halfway".to_owned(), Some(99)), ("old".to_owned(), Some(10))]);
        let automations = store.automations("keeper");
        assert_eq!(automations.list()[0].runs, 1);
        assert_eq!(automations.runs(5)[0].outcome, "Sent");
        // Its numbering goes on.
        let trigger = crate::automations::Trigger::Every { minutes: 5 };
        let action = crate::automations::Action::Message { text: "x".into() };
        assert_eq!(automations.add("Next", trigger, action, None, 0).unwrap().id, "a4");
        assert_eq!(store.instructions("keeper"), "Keep the docs.");
        assert_eq!(std::fs::read(bots.join("keeper/automations.json")).unwrap(), before);
        // Once.
        store.delete("keeper", 100).unwrap();
        import(&hub, &bots, &trash, dir.path(), 200).unwrap();
        assert!(store.get("keeper").is_none());

        // A newer bot.json stops it.
        let newer = dir.path().join("newer");
        std::fs::create_dir_all(newer.join("x")).unwrap();
        std::fs::write(newer.join("x/bot.json"), r#"{"version":4,"id":"x"}"#).unwrap();
        let fresh = Hub::in_memory().unwrap();
        assert!(matches!(import(&fresh, &newer, &trash, dir.path(), 0), Err(ImportError::Newer { found: 4, .. })));
    }
}
