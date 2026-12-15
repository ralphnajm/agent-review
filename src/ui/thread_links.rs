//! Threads talking to each other: the thread tools (`ar_tools::threads`)
//! carried out for the agent of a thread, and what threads watching others
//! hear. Who watches what is kept in the data layer (`ar_store::links`);
//! messages and notices go to their thread as messages from another thread.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use gpui::Context;

use super::workspace::WorkspaceView;
use crate::clock::now;
use ar_agents::delivery::{BotNotice, MessageCard, MessageSource, NoticeKind, Origin, PauseNotice};
use ar_agents::transcript::Item;
use ar_store::bots::Bot;
use ar_store::links::{self, Thread, Watch, WatchEvent};
use ar_store::thread_data;
use ar_store::threads::{Participant, ThreadMeta, ThreadState, TitleSource};
use ar_tasks::sync::ThreadEvent;
use ar_tasks::{TaskId, ThreadRef};
use ar_tools::conversation;
use ar_tools::threads::{self as thread_tools, Call};

/// The most of one message notices show.
const MESSAGE_MOST: usize = 4000;

/// The thread `target` names among the `reachable` ones (repo and id)
/// for the agent of thread `caller`: a thread's id, or a bot (`bot:<id>`, or
/// its name in any case) for the bot's own thread.
fn find_thread<'a>(
    caller: &str,
    reachable: impl IntoIterator<Item = (PathBuf, &'a str)>,
    bots: &[Bot],
    target: &str,
) -> Result<ThreadRef, String> {
    let target = target.trim();
    let bot = match target.strip_prefix("bot:") {
        Some(id) => Some(
            bots.iter()
                .find(|bot| bot.id == id.trim())
                .ok_or_else(|| format!("There's no bot {target}; thread_list lists the bots' threads"))?,
        ),
        None => bots.iter().find(|bot| bot.name.trim().eq_ignore_ascii_case(target)),
    };
    let id = bot.map_or(target, |bot| bot.thread.as_str());
    if id == caller {
        return Err("That's this conversation; give another thread's id".into());
    }
    reachable
        .into_iter()
        .find(|(_, known)| *known == id)
        .map(|(repo, id)| ThreadRef { repo, id: id.to_owned() })
        .ok_or_else(|| format!("There's no thread {target} you can reach; thread_list lists them"))
}

impl WorkspaceView {
    /// Carries out the thread tool `tool` called with `arguments` by the agent
    /// of `caller`; what the tool answers.
    pub(crate) fn thread_tool(
        &mut self,
        caller: &ThreadRef,
        tool: &str,
        arguments: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        match thread_tools::parse(tool, arguments).map_err(|err| format!("{err:#}"))? {
            Call::List => Ok(self.thread_lines(caller, cx)),
            // Its own conversation, all of it, for an agent to look back in.
            Call::Read { thread: None, read } => Ok(self.thread_messages(caller, &read, true, cx)),
            Call::Read { thread: Some(id), read } if id == caller.id => {
                Ok(self.thread_messages(caller, &read, true, cx))
            }
            Call::Read { thread: Some(id), read } => {
                let target = self.reachable_thread(caller, &id)?;
                Ok(self.thread_messages(&target, &read, false, cx))
            }
            Call::Send { thread, message, reply } => self.send_to_thread(caller, &thread, &message, reply, cx),
            Call::ReportToMain { message, needs_user } => self.report_to_main(caller, &message, needs_user, cx),
            Call::RepoLock { repo, take } => self.repo_lock(caller, repo.as_deref(), take),
            Call::Stop { thread, reason } => self.stop_thread(caller, &thread, reason.as_deref(), cx),
            Call::Rename { thread, title } => self.rename_thread_for(caller, &thread, &title, cx),
            Call::Decide { thread, request, decision, note } => {
                self.decide_request(caller, &thread, &request, &decision, note.as_deref(), cx)
            }
            Call::ContinueWith { thread, agent, model, effort, reason } => {
                let to = crate::runner::ContinueWith { agent, model, effort, reason };
                self.continue_thread_for(caller, &thread, &to, cx)
            }
            Call::Watch { thread, events, stop } => {
                let target = self.reachable_thread(caller, &thread)?;
                if stop {
                    let key = Watch::key(&caller.id, &target.id, false);
                    self.links.remove(vec![key]).map_err(|err| err.to_string())?;
                    return Ok(format!("Stopped watching thread {thread}."));
                }
                let names: Vec<&str> = events.iter().map(|event| event.name()).collect();
                let watch = Watch { watcher: link(caller), watched: link(&target), events, reply: false, since: now() };
                self.links.put(watch).map_err(|err| err.to_string())?;
                Ok(format!("Watching thread {thread} for {} until it's marked done.", names.join(", ")))
            }
        }
    }

