//! One open document, edited in place: its title, the editor, and the autosave that saves what's
//! typed as versions. The Documents screen hosts one beside its tree and history; a chat hosts
//! another in its side view.
//!
//! The document is read again after every commit that touches the library, so what an agent's
//! tools write shows without asking. Edits are saved by a debounced autosave: a burst of typing
//! makes one version.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Context, ElementId, Entity, EventEmitter, FontWeight, Global, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::notification::Notification;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use crate::clock::now;
use crate::data::{self, Live};
use crate::ui::copy_button::CopyFeedback;
use crate::ui::doc_editor::{DocEditor, DocEditorEvent};
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_data::{Error, Hub, Reader};
use ar_store::threads::relative_time;
use ar_tasks::documents::{self, Applied, DocAction, DocId, DocState, DocVersion, Document, Op};
use ar_tasks::{Actor, Role, TaskId};

/// How long after the last edit the document is saved.
const SAVE_IDLE: Duration = Duration::from_secs(2);
/// The longest an edit waits to be saved, while typing doesn't pause.
const SAVE_LONGEST: Duration = Duration::from_secs(30);

/// The kinds of entity a document's page shows: the library, and the tickets that link into it.
const KINDS: &[&str] = &["doc_folder", "document", "doc_version", "task"];

/// The widest the document's column is, as the design keeps every column of reading.
const COLUMN: f32 = 720.;

/// A ticket that links the open document.
#[derive(Debug, Clone)]
pub(super) struct Backlink {
    pub id: TaskId,
    pub title: String,
    pub deleted: bool,
}

/// What's read about the open document: its versions, newest last, and who links it.
#[derive(Debug, Clone)]
pub(super) struct Detail {
    pub doc: Document,
    pub versions: Vec<DocVersion>,
    pub backlinks: Vec<Backlink>,
    /// The folder it's in, as a path.
    pub place: String,
}

impl Detail {
    fn latest(&self) -> Option<&DocVersion> {
        self.versions.last()
    }
}

/// What a document pane tells the window.
pub enum DocPaneEvent {
    /// What's typed in a ticket's plan, to write through the task's rules (so the assignee and
    /// the worker are told as for any plan written): answered by [`DocPane::plan_refused`] if it
    /// wasn't.
    WritePlan { task: TaskId, text: String },
}

/// Who wrote a version, as a person would say it.
pub(super) fn author(actor: &Actor) -> String {
    match actor {
        Actor::Operator => "You".to_owned(),
        Actor::Bot { id } => id.clone(),
        Actor::Agent { .. } => "Agent".to_owned(),
        Actor::App => "The app".to_owned(),
    }
}

