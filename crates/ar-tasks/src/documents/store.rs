//! Local reads and transactional writes for the document library.

use std::sync::Mutex;

use ar_data::{Action, Entity, Error, Reader, Refused, Tx};
use serde::{Deserialize, Serialize};

use super::{DocId, DocLink, DocState, DocVersion, Document, Folder, FolderFilter, FolderId};
use crate::data::{acts_as, append_history};
use crate::history::{Change, Entry, Field};
use crate::plan::PlanRecord;
use crate::{Actor, Role, Task, TaskId};

/// Reads a document by stable key, including archived documents.
pub fn document(read: &Reader<'_>, key: DocId) -> Result<Option<Document>, Error> {
    read.get(&key.key())
}

/// Reads a version directly, without loading its neighbors.
pub fn version(read: &Reader<'_>, key: DocId, n: u32) -> Result<Option<DocVersion>, Error> {
    read.get(&DocVersion::storage_key(key, n))
}

/// Reads all versions, oldest first.
pub fn versions(read: &Reader<'_>, key: DocId) -> Result<Vec<DocVersion>, Error> {
    // All version IDs for a document have the same dot-terminated prefix.
    read.filter("id >= ?2 AND id < ?3", &[&format!("{key}."), &format!("{key}/")])
}

/// Lists matching document metadata, most recently updated first.
pub fn list(
    read: &Reader<'_>,
    folder: FolderFilter,
    include_archived: bool,
    search: &str,
) -> Result<Vec<Document>, Error> {
    let search = search.trim().to_lowercase();
    let mut docs = read.all::<Document>()?;
    docs.retain(|doc| {
        let in_folder = match folder {
            FolderFilter::All => true,
            FolderFilter::Root => doc.folder.is_none(),
            FolderFilter::Folder(id) => doc.folder == Some(id),
        };
        in_folder
            && (include_archived || doc.state == DocState::Active)
            && (search.is_empty() || doc.title.to_lowercase().contains(&search))
    });
    docs.sort_by_key(|doc| std::cmp::Reverse((doc.updated, doc.id)));
    Ok(docs)
}

/// Lists folders, in sibling order within each parent.
pub fn folders(read: &Reader<'_>) -> Result<Vec<Folder>, Error> {
    let mut folders = read.all::<Folder>()?;
    folders.sort_by_key(|folder| (folder.parent, folder.order, folder.id));
    Ok(folders)
}

/// Where a folder is: its name after its parents', such as `Guides / Release`, and `Library` for
/// the top level (no folder).
pub fn folder_path(read: &Reader<'_>, folder: Option<FolderId>) -> Result<String, Error> {
    let all = read.all::<Folder>()?;
    let mut names = Vec::new();
    let mut at = folder;
    while let Some(current) = at {
        let Some(found) = all.iter().find(|candidate| candidate.id == current) else { break };
        names.push(found.name.clone());
        at = found.parent;
        if names.len() > all.len() {
            break;
        }
    }
    names.reverse();
    Ok(if names.is_empty() { "Library".to_owned() } else { names.join(" / ") })
}

/// The plan kept in document `key`, if it's some ticket's.
pub fn plan_of(read: &Reader<'_>, key: DocId) -> Result<Option<PlanRecord>, Error> {
    Ok(read.filter::<PlanRecord>("json_extract(body, '$.document') = ?2", &[&key.key()])?.into_iter().next())
}