    /// The threads the agent of `caller` may reach, a bot's or not: those of
    /// every repo and every bot's own thread. Not its own.
    fn reachable(&self, caller: &ThreadRef) -> Vec<(PathBuf, &ThreadMeta)> {
        let mut repos: Vec<PathBuf> = self.workspace.chat_repos().map(Path::to_path_buf).collect();
        repos.extend(self.bots.iter().map(|bot| self.bot_store.home(&bot.id)));
        repos.push(caller.repo.clone());
        let mut threads = Vec::new();
        for repo in repos {
            for meta in self.workspace.threads(&repo) {
                if meta.id != caller.id
                    && !threads.iter().any(|(_, known): &(PathBuf, &ThreadMeta)| known.id == meta.id)
                {
                    threads.push((repo.clone(), meta));
                }
            }
        }
        threads
    }

    /// The thread `id` names (a thread's id, or a bot for its own thread),
    /// if the agent of `caller` may reach it.
    pub(super) fn reachable_thread(&self, caller: &ThreadRef, id: &str) -> Result<ThreadRef, String> {
        let reachable = self.reachable(caller).into_iter().map(|(repo, meta)| (repo, meta.id.as_str()));
        find_thread(&caller.id, reachable, &self.bots, id)
    }

    /// The reachable threads, a line each, most recent first.
    fn thread_lines(&self, caller: &ThreadRef, cx: &Context<Self>) -> String {
        let mut threads = self.reachable(caller);
        threads.sort_by_key(|(_, meta)| std::cmp::Reverse(meta.updated));
        if threads.is_empty() {
            return "No other threads.".into();
        }
        let lines: Vec<String> = threads
            .iter()
            .map(|(repo, meta)| {
                let thread = ThreadRef { repo: repo.clone(), id: meta.id.clone() };
                let mut line = format!(
                    "{} [{}] {} ({})",
                    meta.id,
                    self.reach_state(&thread, meta, cx),
                    meta.title,
                    meta.agent.name()
                );
                if let Some(task) = self.tasks.tasks().executed_by(&thread) {
                    let _ = write!(line, ", works on {}", task.id);
                } else if let Some(task) = self.tasks.tasks().planned_by(&thread) {
                    let _ = write!(line, ", plans {}", task.id);
                }
                if let Some(review) = self.tasks.tasks().review_asked_by(&thread) {
                    let _ =
                        write!(line, ", asked for review {} ({})", review.id, review.state().label().to_lowercase());
                }
                if let Some(bot) = self.bot_of_thread(&meta.id) {
                    let _ = write!(line, ", the bot {}'s own thread (bot:{})", bot.name, bot.id);
                }
                if let Some(side) = self.side_of_thread(&meta.id) {
                    let bot = self
                        .bots
                        .iter()
                        .find(|bot| bot.id == side.bot)
                        .map_or(side.bot.as_str(), |bot| bot.name.as_str());
                    let ticket = TaskId::named(&side.ticket).map_or_else(|| side.ticket.clone(), |id| id.to_string());
                    let _ = write!(
                        line,
                        ", the bot {bot}'s side thread for {ticket}{}",
                        if side.ended.is_some() { " (ended)" } else { "" }
                    );
                }
                let with = self.participant_names(&thread, meta, cx);
                if !with.is_empty() {
                    let _ = write!(line, ", with {}", with.join(" and "));
                }
                line
            })
            .collect();
        lines.join("\n")
    }