/// Applies `op` as the user. A refusal or a failure is shown as a toast.
pub(super) fn apply(hub: &Hub, op: Op, cx: &mut App) -> Option<Applied> {
    let action = DocAction::new(Role::Operator, op);
    match hub.apply(&ar_tasks::data::actor(&Role::Operator), &action) {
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

/// Shows `note` as a toast in the window.
pub(super) fn tell(note: Notification, cx: &mut App) {
    crate::ui::notifications::toast(note, cx);
}

/// Says what was done, as a toast.
pub(super) fn done(what: impl Into<SharedString>, cx: &mut App) {
    tell(Notification::success(what), cx);
}

/// The panes alive, so the app can save what's typed in them as it quits.
#[derive(Default)]
struct OpenPanes(Vec<WeakEntity<DocPane>>);

impl Global for OpenPanes {}

/// Saves the edits waiting in every document pane, now: on quitting and on closing the window.
pub fn flush_all(cx: &mut App) {
    let panes = cx.try_global::<OpenPanes>().map_or_default(|panes| panes.0.clone());
    for pane in panes {
        if let Some(pane) = pane.upgrade() {
            pane.update(cx, DocPane::flush);
        }
    }
}

pub struct DocPane {
    hub: Arc<Hub>,
    /// Hears the commits that touch what's shown.
    _live: Entity<Live<()>>,
    /// The document open, and what's known of it.
    pub(crate) key: Option<DocId>,
    pub(super) detail: Option<Detail>,
    editor: Entity<DocEditor>,
    /// The version of the open document the editor was last given; a newer one was committed since
    /// if it differs from the latest.
    loaded: u32,
    /// An old version shown read-only in place of the current one.
    pub(super) viewing: Option<u32>,
    /// When the edits not yet saved began, and the timer that saves them.
    dirty_since: Option<Instant>,
    save: Option<Task<()>>,
    /// The title being edited in the header.
    title: Option<(Entity<InputState>, Subscription)>,
    scroll: ScrollHandle,
    copy: Entity<CopyFeedback>,
    /// The editor takes the keys once drawn, as after being opened beside a chat.
    refocus: bool,
    _editor_events: Subscription,
    _live_events: Subscription,
}

impl EventEmitter<DocPaneEvent> for DocPane {}

impl DocPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let hub = data::hub(cx);
        let live = Live::new(KINDS, |_| Ok(()), cx);
        let scroll = ScrollHandle::new();
        let editor = cx.new(|cx| DocEditor::new("", cx).scroll_with(scroll.clone()));
        let editor_events = cx.subscribe(&editor, |this, _, _: &DocEditorEvent, cx| this.edited(cx));
        let live_events = cx.observe(&live, |this, _, cx| this.refresh(cx));
        let weak = cx.weak_entity();
        let panes = cx.default_global::<OpenPanes>();
        panes.0.retain(|pane| pane.upgrade().is_some());
        panes.0.push(weak);
        Self {
            hub,
            _live: live,
            key: None,
            detail: None,
            editor,
            loaded: 0,
            viewing: None,
            dirty_since: None,
            save: None,
            title: None,
            scroll,
            copy: CopyFeedback::new(cx),
            refocus: false,
            _editor_events: editor_events,
            _live_events: live_events,
        }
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
            let place = documents::folder_path(read, doc.folder)?;
            Ok(Some(Detail { doc, versions, backlinks, place }))
        };
        self.hub.read(read).unwrap_or_else(|err| {
            tracing::error!("Could not read {key}: {err}");
            None
        })
    }

    /// Reads the open document again after a commit, taking in a newer version unless there are
    /// edits here that aren't saved.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.key {
            self.detail = self.read_detail(key);
            if self.detail.is_none() {
                self.key = None;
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

    /// Opens document `key`, saving what was typed in the one before.
    pub fn open(&mut self, key: DocId, cx: &mut Context<Self>) {
        self.flush(cx);
        self.title = None;
        self.viewing = None;
        self.detail = self.read_detail(key);
        self.key = self.detail.as_ref().map(|_| key);
        self.loaded = 0;
        self.show_latest(true, cx);
        cx.notify();
    }

    /// Gives the keyboard to the editor once it's drawn.
    pub fn focus(&mut self, cx: &mut Context<Self>) {
        self.refocus = true;
        cx.notify();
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

    /// Saves the edits made, as one new version. Done when the typing pauses, on leaving the
    /// document, and as the app quits.
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        self.save = None;
        if self.dirty_since.take().is_none() {
            return;
        }
        cx.notify();
        let (Some(key), Some(detail)) = (self.key, &self.detail) else { return };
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
            cx.emit(DocPaneEvent::WritePlan { task: plan.task, text });
        } else if let Some(Applied::Document { version, .. }) =
            apply(&self.hub, Op::Update { key, text, note: None }, cx)
        {
            self.loaded = version;
        }
    }

    /// The plan wasn't written (the reason was shown): what was typed stays unsaved until the next edit.
    pub fn plan_refused(&mut self, cx: &mut Context<Self>) {
        self.dirty_since.get_or_insert_with(Instant::now);
        cx.notify();
    }

    // ---- the open document ----

    pub(super) fn start_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        if let (Some(key), Some(detail)) = (self.key, &self.detail)
            && !title.is_empty()
            && title != detail.doc.title
        {
            apply(&self.hub, Op::Rename { key, title }, cx);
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
        if let Some(key) = self.key
            && apply(&self.hub, Op::Archive { key }, cx).is_some()
        {
            done(format!("Archived {key}. Restore it to edit."), cx);
        }
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.key
            && apply(&self.hub, Op::Restore { key }, cx).is_some()
        {
            done(format!("Restored {key}"), cx);
        }
    }

    // ---- history ----

    /// Shows version `n` read-only in place of the current one.
    pub(super) fn view_version(&mut self, n: u32, cx: &mut Context<Self>) {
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
        let (Some(key), Some(n), Some(detail)) = (self.key, self.viewing, &self.detail) else { return };
        let Some(text) = detail.versions.iter().find(|version| version.n == n).map(|version| version.text.clone())
        else {
            return;
        };
        let note = Some(format!("Restored version {n}"));
        if apply(&self.hub, Op::Update { key, text, note }, cx).is_some() {
            self.viewing = None;
            done(format!("Restored version {n}"), cx);
            // The new version is read in with the commit; show it now.
            self.detail = self.read_detail(key);
            self.show_latest(true, cx);
            cx.notify();
        }
    }
}

