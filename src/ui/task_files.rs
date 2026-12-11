//! A ticket's files at work: what's pasted, dropped or picked into the new
//! task dialog, a ticket's description or its comment box waits in the
//! text's draft until the text is saved, then is kept with the ticket; and
//! the ticket page's Attachments section, which lists them all.

use std::path::PathBuf;

use gpui::{
    AnyElement, Context, Entity, ExternalPaths, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, div, img,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Paste, Textarea, TextareaState};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::attachments::{self, Clipped};
use super::notifications::toast;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::threads::relative_time;
use ar_tasks::files::{self, Staged};
use ar_tasks::{Actor, Edit, FileStore, Op, Task, TaskFile, TaskId};

/// A text of a ticket being written, which files go into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Editor {
    /// The new task dialog's description.
    NewTask,
    /// Ticket `id`'s description, being edited.
    Purpose(TaskId),
    /// Ticket `id`'s comment box.
    Comment(TaskId),
}

impl Editor {
    /// The draft its files wait in until its text is saved.
    pub fn draft(self) -> String {
        match self {
            Self::NewTask => "new".into(),
            Self::Purpose(id) => format!("{}-description", id.key()),
            Self::Comment(id) => format!("{}-comment", id.key()),
        }
    }

    /// Where the files its text embeds are: its draft's folder, then its ticket's.
    pub fn dirs(self, store: &FileStore) -> Vec<PathBuf> {
        let mut dirs = vec![store.draft_dir(&self.draft())];
        if let Self::Purpose(id) | Self::Comment(id) = self {
            dirs.push(store.task_dir(id));
        }
        dirs
    }

    /// The files waiting in its draft that `text` embeds, as the operator's.
    pub fn staged(self, store: &FileStore, text: &str) -> Vec<TaskFile> {
        store.staged(&self.draft(), text, &Actor::Operator, now())
    }

    /// Moves `files` to ticket `id` once its text is saved there, and drops
    /// the rest of the draft's.
    pub fn adopt(self, store: &FileStore, id: TaskId, files: &[TaskFile]) {
        if let Err(err) = store.adopt(&self.draft(), id, files) {
            tracing::error!("Could not keep the files of {id}: {err}");
        }
    }

    /// Drops what waits in its draft, when its text is thrown away.
    pub fn discard(self, store: &FileStore) {
        if let Err(err) = store.discard(&self.draft()) {
            tracing::warn!("Could not drop the files of a draft: {err}");
        }
    }
}

/// The text box of `input`, its files as chips that open them.
pub fn textarea(input: &Entity<TextareaState>) -> Textarea {
    Textarea::new(input)
        .token(|token, window, cx| {
            if super::mentions::is_token(token.token().id()) {
                super::mentions::render_token(token, cx).into_any_element()
            } else {
                attachments::render_file_token(token, window, cx).into_any_element()
            }
        })
        .on_token_click(|click, window, cx| attachments::open_file_token(click.token().id(), window, cx))
}

impl WorkspaceView {
    fn editor_input(&self, editor: Editor) -> Option<Entity<TextareaState>> {
        match editor {
            Editor::NewTask => self.board.new_task.as_ref().map(|form| form.description.clone()),
            Editor::Purpose(id) => self.pages().find_map(|page| {
                page.editing.as_ref().filter(|editing| editing.id == id).and_then(|editing| editing.purpose.clone())
            }),
            Editor::Comment(id) => {
                self.pages().find(|page| page.selected == Some(id)).and_then(|page| page.comment.clone())
            }
        }
    }

