//! Bots: agents with a standing role, a home folder and a memory, that plan
//! and hand out work as tasks.
//!
//! Each bot has a folder of its own under the app's data, never in a
//! repository: `bot.json` (its definition, versioned), `instructions.md`
//! (what it's for, in its own words to itself) and `memory/`, with
//! `MEMORY.md` as the index its sessions start with. A bot is the app's, not
//! a project's: its one long-running thread runs in its home (which the
//! thread store keys it by, as it would a project's, though it's never shown
//! as one), and it works in the projects its [`Access`] allows.
//!
//! Deleting a bot moves its folder to the trash (`settings::bots_trash_dir()`),
//! stamped with when, where it's kept [`TRASH_DAYS`] and can be restored
//! from; [`BotStore::purge_expired`] removes it after that.

use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use ar_agents::AgentKind;

use crate::durable::{self, Loaded};

const VERSION: u64 = 3;

/// Turns each version of `bot.json` into the next: the one at index `n` reads version `n`.
const MIGRATIONS: [durable::Migration; 3] = [
    // Version 1 only added the version.
    |mut value| {
        value["version"] = 1.into();
        value
    },
    // Version 2: bots are the app's, not a project's. The projects a bot had
    // become the ones it may work in; none (which meant none yet) becomes all.
    |mut value| {
        let projects = value.as_object_mut().and_then(|bot| bot.remove("projects"));
        let chosen = projects.filter(|projects| projects.as_array().is_some_and(|list| !list.is_empty()));
        value["access"] = match chosen {
            Some(projects) => serde_json::json!({ "chosen": projects }),
            None => serde_json::json!("all"),
        };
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
/// Tasks a bot may have running at once, unless it says otherwise.
pub const DEFAULT_WORKERS: usize = 3;
/// A bot's session gives way to a fresh one past this share of its context, in percent…
pub const ROLLOVER_PERCENT: u64 = 80;
/// …or after this long, in seconds.
pub const ROLLOVER_AGE: i64 = 7 * 24 * 60 * 60;

/// What a bot is asked before its session gives way to a fresh one.
pub const CHECKPOINT_REQUEST: &str = "Your session is about to start over fresh, from your instructions and your memory. \
     Before it does, update your memory with what you'll need to carry on: what you're working on, what you decided \
     and why, what you're waiting for. Then reply with a short note of where you are, for your next session.";

/// Whether a bot's session should give way to a fresh one: its context is
/// `used` of `max` tokens, and it started at `started` (Unix seconds).
pub fn needs_rollover(used: u64, max: u64, started: Option<i64>, now: i64) -> bool {
    let full = max > 0 && used.saturating_mul(100) >= max.saturating_mul(ROLLOVER_PERCENT);
    let old = started.is_some_and(|started| now - started >= ROLLOVER_AGE);
    full || old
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
    /// The projects it may work in.
    #[serde(default)]
    pub access: Access,
    /// Tasks it may have running at once.
    #[serde(default = "default_workers")]
    pub max_workers: usize,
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

impl Bot {
    /// When it leaves the trash for good, if it's deleted.
    pub fn purged_at(&self) -> Option<i64> {
        self.deleted.map(|deleted| deleted + TRASH_DAYS * 24 * 60 * 60)
    }
}

fn default_workers() -> usize {
    DEFAULT_WORKERS
}

/// A bot to make.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewBot {
    pub name: String,
    pub purpose: String,
    pub instructions: String,
    pub agent: Option<AgentKind>,
    pub access: Access,
}

/// The projects a bot may work in. It isn't any project's: it works from
/// its own home, and in these projects when its work takes it there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Every project, including ones added later.
    #[default]
    All,
    /// Only these.
    Chosen(Vec<PathBuf>),
}

impl Access {
    /// Whether it may work in `project`.
    pub fn allows(&self, project: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Chosen(projects) => projects.iter().any(|chosen| chosen == project),
        }
    }

    /// The projects it may work in, of the user's `projects`.
    pub fn projects(&self, projects: &[PathBuf]) -> Vec<PathBuf> {
        projects.iter().filter(|project| self.allows(project)).cloned().collect()
    }
}

/// The bots, one folder each.
#[derive(Debug, Clone)]
pub struct BotStore {
    dir: PathBuf,
    /// Where deleted bots' folders wait.
    trash: PathBuf,
}

/// Writes `bot.json` of `bot`'s folder in `dir`.
fn save_in(dir: &Path, bot: &Bot) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(bot).map_err(std::io::Error::other)?;
    durable::write_atomic(&dir.join(&bot.id).join("bot.json"), &json)
}

/// The bots with a folder in `dir`.
fn read_bots(dir: &Path) -> Vec<Bot> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| match durable::read_versioned::<Bot>(&entry.path().join("bot.json"), &MIGRATIONS) {
            Loaded::Read(bot) if entry.file_name().to_str() == Some(bot.id.as_str()) => Some(bot),
            Loaded::Read(_) | Loaded::Missing => None,
            Loaded::SetAside(path) => {
                tracing::warn!("Couldn't read a bot and kept it as {}", path.display());
                None
            }
        })
        .collect()
}

