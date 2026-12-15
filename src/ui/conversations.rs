//! The Conversations list: the bots first, then the operator's chats across
//! every repo, most recent first. Each section's heading has a + that starts
//! one more.

use std::{
    cell::Cell,
    cmp::Reverse,
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, MouseButton, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::{
    ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, tooltip::Tooltip, v_flex, v_virtual_list,
};

use super::board::{Rail, status_icon};
use super::sidebar::{chevron, path_name};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::chat::activity_orb;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_orbs::{OrbSize, OrbState};
use ar_repo::worktree::Removal;
use ar_store::bots::Bot;
use ar_store::threads::{Participant, Participants, Pause, ThreadMeta, ThreadState, TitleSource, relative_time};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::{Assignee, TaskId, Tasks, ThreadRef};

/// Which threads the list of chats shows: chats the
/// operator started, not the threads tasks run in (done or trashed ones too)
/// nor bots' homes. Holds the threads left out; thread IDs are unique across
/// repos.
pub(super) struct UserChats<'a>(HashSet<&'a str>);

impl<'a> UserChats<'a> {
    fn new(tasks: &'a Tasks, bot_homes: impl Iterator<Item = &'a str>) -> Self {
        Self(bot_homes.chain(tasks.executing_threads().map(|thread| thread.id.as_str())).collect())
    }

    /// Whether thread `id` is one. A thread without participants yet (kept
    /// from before them and not migrated) counts as the operator's, as it
    /// does for whom its agent asks.
    pub(super) fn contains(&self, id: &str, participants: &Participants) -> bool {
        !matches!(participants.starter(), Some(Participant::Bot(_))) && !self.0.contains(id)
    }
}

/// How many ended side threads show under a bot, the last ended.
const ENDED_SIDES_SHOWN: usize = 3;

/// A row of the list. Only rows in the scroll viewport build widgets.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    /// A section's name, with its + for a new one.
    Heading(Heading),
    /// A bot, by id: it opens the bot's conversation.
    Bot(String),
    /// A thread one of a bot's tasks runs in, under the bot.
    Worker {
        bot: String,
        thread: ThreadRef,
        task: TaskId,
    },
    /// One of a bot's side threads, for a ticket, under the bot.
    Side {
        bot: String,
        thread: ThreadRef,
        task: TaskId,
        ended: bool,
    },
    /// The new chat being written, not sent yet.
    Draft,
    Chat(ChatAt),
}

/// The list's sections, shown even while empty for their +.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heading {
    Bots,
    Chats,
}

impl Heading {
    fn name(self) -> &'static str {
        match self {
            Self::Bots => "Bots",
            Self::Chats => "Chats",
        }
    }

    /// Its +'s tooltip, and its accessible name: apart from the new chat's
    /// row and the new bot's form, which say "New chat" and "New bot".
    fn new_labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Bots => ("New bot", "Add a bot"),
            Self::Chats => ("New chat", "Start a chat"),
        }
    }
}

/// A chat: its repo and its place in the repo's threads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatAt {
    repo: PathBuf,
    index: usize,
    done: bool,
}

impl Row {
    fn height(&self, cx: &App) -> Pixels {
        match self {
            Self::Chat(_) => Text::Sm.px(cx) * 1.5 + Text::Xs.px(cx) * 1.5 + px(12.),
            Self::Heading(_) => px(30.),
            Self::Bot(_) | Self::Draft => px(36.),
            Self::Worker { .. } | Self::Side { .. } => px(32.),
        }
    }
}

/// A chat as the list orders it.
#[derive(Debug, Clone)]
struct ChatKey {
    at: ChatAt,
    id: String,
    updated: i64,
    finished: i64,
}

/// A bot as the list shows it, with its task threads.
#[derive(Debug, Clone)]
struct BotKey {
    id: String,
    workers: Vec<(ThreadRef, TaskId)>,
    /// Its side threads: the thread, its ticket, and whether the ticket ended.
    sides: Vec<(ThreadRef, TaskId, bool)>,
}

/// What shapes the list besides its items.
struct Listing<'a> {
    /// Whether a new chat is being written, shown at the top of the chats.
    draft: bool,
    expanded: &'a BTreeSet<SidebarGroup>,
}

/// The chats under way, most recent first across repos, and the done ones,
/// most recently finished first.
fn sort_chats(chats: Vec<ChatKey>) -> (Vec<ChatKey>, Vec<ChatKey>) {
    let (mut done, mut active): (Vec<_>, Vec<_>) = chats.into_iter().partition(|chat| chat.at.done);
    active.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
    done.sort_by_key(|chat| (Reverse(chat.finished), chat.id.clone()));
    (active, done)
}

/// The list's rows: the bots, each with its task threads while it's opened,
/// then the chats.
fn list_rows(bots: Vec<BotKey>, chats: Vec<ChatKey>, listing: &Listing<'_>) -> Vec<Row> {
    let mut rows = vec![Row::Heading(Heading::Bots)];
    for bot in bots {
        let open = listing.expanded.contains(&SidebarGroup::Bot(bot.id.clone()));
        rows.push(Row::Bot(bot.id.clone()));
        if open {
            rows.extend(bot.workers.into_iter().map(|(thread, task)| Row::Worker {
                bot: bot.id.clone(),
                thread,
                task,
            }));
            rows.extend(bot.sides.into_iter().map(|(thread, task, ended)| Row::Side {
                bot: bot.id.clone(),
                thread,
                task,
                ended,
            }));
        }
    }
    rows.push(Row::Heading(Heading::Chats));
    if listing.draft {
        rows.push(Row::Draft);
    }
    let (active, _) = sort_chats(chats);
    rows.extend(active.into_iter().map(|chat| Row::Chat(chat.at)));
    rows
}

#[derive(Clone, PartialEq, Eq)]
struct Checkout {
    folder: Option<PathBuf>,
    branch: Option<String>,
}

impl Checkout {
    /// A worktree's folder, with its branch when that's named otherwise.
    fn label(&self) -> String {
        match (&self.folder, &self.branch) {
            (Some(folder), Some(branch)) if folder.file_name().is_none_or(|name| name != branch.as_str()) => {
                format!("{} · {branch}", path_name(folder))
            }
            (_, Some(branch)) => branch.clone(),
            (Some(folder), None) => path_name(folder),
            (None, None) => String::new(),
        }
    }
}