    /// Who `thread`'s agent works with, as another agent reads it: the user, a bot by name.
    fn participant_names(&self, thread: &ThreadRef, meta: &ThreadMeta, cx: &Context<Self>) -> Vec<String> {
        let runner = self.runners.get(&thread.id).map(|runner| runner.read(cx));
        let participants = runner.map_or(&meta.participants, |runner| runner.participants());
        participants
            .iter()
            .map(|who| match who {
                Participant::Operator => "the user".to_owned(),
                Participant::Bot(id) => {
                    let bot = self.bots.iter().chain(&self.deleted_bots).find(|bot| bot.id == *id);
                    format!("the bot {}", bot.map_or(id.as_str(), |bot| bot.name.as_str()))
                }
            })
            .collect()
    }

    /// Where `thread` stands, in a word: from its runner when it's loaded,
    /// which knows what its agent is doing now, else as it was saved.
    fn reach_state(&self, thread: &ThreadRef, meta: &ThreadMeta, cx: &Context<Self>) -> &'static str {
        let Some(runner) = self.runners.get(&thread.id).map(|runner| runner.read(cx)) else {
            return state_word(self.thread_state(meta, cx));
        };
        if runner.transcript.items.iter().rev().take(5).any(|item| {
            matches!(item, Item::Tool(tool) if matches!(tool.status, ar_agents::transcript::ToolStatus::Asking(_)))
        }) {
            return "asking";
        }
        state_word(runner.state())
    }

    /// What `read` asks of `thread`'s whole conversation, as text; `own`
    /// when the reader is its agent.
    fn thread_messages(
        &mut self,
        thread: &ThreadRef,
        read: &conversation::Read,
        own: bool,
        cx: &mut Context<Self>,
    ) -> String {
        let Some(runner) = self.load_runner(&thread.repo, &thread.id, cx) else {
            return format!("Thread {} isn't there", thread.id);
        };
        let runner = runner.read(cx);
        // The items not at hand come from the data; those at hand may be newer than it.
        let offset = runner.transcript.offset;
        let earlier = if offset == 0 {
            Vec::new()
        } else {
            match crate::data::database().read(|data| thread_data::transcript(data, &thread.id, 0..offset)) {
                Ok(items) => items,
                Err(err) => {
                    tracing::error!("Could not read thread {}'s earlier messages: {err}", thread.id);
                    return format!("Couldn't read thread {}'s conversation: {err}", thread.id);
                }
            }
        };
        conversation::read(earlier.iter().chain(&runner.transcript.items), read, own)
    }

    /// Sends `message` from the agent of `caller` to thread `id`; its reply
    /// comes back when `reply`.
    fn send_to_thread(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        message: &str,
        reply: bool,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = self.reachable_thread(caller, id)?;
        let target = self.side_thread_for_worker(caller, target, cx);
        if self.workspace.thread(&target.repo, &target.id).is_some_and(|meta| meta.state == ThreadState::Done) {
            return Err(format!("Thread {id} is done; ask the user to reopen it, or message another"));
        }
        self.link_guard.admit(&caller.id, &target.id, now())?;
        let from = self.thread_name(caller);
        let after = if reply {
            "Your reply (what you say when this turn ends) goes back to it by itself."
        } else {
            "It doesn't wait for a reply; use thread_send if you need to reach it."
        };
        let text = format!("Message from {from}:\n\n{message}\n\n{after}");
        let runner = self.load_runner(&target.repo, &target.id, cx).ok_or(format!("Thread {id} isn't there"))?;
        if reply {
            let watch =
                Watch { watcher: link(caller), watched: link(&target), events: Vec::new(), reply: true, since: now() };
            self.links.put(watch).map_err(|err| err.to_string())?;
        }
        let card = self.thread_card(caller, message.to_owned());
        // A thread its agent's usage limit paused goes on with it, if the limit is gone.
        let go_on = self.deliver_thread_message(caller, &target, &runner, text, card, cx);
        let sent = if reply {
            format!(
                "Sent to thread {id}. Its reply comes to you as a message when it finishes its turn: end your turn now."
            )
        } else {
            format!("Sent to thread {id}.")
        };
        Ok(match go_on.answer(now()) {
            Some(pause) => format!("{sent} {pause}"),
            None => sent,
        })
    }

    /// A worker messaging its bot's main thread reaches the side thread of its ticket instead,
    /// when the bot has them on.
    fn side_thread_for_worker(&mut self, from: &ThreadRef, to: ThreadRef, cx: &mut Context<Self>) -> ThreadRef {
        let Some(bot) = self.bot_of_thread(&to.id).cloned() else { return to };
        if self.bot_of_any_thread(&from.id).is_some() {
            return to;
        }
        let Some(ticket) = self.worker_ticket(from).map(|task| task.id) else { return to };
        let runner = self.bot_notice_runner(&bot, Some(ticket), false, cx);
        let runner = runner.read(cx);
        ThreadRef { repo: runner.cwd().to_path_buf(), id: runner.id().to_owned() }
    }

    /// A side thread hands `message` back to its bot's main thread.
    fn report_to_main(
        &mut self,
        caller: &ThreadRef,
        message: &str,
        needs_user: bool,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let side = self
            .side_of_thread(&caller.id)
            .cloned()
            .ok_or("This is your main thread, the one the user talks to: report_to_main is for side threads")?;
        let bot = self.bots.iter().find(|bot| bot.id == side.bot).cloned().ok_or("The bot is gone")?;
        let label = TaskId::named(&side.ticket).map_or_else(|| side.ticket.clone(), |id| id.to_string());
        let text = if needs_user {
            format!(
                "Side thread for {label} needs the user. Put it to them, then pass their answer back with thread_send to thread {}:\n\n{message}",
                caller.id
            )
        } else {
            format!("Side thread for {label} reports (thread {}):\n\n{message}", caller.id)
        };
        let card = self.thread_card(caller, message.to_owned());
        let notice = BotNotice {
            group: format!("side:{}", side.ticket),
            origin: Origin::Thread,
            card,
            kind: NoticeKind::Message(text),
        };
        // Straight to the main thread, whatever the ticket.
        let runner = self.bot_runner(&bot, cx);
        runner.update(cx, |runner, cx| runner.queue_bot_notice(notice, cx));
        tracing::info!(thread = %caller.id, bot = %bot.id, ticket = %label, "A side thread reported to the main thread");
        Ok(format!("Reported to {}'s main thread.", bot.name))
    }

    /// Takes or lets go of the lock on a repo's main branch for the side thread `caller`.
    fn repo_lock(&self, caller: &ThreadRef, repo: Option<&str>, take: bool) -> Result<String, String> {
        if self.bot_of_any_thread(&caller.id).is_none() {
            return Err("Only a bot has the repo lock".into());
        }
        // By default the repo of the side thread's ticket.
        let repo = match repo {
            Some(repo) => PathBuf::from(repo),
            None => self
                .side_of_thread(&caller.id)
                .and_then(|side| TaskId::named(&side.ticket))
                .and_then(|ticket| self.tasks.tasks().get(ticket))
                .and_then(|task| task.repo.clone())
                .ok_or("Say which repo: its folder (the ticket has none)")?,
        };
        let dir = ar_store::settings::data_dir().join("locks");
        if take {
            match ar_store::repo_lock::acquire(&dir, &repo, &caller.id, now()).map_err(|err| err.to_string())? {
                ar_store::repo_lock::Taken::Yes => Ok(format!(
                    "You hold the lock on {}: land your work, then release it with repo_unlock.",
                    repo.display()
                )),
                ar_store::repo_lock::Taken::HeldBy { holder, since } => Err(format!(
                    "Thread {holder} holds the lock on {} (since {}): wait a little and try again.",
                    repo.display(),
                    ar_store::threads::relative_time(now(), since)
                )),
            }
        } else if ar_store::repo_lock::release(&dir, &repo, &caller.id).map_err(|err| err.to_string())? {
            Ok(format!("Released the lock on {}.", repo.display()))
        } else {
            Ok(format!("You didn't hold the lock on {}.", repo.display()))
        }
    }

    /// Stops the turn thread `id` is in for the agent of `caller`, as the
    /// user's Stop does, with a line saying who stopped it and why.
    fn stop_thread(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        reason: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = self.reachable_thread(caller, id)?;
        let name = self.caller_name(caller);
        // A thread that isn't loaded runs no turn.
        let stopped = self
            .runners
            .get(&target.id)
            .cloned()
            .is_some_and(|runner| runner.update(cx, |runner, cx| runner.stop_for(&name, reason, cx)));
        if !stopped {
            return Ok(format!("Thread {id} isn't in a turn: there's nothing to stop."));
        }
        tracing::info!(thread = %target.id, by = %caller.id, "Stopped by another thread");
        Ok(format!(
            "Stopped thread {id}: its turn ended and its running tools were killed. Its folder, commits and \
             conversation stay, and what was sent to it waits. A message (thread_send) has it go on; to keep its \
             ticket's work from going on until it's resumed, use task_pause instead."
        ))
    }

    /// Renames thread `id`, which `caller` reaches or is, as an agent's rename:
    /// it stands, and the app doesn't name the chat again.
    fn rename_thread_for(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        title: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = if id.trim() == caller.id { caller.clone() } else { self.reachable_thread(caller, id)? };
        let name = self.rename_thread(&target.repo, &target.id, title, TitleSource::Agent, cx)?;
        tracing::info!(thread = %target.id, by = %caller.id, "Renamed by an agent");
        Ok(format!("Renamed thread {} to \"{name}\".", target.id))
    }

    /// Who the agent of `caller` is, by name, for the lines of a thread it
    /// stops or pauses: its bot's name, or its thread's title.
    pub(super) fn caller_name(&self, caller: &ThreadRef) -> String {
        if let Some(bot) = self.bot_of_any_thread(&caller.id) {
            return bot.name.clone();
        }
        match self.workspace.thread(&caller.repo, &caller.id) {
            Some(meta) if !meta.title.trim().is_empty() => meta.title.trim().to_owned(),
            _ => format!("thread {}", caller.id),
        }
    }

    pub(super) fn deliver_thread_message(
        &self,
        from: &ThreadRef,
        to: &ThreadRef,
        runner: &gpui::Entity<crate::runner::ThreadRunner>,
        text: String,
        card: MessageCard,
        cx: &mut Context<Self>,
    ) -> crate::runner::GoOn {
        let group = self.notice_group(from);
        let bot = self.bot_of_any_thread(&to.id).is_some();
        runner.update(cx, |runner, cx| {
            let go_on = runner.go_on_if_free(cx);
            if bot {
                let notice = BotNotice { group, origin: Origin::Thread, card, kind: NoticeKind::Message(text) };
                runner.queue_bot_notice(notice, cx);
            } else {
                runner.deliver_cards(text, Origin::Thread, vec![card], cx);
            }
            // A turn another thread (or the user) stopped goes on with a message from another thread.
            if go_on == crate::runner::GoOn::NotPaused {
                runner.release_stopped(cx);
            }
            go_on
        })
    }

    fn worker_ticket(&self, thread: &ThreadRef) -> Option<&ar_tasks::Task> {
        let tasks = self.tasks.tasks();
        tasks.executed_by(thread).or_else(|| {
            tasks.all().filter(|task| task.threads.executing.as_ref() == Some(thread)).max_by_key(|task| task.updated)
        })
    }

    pub(super) fn notice_group(&self, thread: &ThreadRef) -> String {
        self.worker_ticket(thread).map_or_else(|| thread.id.clone(), ar_tasks::Task::key)
    }

    /// The latest instruction in the worker's conversation came from this bot.
    pub(super) fn last_bot_stop(&self, worker: &ThreadRef, bot_thread: &str, cx: &Context<Self>) -> bool {
        let Some(runner) = self.runners.get(&worker.id) else { return false };
        let last = runner.read(cx).transcript.items.iter().rev().find(|item| matches!(item, Item::User { .. }));
        matches!(last, Some(Item::User { origin: Origin::Thread, cards, .. })
            if cards.iter().any(|card| card.source.as_ref().is_some_and(|source| source.thread == bot_thread)
                && stop_instruction(&card.text)))
    }

    pub(super) fn worker_completed(&self, thread: &ThreadRef, cx: &Context<Self>) -> bool {
        use ar_tasks::history::{Cause, Change};

        let Some(task) = self.worker_ticket(thread) else { return false };
        let Some(runner) = self.runners.get(&thread.id) else { return false };
        let started = runner
            .read(cx)
            .transcript
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::User { at, .. } => Some(*at),
                _ => None,
            })
            .flatten()
            .unwrap_or_else(now);
        self.tasks.history(task.id).iter().rev().take_while(|entry| entry.at >= started.saturating_sub(20)).any(
            |entry| {
                matches!(entry.change, Change::Status { cause: Some(Cause::Completed), .. })
                    && matches!(&entry.actor, ar_tasks::Actor::Agent { thread: by } if by == thread)
            },
        )
    }

    fn tells_bot_about_turn(&self, thread: &ThreadRef, id: &str, cx: &Context<Self>) -> bool {
        let Some(task) = self.worker_ticket(thread) else { return true };
        let party = ar_tasks::Assignee::Bot { id: id.to_owned() };
        (task.is_open() && task.works_for() == party)
            || (task.is_open()
                && self
                    .tasks
                    .tasks()
                    .all()
                    .any(|other| other.is_open() && other.works_for() == party && other.blocked_by.contains(&task.id)))
            || self.worker_completed(thread, cx)
            || self
                .runners
                .get(&thread.id)
                .is_some_and(|runner| runner.read(cx).transcript.requests().any(|request| request.prompt.is_some()))
    }

    /// Tells the threads watching `thread` what `event` was, and ends the
    /// watches it ends.
    pub(crate) fn fire_watches(
        &mut self,
        thread: &ThreadRef,
        event: &ThreadEvent,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let (event, said, pause) = match event {
            ThreadEvent::TurnEnded { more_waiting: false, last_reply, .. } => {
                (WatchEvent::TurnEnd, last_reply.clone(), None)
            }
            ThreadEvent::Failed { error } => (WatchEvent::Error, Some(error.clone()), None),
            ThreadEvent::Interrupted => (WatchEvent::Error, None, None),
            ThreadEvent::Paused { since } => (WatchEvent::Paused, None, Some(*since)),
            ThreadEvent::MarkedDone => (WatchEvent::Done, None, None),
            ThreadEvent::Running | ThreadEvent::Corresponding | ThreadEvent::TurnEnded { .. } => return Vec::new(),
        };
        self.tell_watchers_but(thread, event, said.as_deref(), pause, None, cx)
    }

    /// Tells the threads watching `thread` it asks something, but for
    /// `asked`, the bot's thread it asked, which knows.
    pub(crate) fn thread_asking(&mut self, thread: &ThreadRef, asked: Option<&str>, cx: &mut Context<Self>) {
        self.tell_watchers_but(thread, WatchEvent::Question, None, None, asked, cx);
    }

    fn tell_watchers_but(
        &mut self,
        thread: &ThreadRef,
        event: WatchEvent,
        said: Option<&str>,
        pause: Option<i64>,
        except: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Vec<String> {
        let watches = self.links.all();
        let (mut fire, mut ended) = links::fired(&watches, &thread.id, event);
        fire.retain(|watch| Some(watch.watcher.id.as_str()) != except);
        if fire.is_empty() && ended.is_empty() {
            return Vec::new();
        }
        let name = self.thread_name(thread);
        let said = said.map(str::trim).filter(|said| !said.is_empty());
        let shortened_body = said.map(shortened);
        let mut replied_to = Vec::new();
        for watch in fire {
            let bot = self.bot_of_any_thread(&watch.watcher.id);
            if event == WatchEvent::TurnEnd
                && !watch.reply
                && bot.is_some_and(|bot| !self.tells_bot_about_turn(thread, &bot.id, cx))
            {
                continue;
            }
            let bot = bot.cloned();
            // Two threads watching each other would wake each other without end.
            if let Err(why) = self.link_guard.admit(&thread.id, &watch.watcher.id, now()) {
                tracing::warn!("Stopped thread {} watching {}: {why}", watch.watcher.id, thread.id);
                ended.push(ar_data::Entity::id(watch));
                continue;
            }
            let body = if watch.reply && event == WatchEvent::TurnEnd { said } else { shortened_body.as_deref() };
            let to = ThreadRef { repo: watch.watcher.repo.clone(), id: watch.watcher.id.clone() };
            match self.load_runner(&to.repo, &to.id, cx) {
                Some(runner) => {
                    if let Some(since) = pause {
                        let card = self.thread_card(thread, String::new());
                        let notice = PauseNotice {
                            origin: Origin::Thread,
                            thread: thread.id.clone(),
                            since,
                            label: name.clone(),
                            card,
                            offer: self.limit_offer_notice(thread, cx),
                        };
                        runner
                            .update(cx, |runner, cx| runner.queue_pause_notice(self.notice_group(thread), notice, cx));
                        continue;
                    }
                    let text = notice(&name, event, watch.reply, body);
                    let display = match (watch.reply, event, body) {
                        (true, WatchEvent::TurnEnd, Some(reply)) => reply.to_owned(),
                        _ => notice("This thread", event, watch.reply, body),
                    };
                    let card = self.thread_card(thread, display);
                    if let Some(bot) = bot {
                        let group = self.notice_group(thread);
                        let kind = if event == WatchEvent::Question {
                            NoticeKind::Request { text, pending: None }
                        } else {
                            NoticeKind::Message(text)
                        };
                        let ticket = self.worker_ticket(thread).map(|task| task.id);
                        let notice = BotNotice { group, origin: Origin::Thread, card, kind };
                        self.route_bot_notice(&bot.id, ticket, notice, cx);
                    } else {
                        runner.update(cx, |runner, cx| runner.deliver_cards(text, Origin::Thread, vec![card], cx));
                    }
                    if watch.reply && event == WatchEvent::TurnEnd && body.is_some() {
                        replied_to.push(to.id);
                    }
                }
                None => ended.push(ar_data::Entity::id(watch)),
            }
        }
        ended.dedup();
        if let Err(err) = self.links.remove(ended) {
            tracing::warn!("Couldn't end the watches on thread {}: {err}", thread.id);
        }
        replied_to
    }

    pub(super) fn thread_card(&self, thread: &ThreadRef, text: String) -> MessageCard {
        let meta = self.workspace.thread(&thread.repo, &thread.id);
        let title = if let Some(task) =
            self.tasks.tasks().executed_by(thread).or_else(|| self.tasks.tasks().planned_by(thread))
        {
            format!("{} · {}", task.id, task.title)
        } else if let Some(side) = self.side_of_thread(&thread.id) {
            let label = TaskId::named(&side.ticket).map_or_else(|| side.ticket.clone(), |id| id.to_string());
            format!("{label} · side thread")
        } else if let Some(bot) = self.bot_of_thread(&thread.id) {
            bot.name.clone()
        } else {
            meta.map(|meta| meta.title.trim()).filter(|title| !title.is_empty()).unwrap_or("Thread").to_owned()
        };
        MessageCard { title, text, source: self.message_source(thread) }
    }

    /// Finds the source of a message saved before its card stored the repo.
    pub(super) fn message_thread(&self, id: &str) -> Option<ThreadRef> {
        self.workspace
            .chat_repos()
            .map(Path::to_path_buf)
            .chain(self.bots.iter().chain(&self.deleted_bots).map(|bot| self.bot_store.home(&bot.id)))
            .find(|repo| self.workspace.thread(repo, id).is_some())
            .map(|repo| ThreadRef { repo, id: id.to_owned() })
    }

    pub(super) fn message_source(&self, thread: &ThreadRef) -> Option<MessageSource> {
        let meta = self.workspace.thread(&thread.repo, &thread.id)?;
        Some(MessageSource { repo: thread.repo.clone(), thread: thread.id.clone(), agent: meta.agent })
    }

    /// How a thread is named to another: its id and title.
    pub(super) fn thread_name(&self, thread: &ThreadRef) -> String {
        match self.workspace.thread(&thread.repo, &thread.id) {
            Some(meta) if !meta.title.trim().is_empty() => format!("thread {} ({})", thread.id, meta.title.trim()),
            _ => format!("thread {}", thread.id),
        }
    }
}

