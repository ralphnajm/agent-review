//! Documents: the app-wide library of rich-text documents, in folders. The sidebar is the folder
//! tree; the main area is the open document, edited in place (`ui::doc_editor`) with its history
//! and the tickets that link it beside it.
//!
//! The library is read from the local data layer through a [`Live`] query, so what an agent's
//! tools write shows without asking. Everything the user changes goes through [`DocAction`].
//! Edits are saved as versions by a debounced autosave: a burst of typing makes one version.

mod page;
mod pane;
mod sidebar;

pub use pane::{DocPane, DocPaneEvent, flush_all};
use pane::{apply as apply_op, done};

use std::collections::BTreeSet;
use std::sync::Arc;

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Subscription, Window};
use gpui_component::input::{InputEvent, InputState};

use crate::data::{self, Live};
use ar_data::{Error, Hub, Reader};
use ar_store::ui_state::{SidebarGroup, SidebarState};
use ar_tasks::TaskId;
use ar_tasks::documents::{self, Applied, DocId, DocState, Document, Folder, FolderFilter, FolderId, Op};

/// The kinds of entity the tree shows: the library.
const KINDS: &[&str] = &["doc_folder", "document"];

/// Every folder and document, as last committed.
#[derive(Debug, Clone, Default)]
pub struct Library {
    folders: Vec<Folder>,
    docs: Vec<Document>,
}

fn read_library(read: &Reader<'_>) -> Result<Library, Error> {
    Ok(Library { folders: documents::folders(read)?, docs: documents::list(read, FolderFilter::All, true, "")? })
}

/// What Documents tells the window.
pub enum DocumentsEvent {
    /// A ticket in "Referenced by" was clicked.
    OpenTicket(TaskId),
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
    /// The document open, edited in place.
    pub(crate) pane: Entity<DocPane>,
    renaming: Option<Renaming>,
    /// The folder new documents and folders go in.
    target: Option<FolderId>,
    search: Entity<InputState>,
    _pane_events: Subscription,
    _live: Subscription,
    _search_events: Subscription,
}

impl EventEmitter<DocumentsEvent> for Documents {}

impl Documents {
    pub fn new(sidebar: &SidebarState, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = data::hub(cx);
        let live = Live::new(KINDS, read_library, cx);
        let library = live.read(cx).get().clone();
        let pane = cx.new(DocPane::new);
        let pane_events = cx.observe(&pane, |_, _, cx| cx.notify());
        let live_events = cx.observe(&live, |this, live, cx| {
            this.library = live.read(cx).get().clone();
            cx.notify();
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
            pane,
            renaming: None,
            target: None,
            search,
            _pane_events: pane_events,
            _live: live_events,
            _search_events: search_events,
        };
        if let Some(key) = sidebar.document.as_deref().and_then(|key| key.parse().ok()) {
            this.open_document(key, cx);
        }
        this
    }

    /// Notes in `sidebar` what's open here, to keep with the rest of the window's state.
    pub fn note(&self, sidebar: &mut SidebarState, cx: &App) {
        sidebar.expanded.retain(|group| !matches!(group, SidebarGroup::DocFolder(_) | SidebarGroup::DocsArchived));
        sidebar.expanded.extend(self.expanded.iter().cloned());
        sidebar.document = self.open(cx).map(DocId::key);
    }

    /// The document open.
    pub(crate) fn open(&self, cx: &App) -> Option<DocId> {
        self.pane.read(cx).key
    }

    /// Whether the library has document `key`, archived or not.
    pub(crate) fn has(&self, key: DocId) -> bool {
        self.library.docs.iter().any(|doc| doc.id == key)
    }

    /// What a link's card says of document `key`: its title, where it is, and whether it's archived.
    pub(crate) fn summary(&self, key: DocId) -> Option<(String, String, bool)> {
        let doc = self.library.docs.iter().find(|doc| doc.id == key)?;
        let place = doc.folder.map_or_else(|| "Library".to_owned(), |folder| self.folder_path(folder));
        Some((doc.title.clone(), place, doc.state == DocState::Archived))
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
        apply_op(&self.hub, op, cx)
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
        self.pane.update(cx, |pane, cx| pane.open(key, cx));
        if let Some(detail) = &self.pane.read(cx).detail {
            self.target = detail.doc.folder;
        }
        cx.notify();
    }

    /// Saves the edits waiting in the open document, as on leaving the screen.
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        self.pane.update(cx, DocPane::flush);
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
        self.pane.update(cx, |pane, cx| pane.start_title(window, cx));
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

    fn set_archived(&mut self, key: DocId, archived: bool, cx: &mut Context<Self>) {
        if self.open(cx) == Some(key) {
            self.flush(cx);
        }
        let op = if archived { Op::Archive { key } } else { Op::Restore { key } };
        if self.apply(op, cx).is_some() {
            done(if archived { format!("Archived {key}") } else { format!("Restored {key}") }, cx);
        }
    }

    fn move_document(&mut self, key: DocId, folder: Option<FolderId>, cx: &mut Context<Self>) {
        if self.apply(Op::Move { key, folder }, cx).is_some() {
            let place = folder.map_or_else(|| "the library".to_owned(), |id| self.folder_path(id));
            done(format!("Moved {key} to {place}"), cx);
        }
    }

    fn move_folder(&mut self, id: FolderId, parent: Option<FolderId>, cx: &mut Context<Self>) {
        if self.apply(Op::MoveFolder { id, parent }, cx).is_some() {
            if let Some(parent) = parent {
                self.expanded.insert(SidebarGroup::DocFolder(parent.0));
            }
            done("Moved the folder", cx);
        }
    }

    fn delete_folder(&mut self, id: FolderId, cx: &mut Context<Self>) {
        if self.apply(Op::DeleteFolder { id }, cx).is_some() {
            self.expanded.remove(&SidebarGroup::DocFolder(id.0));
            if self.target == Some(id) {
                self.target = None;
            }
            done("Deleted the folder", cx);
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
