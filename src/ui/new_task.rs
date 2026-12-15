//! The new task dialog, as in Linear: where it goes, a title and a
//! description, its properties as chips, and Create task (Ctrl+Enter), with
//! "Create more" to stay for the next one. It floats over the window or,
//! expanded, fills the main area. What's typed is kept as a draft.

use std::path::Path;

use gpui::{
    AnyElement, AppContext as _, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Escape, Input, InputEvent, InputState, TextareaState};
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};

use super::attachments;
use super::board::status_icon;
use super::places;
use super::sidebar::path_name;
use super::task_files::{self, Editor};
use super::task_picker::{Field, Props, Target, priority_label, priority_mark};
use super::workspace::WorkspaceView;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::ui_state::NewTaskDraft;
use ar_tasks::{Assignee, FileStore, Host, NewHost, NewTask, Op, Priority, Status};

/// The dialog's width when it floats.
const WIDTH: f32 = 720.;

/// A new task being written.
pub struct NewTaskForm {
    pub title: gpui::Entity<InputState>,
    pub description: gpui::Entity<TextareaState>,
    pub props: Props,
    pub create_more: bool,
    pub expanded: bool,
    /// Whether it shows; a closed one keeps what was typed.
    pub open: bool,
    focus: FocusHandle,
}

impl NewTaskForm {
    /// What to keep of it, or nothing when there's nothing to keep.
    pub fn draft(&self, cx: &gpui::App) -> Option<NewTaskDraft> {
        let title = self.title.read(cx).value().to_string();
        let description = self.description.read(cx).value().to_string();
        let empty = title.trim().is_empty() && description.trim().is_empty();
        (self.open || !empty).then(|| NewTaskDraft {
            open: self.open,
            expanded: self.expanded,
            create_more: self.create_more,
            title,
            description,
            properties: serde_json::to_value(&self.props).unwrap_or_default(),
        })
    }
}

impl WorkspaceView {
    /// Opens the new task dialog, with what was typed last time if it wasn't
    /// made; `status` sets where it starts, from a board column.
    pub(super) fn open_new_task(&mut self, status: Option<Status>, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.new_task.is_none() {
            let draft = places::store().read(|state| state.board_drafts.new_task.clone());
            self.board.new_task = Some(self.new_task_form(draft.as_ref(), window, cx));
        }
        let repo = self.default_repo();
        let assignee = self.board_only("assignee").filter(|who| who == "me").map(|_| Assignee::operator());
        if let Some(form) = &mut self.board.new_task {
            let fresh = !form.open && form.title.read(cx).value().trim().is_empty();
            if fresh {
                form.props.repo = repo;
                if let Some(assignee) = assignee {
                    form.props.assignee = assignee;
                }
            }
            if let Some(status) = status {
                form.props.status = status;
            }
            form.open = true;
        }
        self.focus_new_task(window, cx);
        cx.notify();
    }