/// Recognizes direct requests to end or suspend work in a bot's last message.
fn stop_instruction(text: &str) -> bool {
    text.split(['.', '!', '?', '\n']).any(|sentence| {
        let sentence = sentence.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '*' | '>'));
        let sentence = sentence.to_ascii_lowercase();
        let sentence = sentence.strip_prefix("please ").unwrap_or(&sentence);
        let directives = [
            "stop",
            "stop work",
            "stop here",
            "stop now",
            "stop for",
            "stop on",
            "pause",
            "pause work",
            "pause here",
            "pause now",
            "pause for",
            "pause on",
            "stand down",
            "hold off",
            "end your turn",
            "do not continue",
            "don't continue",
        ];
        directives.iter().any(|directive| {
            sentence == *directive
                || sentence.strip_prefix(directive).is_some_and(|rest| {
                    rest.starts_with([',', ':']) || (directive.contains(' ') && rest.starts_with(' '))
                })
        })
    })
}

/// What a watcher is told about `event` in the thread `name`: a reply to its
/// message, or what the thread it watches did.
fn notice(name: &str, event: WatchEvent, reply: bool, said: Option<&str>) -> String {
    let said = said.map_or_default(|said| format!(":\n\n{said}"));
    match (reply, event) {
        (true, WatchEvent::TurnEnd) if said.is_empty() => format!("Reply from {name}: it ended its turn without one."),
        (true, WatchEvent::TurnEnd) => format!("Reply from {name}{said}"),
        (true, WatchEvent::Done) => format!("{name} was marked done before it replied."),
        (true, _) => format!("{name} couldn't reply: its turn failed or stopped{said}"),
        (false, WatchEvent::TurnEnd) => format!("{name} finished a turn{said}"),
        (false, WatchEvent::Question) => format!("{name} asks the user something and waits."),
        (false, WatchEvent::Error) => format!("{name}'s turn failed or stopped{said}"),
        (false, WatchEvent::Paused) => unreachable!("pause notices are rendered on delivery"),
        (false, WatchEvent::Done) => format!("{name} was marked done; watching it ends."),
    }
}