fn open_thread_item(workspace: Entity<WorkspaceView>, repo: PathBuf, id: String) -> PopupMenuItem {
    PopupMenuItem::new("Open").on_click(move |_, window, cx| {
        workspace.update(cx, |this, cx| this.open_thread(&repo, &id, window, cx));
    })
}

fn copy_id_item(id: String) -> PopupMenuItem {
    PopupMenuItem::new("Copy chat ID").icon(icon(IconName::Copy, IconSize::Sm)).on_click(move |_, window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
        window.push_notification(Notification::success("Copied chat ID"), cx);
    })
}

/// A chat's name being edited in place in its row.
pub(super) struct ChatRenaming {
    id: String,
    repo: PathBuf,
    /// The name it had, to tell a change.
    was: String,
    input: Entity<InputState>,
    _events: Subscription,
}

fn rename_chat_item(workspace: Entity<WorkspaceView>, repo: PathBuf, id: String, title: String) -> PopupMenuItem {
    PopupMenuItem::new("Rename").icon(icon(IconName::Pencil, IconSize::Sm)).on_click(move |_, window, cx| {
        let (workspace, repo, id, title) = (workspace.clone(), repo.clone(), id.clone(), title.clone());
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |this, cx| this.start_chat_rename(repo, id, title, window, cx));
        });
    })
}

fn with_delete_chat(
    menu: PopupMenu,
    workspace: Entity<WorkspaceView>,
    thread: ThreadRef,
    can_delete: bool,
) -> PopupMenu {
    menu.when(can_delete, |menu| {
        menu.separator().item(PopupMenuItem::new("Delete").icon(icon(IconName::Trash, IconSize::Sm)).danger().on_click(
            move |_, window, cx| {
                let (workspace, thread) = (workspace.clone(), thread.clone());
                window.defer(cx, move |window, cx| {
                    workspace.update(cx, |this, cx| this.confirm_chat_delete(thread, window, cx));
                });
            },
        ))
    })
}

fn add_worktree_action(
    workspace: Entity<WorkspaceView>,
    thread: ThreadRef,
    folder: PathBuf,
    can_delete: bool,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) {
    // Whether it could go, as the git connector last read the folder; read again now.
    let checked = folder.clone();
    let hub = crate::data::database().clone();
    crate::data::apply(ar_data::Actor::App, ar_store::git_data::GitAction::Ask { folder: folder.clone() }, cx);
    cx.spawn_in(window, async move |menu, cx| {
        let state =
            cx.background_spawn(async move { hub.read(|read| ar_store::git_data::state(read, &checked)) }).await;
        let removal = state.ok().flatten().and_then(|state| state.removal);
        if let Some(Removal::Safe(landed)) = removal {
            let _ = menu.update_in(cx, |menu, window, cx| {
                menu.rebuild(window, cx, |menu, _, _| {
                    let (repo, id) = (thread.repo.clone(), thread.id.clone());
                    let view = workspace.clone();
                    let menu = menu.item(open_thread_item(workspace.clone(), repo.clone(), id.clone())).item(
                        PopupMenuItem::new("Remove worktree").on_click(move |_, _, cx| {
                            workspace.update(cx, |this, cx| {
                                if let Some(runner) = this.load_runner(&repo, &id, cx) {
                                    runner.update(cx, |runner, cx| {
                                        runner.remove_checked_worktree(&folder, landed.clone(), cx);
                                    });
                                }
                            });
                        }),
                    );
                    with_delete_chat(menu, view, thread, can_delete)
                });
            });
        }
    })
    .detach();
}

