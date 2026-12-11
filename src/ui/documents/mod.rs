//! Documents: the app-wide library of rich-text documents, in folders. The sidebar is the folder
//! tree; the main area is the open document, edited in place (`ui::doc_editor`) with its history
//! and the tickets that link it beside it.
//!
//! The library is read from the local data layer through a [`Live`] query, so what an agent's
//! tools write shows without asking. Everything the user changes goes through [`DocAction`].
//! Edits are saved as versions by a debounced autosave: a burst of typing makes one version.

mod page;
mod sidebar;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, ScrollHandle, SharedString, Subscription, Task, Window,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::notification::Notification;

use super::copy_button::CopyFeedback;
use super::doc_editor::{DocEditor, DocEditorEvent};
use crate::data::{self, Live};
use ar_data::{Error, Hub, Reader};
use ar_store::ui_state::{SidebarGroup, SidebarState};
use ar_tasks::documents::{
    self, Applied, DocAction, DocId, DocState, DocVersion, Document, Folder, FolderFilter, FolderId, Op,
};
use ar_tasks::{Role, TaskId};

/// How long after the last edit the document is saved.
const SAVE_IDLE: Duration = Duration::from_secs(2);
/// The longest an edit waits to be saved, while typing doesn't pause.
const SAVE_LONGEST: Duration = Duration::from_secs(30);

/// The kinds of entity the screen shows: the library, and the tasks that link into it.
const KINDS: &[&str] = &["doc_folder", "document", "doc_version", "task"];

/// Every folder and document, as last committed.
#[derive(Debug, Clone, Default)]
pub struct Library {
    folders: Vec<Folder>,
    docs: Vec<Document>,
}

fn read_library(read: &Reader<'_>) -> Result<Library, Error> {
    Ok(Library { folders: documents::folders(read)?, docs: documents::list(read, FolderFilter::All, true, "")? })
}

/// A ticket that links the open document.
#[derive(Debug, Clone)]
struct Backlink {
    id: TaskId,
    title: String,
    deleted: bool,
}

/// What's read about the open document: its versions, newest last, and who links it.
#[derive(Debug, Clone)]
struct Detail {
    doc: Document,
    versions: Vec<DocVersion>,
    backlinks: Vec<Backlink>,
}

impl Detail {
    fn latest(&self) -> Option<&DocVersion> {
        self.versions.last()
    }
}

/// What Documents tells the window.
pub enum DocumentsEvent {
    /// A ticket in "Referenced by" was clicked.
    OpenTicket(TaskId),
    /// What's typed in a ticket's plan, to write through the task's rules (so the assignee and
    /// the worker are told as for any plan written): answered by [`Documents::plan_refused`] if
    /// it wasn't.
    WritePlan { task: TaskId, text: String },
}

/// A folder being renamed in the tree.
struct Renaming {
    id: FolderId,
    input: Entity<InputState>,
    _events: Subscription,
}

pub struct Documents {
    hub: Arc<Hub>,
    /// The library's query, which keeps being followed while it's held.
    _query: Entity<Live<Library>>,
    library: Library,
    expanded: BTreeSet<SidebarGroup>,
    /// The document open, and what's known of it.
    open: Option<DocId>,
    detail: Option<Detail>,
    editor: Entity<DocEditor>,
    /// The version of the open document the editor was last given; a newer one was committed since
    /// if it differs from the latest.
    loaded: u32,
    /// An old version shown read-only in place of the current one.
    viewing: Option<u32>,
    /// When the edits not yet saved began, and the timer that saves them.
    dirty_since: Option<Instant>,
    save: Option<Task<()>>,
    /// The title being edited in the header.
    title: Option<(Entity<InputState>, Subscription)>,
    renaming: Option<Renaming>,
    /// The folder new documents and folders go in.
    target: Option<FolderId>,
    search: Entity<InputState>,
    scroll: ScrollHandle,
    copy: Entity<CopyFeedback>,
    _editor_events: Subscription,
    _live: Subscription,
    _search_events: Subscription,
}

impl EventEmitter<DocumentsEvent> for Documents {}