fn link(thread: &ThreadRef) -> Thread {
    Thread { repo: thread.repo.clone(), id: thread.id.clone() }
}

/// `text`, cut to [`MESSAGE_MOST`] characters.
fn shortened(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MESSAGE_MOST) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// A thread's state, in a word, as other agents read it.
fn state_word(state: ThreadState) -> &'static str {
    match state {
        ThreadState::Running => "running",
        ThreadState::Idle => "idle",
        ThreadState::Interrupted => "interrupted",
        ThreadState::Failed => "failed",
        ThreadState::Paused => "paused",
        ThreadState::Done => "done",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_say_who_did_what() {
        let name = "thread b (Fix login)";
        assert_eq!(
            notice(name, WatchEvent::TurnEnd, true, Some("Fixed it")),
            "Reply from thread b (Fix login):\n\nFixed it"
        );
        assert_eq!(
            notice(name, WatchEvent::TurnEnd, true, None),
            "Reply from thread b (Fix login): it ended its turn without one."
        );
        assert_eq!(
            notice(name, WatchEvent::Question, false, None),
            "thread b (Fix login) asks the user something and waits."
        );
        assert!(notice(name, WatchEvent::Error, true, Some("Overloaded")).ends_with("stopped:\n\nOverloaded"));
        assert_eq!(shortened(&"x".repeat(MESSAGE_MOST + 5)).chars().count(), MESSAGE_MOST + 1);
    }

    fn bot(id: &str, name: &str) -> Bot {
        Bot {
            version: 3,
            id: id.into(),
            name: name.into(),
            purpose: String::new(),
            agent: ar_agents::AgentKind::Claude,
            model: None,
            effort: None,
            side_threads: true,
            side_model: None,
            thread: format!("home-{id}"),
            created: 0,
            session_started: None,
            deleted: None,
        }
    }

    #[test]
    fn a_worker_reaches_the_bot_it_works_for_by_id_or_name() {
        let bots = [bot("hubie", "Hubie"), bot("docs", "Docs Keeper")];
        let reachable = || {
            [("/work/app", "worker"), ("/work/wg", "other"), ("/bots/hubie", "home-hubie"), ("/bots/docs", "home-docs")]
                .map(|(repo, id)| (PathBuf::from(repo), id))
        };
        let find = |caller: &str, target: &str| find_thread(caller, reachable(), &bots, target);
        let home = ThreadRef { repo: "/bots/hubie".into(), id: "home-hubie".into() };
        for target in ["bot:hubie", "Hubie", "hubie", " HUBIE ", "home-hubie"] {
            assert_eq!(find("worker", target), Ok(home.clone()), "{target}");
        }
        assert_eq!(find("worker", "docs keeper").unwrap().id, "home-docs");
        // Another repo's thread, by its id.
        assert_eq!(find("worker", "other"), Ok(ThreadRef { repo: "/work/wg".into(), id: "other".into() }));
        assert!(find("worker", "bot:nobody").unwrap_err().contains("There's no bot bot:nobody"));
        assert!(find("worker", "Nobody").unwrap_err().contains("There's no thread Nobody"));
        // A bot doesn't message its own thread.
        assert!(find("home-hubie", "Hubie").unwrap_err().contains("That's this conversation"));
    }
}