impl WorkspaceView {
    /// Starts editing the name `title` of chat `id` in its row.
    fn start_chat_rename(
        &mut self,
        repo: PathBuf,
        id: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(title.clone(), window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_chat_rename(cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.renaming_chat = Some(ChatRenaming { id, repo, was: title, input, _events: events });
        cx.notify();
    }

    /// Saves the name typed, as a person's. An empty one, or none changed, leaves the name it was.
    fn commit_chat_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming_chat.take() else { return };
        let name = renaming.input.read(cx).value().trim().to_owned();
        if !name.is_empty()
            && name != renaming.was
            && let Err(err) = self.rename_thread(&renaming.repo, &renaming.id, &name, TitleSource::Person, cx)
        {
            tracing::error!("Could not rename the chat: {err}");
        }
        cx.notify();
    }

    fn cancel_chat_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming_chat.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn confirm_chat_delete(&self, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_delete_chat(&thread) {
            return;
        }
        let folder = self.chat_delete_folder(&thread, cx);
        let Some(folder) = folder else {
            show_chat_delete_dialog(thread, None, None, window, cx);
            return;
        };
        let hub = crate::data::database().clone();
        let repos = self.workspace.repos().to_vec();
        cx.spawn_in(window, async move |this, cx| {
            let id = thread.id.clone();
            let (worktree, note) = cx
                .background_spawn(async move {
                    let shared = repos.contains(&folder)
                        || hub.read(ar_store::thread_data::all).map_or(true, |threads| {
                            threads
                                .iter()
                                .any(|other| other.meta.id != id && other.meta.workspace.as_ref() == Some(&folder))
                        });
                    if !folder.exists() {
                        (None, None)
                    } else if shared {
                        (None, Some("The worktree is also in use elsewhere and will stay."))
                    } else if ar_repo::worktree::can_remove_for_deleted_chat(&folder) {
                        (Some(folder), Some("The clean worktree will be removed. Its branch will stay."))
                    } else {
                        (None, Some("The worktree will stay to keep any uncommitted changes or detached commits."))
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.can_delete_chat(&thread) {
                    show_chat_delete_dialog(thread, worktree, note, window, cx);
                }
            });
        })
        .detach();
    }

    fn chat_delete_folder(&self, thread: &ThreadRef, cx: &App) -> Option<PathBuf> {
        // A chat with no repo has its own folder, not a worktree.
        if thread.repo == self.workspace.no_repo() {
            return None;
        }
        let meta = self.workspace.thread(&thread.repo, &thread.id)?;
        self.thread_checkout(&thread.repo, meta, cx).folder.filter(|folder| *folder != thread.repo)
    }

    pub(super) fn user_chats(&self) -> UserChats<'_> {
        let homes = self.bots.iter().chain(&self.deleted_bots).map(|bot| bot.thread.as_str());
        UserChats::new(self.tasks.tasks(), homes)
    }

    /// Where `thread` stands now: its runner's state when it's loaded, which
    /// knows what its agent is doing; else as saved, a usage pause holding only
    /// while its agent's usage says the limit does. Every display of a
    /// thread's state reads it here.
    pub(crate) fn thread_state(&self, thread: &ThreadMeta, cx: &App) -> ThreadState {
        if let Some(runner) = self.runners.get(&thread.id) {
            return runner.read(cx).state();
        }
        let since = thread.paused.as_ref().map_or(i64::MIN, |pause| pause.since);
        let now = now();
        let limited = crate::usage::UsageBook::global(cx).and_then(|book| {
            let book = book.read(cx);
            book.status(thread.agent).filter(|status| status.read_at > since).map(|status| status.is_limited(now))
        });
        thread.state_now(limited, now)
    }

    /// The operator's chats, across repos.
    fn chat_keys(&self, cx: &App) -> Vec<ChatKey> {
        let user_chats = self.user_chats();
        let mut keys = Vec::new();
        for repo in self.workspace.chat_repos() {
            for (index, thread) in self.workspace.threads(repo).iter().enumerate() {
                if !user_chats.contains(&thread.id, &thread.participants) {
                    continue;
                }
                let done = self.thread_state(thread, cx) == ThreadState::Done;
                keys.push(ChatKey {
                    at: ChatAt { repo: repo.to_path_buf(), index, done },
                    id: thread.id.clone(),
                    updated: thread.updated,
                    finished: thread.finished_at(),
                });
            }
        }
        keys
    }

    /// The active chats in sidebar order, for the keys that step through them.
    pub(super) fn chat_order(&self, cx: &App) -> Vec<(PathBuf, String)> {
        let (active, _) = sort_chats(self.chat_keys(cx));
        active.into_iter().map(|chat| (chat.at.repo, chat.id)).collect()
    }

    pub(super) fn done_conversations(&self, cx: &App) -> Vec<(ThreadRef, String)> {
        let (_, done) = sort_chats(self.chat_keys(cx));
        done.into_iter()
            .filter_map(|chat| {
                let title = self.workspace.threads(&chat.at.repo).get(chat.at.index)?.title.clone();
                Some((ThreadRef { repo: chat.at.repo, id: chat.id }, title))
            })
            .collect()
    }

    /// What a bot says it's at, in its row's tooltip:
    /// what it asks the operator (`asks`), first.
    fn bot_status(&self, bot: &Bot, asks: Option<String>, cx: &App) -> String {
        let home = self.bot_store.home(&bot.id);
        if let Some(asks) = asks {
            asks
        } else if self.runners.get(&bot.thread).is_some_and(|runner| runner.read(cx).is_busy()) {
            "Working".into()
        } else if let Some(meta) = self.workspace.thread(&home, &bot.thread) {
            format!("Active {}", relative_time(now(), meta.updated))
        } else {
            "No activity yet".into()
        }
    }

    /// What holds thread `id`, if something does: its agent's usage limit, or
    /// someone's pause, as its runner has it when it's loaded, else as saved.
    pub(crate) fn thread_pause(&self, meta: Option<&ThreadMeta>, id: &str, cx: &App) -> Option<Pause> {
        match self.runners.get(id) {
            Some(runner) => runner.read(cx).pause().cloned(),
            None => meta.and_then(|meta| meta.paused.clone()),
        }
    }

    /// When the usage limit holding thread `id` lets it go on, if one does and says when.
    pub(super) fn paused_until(&self, meta: Option<&ThreadMeta>, id: &str, cx: &App) -> Option<i64> {
        // A loaded thread's pause is its runner's, which ends it; the saved one may be past.
        let pause = match self.runners.get(id) {
            Some(runner) => runner.read(cx).pause(),
            None => meta.and_then(|meta| meta.paused.as_ref()),
        };
        pause.and_then(|pause| pause.until).filter(|until| *until > now())
    }

    /// What bot `bot` and its task threads are at, for its row's mark.
    fn bot_activity(
        &self,
        bot: &Bot,
        workers: &[(ThreadRef, TaskId, String)],
        sides: &[(ThreadRef, TaskId, bool)],
        cx: &App,
    ) -> BotActivity {
        let home = self.bot_store.home(&bot.id);
        let threads = std::iter::once((home.as_path(), bot.thread.as_str()))
            .chain(workers.iter().map(|(thread, _, _)| (thread.repo.as_path(), thread.id.as_str())))
            .chain(
                sides
                    .iter()
                    .filter(|(_, _, ended)| !ended)
                    .map(|(thread, _, _)| (thread.repo.as_path(), thread.id.as_str())),
            );
        let mut activity = BotActivity { asks: self.bot_asks(bot, cx), ..BotActivity::default() };
        let mut resumes = None::<i64>;
        for (index, (repo, id)) in threads.enumerate() {
            let meta = self.workspace.thread(repo, id);
            let state = match self.runners.get(id) {
                Some(runner) => Some(runner.read(cx).state()),
                None => meta.map(|meta| self.thread_state(meta, cx)),
            };
            activity.unread |= self.thread_unread_for_user(repo, id, cx);
            match state {
                Some(ThreadState::Running) if index == 0 => activity.working = true,
                Some(ThreadState::Running) => activity.tasks_working += 1,
                Some(ThreadState::Paused) => {
                    activity.paused = true;
                    if let Some(until) = self.paused_until(meta, id, cx) {
                        resumes = Some(resumes.map_or(until, |first| first.min(until)));
                    }
                }
                _ => {}
            }
        }
        activity.resumes = resumes.map(|until| crate::usage::clock_time(until, now()));
        activity
    }

    /// The threads a bot's open tasks run in, once each: a finished task's
    /// thread leaves the list, which is for following work still going on.
    /// Only the tasks assigned to the bot: a task it made for another bot runs
    /// under that bot, and shows there alone.
    fn bot_workers(&self, bot: &Bot) -> Vec<(ThreadRef, TaskId, String)> {
        let mut seen = HashSet::new();
        let assignee = Assignee::Bot { id: bot.id.clone() };
        self.bot_tasks(bot)
            .into_iter()
            .filter(|task| task.is_open() && task.works_for() == assignee)
            .filter_map(|task| {
                let thread = task.threads.executing.clone()?;
                if !seen.insert((thread.repo.clone(), thread.id.clone())) {
                    return None;
                }
                let title = self
                    .workspace
                    .thread(&thread.repo, &thread.id)
                    .map_or(task.title.clone(), |meta| meta.title.clone());
                Some((thread, task.id, title))
            })
            .collect()
    }

    /// The bot's side threads, those of tickets under way first (the latest first), then the few
    /// last ended ones, which stay readable.
    fn bot_sides(&self, bot: &Bot) -> Vec<(ThreadRef, TaskId, bool)> {
        let home = self.bot_store.home(&bot.id);
        let sides = ar_store::bot_side::of_bot(&self.side_threads, &bot.id);
        let of = |ended: bool| {
            sides
                .iter()
                .filter(move |side| side.ended.is_some() == ended)
                .filter_map(|side| {
                    Some((
                        ThreadRef { repo: home.clone(), id: side.thread.clone() },
                        TaskId::named(&side.ticket)?,
                        ended,
                    ))
                })
                .collect::<Vec<_>>()
        };
        let mut rows = of(false);
        rows.extend(of(true).into_iter().take(ENDED_SIDES_SHOWN));
        rows
    }

    fn bot_keys(&self) -> Vec<BotKey> {
        self.bots
            .iter()
            .map(|bot| {
                let workers = self.bot_workers(bot).into_iter().map(|(thread, task, _)| (thread, task)).collect();
                BotKey { id: bot.id.clone(), workers, sides: self.bot_sides(bot) }
            })
            .collect()
    }

    fn thread_checkout(&self, repo: &Path, thread: &ThreadMeta, cx: &App) -> Checkout {
        let saved = || Checkout { folder: thread.workspace.clone(), branch: thread.branch.clone() };
        if let Some(runner) = self.runners.get(&thread.id) {
            let folder = runner.read(cx).folder().read(cx);
            Checkout {
                folder: (folder.path() != repo).then(|| folder.path().to_path_buf()),
                branch: folder.info.branch.clone().or_else(|| thread.branch.clone()),
            }
        } else {
            saved()
        }
    }

    /// Where a chat of `repo` works, unless that's the repo's own folder on
    /// its base branch: its worktree, or its branch.
    fn checkout_label(&self, repo: &Path, checkout: Checkout, cx: &App) -> Option<String> {
        if checkout.folder.is_some() {
            return Some(checkout.label());
        }
        let base = self.folders.get(repo).and_then(|folder| folder.read(cx).info.base_branch.clone());
        checkout.branch.filter(|branch| match &base {
            Some(base) => branch != base,
            None => branch != "main" && branch != "master",
        })
    }

    /// The repo of a chat, with its branch or worktree when it isn't the default.
    /// The repo a chat of `repo` works in, and where in it; none for a chat with no repo.
    fn repo_label(&self, repo: &Path, checkout: Checkout, cx: &App) -> Option<String> {
        if repo == self.workspace.no_repo() {
            return None;
        }
        let name = path_name(repo);
        Some(match self.checkout_label(repo, checkout, cx) {
            Some(checkout) => format!("{name} · {checkout}"),
            None => name,
        })
    }

    /// The open chat's repo and checkout, while it's a new one not sent yet.
    fn new_chat_place(&self, cx: &App) -> Option<(PathBuf, Checkout)> {
        let repo = self.workspace.active()?;
        let chat = self.open_chat(repo)?;
        let runner = chat.read(cx).runner().read(cx);
        // A thread with no message yet; one emptied by editing its only message keeps its row.
        if runner.meta(cx).is_some() || self.workspace.thread(repo, runner.id()).is_some() {
            return None;
        }
        let folder = runner.folder().read(cx);
        let checkout = Checkout {
            folder: (folder.path() != repo).then(|| folder.path().to_path_buf()),
            branch: folder.info.branch.clone(),
        };
        Some((repo.to_path_buf(), checkout))
    }

    /// The bots, then the chats.
    pub(super) fn render_conversations(&self, cx: &mut Context<Self>) -> AnyElement {
        let listing = Listing {
            draft: !self.sidebar.history_open && !self.bot_side() && self.new_chat_place(cx).is_some(),
            expanded: &self.sidebar.expanded,
        };
        let rows = list_rows(self.bot_keys(), self.chat_keys(cx), &listing);
        let sizes = Rc::new(rows.iter().map(|row| size(px(0.), row.height(cx))).collect());
        let scroll = self.sidebar_scroll[&Rail::Conversations].clone().into();
        v_virtual_list(cx.entity(), "conversations", sizes, move |this, range, _, cx| {
            rows[range].iter().map(|row| div().w_full().h(row.height(cx)).child(this.render_row(row, cx))).collect()
        })
        .track_scroll(&scroll)
        .size_full()
        .min_h_0()
        .into_any_element()
    }

    fn render_row(&self, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        match row {
            Row::Heading(heading) => Self::render_heading(*heading, cx),
            Row::Bot(id) => self
                .bots
                .iter()
                .find(|bot| bot.id == *id)
                .map_or_else(|| div().into_any_element(), |bot| self.render_bot_row(bot, cx)),
            Row::Worker { bot, thread, task } => self.render_worker_row(bot, thread, *task, cx),
            Row::Side { bot, thread, task, ended } => self.render_side_row(bot, thread, *task, *ended, cx),
            Row::Draft => self.render_draft_row(cx),
            Row::Chat(at) => {
                let Some(thread) = self.workspace.threads(&at.repo).get(at.index) else {
                    return div().into_any_element();
                };
                self.render_chat_row(&at.repo, thread, cx)
            }
        }
    }

    /// A section's name, and its + at the right end.
    fn render_heading(heading: Heading, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (tooltip, label) = heading.new_labels();
        h_flex()
            .h_full()
            .pl_3()
            .pr_1()
            .pt_1()
            .text(Text::Xs, cx)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(div().flex_1().min_w_0().child(heading.name()))
            .child(
                Button::new(SharedString::from(format!("new-{}", heading.name().to_lowercase())))
                    .icon(icon(IconName::Plus, IconSize::Sm))
                    .ghost()
                    .small()
                    .accessibility_label(label)
                    .tooltip(tooltip)
                    .on_click(cx.listener(move |this, _, window, cx| match heading {
                        Heading::Bots => this.open_bot_form(window, cx),
                        Heading::Chats => this.new_chat(window, cx),
                    })),
            )
            .into_any_element()
    }

    fn render_bot_row(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let workers = self.bot_workers(bot);
        let sides = self.bot_sides(bot);
        let activity = self.bot_activity(bot, &workers, &sides, cx);
        let status = self.bot_status(bot, activity.asks.clone(), cx);
        let mark = BotMark::of(activity).render(&bot.id, cx);
        let group = SidebarGroup::Bot(bot.id.clone());
        let open = self.group_open(&group);
        let settings_open = self.bot_settings.as_ref().is_some_and(|settings| settings.bot() == bot.id);
        let selected = !self.sidebar.history_open
            && self.bot_side()
            && self.open_bot_id.as_deref() == Some(bot.id.as_str())
            && (self.open_worker.is_none() || settings_open);
        let (bot_id, menu_id, view) = (bot.id.clone(), bot.id.clone(), cx.weak_entity());
        let home = bot.thread.clone();
        let toggle = (!workers.is_empty() || !sides.is_empty()).then(|| {
            Button::new("bot-threads-toggle")
                .icon(icon(chevron(open), IconSize::Sm))
                .ghost()
                .small()
                .accessibility_label(if open { "Hide task threads" } else { "Show task threads" })
                .tooltip(if open { "Hide task threads" } else { "Show task threads" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_group(&group, cx);
                }))
        });
        h_flex()
            .id(SharedString::from(format!("bot-{}", bot.id)))
            .role(gpui::Role::ListItem)
            .aria_label(bot.name.clone())
            .mx_1()
            .h_full()
            .pl_2()
            .pr_1()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .tooltip(move |window, cx| Tooltip::new(status.clone()).build(window, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_bot(&bot_id, window, cx);
                this.bot_focus.focus(window, cx);
                // Its row says it needs the operator: it opens on what for.
                if let Some(thread) = this.bots.iter().find(|bot| bot.id == bot_id).map(|bot| bot.thread.clone()) {
                    this.show_operator_request(&thread, cx);
                }
            }))
            .child(
                div()
                    .flex_none()
                    .size(IconSize::Xl.px())
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .bg(theme.sidebar_accent)
                    .text_color(theme.sidebar_accent_foreground)
                    .child(icon(IconName::Bot, IconSize::Sm)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |name| name.font_weight(FontWeight::SEMIBOLD))
                    .child(SharedString::from(bot.name.clone())),
            )
            .children(mark)
            .children(toggle)
            .context_menu(move |menu, _, _| {
                let (view, id) = (view.clone(), menu_id.clone());
                let (delete_view, delete_id) = (view.clone(), id.clone());
                menu.item(copy_id_item(home.clone()))
                    .item(PopupMenuItem::new("Settings").icon(icon(IconName::Settings, IconSize::Sm)).on_click(
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.open_bot_settings(&id, window, cx));
                        },
                    ))
                    .separator()
                    .item(PopupMenuItem::new("Delete").icon(icon(IconName::Trash, IconSize::Sm)).danger().on_click(
                        move |_, window, cx| {
                            // Let the menu dismiss and restore focus before opening the dialog.
                            let (view, id) = (delete_view.clone(), delete_id.clone());
                            window.defer(cx, move |window, cx| {
                                let _ = view.update(cx, |this, cx| this.confirm_bot_delete(&id, window, cx));
                            });
                        },
                    ))
            })
            .into_any_element()
    }

    fn render_worker_row(&self, bot: &str, thread: &ThreadRef, task: TaskId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(task) = self.tasks.tasks().get(task) else { return div().into_any_element() };
        let name =
            self.workspace.thread(&thread.repo, &thread.id).map_or(task.title.clone(), |meta| meta.title.clone());
        let selected = !self.sidebar.history_open
            && self.bot_side()
            && self.bot_settings.is_none()
            && self.open_worker.as_ref() == Some(thread);
        let unread = self.thread_unread_for_user(&thread.repo, &thread.id, cx);
        let asks = self.worker_asks(thread, &name, cx);
        let (glyph, color) = status_icon(task.status, cx);
        let (id, open) = (bot.to_owned(), thread.clone());
        h_flex()
            .id(SharedString::from(format!("worker-{}", thread.id)))
            .role(gpui::Role::ListItem)
            .aria_label(name.clone())
            .mx_1()
            .h_full()
            .pl_10()
            .pr_2()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_bot_worker(&id, open.clone(), window, cx);
                this.show_operator_request(&open.id, cx);
            }))
            .when_some(asks.clone(), |row, asks| {
                row.tooltip(move |window, cx| Tooltip::new(asks.clone()).build(window, cx))
            })
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(name)))
            .when(asks.is_some(), |row| row.child(needs_you_pill("worker-needs-you", cx)))
            .when(unread, |row| row.child(super::notifications::unread_dot(cx)))
            .into_any_element()
    }

    /// A side thread under its bot: the ticket it handles, folded with the bot's task threads. It
    /// never asks for the user, so it has no mark of that.
    fn render_side_row(
        &self,
        bot: &str,
        thread: &ThreadRef,
        task: TaskId,
        ended: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let title = self.tasks.tasks().get(task).map_or_default(|task| task.title.clone());
        let name = SharedString::from(format!("{task} · {title}"));
        let aria = format!("Side thread of {task}: {title}");
        let selected = !self.sidebar.history_open
            && self.bot_side()
            && self.bot_settings.is_none()
            && self.open_worker.as_ref() == Some(thread);
        let working = self.runners.get(&thread.id).is_some_and(|runner| runner.read(cx).is_busy());
        let (id, open) = (bot.to_owned(), thread.clone());
        let label = SharedString::from(format!("Side thread of {task}"));
        h_flex()
            .id(SharedString::from(format!("side-{}", thread.id)))
            .role(gpui::Role::ListItem)
            .aria_label(aria)
            .mx_1()
            .h_full()
            .pl_10()
            .pr_2()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent))
            .when(ended, |row| row.opacity(0.6))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_bot_worker(&id, open.clone(), window, cx);
            }))
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .child(
                icon(if working { IconName::Loader } else { IconName::MessagesSquare }, IconSize::Sm)
                    .text_color(theme.muted_foreground),
            )
            .child(div().flex_1().min_w_0().truncate().child(name))
            .into_any_element()
    }

    fn render_draft_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let repo_label = self.new_chat_place(cx).and_then(|(repo, checkout)| self.repo_label(&repo, checkout, cx));
        h_flex()
            .mx_1()
            .h_full()
            .px_2()
            .gap_2()
            .rounded_md()
            .bg(theme.sidebar_accent)
            .text_color(theme.sidebar_accent_foreground)
            .child(icon(IconName::Circle, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child("New chat"))
            .children(repo_label.map(|repo| {
                div()
                    .min_w_0()
                    .truncate()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(repo))
            }))
            .into_any_element()
    }

    fn render_chat_row(&self, repo: &Path, thread: &ThreadMeta, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let state = self.thread_state(thread, cx);
        let runner = self.runners.get(&thread.id);
        let activity = runner.and_then(|runner| runner.read(cx).activity());
        let selected = !self.sidebar.history_open
            && !self.bot_side()
            && self.workspace.active() == Some(repo)
            && self.open.get(repo).is_some_and(|open| *open == thread.id);
        let repo = repo.to_path_buf();
        let id = thread.id.clone();
        let timestamp = if state == ThreadState::Done { thread.finished_at() } else { thread.updated };
        let marker = if state == ThreadState::Running {
            orb(
                SharedString::from(format!("thread-orb-{id}")),
                activity.map_or(OrbState::Working, |activity| activity_orb(activity).0),
                OrbSize::Small,
            )
            .tint(theme.primary)
            .into_any_element()
        } else {
            let (glyph, color, label) = state_mark(state, cx);
            // Who paused it, or its agent's usage limit.
            let label: SharedString = match self.thread_pause(Some(thread), &thread.id, cx) {
                Some(pause) if state == ThreadState::Paused => pause.label().into(),
                _ => label.into(),
            };
            div()
                .id("thread-state")
                .flex_none()
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .into_any_element()
        };
        let title = SharedString::from(thread.title.clone());
        let renaming = self.renaming_chat.as_ref().filter(|renaming| renaming.id == id).map(|r| r.input.clone());
        let checkout = self.thread_checkout(&repo, thread, cx);
        let worktree =
            (state == ThreadState::Done && repo != self.workspace.no_repo()).then(|| checkout.folder.clone()).flatten();
        let repo_label = self.repo_label(&repo, checkout, cx);
        let workspace = cx.entity();
        let (open_repo, open_id) = (repo.clone(), id.clone());
        let is_bot_home = self.bot_of_thread(&id).is_some();
        let thread_ref = ThreadRef { repo: repo.clone(), id: id.clone() };
        let can_delete = self.can_delete_chat(&thread_ref);
        let current = thread.title.clone();
        h_flex()
            .id(SharedString::from(format!("thread-{id}")))
            .role(gpui::Role::ListItem)
            .aria_label(title.clone())
            .mx_1()
            .px_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| this.open_thread(&open_repo, &open_id, window, cx)))
            .child(marker)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(match renaming {
                        Some(input) => div()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                if event.keystroke.key == "escape" {
                                    this.cancel_chat_rename(cx);
                                }
                            }))
                            .child(Input::new(&input).small())
                            .into_any_element(),
                        None => div()
                            .truncate()
                            .when(selected, |row| row.font_weight(FontWeight::SEMIBOLD))
                            .child(title)
                            .into_any_element(),
                    })
                    .child(
                        h_flex().min_w_0().gap_1().text(Text::Xs, cx).text_color(theme.muted_foreground).children(
                            repo_label.map(|repo| div().min_w_0().truncate().child(SharedString::from(repo))),
                        ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(relative_time(now(), timestamp))),
            )
            .when(self.thread_unread_for_user(&repo, &id, cx), |row| row.child(super::notifications::unread_dot(cx)))
            .context_menu(move |menu, window, cx| {
                let mut menu = menu
                    .item(open_thread_item(workspace.clone(), repo.clone(), id.clone()))
                    .item(copy_id_item(id.clone()))
                    .item(rename_chat_item(workspace.clone(), repo.clone(), id.clone(), current.clone()));
                // Not a bot's chat or a ticket's thread: those are can_delete's exclusions too.
                if can_delete {
                    let (view, chat) = (workspace.clone(), thread_ref.clone());
                    menu =
                        menu.item(PopupMenuItem::new("Make a bot…").icon(icon(IconName::Bot, IconSize::Sm)).on_click(
                            move |_, window, cx| {
                                let (view, chat) = (view.clone(), chat.clone());
                                window.defer(cx, move |window, cx| {
                                    view.update(cx, |this, cx| this.open_bot_form_from(Some(chat), window, cx));
                                });
                            },
                        ));
                }
                if matches!(state, ThreadState::Done) {
                    if let Some(folder) = worktree.clone() {
                        add_worktree_action(workspace.clone(), thread_ref.clone(), folder, can_delete, window, cx);
                    }
                } else if state != ThreadState::Running {
                    let (repo, id, workspace) = (repo.clone(), id.clone(), workspace.clone());
                    menu = menu.when(!is_bot_home, |menu| {
                        menu.item(PopupMenuItem::new("Mark done").on_click(move |_, window, cx| {
                            workspace.update(cx, |this, cx| {
                                if !this.runners.get(&id).is_some_and(|runner| runner.read(cx).is_busy()) {
                                    this.mark_done(&repo, &id, window, cx);
                                }
                            });
                        }))
                    });
                }
                with_delete_chat(menu, workspace.clone(), thread_ref.clone(), can_delete)
            })
            .into_any_element()
    }
}