impl BotStore {
    /// The bots kept in `dir`, and deleted to `trash` (`settings::bots_dir()`
    /// and `settings::bots_trash_dir()` for the app's own).
    pub fn new(dir: PathBuf, trash: PathBuf) -> Self {
        Self { dir, trash }
    }

    /// Every bot, by name.
    pub fn list(&self) -> Vec<Bot> {
        let mut bots: Vec<Bot> = read_bots(&self.dir).into_iter().filter(|bot| bot.deleted.is_none()).collect();
        bots.sort_by_key(|bot| (bot.name.to_lowercase(), bot.id.clone()));
        bots
    }

    /// The deleted bots in the trash, the last deleted first. One whose
    /// deletion wasn't stamped (the app stopped halfway) counts as deleted `now`.
    pub fn deleted(&self, now: i64) -> Vec<Bot> {
        let mut bots = read_bots(&self.trash);
        for bot in bots.iter_mut().filter(|bot| bot.deleted.is_none()) {
            bot.deleted = Some(now);
            if let Err(err) = save_in(&self.trash, bot) {
                tracing::warn!("Couldn't stamp the deleted bot {}: {err}", bot.id);
            }
        }
        bots.sort_by_key(|bot| (std::cmp::Reverse(bot.deleted), bot.id.clone()));
        bots
    }