/// Finds tickets from the links they own, including tickets in Recently deleted.
pub fn backlinks(read: &Reader<'_>, key: DocId) -> Result<Vec<Task>, Error> {
    read.filter(
        "EXISTS (SELECT 1 FROM json_each(body, '$.documents') AS link WHERE json_extract(link.value, '$.key') = ?2)",
        &[&key.key()],
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Counter {
    next_doc: u64,
    next_folder: u64,
}

impl Default for Counter {
    fn default() -> Self {
        Self { next_doc: 1, next_folder: 1 }
    }
}

impl Entity for Counter {
    const KIND: &'static str = "doc_counter";

    fn id(&self) -> String {
        "next".into()
    }
}

#[derive(Debug)]
pub enum Op {
    Create { title: String, folder: Option<FolderId>, text: String, ticket: Option<(TaskId, Option<String>)> },
    Update { key: DocId, text: String, note: Option<String> },
    Archive { key: DocId },
    Restore { key: DocId },
    Move { key: DocId, folder: Option<FolderId> },
    Rename { key: DocId, title: String },
    CreateFolder { name: String, parent: Option<FolderId> },
    RenameFolder { id: FolderId, name: String },
    MoveFolder { id: FolderId, parent: Option<FolderId> },
    DeleteFolder { id: FolderId },
    Attach { task: TaskId, link: DocLink },
    Detach { task: TaskId, key: DocId },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    Document { key: DocId, version: u32 },
    Folder(FolderId),
    Link { task: TaskId, key: DocId },
}

#[derive(Debug)]
pub struct DocAction {
    role: Role,
    op: Op,
    done: Mutex<Option<Applied>>,
}

impl DocAction {
    pub fn new(role: Role, op: Op) -> Self {
        Self { role, op, done: Mutex::new(None) }
    }

    /// The result of a successful commit.
    pub fn take(&self) -> Option<Applied> {
        self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }
}

impl Action for DocAction {
    fn name(&self) -> &'static str {
        match self.op {
            Op::Create { .. } => "doc.create",
            Op::Update { .. } => "doc.update",
            Op::Archive { .. } => "doc.archive",
            Op::Restore { .. } => "doc.restore",
            Op::Move { .. } => "doc.move",
            Op::Rename { .. } => "doc.rename",
            Op::CreateFolder { .. } => "folder.create",
            Op::RenameFolder { .. } => "folder.rename",
            Op::MoveFolder { .. } => "folder.move",
            Op::DeleteFolder { .. } => "folder.delete",
            Op::Attach { .. } => "task.attach_doc",
            Op::Detach { .. } => "task.detach_doc",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !acts_as(tx.actor(), &self.role) {
            return Err(Refused::NotAllowed("The document action must use the caller's role".into()));
        }
        let result = run(tx, &self.role, &self.op)?;
        *self.done.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
        Ok(())
    }
}

fn run(tx: &mut Tx<'_>, role: &Role, op: &Op) -> Result<Applied, Refused> {
    match op {
        Op::Create { title, folder, text, ticket } => create(tx, role, title, *folder, text, ticket.as_ref()),
        Op::Update { key, text, note } => {
            let mut doc = require_document(&tx.read(), *key)?;
            // A plan's edit is a version of the plan, which its ticket's rules decide on:
            // approved as written by the operator or the assignee, else proposed.
            if let Some(plan) = plan_of(&tx.read(), *key).map_err(invalid)? {
                let op = crate::tasks::Op::WritePlan {
                    id: plan.task,
                    text: text.clone(),
                    request: None,
                    note: note.clone(),
                };
                crate::data::run_as(tx, role, &op, None)?;
                return Ok(doc_result(&require_document(&tx.read(), *key)?));
            }
            doc.latest = doc.latest.checked_add(1).ok_or_else(|| Refused::Invalid("Version limit reached".into()))?;
            doc.updated = tx.now();
            write_version(tx, &doc, text, role, note.clone());
            tx.put(&doc);
            Ok(doc_result(&doc))
        }
        Op::Archive { key } => set_state(tx, *key, DocState::Archived),
        Op::Restore { key } => set_state(tx, *key, DocState::Active),
        Op::Move { key, folder } => {
            let mut doc = require_document(&tx.read(), *key)?;
            check_folder(&tx.read(), *folder)?;
            if doc.folder != *folder {
                doc.folder = *folder;
                doc.updated = tx.now();
                tx.put(&doc);
            }
            Ok(doc_result(&doc))
        }
        Op::Rename { key, title } => {
            let mut doc = require_document(&tx.read(), *key)?;
            let title = named(title, "A document needs a title")?;
            if doc.title != title {
                doc.title = title;
                doc.updated = tx.now();
                tx.put(&doc);
            }
            Ok(doc_result(&doc))
        }
        Op::CreateFolder { name, parent } => create_folder(tx, name, *parent),
        Op::RenameFolder { id, name } => {
            let mut folder = require_folder(&tx.read(), *id)?;
            let name = named(name, "A folder needs a name")?;
            if folder.name != name {
                folder.name = name;
                tx.put(&folder);
            }
            Ok(Applied::Folder(*id))
        }
        Op::MoveFolder { id, parent } => move_folder(tx, *id, *parent),
        Op::DeleteFolder { id } => delete_folder(tx, *id),
        Op::Attach { task, link } => {
            require_document(&tx.read(), link.key)?;
            change_link(tx, role, *task, link.key, Some(link))
        }
        Op::Detach { task, key } => {
            if plan_of(&tx.read(), *key).map_err(invalid)?.is_some_and(|plan| plan.task == *task) {
                return Err(Refused::Invalid(format!("{key} is {task}'s plan: it stays linked")));
            }
            change_link(tx, role, *task, *key, None)
        }
    }
}

fn create(
    tx: &mut Tx<'_>,
    role: &Role,
    title: &str,
    folder: Option<FolderId>,
    text: &str,
    ticket: Option<&(TaskId, Option<String>)>,
) -> Result<Applied, Refused> {
    let title = named(title, "A document needs a title")?;
    check_folder(&tx.read(), folder)?;
    let mut counter = counter(&tx.read())?;
    let key = DocId(counter.next_doc);
    counter.next_doc = next_number(counter.next_doc)?;
    if let Some((task, label)) = ticket {
        change_link(tx, role, *task, key, Some(&DocLink { key, label: label.clone() }))?;
    }
    let now = tx.now();
    let doc = Document {
        remote: None,
        id: key,
        title,
        folder,
        state: DocState::Active,
        restored: false,
        author: role.actor(),
        created: now,
        updated: now,
        latest: 1,
    };
    write_version(tx, &doc, text, role, None);
    tx.put(&doc);
    tx.put(&counter);
    Ok(doc_result(&doc))
}

/// The library's Plans folder (at its root), made when the first plan needs it.
pub(crate) fn plan_folder(tx: &mut Tx<'_>) -> Result<FolderId, Refused> {
    let found = folders(&tx.read()).map_err(invalid)?;
    if let Some(folder) = found.iter().find(|folder| folder.parent.is_none() && folder.name == crate::plan::FOLDER) {
        return Ok(folder.id);
    }
    let Applied::Folder(id) = create_folder(tx, crate::plan::FOLDER, None)? else {
        unreachable!("a folder was made");
    };
    Ok(id)
}

/// Makes the document of a plan, in the Plans folder and without a version yet: its versions
/// follow, through [`put_plan_version`].
pub(crate) fn new_plan_document(tx: &mut Tx<'_>, title: &str, author: Actor, now: i64) -> Result<DocId, Refused> {
    let folder = plan_folder(tx)?;
    let mut counter = counter(&tx.read())?;
    let key = DocId(counter.next_doc);
    counter.next_doc = next_number(counter.next_doc)?;
    let title = named(title, "A document needs a title")?;
    tx.put(&Document {
        remote: None,
        id: key,
        title,
        folder: Some(folder),
        state: DocState::Active,
        restored: false,
        author,
        created: now,
        updated: now,
        latest: 0,
    });
    tx.put(&counter);
    Ok(key)
}

/// Keeps `version` as a version of the plan's document, and the latest it has.
pub(crate) fn put_plan_version(tx: &mut Tx<'_>, version: &DocVersion) -> Result<(), Refused> {
    let mut doc = require_document(&tx.read(), version.document)?;
    doc.latest = doc.latest.max(version.n);
    doc.updated = doc.updated.max(version.written);
    tx.put(&doc);
    tx.put(version);
    Ok(())
}

/// Links ticket `task` to `key` as its Implementation plan, as the history of the ticket says.
pub(crate) fn link_plan(tx: &mut Tx<'_>, role: &Role, task: TaskId, key: DocId) -> Result<(), Refused> {
    let link = DocLink { key, label: Some(crate::plan::LINK_LABEL.to_owned()) };
    change_link(tx, role, task, key, Some(&link)).map(drop)
}

fn write_version(tx: &mut Tx<'_>, doc: &Document, text: &str, role: &Role, note: Option<String>) {
    tx.put(&DocVersion {
        document: doc.id,
        n: doc.latest,
        text: text.to_owned(),
        author: role.actor(),
        written: tx.now(),
        note,
    });
}

fn doc_result(doc: &Document) -> Applied {
    Applied::Document { key: doc.id, version: doc.latest }
}

/// Archives the document of a done ticket's plan (nothing when it's archived already).
pub(crate) fn archive_plan(tx: &mut Tx<'_>, key: DocId) -> Result<(), Refused> {
    set_state(tx, key, DocState::Archived).map(drop)
}

fn set_state(tx: &mut Tx<'_>, key: DocId, state: DocState) -> Result<Applied, Refused> {
    let mut doc = require_document(&tx.read(), key)?;
    if doc.state != state {
        doc.state = state;
        if state == DocState::Active {
            doc.restored = true;
        }
        doc.updated = tx.now();
        tx.put(&doc);
    }
    Ok(doc_result(&doc))
}

fn create_folder(tx: &mut Tx<'_>, name: &str, parent: Option<FolderId>) -> Result<Applied, Refused> {
    let name = named(name, "A folder needs a name")?;
    check_folder(&tx.read(), parent)?;
    let order = next_sibling_order(&tx.read(), parent)?;
    let mut counter = counter(&tx.read())?;
    let id = FolderId(counter.next_folder);
    counter.next_folder = next_number(counter.next_folder)?;
    tx.put(&Folder { id, name, parent, order });
    tx.put(&counter);
    Ok(Applied::Folder(id))
}

fn move_folder(tx: &mut Tx<'_>, id: FolderId, parent: Option<FolderId>) -> Result<Applied, Refused> {
    let mut folder = require_folder(&tx.read(), id)?;
    if folder.parent != parent {
        let mut ancestor = parent;
        while let Some(at) = ancestor {
            if at == id {
                return Err(Refused::Invalid("A folder cannot contain itself".into()));
            }
            ancestor = require_folder(&tx.read(), at)?.parent;
        }
        folder.parent = parent;
        folder.order = next_sibling_order(&tx.read(), parent)?;
        tx.put(&folder);
    }
    Ok(Applied::Folder(id))
}

fn delete_folder(tx: &mut Tx<'_>, id: FolderId) -> Result<Applied, Refused> {
    let folder = require_folder(&tx.read(), id)?;
    let read = tx.read();
    let id_text = id.0.to_string();
    let has_docs = read
        .count_where::<Document>("CAST(json_extract(body, '$.folder') AS TEXT) = ?2", &[&id_text])
        .map_err(invalid)?
        > 0;
    let has_folders = read
        .count_where::<Folder>("CAST(json_extract(body, '$.parent') AS TEXT) = ?2", &[&id_text])
        .map_err(invalid)?
        > 0;
    if has_docs || has_folders {
        return Err(Refused::Invalid(format!("Folder {} is not empty", id.0)));
    }
    tx.delete::<Folder>(&folder.id());
    Ok(Applied::Folder(id))
}

fn change_link(
    tx: &mut Tx<'_>,
    role: &Role,
    id: TaskId,
    key: DocId,
    link: Option<&DocLink>,
) -> Result<Applied, Refused> {
    ar_data::import::refuse_while_unimported(tx, crate::legacy::DOMAIN)?;
    let mut task = tx
        .read()
        .get::<Task>(&id.key())
        .map_err(invalid)?
        .filter(|task| !task.deleted)
        .ok_or_else(|| Refused::NotFound(format!("There's no task {id}")))?;
    let from = task.documents.clone();
    let position = task.documents.iter().position(|link| link.key == key);
    match (position, link) {
        (Some(at), Some(link)) => task.documents[at] = link.clone(),
        (Some(at), None) => {
            task.documents.remove(at);
        }
        (None, Some(link)) => task.documents.push(link.clone()),
        (None, None) => {}
    }
    if from != task.documents {
        let now = tx.now();
        task.updated = now;
        let change = Change::Set {
            field: Field::Documents,
            from: serde_json::to_value(from).map_err(invalid)?,
            to: serde_json::to_value(&task.documents).map_err(invalid)?,
        };
        tx.put(&task);
        append_history(tx, id, &[Entry { at: now, actor: role.actor(), change }])?;
    }
    Ok(Applied::Link { task: id, key })
}

fn counter(read: &Reader<'_>) -> Result<Counter, Refused> {
    Ok(read.get("next").map_err(invalid)?.unwrap_or_default())
}

fn next_sibling_order(read: &Reader<'_>, parent: Option<FolderId>) -> Result<u64, Refused> {
    let siblings: Vec<Folder> = if let Some(parent) = parent {
        read.filter("CAST(json_extract(body, '$.parent') AS TEXT) = ?2", &[&parent.0.to_string()])
    } else {
        read.filter("json_extract(body, '$.parent') IS NULL", &[])
    }
    .map_err(invalid)?;
    next_number(siblings.iter().map(|folder| folder.order).max().unwrap_or(0))
}

fn check_folder(read: &Reader<'_>, id: Option<FolderId>) -> Result<(), Refused> {
    if let Some(id) = id {
        require_folder(read, id)?;
    }
    Ok(())
}

fn require_folder(read: &Reader<'_>, id: FolderId) -> Result<Folder, Refused> {
    read.get(&id.0.to_string())
        .map_err(invalid)?
        .ok_or_else(|| Refused::NotFound(format!("There's no folder {}", id.0)))
}

fn require_document(read: &Reader<'_>, key: DocId) -> Result<Document, Refused> {
    document(read, key).map_err(invalid)?.ok_or_else(|| Refused::NotFound(format!("There's no document {key}")))
}

fn next_number(n: u64) -> Result<u64, Refused> {
    n.checked_add(1).ok_or_else(|| Refused::Invalid("Number limit reached".into()))
}

fn named(name: &str, missing: &str) -> Result<String, Refused> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Refused::Invalid(missing.into()));
    }
    Ok(name.to_owned())
}

fn invalid(err: impl std::fmt::Display) -> Refused {
    Refused::Invalid(err.to_string())
}

/// One version of a plan as it was written, for [`keep_plan_document`].
#[derive(Debug, Clone)]
pub struct Written {
    pub text: String,
    pub author: Actor,
    /// Unix seconds.
    pub written: i64,
}

/// Makes the document of a plan from the versions it was written in (numbered from 1, in order):
/// the document in the Plans folder, and the key it's kept under. The ticket's link is the caller's.
pub fn keep_plan_document(tx: &mut Tx<'_>, title: &str, versions: &[Written]) -> Result<DocId, Refused> {
    let first = versions.first().ok_or_else(|| Refused::Invalid("A plan has a version".into()))?;
    let document = new_plan_document(tx, title, first.author.clone(), first.written)?;
    for (n, version) in (1..).zip(versions) {
        let (text, author, written) = (version.text.clone(), version.author.clone(), version.written);
        put_plan_version(tx, &DocVersion { document, n, text, author, written, note: None })?;
    }
    Ok(document)
}