fn show_chat_delete_dialog(
    thread: ThreadRef,
    worktree: Option<PathBuf>,
    note: Option<&'static str>,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    let view = cx.weak_entity();
    let cancel_focus = cx.focus_handle();
    let first_render = Cell::new(true);
    let message = "Its messages are removed for good.";
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_render.replace(false) {
            cancel_focus.focus(window, cx);
        }
        let (view, thread, worktree) = (view.clone(), thread.clone(), worktree.clone());
        dialog
            .title("Delete this chat?")
            .centered()
            .close_button(false)
            .overlay_closable(false)
            .on_ok(move |_, window, cx| {
                let result = view.update(cx, |this, cx| {
                    // The connector checks the worktree again before removal.
                    let worktree =
                        worktree.clone().filter(|folder| this.chat_delete_folder(&thread, cx).as_ref() == Some(folder));
                    this.delete_chat(&thread, worktree, window, cx)
                });
                if let Ok(Err(err)) = result {
                    window.push_notification(Notification::error(err), cx);
                    return false;
                }
                true
            })
            .child(
                v_flex()
                    .gap_2()
                    .text(Text::Sm, cx)
                    .child(div().id("delete-chat-message").role(gpui::Role::Label).aria_value(message).child(message))
                    .when_some(note, |body, note| {
                        body.child(
                            div()
                                .id("delete-chat-worktree")
                                .role(gpui::Role::Label)
                                .aria_value(note)
                                .text_color(cx.theme().muted_foreground)
                                .child(note),
                        )
                    }),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("cancel-delete-chat")
                            .label("Cancel")
                            .track_focus(&cancel_focus)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("confirm-delete-chat").label("Delete").danger().on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                    })),
            )
    });
}