impl Documents {
    pub fn new(sidebar: &SidebarState, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = data::hub(cx);
        let live = Live::new(KINDS, read_library, cx);
        let library = live.read(cx).get().clone();
        let scroll = ScrollHandle::new();
        let editor = cx.new(|cx| DocEditor::new("", cx).scroll_with(scroll.clone()));
        let editor_events = cx.subscribe(&editor, |this, _, _: &DocEditorEvent, cx| this.edited(cx));
        let live_events = cx.observe(&live, |this, live, cx| {
            this.library = live.read(cx).get().clone();
            this.refresh(cx);
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search documents"));
        let search_events = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let expanded = sidebar
            .expanded
            .iter()
            .filter(|group| matches!(group, SidebarGroup::DocFolder(_) | SidebarGroup::DocsArchived))
            .cloned()
            .collect();
        let mut this = Self {
            hub,
            _query: live,
            library,
            expanded,
            open: None,
            detail: None,
            editor,
            loaded: 0,
            viewing: None,
            dirty_since: None,
            save: None,
            title: None,
            renaming: None,
            target: None,
            search,
            scroll,
            copy: CopyFeedback::new(cx),
            _editor_events: editor_events,
            _live: live_events,
            _search_events: search_events,
        };
        if let Some(key) = sidebar.document.as_deref().and_then(|key| key.parse().ok()) {
            this.open_document(key, cx);
        }
        this
    }

    /// Notes in `sidebar` what's open here, to keep with the rest of the window's state.
    pub fn note(&self, sidebar: &mut SidebarState) {
        sidebar.expanded.retain(|group| !matches!(group, SidebarGroup::DocFolder(_) | SidebarGroup::DocsArchived));
        sidebar.expanded.extend(self.expanded.iter().cloned());
        sidebar.document = self.open.map(DocId::key);
    }

    fn is_open(&self, group: &SidebarGroup) -> bool {
        self.expanded.contains(group)
    }

    fn toggle(&mut self, group: SidebarGroup, cx: &mut Context<Self>) {
        if !self.expanded.remove(&group) {
            self.expanded.insert(group);
        }
        cx.notify();
    }

    // ---- writing ----

    /// Applies `op` as the user. A refusal or a failure is shown as a toast.
    fn apply(&self, op: Op, cx: &mut App) -> Option<Applied> {
        let action = DocAction::new(Role::Operator, op);
        match self.hub.apply(&ar_tasks::data::actor(&Role::Operator), &action) {
            Ok(_) => action.take(),
            Err(err) => {
                let why = match err {
                    Error::Refused(why) => why.to_string(),
                    err => format!("Couldn't save the document: {err}"),
                };
                tell(Notification::error(why), cx);
                None
            }
        }
    }

    /// Says what was done, as a toast.
    fn done(what: impl Into<SharedString>, cx: &mut App) {
        tell(Notification::success(what), cx);
    }

    // ---- reading ----

    fn read_detail(&self, key: DocId) -> Option<Detail> {
        let read = |read: &Reader<'_>| -> Result<Option<Detail>, Error> {
            let Some(doc) = documents::document(read, key)? else { return Ok(None) };
            let versions = documents::versions(read, key)?;
            let backlinks = documents::backlinks(read, key)?
                .into_iter()
                .map(|task| Backlink { id: task.id, title: task.title, deleted: task.deleted })
                .collect();
            Ok(Some(Detail { doc, versions, backlinks }))
        };
        self.hub.read(read).unwrap_or_else(|err| {
            tracing::error!("Could not read {key}: {err}");
            None
        })
    }

    /// Reads the open document again after a commit, taking in a newer version unless there are
    /// edits here that aren't saved.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.open {
            self.detail = self.read_detail(key);
            if self.detail.is_none() {
                self.open = None;
            } else {
                self.show_latest(false, cx);
            }
        }
        cx.notify();
    }

    /// Gives the editor the latest version when it hasn't it yet (or `force`), unless the user's
    /// edits are waiting to be saved or an old version is shown.
    fn show_latest(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        let archived = detail.doc.state == DocState::Archived;
        let (latest, text) = (detail.doc.latest, detail.latest().map(|version| version.text.clone()));
        let editing = self.dirty_since.is_some() && !force;
        let past = self.viewing.is_some() && !force;
        self.editor.update(cx, |editor, cx| {
            if !editing && !past && (force || latest != self.loaded) {
                editor.set_markdown(text.as_deref().unwrap_or_default(), cx);
            }
            editor.set_read_only(archived || past, cx);
        });
        if !editing && !past {
            self.loaded = latest;
        }
    }

    /// The documents not archived, newest first, with the folders holding each
    /// (`Guides/Releases`), for finding them from anywhere.
    pub fn for_search(&self) -> Vec<(DocId, String, String)> {
        let folder_path = |mut at: Option<FolderId>| {
            let mut names = Vec::new();
            // Folders are never deep, and a loop in the data mustn't hang the app.
            while let Some(folder) = at.and_then(|id| self.library.folders.iter().find(|folder| folder.id == id)) {
                names.push(folder.name.as_str());
                at = folder.parent;
                if names.len() > 32 {
                    break;
                }
            }
            names.reverse();
            names.join("/")
        };
        let mut docs: Vec<&Document> = self.library.docs.iter().filter(|doc| doc.state == DocState::Active).collect();
        docs.sort_by_key(|doc| std::cmp::Reverse(doc.updated));
        docs.into_iter().map(|doc| (doc.id, doc.title.clone(), folder_path(doc.folder))).collect()
    }

    // ---- opening ----

    pub fn open_document(&mut self, key: DocId, cx: &mut Context<Self>) {
        self.flush(cx);
        self.title = None;
        self.viewing = None;
        self.detail = self.read_detail(key);
        self.open = self.detail.as_ref().map(|_| key);
        self.loaded = 0;
        self.show_latest(true, cx);
        if let Some(detail) = &self.detail {
            self.target = detail.doc.folder;
        }
        cx.notify();
    }

    pub fn new_document(&mut self, folder: Option<FolderId>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Applied::Document { key, .. }) =
            self.apply(Op::Create { title: "Untitled".into(), folder, text: String::new(), ticket: None }, cx)
        else {
            return;
        };
        if let Some(folder) = folder {
            self.expanded.insert(SidebarGroup::DocFolder(folder.0));
        }
        self.open_document(key, cx);
        self.start_title(window, cx);
    }

    pub fn new_folder(&mut self, parent: Option<FolderId>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Applied::Folder(id)) = self.apply(Op::CreateFolder { name: "New folder".into(), parent }, cx) else {
            return;
        };
        if let Some(parent) = parent {
            self.expanded.insert(SidebarGroup::DocFolder(parent.0));
        }
        self.target = Some(id);
        self.start_rename(id, "New folder", window, cx);
    }

    // ---- saving ----

    /// The editor changed the document: save it once the typing pauses.
    fn edited(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let since = *self.dirty_since.get_or_insert(now);
        let wait = SAVE_IDLE.min((since + SAVE_LONGEST).saturating_duration_since(now));
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, Self::flush);
        }));
        cx.notify();
    }

    /// Whether edits are waiting to be saved.
    fn unsaved(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Saves the edits made, as one new version. Done when the typing pauses, and on leaving the
    /// document.
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        self.save = None;
        if self.dirty_since.take().is_none() {
            return;
        }
        cx.notify();
        let (Some(key), Some(detail)) = (self.open, &self.detail) else { return };
        if self.viewing.is_some() || detail.doc.state == DocState::Archived {
            return;
        }
        let text = self.editor.read(cx).markdown();
        if detail.latest().is_some_and(|version| version.text == text) {
            return;
        }
        // A plan is saved by its ticket's rules, which the window applies; it makes the next version.
        let plan = self.hub.read(|read| documents::plan_of(read, key)).ok().flatten();
        if let Some(plan) = plan {
            self.loaded = detail.doc.latest.saturating_add(1);
            cx.emit(DocumentsEvent::WritePlan { task: plan.task, text });
        } else if let Some(Applied::Document { version, .. }) = self.apply(Op::Update { key, text, note: None }, cx) {
            self.loaded = version;
        }
    }

    /// The plan wasn't written (the reason was shown): what was typed stays unsaved until the next edit.
    pub fn plan_refused(&mut self, cx: &mut Context<Self>) {
        self.dirty_since.get_or_insert_with(Instant::now);
        cx.notify();
    }

    // ---- the open document ----

    fn start_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        let title = detail.doc.title.clone();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Title");
            input.set_value(title, window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_title(window, cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.title = Some((input, events));
        cx.notify();
    }

    fn commit_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((input, _)) = self.title.take() else { return };
        let title = input.read(cx).value().trim().to_owned();
        if let (Some(key), Some(detail)) = (self.open, &self.detail)
            && !title.is_empty()
            && title != detail.doc.title
        {
            self.apply(Op::Rename { key, title }, cx);
        }
        self.editor.update(cx, |editor, cx| editor.focus(window, cx));
        cx.notify();
    }

    fn cancel_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.title.take().is_some() {
            self.editor.update(cx, |editor, cx| editor.focus(window, cx));
            cx.notify();
        }
    }

    fn archive(&mut self, cx: &mut Context<Self>) {
        self.flush(cx);
        if let Some(key) = self.open
            && self.apply(Op::Archive { key }, cx).is_some()
        {
            Self::done(format!("Archived {key}. Restore it to edit."), cx);
        }
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.open
            && self.apply(Op::Restore { key }, cx).is_some()
        {
            Self::done(format!("Restored {key}"), cx);
        }
    }

    fn set_archived(&mut self, key: DocId, archived: bool, cx: &mut Context<Self>) {
        if self.open == Some(key) {
            self.flush(cx);
        }
        let op = if archived { Op::Archive { key } } else { Op::Restore { key } };
        if self.apply(op, cx).is_some() {
            Self::done(if archived { format!("Archived {key}") } else { format!("Restored {key}") }, cx);
        }
    }

    fn move_document(&mut self, key: DocId, folder: Option<FolderId>, cx: &mut Context<Self>) {
        if self.apply(Op::Move { key, folder }, cx).is_some() {
            let place = folder.map_or_else(|| "the library".to_owned(), |id| self.folder_path(id));
            Self::done(format!("Moved {key} to {place}"), cx);
        }
    }

    fn move_folder(&mut self, id: FolderId, parent: Option<FolderId>, cx: &mut Context<Self>) {
        if self.apply(Op::MoveFolder { id, parent }, cx).is_some() {
            if let Some(parent) = parent {
                self.expanded.insert(SidebarGroup::DocFolder(parent.0));
            }
            Self::done("Moved the folder", cx);
        }
    }

    fn delete_folder(&mut self, id: FolderId, cx: &mut Context<Self>) {
        if self.apply(Op::DeleteFolder { id }, cx).is_some() {
            self.expanded.remove(&SidebarGroup::DocFolder(id.0));
            if self.target == Some(id) {
                self.target = None;
            }
            Self::done("Deleted the folder", cx);
        }
    }

    // ---- history ----

    /// Shows version `n` read-only in place of the current one.
    fn view_version(&mut self, n: u32, cx: &mut Context<Self>) {
        self.flush(cx);
        let Some(detail) = &self.detail else { return };
        if n == detail.doc.latest {
            self.back_to_current(cx);
            return;
        }
        let Some(text) = detail.versions.iter().find(|version| version.n == n).map(|version| version.text.clone())
        else {
            return;
        };
        self.viewing = Some(n);
        self.editor.update(cx, |editor, cx| {
            editor.set_markdown(&text, cx);
            editor.set_read_only(true, cx);
        });
        cx.notify();
    }

    fn back_to_current(&mut self, cx: &mut Context<Self>) {
        self.viewing = None;
        self.show_latest(true, cx);
        cx.notify();
    }

    /// Saves the old version shown as a new version, which becomes the current one.
    fn restore_version(&mut self, cx: &mut Context<Self>) {
        let (Some(key), Some(n), Some(detail)) = (self.open, self.viewing, &self.detail) else { return };
        let Some(text) = detail.versions.iter().find(|version| version.n == n).map(|version| version.text.clone())
        else {
            return;
        };
        let note = Some(format!("Restored version {n}"));
        if self.apply(Op::Update { key, text, note }, cx).is_some() {
            self.viewing = None;
            Self::done(format!("Restored version {n}"), cx);
            // The new version is read in with the commit; show it now.
            self.detail = self.read_detail(key);
            self.show_latest(true, cx);
            cx.notify();
        }
    }

    // ---- folders ----

    /// `id`'s name with its parents', such as `Guides / Release`.
    fn folder_path(&self, id: FolderId) -> String {
        let mut names = Vec::new();
        let mut at = Some(id);
        while let Some(current) = at {
            let Some(folder) = self.library.folders.iter().find(|folder| folder.id == current) else { break };
            names.push(folder.name.clone());
            at = folder.parent;
            if names.len() > self.library.folders.len() {
                break;
            }
        }
        names.reverse();
        names.join(" / ")
    }

    /// Whether `id` is `of` or inside it.
    fn within(&self, id: FolderId, of: FolderId) -> bool {
        let mut at = Some(id);
        for _ in 0..=self.library.folders.len() {
            match at {
                Some(current) if current == of => return true,
                Some(current) => {
                    at = self
                        .library
                        .folders
                        .iter()
                        .find(|folder| folder.id == current)
                        .and_then(|folder| folder.parent);
                }
                None => return false,
            }
        }
        false
    }

    fn start_rename(&mut self, id: FolderId, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let name = name.to_owned();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(name, window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_rename(cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.renaming = Some(Renaming { id, input, _events: events });
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else { return };
        let name = renaming.input.read(cx).value().trim().to_owned();
        let changed = self.library.folders.iter().any(|folder| folder.id == renaming.id && folder.name != name);
        if !name.is_empty() && changed {
            self.apply(Op::RenameFolder { id: renaming.id, name }, cx);
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming.take().is_some() {
            cx.notify();
        }
    }
}

/// Shows `note` as a toast in the window.
fn tell(note: Notification, cx: &mut App) {
    super::notifications::toast(note, cx);
}