    /// Deletes the bot `id`: its folder (instructions, memory, automations)
    /// moves to the trash, stamped `now`. Its threads and tasks are kept
    /// elsewhere and stay.
    pub fn delete(&self, id: &str, now: i64) -> std::io::Result<Bot> {
        let mut bot = self.get(id).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "No such bot"))?;
        let trashed = self.trash.join(id);
        if trashed.exists() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "A deleted bot has its id"));
        }
        std::fs::create_dir_all(&self.trash)?;
        std::fs::rename(self.home(id), &trashed)?;
        bot.deleted = Some(now);
        save_in(&self.trash, &bot)?;
        Ok(bot)
    }

    /// Brings the deleted bot `id` back from the trash, with its home, its
    /// automations paused.
    pub fn restore(&self, id: &str) -> std::io::Result<Bot> {
        let trashed = self.trash.join(id);
        let mut bot = match durable::read_versioned::<Bot>(&trashed.join("bot.json"), &MIGRATIONS) {
            Loaded::Read(bot) if bot.id == id => bot,
            _ => return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "No such deleted bot")),
        };
        if self.home(id).exists() {
            return Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "Another bot has its id"));
        }
        std::fs::create_dir_all(&self.dir)?;
        std::fs::rename(&trashed, self.home(id))?;
        bot.deleted = None;
        self.save(&bot)?;
        crate::automations::store_of(&self.home(id)).pause_all()?;
        Ok(bot)
    }

    /// Removes the deleted bots kept past [`TRASH_DAYS`]; their ids.
    pub fn purge_expired(&self, now: i64) -> Vec<String> {
        self.deleted(now)
            .into_iter()
            .filter(|bot| bot.purged_at().is_some_and(|at| at <= now))
            .filter_map(|bot| match std::fs::remove_dir_all(self.trash.join(&bot.id)) {
                Ok(()) => Some(bot.id),
                Err(err) => {
                    tracing::warn!("Couldn't remove the deleted bot {}: {err}", bot.id);
                    None
                }
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<Bot> {
        self.list().into_iter().find(|bot| bot.id == id)
    }

    /// Makes a bot: its folder, instructions and an empty memory index.
    pub fn create(&self, new: &NewBot, agent: AgentKind, thread: String, now: i64) -> std::io::Result<Bot> {
        let id = self.free_id(&new.name);
        let bot = Bot {
            version: VERSION,
            id,
            name: new.name.trim().to_owned(),
            purpose: new.purpose.trim().to_owned(),
            agent,
            model: None,
            effort: None,
            access: new.access.clone(),
            max_workers: DEFAULT_WORKERS,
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
        self.save(&bot)?;
        Ok(bot)
    }

    pub fn save(&self, bot: &Bot) -> std::io::Result<()> {
        save_in(&self.dir, bot)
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

    /// Where the bot's last session left off, in its own words.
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
        (1..=10_000)
            .map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") })
            .find(|id| !self.home(id).exists() && !self.trash.join(id).exists())
            .unwrap_or(base)
    }
}

/// What a bot's sessions start with, after the app's own context: who it
/// is, its instructions, its memory index, and how it works.
pub fn bot_prompt(
    bot: &Bot,
    instructions: &str,
    memory: &str,
    memory_cut: bool,
    checkpoint: Option<&str>,
    home: &Path,
) -> String {
    let mut text = format!(
        "You are {name}, a bot in Agent Hub: a standing agent with a role, a memory and the projects it looks after.",
        name = bot.name
    );
    if !bot.purpose.is_empty() {
        let _ = write!(text, "\nYour purpose: {}", bot.purpose);
    }
    let _ = write!(
        text,
        "\n\nYou work from your home folder, {home}, not from a project. You don't change projects yourself: \
         you plan the work, hand it out to agents in the projects it's for, follow it and look at what comes \
         back. You may work in {projects}.",
        home = home.display(),
        projects = match &bot.access {
            Access::All => "every project in Agent Hub".to_owned(),
            Access::Chosen(projects) if projects.is_empty() => "no project yet".to_owned(),
            Access::Chosen(projects) => {
                projects.iter().map(|project| project.display().to_string()).collect::<Vec<_>>().join(", ")
            }
        },
    );
    text.push_str(
        "\n\nYour memory is the folder memory/ in your home. MEMORY.md is its index, one short line per memory \
         linking to a file beside it; keep it short. Write down what you'll need in a later session, since your \
         sessions start fresh from time to time.",
    );
    if !instructions.trim().is_empty() {
        text.push_str("\n\n# Your instructions\n\n");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: &str) -> NewBot {
        NewBot {
            name: name.into(),
            purpose: "Keeps the docs right".into(),
            instructions: "Check the README weekly.".into(),
            agent: None,
            access: Access::Chosen(vec![PathBuf::from("/p")]),
        }
    }

    #[test]
    fn bots_have_a_home_with_instructions_and_a_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().to_path_buf(), dir.path().join(".trash"));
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
        let store = BotStore::new(dir.path().to_path_buf(), dir.path().join(".trash"));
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
    fn a_session_gives_way_when_its_context_is_full_or_it_is_old() {
        assert!(!needs_rollover(790, 1000, Some(0), 10));
        assert!(needs_rollover(800, 1000, Some(0), 10));
        assert!(!needs_rollover(10, 0, None, 10));
        assert!(needs_rollover(10, 1000, Some(0), ROLLOVER_AGE));
        assert!(!needs_rollover(10, 1000, None, ROLLOVER_AGE * 5));
    }

    #[test]
    fn a_long_memory_is_cut_and_the_prompt_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().to_path_buf(), dir.path().join(".trash"));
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
        // Context only: the tools describe themselves.
        assert!(!prompt.contains("task_") && !prompt.contains("at most"));
    }

    #[test]
    fn a_bot_of_a_project_becomes_the_apps_with_access_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().to_path_buf(), dir.path().join(".trash"));
        let write = |id: &str, projects: &str| {
            std::fs::create_dir_all(dir.path().join(id)).unwrap();
            let bot = format!(
                r#"{{"version":1,"id":"{id}","name":"{id}","agent":"claude","projects":{projects},"thread":"t","created":0}}"#
            );
            std::fs::write(dir.path().join(id).join("bot.json"), bot).unwrap();
        };
        write("kept", r#"["/work/a"]"#);
        write("open", "[]");
        let kept = store.get("kept").unwrap();
        assert_eq!(kept.access, Access::Chosen(vec![PathBuf::from("/work/a")]));
        assert!(kept.access.allows(Path::new("/work/a")) && !kept.access.allows(Path::new("/work/b")));
        let open = store.get("open").unwrap();
        assert_eq!(open.access, Access::All);
        let all = [PathBuf::from("/work/a"), PathBuf::from("/work/b")];
        assert_eq!(open.access.projects(&all), all);
    }

    #[test]
    fn a_deleted_bot_waits_in_the_trash_and_comes_back_with_its_automations_paused() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().join("bots"), dir.path().join("trash"));
        let bot = store.create(&new("Keeper"), AgentKind::Claude, "t".into(), 0).unwrap();
        let automations = crate::automations::store_of(&store.home(&bot.id));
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
        let automations = crate::automations::store_of(&store.home(&bot.id)).list();
        assert_eq!(automations.len(), 1);
        assert!(!automations[0].enabled);
        assert!(store.restore(&bot.id).is_err());
    }

    #[test]
    fn a_deleted_bot_is_removed_after_thirty_days() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().join("bots"), dir.path().join("trash"));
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
    fn a_bot_moved_to_the_trash_without_its_stamp_counts_as_deleted_when_found() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path().join("bots"), dir.path().join("trash"));
        let bot = store.create(&new("Halfway"), AgentKind::Claude, "t".into(), 0).unwrap();
        std::fs::create_dir_all(dir.path().join("trash")).unwrap();
        std::fs::rename(store.home(&bot.id), dir.path().join("trash").join(&bot.id)).unwrap();
        assert_eq!(store.deleted(50)[0].deleted, Some(50));
        assert_eq!(store.deleted(80)[0].deleted, Some(50));
    }
}