impl Render for DocPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.refocus) {
            self.editor.update(cx, |editor, cx| editor.focus(window, cx));
        }
        let Some(detail) = self.detail.clone() else {
            return div().flex_1().min_w_0().h_full().into_any_element();
        };
        let theme = cx.theme().clone();
        let doc = &detail.doc;
        let archived = doc.state == DocState::Archived;
        let title = match &self.title {
            Some((input, _)) => div()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.cancel_title(window, cx);
                    }
                }))
                .child(Input::new(input).large())
                .into_any_element(),
            None => div()
                .id("document-title")
                .h_9()
                .truncate()
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_text()
                .on_click(cx.listener(|this, _, window, cx| this.start_title(window, cx)))
                .child(SharedString::from(doc.title.clone()))
                .into_any_element(),
        };
        let unsaved = self.unsaved();
        let saved = div()
            .id("document-saved")
            .flex_none()
            .role(gpui::Role::Image)
            .aria_label(if unsaved { "Unsaved changes" } else { "Saved" })
            .tooltip(move |window, cx| {
                Tooltip::new(if unsaved { "Unsaved changes" } else { "Saved" }).build(window, cx)
            })
            .child(icon(IconName::CloudCheck, IconSize::Sm).text_color(if unsaved {
                theme.primary
            } else {
                theme.muted_foreground
            }));
        let (key, state) = (doc.id, doc.state);
        let meta = h_flex()
            .h_7()
            .gap_2()
            .text(Text::Sm, cx)
            .text_color(theme.muted_foreground)
            .child(SharedString::from(key.key()))
            .child(CopyFeedback::button(
                &self.copy,
                ElementId::from(("document-key-copy", usize::try_from(key.0).unwrap_or_default())),
                key.key(),
                cx,
            ))
            .child(icon(IconName::Folder, IconSize::Sm))
            .child(div().min_w_0().truncate().child(SharedString::from(detail.place.clone())))
            .when(archived, |meta| meta.child(div().flex_none().text_color(theme.warning).child("Archived")))
            .child(div().flex_1())
            .child(saved)
            .child(
                Button::new("document-archive")
                    .ghost()
                    .small()
                    .icon(icon(if archived { IconName::ArchiveRestore } else { IconName::Archive }, IconSize::Sm))
                    .label(if archived { "Restore" } else { "Archive" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if state == DocState::Archived {
                            this.restore(cx);
                        } else {
                            this.archive(cx);
                        }
                    })),
            );
        let past = self.viewing.and_then(|n| detail.versions.iter().find(|version| version.n == n));
        let strip = past.map(|version| {
            h_flex()
                .h_10()
                .mt_2()
                .px_3()
                .gap_2()
                .rounded_md()
                .bg(theme.secondary)
                .text(Text::Sm, cx)
                .child(icon(IconName::RotateCcw, IconSize::Sm).text_color(theme.muted_foreground))
                .child(div().flex_1().min_w_0().truncate().child(SharedString::from(format!(
                    "Version {} of {}, by {}, {} ago",
                    version.n,
                    doc.id,
                    author(&version.author),
                    relative_time(now(), version.written),
                ))))
                .child(
                    Button::new("document-back")
                        .ghost()
                        .small()
                        .label("Back to current")
                        .on_click(cx.listener(|this, _, _, cx| this.back_to_current(cx))),
                )
                .when(!archived, |strip| {
                    strip.child(
                        Button::new("document-restore-version")
                            .primary()
                            .small()
                            .label("Restore this version")
                            .on_click(cx.listener(|this, _, _, cx| this.restore_version(cx))),
                    )
                })
        });
        div()
            .id("document-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(COLUMN))
                    .mx_auto()
                    .px_8()
                    .py_8()
                    .gap_1()
                    .child(title)
                    .child(meta)
                    .children(strip)
                    .child(div().pt_4().min_h_64().child(self.editor.clone())),
            )
            .into_any_element()
    }
}