    /// Adds what was pasted, dropped or picked into `editor`'s text, at its
    /// cursor: each file copied into the text's draft, and a chip for it.
    pub(super) fn add_to_editor(
        &mut self,
        editor: Editor,
        clipped: Vec<Clipped>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Editor::Purpose(id) = editor
            && self.editor_input(editor).is_none()
        {
            // Picking files took the focus, which saved the description: it opens again for them.
            self.start_editing_purpose(self.host_showing(id), id, window, cx);
        }
        let Some(input) = self.editor_input(editor) else { return };
        let store = FileStore::app();
        let draft = editor.draft();
        let mut staged: Vec<Staged> = Vec::new();
        for item in clipped {
            let kept = match &item {
                Clipped::Image(image) => {
                    store.stage_bytes(&draft, &files::pasted_name(image.media_type, now()), &image.data)
                }
                Clipped::Path(path) => store.stage_copy(&draft, path),
            };
            match kept {
                Ok(file) => staged.push(file),
                Err(err) => {
                    let what = match item {
                        Clipped::Image(..) => "the image".to_owned(),
                        Clipped::Path(path) => path.display().to_string(),
                    };
                    toast(Notification::error(format!("Could not attach {what}: {err}")), cx);
                }
            }
        }
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            attachments::insert_files(input, &staged, window, cx);
        });
        cx.notify();
    }

    /// Attaches the images and files on the clipboard to `editor`'s text;
    /// other pastes go to the text as they are.
    pub(super) fn paste_into(&mut self, editor: Editor, window: &mut Window, cx: &mut Context<Self>) {
        let clipped = attachments::clipboard(cx);
        if clipped.is_empty() {
            return;
        }
        cx.stop_propagation();
        self.add_to_editor(editor, clipped, window, cx);
    }

    /// Asks for files to attach to `editor`'s text.
    pub(super) fn pick_into(editor: Editor, window: &mut Window, cx: &mut Context<Self>) {
        attachments::pick(window, cx, move |this: &mut Self, paths, window, cx| {
            this.add_to_editor(editor, paths.into_iter().map(Clipped::Path).collect(), window, cx);
        });
    }

    /// `element`, taking files pasted into or dropped on `editor`'s text.
    pub(super) fn takes_files<E>(element: E, editor: Editor, cx: &mut Context<Self>) -> E
    where
        E: gpui::InteractiveElement,
    {
        element
            .capture_action(cx.listener(move |this, _: &Paste, window, cx| this.paste_into(editor, window, cx)))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().ring))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                let clipped = paths.paths().iter().cloned().map(Clipped::Path).collect();
                this.add_to_editor(editor, clipped, window, cx);
            }))
    }

    /// The + button that picks files for `editor`'s text.
    pub(super) fn attach_button(editor: Editor, id: &'static str, cx: &mut Context<Self>) -> Button {
        Button::new(id)
            .icon(icon(IconName::Plus, IconSize::Sm))
            .ghost()
            .small()
            .tooltip("Attach files")
            .on_click(cx.listener(move |_, _, window, cx| Self::pick_into(editor, window, cx)))
    }

    /// Keeps the files at `paths` with ticket `id`, listed in its Attachments.
    fn attach_to_ticket(&mut self, id: TaskId, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let store = FileStore::app();
        let mut added = Vec::new();
        for path in paths {
            match store.add(id, &path, &Actor::Operator, now()) {
                Ok(file) => added.push(file),
                Err(err) => toast(Notification::error(format!("Could not attach {}: {err}", path.display())), cx),
            }
        }
        if added.is_empty() {
            cx.notify();
            return;
        }
        if self.task_op(Op::AddFiles { id, files: added.clone(), comment: None }, cx).is_none() {
            for file in added {
                let _ = store.remove(id, &file.id);
            }
        }
        cx.notify();
    }

    /// Takes `file` off ticket `id`: out of its list, out of its description, and off the disk.
    fn remove_attachment(&mut self, id: TaskId, file: &TaskFile, cx: &mut Context<Self>) {
        if self.task_op(Op::RemoveFile { id, file: file.id.clone() }, cx).is_none() {
            return;
        }
        if let Some(task) = self.tasks.tasks().get(id) {
            let purpose = files::without(&task.purpose, &file.id);
            if purpose != task.purpose {
                self.task_op(Op::Edit { id, edit: Edit { purpose: Some(purpose), ..Edit::default() } }, cx);
            }
        }
        if let Err(err) = FileStore::app().remove(id, &file.id) {
            tracing::warn!("Could not delete {} of {id}: {err}", file.name);
        }
        cx.notify();
    }

    /// The ticket's files, from its description and comments and added on
    /// their own: each opens on a click, shows in its folder or comes off;
    /// Attach files (or a drop) adds more. None without files: Attach files
    /// sits beside Add subtask then.
    pub(super) fn render_attachments(&self, task: &Task, cx: &mut Context<Self>) -> Option<AnyElement> {
        if task.files.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let id = task.id;
        let store = FileStore::app();
        let now = now();
        let gallery = attachments::ticket_images(&store.task_dir(id), &task.files);
        let rows: Vec<AnyElement> = task
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let path = store.path(id, file);
                let mark = if file.is_image() && path.is_file() {
                    img(path.clone())
                        .size(IconSize::Xl.px())
                        .flex_none()
                        .rounded_sm()
                        .object_fit(ObjectFit::Cover)
                        .into_any_element()
                } else {
                    div()
                        .size(IconSize::Xl.px())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(attachments::file_icon(&path), IconSize::Md).text_color(theme.muted_foreground))
                        .into_any_element()
                };
                let details = format!(
                    "{} · {} · {}",
                    files::size_label(file.size),
                    self.actor_name(&file.added_by),
                    relative_time(now, file.added)
                );
                let open = path.clone();
                let gallery = gallery.clone();
                let reveal = path.clone();
                let removed = file.clone();
                h_flex()
                    .id(("attachment", index))
                    .group("attachment")
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(move |_, window, cx| super::lightbox::open_attachment(&open, &gallery, window, cx))
                    .child(mark)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(SharedString::from(file.name.clone())))
                            .child(
                                div()
                                    .truncate()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(details)),
                            ),
                    )
                    .child(
                        Button::new(("reveal-attachment", index))
                            .icon(icon(IconName::FolderOpen, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Show in folder")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                cx.reveal_path(&reveal);
                            }),
                    )
                    .when(!task.deleted, |row| {
                        row.child(
                            Button::new(("remove-attachment", index))
                                .icon(icon(IconName::Trash, IconSize::Sm))
                                .ghost()
                                .small()
                                .tooltip("Remove")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.remove_attachment(id, &removed, cx);
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        let count = task.files.len();
        Some(
            v_flex()
                .id("attachments")
                .gap_1()
                .text(Text::Sm, cx)
                .rounded_md()
                .border_1()
                .border_color(gpui::transparent_black())
                .when(!task.deleted, |section| {
                    section.drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().ring)).on_drop(
                        cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                            this.attach_to_ticket(id, paths.paths().to_vec(), cx);
                        }),
                    )
                })
                .child(super::task_detail::section_heading(format!("Attachments {count}"), cx))
                .children(rows)
                .when(!task.deleted, |section| section.child(h_flex().child(Self::attach_files_button(id, cx))))
                .into_any_element(),
        )
    }

    /// Attach files: picks files to add to ticket `id`; files dropped on it
    /// are added too.
    pub(super) fn attach_files_button(id: TaskId, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        div()
            .id("attach-files-target")
            .rounded_md()
            .border_1()
            .border_color(gpui::transparent_black())
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().ring))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                this.attach_to_ticket(id, paths.paths().to_vec(), cx);
            }))
            .child(
                Button::new("attach-files")
                    .icon(icon(IconName::Paperclip, IconSize::Sm))
                    .label("Attach files")
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |_, _, window, cx| {
                        attachments::pick(window, cx, move |this: &mut Self, paths, _, cx| {
                            this.attach_to_ticket(id, paths, cx);
                        });
                    })),
            )
    }
}

/// Where a ticket's text finds its files: the ticket's folder.
pub fn ticket_dir(id: TaskId) -> PathBuf {
    FileStore::app().task_dir(id)
}