/// How a thread shows where it stands: an icon, its color and the word for
/// it. A running one shows an orb in the icon's place where there's room.
pub(super) fn state_mark(state: ThreadState, cx: &App) -> (IconName, gpui::Hsla, &'static str) {
    let theme = cx.theme();
    match state {
        ThreadState::Running => (IconName::CircleDot, theme.primary, "Working"),
        ThreadState::Interrupted => (IconName::CircleAlert, theme.warning, "Interrupted"),
        ThreadState::Failed => (IconName::CircleX, theme.danger, "Failed"),
        ThreadState::Paused => (IconName::CirclePause, theme.warning, "Paused: usage limit"),
        ThreadState::Done => (IconName::CircleCheck, theme.success, "Done"),
        ThreadState::Idle => (IconName::Circle, theme.muted_foreground, "Idle"),
    }
}

/// The pill a row shows when it waits on the operator.
fn needs_you_pill(id: &'static str, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id(id)
        .role(gpui::accesskit::Role::Status)
        .aria_label("Needs you")
        .flex_none()
        .px_1p5()
        .rounded_full()
        .bg(theme.warning)
        .text_color(theme.background)
        .text(Text::Xs, cx)
        .child("Needs you")
}

/// What a bot and its task threads are at, for the one mark its row shows.
#[derive(Debug, Default)]
struct BotActivity {
    /// What the bot's own thread asks the operator.
    asks: Option<String>,
    /// Whether the bot's thread or one of its task threads has replies the operator hasn't read.
    unread: bool,
    /// Whether the bot's own thread is working.
    working: bool,
    /// How many of its task threads are working.
    tasks_working: usize,
    /// Whether a usage limit holds the bot's thread or one of its task threads.
    paused: bool,
    /// When the first of those goes on, as a clock time, when known.
    resumes: Option<String>,
}

