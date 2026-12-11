//! MCP tools for Agent Hub's local Markdown library.

use std::fmt::Write as _;

use ar_data::{Hub, Reader};
use ar_tasks::documents::{self, Applied, DocAction, DocId, DocLink, FolderFilter, FolderId, Op};
use ar_tasks::{Role, Task, TaskId};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub enum Call {
    DocCreate {
        title: String,
        folder: Option<FolderId>,
        text: String,
        ticket: Option<TaskId>,
        label: Option<String>,
    },
    DocGet {
        key: DocId,
        version: Option<u32>,
    },
    DocUpdate {
        key: DocId,
        text: String,
        note: Option<String>,
    },
    DocList {
        #[serde(default, deserialize_with = "present_folder")]
        folder: FolderFilter,
        #[serde(default)]
        include_archived: bool,
        #[serde(default)]
        search: String,
    },
    DocArchive {
        key: DocId,
    },
    DocRestore {
        key: DocId,
    },
    DocMove {
        key: DocId,
        folder: Option<FolderId>,
    },
    DocRename {
        key: DocId,
        title: String,
    },
    FolderCreate {
        name: String,
        parent: Option<FolderId>,
    },
    FolderList {},
    FolderRename {
        id: FolderId,
        name: String,
    },
    FolderMove {
        id: FolderId,
        parent: Option<FolderId>,
    },
    FolderDelete {
        id: FolderId,
    },
    TaskAttachDoc {
        id: Option<TaskId>,
        key: DocId,
        label: Option<String>,
    },
    TaskDetachDoc {
        id: Option<TaskId>,
        key: DocId,
    },
}

pub const NAMES: &[&str] = &[
    "doc_create",
    "doc_get",
    "doc_update",
    "doc_list",
    "doc_archive",
    "doc_restore",
    "doc_move",
    "doc_rename",
    "folder_create",
    "folder_list",
    "folder_rename",
    "folder_move",
    "folder_delete",
    "task_attach_doc",
    "task_detach_doc",
];

/// The list filter distinguishes an omitted folder from an explicit root.
fn present_folder<'de, D: serde::Deserializer<'de>>(input: D) -> Result<FolderFilter, D::Error> {
    Ok(Option::<FolderId>::deserialize(input)?.map_or(FolderFilter::Root, FolderFilter::Folder))
}

pub fn parse(tool: &str, arguments: &Value) -> serde_json::Result<Call> {
    serde_json::from_value(json!({"tool": tool, "arguments": arguments}))
}

pub fn answer(hub: &Hub, role: &Role, own: Option<TaskId>, call: Call) -> Result<String, String> {
    let task = |id: Option<TaskId>| id.or(own).ok_or_else(|| "You have no task here; give the task's id".to_owned());
    let op = match call {
        Call::DocGet { key, version } => return read_doc(hub, key, version),
        Call::DocList { folder, include_archived, search } => {
            let docs = hub.read(|read| documents::list(read, folder, include_archived, &search)).map_err(message)?;
            return pretty(&json!({"documents": docs}));
        }
        Call::FolderList {} => {
            let folders = hub.read(documents::folders).map_err(message)?;
            return pretty(&json!({"folders": folders}));
        }
        Call::DocCreate { title, folder, text, ticket, label } => {
            if ticket.is_none() && label.is_some() {
                return Err("Give a ticket to use a link label".into());
            }
            Op::Create { title, folder, text, ticket: ticket.map(|id| (id, label)) }
        }
        Call::DocUpdate { key, text, note } => Op::Update { key, text, note },
        Call::DocArchive { key } => Op::Archive { key },
        Call::DocRestore { key } => Op::Restore { key },
        Call::DocMove { key, folder } => Op::Move { key, folder },
        Call::DocRename { key, title } => Op::Rename { key, title },
        Call::FolderCreate { name, parent } => Op::CreateFolder { name, parent },
        Call::FolderRename { id, name } => Op::RenameFolder { id, name },
        Call::FolderMove { id, parent } => Op::MoveFolder { id, parent },
        Call::FolderDelete { id } => Op::DeleteFolder { id },
        Call::TaskAttachDoc { id, key, label } => Op::Attach { task: task(id)?, link: DocLink { key, label } },
        Call::TaskDetachDoc { id, key } => Op::Detach { task: task(id)?, key },
    };
    let action = DocAction::new(role.clone(), op);
    hub.apply(&ar_tasks::data::actor(role), &action).map_err(message)?;
    match action.take().ok_or("The document change wasn't made")? {
        Applied::Document { key, version } => pretty(&json!({"key": key, "version": version})),
        Applied::Folder(id) => pretty(&json!({"id": id})),
        Applied::Link { task, key } => pretty(&json!({"ticket": task.to_string(), "key": key})),
    }
}