    /// Opens the dialog again after a restart, if it was open.
    pub(super) fn restore_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = places::store().read(|state| state.board_drafts.new_task.clone()) else { return };
        self.board.new_task = Some(self.new_task_form(Some(&draft), window, cx));
        if draft.open {
            self.focus_new_task(window, cx);
        }
    }

    /// The one value the board is filtered on for `field`, if it's filtered on just one.
    fn board_only(&self, field: &str) -> Option<String> {
        let filters = self.task_filters();
        filters
            .clause(field)
            .filter(|clause| !clause.negate && clause.values.len() == 1)
            .map(|clause| clause.values[0].clone())
    }

    /// The repo new tasks go to: the one the board is filtered on, else the open one.
    fn default_repo(&self) -> Option<std::path::PathBuf> {
        self.board_only("repo")
            .filter(|repo| repo != "none")
            .map(std::path::PathBuf::from)
            .or_else(|| self.workspace.active().map(Path::to_path_buf))
    }

    fn new_task_form(&self, draft: Option<&NewTaskDraft>, window: &mut Window, cx: &mut Context<Self>) -> NewTaskForm {
        let title = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Task title");
            if let Some(draft) = draft {
                input.set_value(draft.title.clone(), window, cx);
            }
            input
        });
        let description = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 16).placeholder("Add description…");
            if let Some(draft) = draft {
                let dirs = Editor::NewTask.dirs(&FileStore::app());
                input.set_value(attachments::editor_content(&draft.description, &dirs), window, cx);
            }
            input
        });
        cx.subscribe_in(&title, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary, .. } = event {
                if *secondary {
                    this.create_new_task(window, cx);
                } else if let Some(form) = &this.board.new_task {
                    form.description.update(cx, |input, cx| input.focus(window, cx));
                }
            }
        })
        .detach();
        cx.subscribe_in(&description, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = event {
                this.create_new_task(window, cx);
            }
        })
        .detach();
        let mut props = draft
            .and_then(|draft| Props::from_draft(draft.properties.clone()).ok())
            .unwrap_or_else(|| Props { repo: self.default_repo(), ..Props::default() });
        // Blockers deleted since don't come back.
        props.blocked_by.retain(|id| self.tasks.tasks().get(*id).is_some());
        // A project archived since doesn't come back either.
        props.in_project =
            props.in_project.filter(|id| self.tasks.project(*id).is_some_and(|project| !project.archived));
        NewTaskForm {
            title,
            description,
            props,
            create_more: draft.is_some_and(|draft| draft.create_more),
            expanded: draft.is_some_and(|draft| draft.expanded),
            open: draft.is_some_and(|draft| draft.open),
            focus: cx.focus_handle(),
        }
    }

    /// Puts the cursor in the dialog's title.
    pub(super) fn focus_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(form) = self.board.new_task.as_ref().filter(|form| form.open) {
            form.title.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// Hides the dialog, keeping what was typed for next time.
    fn close_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.board.picker.take_if(|picker| picker.target == Target::Draft);
        if let Some(form) = &mut self.board.new_task {
            form.open = false;
        }
        self.focus_board(window, cx);
        cx.notify();
    }

    fn new_task_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.board.picker.as_ref().is_some_and(|picker| picker.target == Target::Draft) {
            self.close_picker(window, cx);
        } else {
            self.close_new_task(window, cx);
        }
    }

    /// Makes the task written in the dialog. With "Create more" the dialog
    /// stays for the next one, keeping its properties; otherwise the task opens.
    fn create_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.board.new_task else { return };
        let title = form.title.read(cx).value().trim().to_owned();
        if title.is_empty() {
            form.title.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        let purpose = form.description.read(cx).value().trim_end().to_owned();
        let props = form.props.clone();
        let create_more = form.create_more;
        // What was pasted, dropped or picked into it is kept with the task it makes.
        let store = FileStore::app();
        let files = Editor::NewTask.staged(&store, &purpose);
        let new = NewTask {
            files: files.clone(),
            title,
            purpose,
            repo: props.repo.clone(),
            project: props.in_project,
            assignee: props.assignee,
            agent: props.agent,
            strongest: props.strongest,
            priority: props.priority,
            parent: props.parent,
            blocked_by: props.blocked_by.clone(),
            host: props
                .linear_team
                .clone()
                .map(|team| Box::new(NewHost { host: Some(Host::Linear), team, ..NewHost::default() })),
            ready: props.status != Status::Backlog,
            ..NewTask::default()
        };
        let Some(id) = self.task_op(Op::Create(new), cx).and_then(|applied| applied.created) else { return };
        Editor::NewTask.adopt(&store, id, &files);
        if !matches!(props.status, Status::Backlog | Status::ToDo) {
            self.move_task(id, props.status, window, cx);
        }
        if create_more {
            if let Some(form) = &mut self.board.new_task {
                // Where it's made isn't remembered: the next one is local again.
                form.props.linear_team = None;
            }
            if let Some(form) = &self.board.new_task {
                form.title.update(cx, |input, cx| input.set_value("", window, cx));
                form.description.update(cx, |input, cx| input.set_value("", window, cx));
                form.title.update(cx, |input, cx| input.focus(window, cx));
            }
        } else {
            self.board.new_task = None;
            self.board.picker.take_if(|picker| picker.target == Target::Draft);
            places::store().update(|state| state.board_drafts.new_task = None);
            self.select_task(id, window, cx);
        }
        cx.notify();
    }

    /// The dialog over the window, while open and not expanded.
    pub(super) fn render_new_task_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.board.new_task.as_ref().filter(|form| form.open && !form.expanded)?;
        let theme = cx.theme().clone();
        Some(
            div()
                .id("new-task-overlay")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .pt(px(120.))
                .bg(theme.overlay)
                .on_click(cx.listener(|this, _, window, cx| this.close_new_task(window, cx)))
                .child(
                    div()
                        .id("new-task-dialog")
                        .w(px(WIDTH))
                        .max_w_full()
                        .h_auto()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(self.render_new_task_card(form, false, cx)),
                )
                .into_any_element(),
        )
    }

    /// The dialog filling the main area, while expanded.
    pub(super) fn render_new_task_page(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.board.new_task.as_ref().filter(|form| form.open && form.expanded)?;
        Some(
            div()
                .id("new-task-page")
                .flex_1()
                .min_w_0()
                .h_full()
                .p_8()
                .child(div().max_w(px(900.)).mx_auto().child(self.render_new_task_card(form, true, cx)))
                .into_any_element(),
        )
    }

    fn render_new_task_card(&self, form: &NewTaskForm, expanded: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let props = &form.props;
        let repo = props.repo.as_deref().map_or_else(|| "No repo".to_owned(), path_name);
        let chip = |this: &Self, field, mark: AnyElement, label: String, muted: bool, cx: &mut Context<Self>| {
            let content = Self::chip_content(mark, label, muted, cx);
            this.property_chip(field, Target::Draft, content, false, cx)
        };
        let (status_glyph, status_color) = status_icon(props.status, cx);
        let (priority_glyph, priority_color) = priority_mark(props.priority, cx);
        let chips = vec![
            chip(
                self,
                Field::Status,
                icon(status_glyph, IconSize::Sm).text_color(status_color).into_any_element(),
                props.status.label().to_owned(),
                false,
                cx,
            ),
            chip(
                self,
                Field::Priority,
                icon(priority_glyph, IconSize::Sm).text_color(priority_color).into_any_element(),
                if props.priority == Priority::Normal {
                    "Priority".to_owned()
                } else {
                    priority_label(props.priority).to_owned()
                },
                props.priority == Priority::Normal,
                cx,
            ),
            chip(
                self,
                Field::Assignee,
                self.assignee_avatar(&props.assignee, IconSize::Sm, cx),
                if props.assignee == Assignee::Unassigned {
                    "Assignee".to_owned()
                } else {
                    self.assignee_name(&props.assignee)
                },
                props.assignee == Assignee::Unassigned,
                cx,
            ),
            chip(
                self,
                Field::Agent,
                Self::agent_avatar(props.agent.as_ref(), IconSize::Sm, cx),
                match &props.agent {
                    Some(spec) => self.agent_spec_name(spec, cx),
                    None => "Default agent".to_owned(),
                },
                props.agent.is_none(),
                cx,
            ),
            chip(
                self,
                Field::Repo,
                icon(IconName::Folder, IconSize::Sm).text_color(theme.muted_foreground).into_any_element(),
                repo.clone(),
                props.repo.is_none(),
                cx,
            ),
            chip(
                self,
                Field::Project,
                icon(IconName::Boxes, IconSize::Sm).text_color(theme.muted_foreground).into_any_element(),
                props
                    .in_project
                    .and_then(|id| self.tasks.project(id))
                    .map_or_else(|| "Project".to_owned(), |project| project.name.clone()),
                props.in_project.is_none(),
                cx,
            ),
            chip(
                self,
                Field::BlockedBy,
                icon(IconName::OctagonPause, IconSize::Sm).text_color(theme.muted_foreground).into_any_element(),
                match props.blocked_by.as_slice() {
                    [] => "Blocked by".to_owned(),
                    [one] => format!("Blocked by {one}"),
                    many => format!("Blocked by {}", many.len()),
                },
                props.blocked_by.is_empty(),
                cx,
            ),
        ];
        let mut chips = chips;
        // Beside the repo, where Linear is connected with a team on.
        if props.linear_team.is_some() || !self.linear_teams(cx).is_empty() {
            let host = chip(
                self,
                Field::Host,
                match &props.linear_team {
                    Some(_) => crate::ui::assets::host_icon(Host::Linear).size(IconSize::Sm.px()).into_any_element(),
                    None => icon(IconName::Folder, IconSize::Sm).text_color(theme.muted_foreground).into_any_element(),
                },
                match &props.linear_team {
                    Some(team) => format!("Linear · {}", self.linear_team_key(team, cx)),
                    None => "Local".to_owned(),
                },
                props.linear_team.is_none(),
                cx,
            );
            chips.insert(5, host);
        }
        let create_more = form.create_more;
        v_flex()
            .id("new-task-card")
            .track_focus(&form.focus)
            .w_full()
            .p_4()
            .gap_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .text(Text::Sm, cx)
            .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                cx.stop_propagation();
                this.new_task_escape(window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                if keys.key == "escape" {
                    cx.stop_propagation();
                    this.new_task_escape(window, cx);
                } else if keys.key == "enter" && (keys.modifiers.control || keys.modifiers.platform) {
                    cx.stop_propagation();
                    this.create_new_task(window, cx);
                }
            }))
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .px_2()
                            .h_7()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .child(icon(IconName::Folder, IconSize::Sm).text_color(theme.muted_foreground))
                            .child(SharedString::from(repo)),
                    )
                    .child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(div().font_weight(FontWeight::MEDIUM).child("New task"))
                    .child(div().flex_1())
                    .child(
                        Button::new("new-task-expand")
                            .icon(icon(if expanded { IconName::Shrink } else { IconName::Expand }, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip(if expanded { "Collapse" } else { "Expand" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(form) = &mut this.board.new_task {
                                    form.expanded = !form.expanded;
                                }
                                this.focus_new_task(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("new-task-close")
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| this.close_new_task(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(Input::new(&form.title).large().appearance(false)),
                    )
                    .child(
                        Self::takes_files(div().id("new-task-description"), Editor::NewTask, cx)
                            .rounded_md()
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .text(Text::Base, cx)
                            .child(task_files::textarea(&form.description).appearance(false)),
                    ),
            )
            .child(h_flex().flex_wrap().gap_1p5().children(chips))
            .child(div().h(px(1.)).bg(theme.border))
            .child(
                h_flex()
                    .gap_3()
                    .child(Self::attach_button(Editor::NewTask, "new-task-attach", cx))
                    .child(div().flex_1())
                    .child(Switch::new("new-task-more").checked(create_more).label("Create more").small().on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(form) = &mut this.board.new_task {
                                form.create_more = *checked;
                            }
                            cx.notify();
                        }),
                    ))
                    .child(
                        Button::new("new-task-create")
                            .label("Create task")
                            .primary()
                            .small()
                            .tooltip("Ctrl+Enter")
                            .on_click(cx.listener(|this, _, window, cx| this.create_new_task(window, cx))),
                    ),
            )
            .into_any_element()
    }
}