/// The one mark a bot's row shows: the most urgent of what it's at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BotMark {
    /// Something waits on the operator: what the bot asks them, or else replies unread.
    NeedsYou { asks: bool },
    /// The bot or its task threads work: how many of those.
    Running { tasks: usize },
    /// A usage limit holds its work, until a clock time when known.
    Paused { until: Option<String> },
    /// Nothing going on: no mark.
    Idle,
}

impl BotMark {
    fn of(activity: BotActivity) -> Self {
        if activity.asks.is_some() || activity.unread {
            Self::NeedsYou { asks: activity.asks.is_some() }
        } else if activity.working || activity.tasks_working > 0 {
            Self::Running { tasks: activity.tasks_working }
        } else if activity.paused {
            Self::Paused { until: activity.resumes }
        } else {
            Self::Idle
        }
    }

    /// The words for it, as its tooltip says them.
    fn label(&self) -> String {
        match self {
            Self::NeedsYou { asks: true } => "Needs you".into(),
            Self::NeedsYou { asks: false } => "Needs you: unread replies".into(),
            Self::Running { tasks: 0 } => "Running".into(),
            Self::Running { tasks: 1 } => "Running: 1 task".into(),
            Self::Running { tasks } => format!("Running: {tasks} tasks"),
            Self::Paused { until: Some(until) } => format!("Paused until {until}"),
            Self::Paused { until: None } => "Paused: usage limit".into(),
            Self::Idle => String::new(),
        }
    }