fn read_doc(hub: &Hub, key: DocId, version: Option<u32>) -> Result<String, String> {
    let data = hub
        .read(|read| {
            let doc = documents::document(read, key)?.ok_or_else(|| refused(format!("There's no document {key}")))?;
            let n = version.unwrap_or(doc.latest);
            let selected = documents::version(read, key, n)?
                .filter(|_| n <= doc.latest)
                .ok_or_else(|| refused(format!("{key} has no version {n}")))?;
            let versions: Vec<_> = documents::versions(read, key)?
                .into_iter()
                .take_while(|v| v.n <= doc.latest)
                .map(|v| json!({"n": v.n, "author": v.author, "written": v.written, "note": v.note}))
                .collect();
            let references: Vec<_> = documents::backlinks(read, key)?.iter().filter_map(|task| {
            let link = task.documents.iter().find(|link| link.key == key)?;
            Some(json!({
                "ticket": task.id.to_string(), "title": task.title, "label": link.label, "deleted": task.deleted,
            }))
        }).collect();
            Ok(json!({
                "document": doc,
                "version": selected.n,
                "text": selected.text,
                "versions": versions,
                "references": references,
            }))
        })
        .map_err(message)?;
    pretty(&data)
}

/// The document section of `task_get`, resolving titles even when archived.
pub fn ticket_links(hub: &Hub, id: TaskId) -> Result<String, String> {
    hub.read(|read| {
        let Some(task) = read.get::<Task>(&id.key())?.filter(|task| !task.deleted) else {
            return Ok(String::new());
        };
        let mut section = String::new();
        if !task.documents.is_empty() {
            section.push_str("\n\nDocuments:");
            for link in &task.documents {
                link_line(read, link, &mut section)?;
            }
        }
        Ok(section)
    })
    .map_err(message)
}

fn link_line(read: &Reader<'_>, link: &DocLink, section: &mut String) -> Result<(), ar_data::Error> {
    let _ = write!(section, "\n- {}", link.key);
    if let Some(doc) = documents::document(read, link.key)? {
        let _ = write!(section, " {}", doc.title);
    }
    if let Some(label) = &link.label {
        let _ = write!(section, " ({label})");
    }
    Ok(())
}

fn refused(reason: String) -> ar_data::Error {
    ar_data::Error::Refused(ar_data::Refused::NotFound(reason))
}

fn message(err: impl std::fmt::Display) -> String {
    err.to_string()
}

fn pretty(answer: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(answer).map_err(message)
}

pub fn definitions() -> Vec<Value> {
    let text = |description: &str| json!({"type": "string", "description": description});
    let folder_id = |description: &str| json!({"type": "integer", "minimum": 1, "description": description});
    let location = |description: &str| json!({"type": ["integer", "null"], "minimum": 1, "description": description});
    let key = text("The document's key, such as DOC-3.");
    let markdown = text("The full Markdown text.");
    let name = text("The folder's name.");
    let id = folder_id("The folder's ID from folder_list.");
    let folder = location("The destination folder's ID. Use null or omit for the root.");
    let parent = location("The parent folder's ID. Use null or omit for the root.");
    let label = text("A label for the link, such as Implementation plan.");
    let ticket = text("The ticket's ID, such as AH-42. Omit to use your own ticket.");
    [
        ("doc_create", "Creates a Markdown document and returns its key. It can also link the document to a ticket.",
            json!({"title": text("The document's title."), "folder": folder, "text": markdown,
                "ticket": text("The ID of a ticket to link, such as AH-42."), "label": label}),
            &["title", "text"][..], false),
        ("doc_get", "Reads a document, including archived documents. Returns the Markdown for the latest or requested version, metadata, version history and linked tickets.",
            json!({"key": key, "version": {"type": "integer", "minimum": 1, "description": "The version to read. Omit for the latest."}}),
            &["key"], true),
        ("doc_update", "Saves new Markdown as the next version of an active document.",
            json!({"key": key, "text": markdown, "note": text("An optional note about what changed.")}), &["key", "text"], false),
        ("doc_list", "Lists document metadata across the library or in one folder. Archived documents are hidden by default.",
            json!({"folder": location("Omit for all folders. Use null for only the root, or give a folder ID."),
                "include_archived": {"type": "boolean", "description": "Include archived documents."},
                "search": text("Case-insensitive text to find in titles.")}), &[], true),
        ("doc_archive", "Archives a document. Its key, versions and ticket links remain readable.",
            json!({"key": key}), &["key"], false),
        ("doc_restore", "Restores an archived document to the active library.", json!({"key": key}), &["key"], false),
        ("doc_move", "Moves a document to a folder or the library root.", json!({"key": key, "folder": folder}), &["key"], false),
        ("doc_rename", "Renames a document. Its key and versions stay the same.",
            json!({"key": key, "title": text("The document's new title.")}), &["key", "title"], false),
        ("folder_create", "Creates a folder and returns its ID.", json!({"name": name, "parent": parent}), &["name"], false),
        ("folder_list", "Lists the library's folders with their IDs, parents and sibling order.", json!({}), &[], true),
        ("folder_rename", "Renames a folder.", json!({"id": id, "name": name}), &["id", "name"], false),
        ("folder_move", "Moves a folder and its contents under another folder or to the library root.",
            json!({"id": id, "parent": parent}), &["id"], false),
        ("folder_delete", "Deletes a folder if it has no child folders or documents, including archived documents.",
            json!({"id": id}), &["id"], false),
        ("task_attach_doc", "Links a document to a ticket. Calling again with the same key sets the link's label.",
            json!({"id": ticket, "key": key, "label": label}), &["key"], false),
        ("task_detach_doc", "Removes a document link from a ticket. The document remains in the library.",
            json!({"id": ticket, "key": key}), &["key"], false),
    ].into_iter().map(|(name, description, properties, required, read_only)| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {"type": "object", "properties": properties, "required": required},
            "annotations": {"readOnlyHint": read_only},
        })
    }).collect()
}