    /// The mark itself, in the looks thread and task rows use: the attention
    /// pill or the unread dot, the working orb, the paused icon.
    fn render(&self, bot: &str, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let label = SharedString::from(self.label());
        let mark = match self {
            Self::Idle => return None,
            Self::NeedsYou { asks: true } => return Some(needs_you_pill("bot-needs-you", cx).into_any_element()),
            Self::NeedsYou { asks: false } => super::notifications::unread_dot(cx).into_any_element(),
            Self::Running { .. } => {
                orb(SharedString::from(format!("bot-orb-{bot}")), OrbState::Working, OrbSize::Small)
                    .tint(theme.primary)
                    .into_any_element()
            }
            Self::Paused { .. } => {
                let (glyph, color, _) = state_mark(ThreadState::Paused, cx);
                icon(glyph, IconSize::Sm).text_color(color).into_any_element()
            }
        };
        Some(
            div()
                .id("bot-mark")
                .role(gpui::accesskit::Role::Status)
                .aria_label(label.clone())
                .flex_none()
                .flex()
                .items_center()
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .child(mark)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use ar_tasks::{NewTask, Op, Role};

    use super::*;

    #[test]
    fn only_operator_started_chats_belong_in_the_list() {
        let repo = PathBuf::from("/work/demo");
        let mut tasks = Tasks::default();
        let task = tasks
            .apply(&Role::Operator, Op::Create(NewTask { title: "Work".into(), ..NewTask::default() }), 1)
            .unwrap()
            .created
            .unwrap();
        for (id, executing) in [("context", false), ("worker", true)] {
            let thread = ThreadRef { repo: repo.clone(), id: id.into() };
            tasks.apply(&Role::App, Op::Attach { id: task, thread, executing }, 2).unwrap();
        }

        let chats = UserChats::new(&tasks, ["bot-home"].into_iter());
        let operator = Participants::started_by(Participant::Operator);
        let mut bot = Participants::started_by(Participant::Bot("watcher".into()));
        bot.join(Participant::Operator);
        assert!(chats.contains("chat", &operator));
        assert!(chats.contains("context", &operator));
        assert!(!chats.contains("worker", &operator));
        assert!(!chats.contains("bot-started", &bot));
        assert!(!chats.contains("bot-home", &operator));
        assert!(chats.contains("unmigrated", &Participants::default()));

        tasks.apply(&Role::Operator, Op::Delete { id: task, with_subtasks: false }, 3).unwrap();
        let chats = UserChats::new(&tasks, std::iter::empty());
        assert!(!chats.contains("worker", &operator));
        assert!(chats.contains("context", &operator));
    }

    fn chat(repo: &str, index: usize, id: &str, updated: i64, done: bool) -> ChatKey {
        ChatKey { at: ChatAt { repo: PathBuf::from(repo), index, done }, id: id.into(), updated, finished: updated }
    }

    fn bot(id: &str, workers: &[&str]) -> BotKey {
        let workers = workers
            .iter()
            .enumerate()
            .map(|(n, id)| (ThreadRef { repo: PathBuf::from("/work/app"), id: (*id).into() }, TaskId(n as u64 + 1)))
            .collect();
        BotKey { id: id.into(), workers, sides: Vec::new() }
    }

    /// The rows as short names: `h:Bots`, `bot:scout`, `worker:t9`, `chat:id`, `done:2`…
    fn names(rows: &[Row], chats: &[ChatKey]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Heading(heading) => format!("h:{}", heading.name()),
                Row::Bot(id) => format!("bot:{id}"),
                Row::Worker { thread, .. } => format!("worker:{}", thread.id),
                Row::Side { thread, ended, .. } => format!("side:{}{}", thread.id, if *ended { ":ended" } else { "" }),
                Row::Draft => "draft".into(),
                Row::Chat(at) => {
                    let chat = chats.iter().find(|chat| chat.at == *at).unwrap();
                    format!("chat:{}", chat.id)
                }
            })
            .collect()
    }

    #[test]
    fn chats_are_one_list_across_repos_most_recent_first_with_done_ones_last() {
        let chats = vec![
            chat("/work/app", 0, "app-new", 50, false),
            chat("/work/app", 1, "app-old", 10, false),
            chat("/work/site", 0, "site", 30, false),
            chat("/work/site", 1, "site-done", 40, true),
            chat("/work/app", 2, "app-done", 20, true),
        ];
        let expanded = BTreeSet::new();
        let mut listing = Listing { draft: false, expanded: &expanded };
        let rows = list_rows(Vec::new(), chats.clone(), &listing);
        assert_eq!(names(&rows, &chats), ["h:Bots", "h:Chats", "chat:app-new", "chat:site", "chat:app-old"]);

        listing.draft = true;
        let rows = list_rows(Vec::new(), chats.clone(), &listing);
        assert_eq!(names(&rows, &chats), ["h:Bots", "h:Chats", "draft", "chat:app-new", "chat:site", "chat:app-old"]);
        let (_, done) = sort_chats(chats);
        assert_eq!(done.iter().map(|chat| chat.id.as_str()).collect::<Vec<_>>(), ["site-done", "app-done"]);
    }

    #[test]
    fn bots_come_first_with_their_task_threads_closed_until_opened() {
        let chats = vec![chat("/work/app", 0, "mine", 5, false)];
        let bots = vec![bot("scout", &["t9"]), bot("keeper", &[])];
        let mut expanded = BTreeSet::new();
        let listing = Listing { draft: false, expanded: &expanded };
        let rows = list_rows(bots.clone(), chats.clone(), &listing);
        assert_eq!(names(&rows, &chats), ["h:Bots", "bot:scout", "bot:keeper", "h:Chats", "chat:mine"]);

        expanded.insert(SidebarGroup::Bot("scout".into()));
        let listing = Listing { draft: false, expanded: &expanded };
        let rows = list_rows(bots, chats.clone(), &listing);
        assert_eq!(names(&rows, &chats), ["h:Bots", "bot:scout", "worker:t9", "bot:keeper", "h:Chats", "chat:mine"]);
    }

    #[test]
    fn a_bots_side_threads_fold_under_it_after_its_task_threads() {
        let chats = Vec::new();
        let mut scout = bot("scout", &["t9"]);
        let side = |id: &str, n: u64, ended| {
            (ThreadRef { repo: PathBuf::from("/bots/scout"), id: id.into() }, TaskId(n), ended)
        };
        scout.sides = vec![side("s1", 1, false), side("s2", 2, true)];
        let mut expanded = BTreeSet::new();
        let rows = list_rows(vec![scout.clone()], chats.clone(), &Listing { draft: false, expanded: &expanded });
        assert_eq!(names(&rows, &chats), ["h:Bots", "bot:scout", "h:Chats"]);
        expanded.insert(SidebarGroup::Bot("scout".into()));
        let rows = list_rows(vec![scout], chats.clone(), &Listing { draft: false, expanded: &expanded });
        assert_eq!(names(&rows, &chats), ["h:Bots", "bot:scout", "worker:t9", "side:s1", "side:s2:ended", "h:Chats"]);
    }

    #[test]
    fn a_bot_row_shows_the_most_urgent_of_what_it_is_at() {
        let paused = || BotActivity { paused: true, resumes: Some("13:27".into()), ..BotActivity::default() };
        let running = || BotActivity { tasks_working: 2, ..paused() };
        // What it asks wins over anything else, unread replies too.
        let asking = BotActivity { asks: Some("Genie asks: which?".into()), working: true, ..running() };
        assert_eq!(BotMark::of(asking), BotMark::NeedsYou { asks: true });
        let unread = BotActivity { unread: true, ..running() };
        assert_eq!(BotMark::of(unread), BotMark::NeedsYou { asks: false });
        // Work going on wins over work a usage limit holds.
        assert_eq!(BotMark::of(running()), BotMark::Running { tasks: 2 });
        let own = BotActivity { working: true, ..paused() };
        assert_eq!(BotMark::of(own), BotMark::Running { tasks: 0 });
        assert_eq!(BotMark::of(paused()), BotMark::Paused { until: Some("13:27".into()) });
        assert_eq!(BotMark::of(BotActivity::default()), BotMark::Idle);
    }

    #[test]
    fn a_bot_mark_names_its_state() {
        assert_eq!(BotMark::NeedsYou { asks: true }.label(), "Needs you");
        assert_eq!(BotMark::Running { tasks: 0 }.label(), "Running");
        assert_eq!(BotMark::Running { tasks: 1 }.label(), "Running: 1 task");
        assert_eq!(BotMark::Running { tasks: 2 }.label(), "Running: 2 tasks");
        assert_eq!(BotMark::Paused { until: Some("13:27".into()) }.label(), "Paused until 13:27");
        assert_eq!(BotMark::Paused { until: None }.label(), "Paused: usage limit");
    }

    #[test]
    fn both_headings_show_with_nothing_under_them() {
        let expanded = BTreeSet::new();
        let rows = list_rows(Vec::new(), Vec::new(), &Listing { draft: false, expanded: &expanded });
        assert_eq!(names(&rows, &[]), ["h:Bots", "h:Chats"]);
    }
}
