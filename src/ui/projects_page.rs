//! The Projects screen: the projects in the sidebar, the selected one beside it on its own page,
//! with its fields (name, status, lead, dates, description) edited in place and its tickets listed.
//!
//! Projects are read from the task snapshot (the local store) and changed only through
//! [`ProjectAction`](ar_tasks::ProjectAction)s; a refusal is a toast. What's open is in the
//! sidebar's saved state.

use gpui::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::text::TextView;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use jiff::civil::Date;

use super::board::{Rail, status_icon};
use super::empty::empty_state;
use super::host_mark::{host_chip, host_mark};
use super::sidebar::chevron;
use super::task_picker::mark_slot;
use super::workspace::WorkspaceView;
use crate::ui::assets::host_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::ui_state::SidebarGroup;
use ar_tasks::project_updates::{self, Health, ProjectUpdate, ProjectUpdateId};
use ar_tasks::projects::{NewProject, Op, Project, ProjectEdit, ProjectId, ProjectStatus};
use ar_tasks::{Host, NewHost, Party, Status, TaskId};

/// A date of a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateField {
    Start,
    Target,
}

impl DateField {
    fn label(self) -> &'static str {
        match self {
            Self::Start => "Start date",
            Self::Target => "Target date",
        }
    }
}

/// The text of a project's description as it was last read or written, in its box.
struct Description {
    project: ProjectId,
    input: Entity<TextareaState>,
    /// What the project held when the box last took it, to tell a change made elsewhere from one
    /// being typed.
    held: String,
    _events: Subscription,
}

/// An update being written or edited, in a box in the Updates section.
struct Composer {
    /// The update being edited, none for a new one.
    editing: Option<ProjectUpdateId>,
    health: Health,
    input: Entity<TextareaState>,
    _events: Subscription,
}

/// The Projects screen's live state: what's being typed.
pub struct ProjectsPage {
    /// The name of a project being made, in the sidebar.
    new: Option<(Entity<InputState>, Subscription)>,
    /// The Linear team (its id) the project being made is for; none makes it local. Not
    /// remembered: the next one is local again.
    new_team: Option<String>,
    /// The open project's name, while it's edited.
    name: Option<(Entity<InputState>, Subscription)>,
    /// A date being typed.
    date: Option<(DateField, Entity<InputState>, Subscription)>,
    description: Option<Description>,
    /// The update being written or edited on the open project.
    composer: Option<Composer>,
    scroll: ScrollHandle,
}

impl ProjectsPage {
    pub fn new() -> Self {
        Self {
            new: None,
            new_team: None,
            name: None,
            date: None,
            description: None,
            composer: None,
            scroll: ScrollHandle::new(),
        }
    }
}

impl Default for ProjectsPage {
    fn default() -> Self {
        Self::new()
    }
}

/// A project's status icon and its color.
fn project_icon(status: ProjectStatus, cx: &gpui::App) -> (IconName, Hsla) {
    let theme = cx.theme();
    match status {
        ProjectStatus::Backlog => (IconName::CircleDashed, theme.muted_foreground),
        ProjectStatus::Planned => (IconName::Circle, theme.muted_foreground),
        ProjectStatus::Started => (IconName::CircleDot, theme.info),
        ProjectStatus::Paused => (IconName::CirclePause, theme.warning),
        ProjectStatus::Completed => (IconName::CircleCheck, theme.success),
        ProjectStatus::Cancelled => (IconName::CircleSlash, theme.muted_foreground),
    }
}

/// A health's mark and its color.
fn health_icon(health: Health, cx: &gpui::App) -> (IconName, Hsla) {
    let theme = cx.theme();
    match health {
        Health::OnTrack => (IconName::CircleCheck, theme.success),
        Health::AtRisk => (IconName::TriangleAlert, theme.warning),
        Health::OffTrack => (IconName::CircleAlert, theme.danger),
    }
}

/// When an update was written: how long ago, and that it was changed since.
fn update_time(update: &ProjectUpdate) -> String {
    let now = jiff::Timestamp::now().as_second();
    let ago = match ar_store::threads::relative_time(now, update.created) {
        just if just == "now" => just,
        ago => format!("{ago} ago"),
    };
    if update.edited.is_some() { format!("{ago} · edited") } else { ago }
}

/// A moment in full, local time, for a tooltip.
fn full_time(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds).map_or_else(
        |_| seconds.to_string(),
        |at| at.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string(),
    )
}

/// The days of the week, the month and today, in local time, for the date presets.
fn today() -> Date {
    jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).date()
}

/// The coming Sunday (today, on a Sunday): the end of the week.
fn end_of_week(from: Date) -> Date {
    let mut day = from;
    for _ in 0..7 {
        if day.weekday() == jiff::civil::Weekday::Sunday {
            break;
        }
        match day.tomorrow() {
            Ok(next) => day = next,
            Err(_) => break,
        }
    }
    day
}

/// The last day of `from`'s month.
fn end_of_month(from: Date) -> Date {
    (28..=31).rev().find_map(|day| Date::new(from.year(), from.month(), day).ok()).unwrap_or(from)
}

impl WorkspaceView {
    /// The project open, if it's still there.
    fn open_project(&self) -> Option<&Project> {
        let id: ProjectId = self.sidebar.project.as_deref()?.parse().ok()?;
        self.tasks.project(id)
    }

    /// The tickets in `id`: how many, and how many are done.
    fn project_counts(&self, id: ProjectId) -> (usize, usize) {
        let tickets = self.tasks.tasks().all().filter(|task| task.project == Some(id));
        tickets.fold((0, 0), |(all, done), task| (all + 1, done + usize::from(task.status == Status::Done)))
    }

    /// Applies a project change; a refusal is a toast. The project it made or changed.
    fn project_op(&mut self, op: Op, cx: &mut Context<Self>) -> Option<ProjectId> {
        match self.tasks.apply_project(op) {
            Ok(id) => {
                cx.notify();
                Some(id)
            }
            Err(err) => {
                super::notifications::toast(Notification::error(err.to_string()), cx);
                None
            }
        }
    }

    fn edit_project(&mut self, id: ProjectId, edit: ProjectEdit, cx: &mut Context<Self>) {
        self.project_op(Op::Update { id, edit }, cx);
    }

    pub(super) fn select_project(&mut self, id: ProjectId, cx: &mut Context<Self>) {
        self.sidebar.project = Some(id.key());
        self.projects_page.name = None;
        self.projects_page.date = None;
        self.projects_page.composer = None;
        self.show_rail(Rail::Projects, cx);
    }

    /// Opens the new ticket form with the project already chosen.
    fn new_ticket_in(&mut self, id: ProjectId, window: &mut Window, cx: &mut Context<Self>) {
        self.close_review(window, cx);
        self.show_rail(Rail::Tasks, cx);
        self.open_new_task(None, window, cx);
        if let Some(form) = &mut self.board.new_task {
            form.props.in_project = Some(id);
        }
        cx.notify();
    }

    fn open_ticket(&mut self, id: TaskId, window: &mut Window, cx: &mut Context<Self>) {
        self.select_task(id, window, cx);
    }

    // ---- making a project ----

    /// Starts the name of a new project, for Linear's team `team` (an id) or local.
    fn start_new_project(&mut self, team: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((input, _)) = &self.projects_page.new {
            self.projects_page.new_team = team;
            input.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
            return;
        }
        self.projects_page.new_team = team;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Project name"));
        let events = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, _, cx| match event {
            InputEvent::PressEnter { .. } => this.commit_new_project(input, cx),
            InputEvent::Blur => {
                this.projects_page.new = None;
                this.projects_page.new_team = None;
            }
            _ => {}
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.projects_page.new = Some((input, events));
        cx.notify();
    }

    fn commit_new_project(&mut self, input: &Entity<InputState>, cx: &mut Context<Self>) {
        let name = input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let host = self
            .projects_page
            .new_team
            .clone()
            .map(|team| Box::new(NewHost { host: Some(Host::Linear), team, ..NewHost::default() }));
        let new = NewProject { name: name.clone(), host, ..NewProject::default() };
        if let Some(id) = self.project_op(Op::Create(new), cx) {
            self.projects_page.new = None;
            self.projects_page.new_team = None;
            self.select_project(id, cx);
            super::notifications::toast(Notification::success(format!("Made {id} {name}")), cx);
        }
    }

    // ---- the open project ----

    fn start_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.open_project().map(|project| project.name.clone()) else { return };
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Project name");
            input.set_value(name, window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_name(cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.projects_page.name = Some((input, events));
        cx.notify();
    }

    fn commit_name(&mut self, cx: &mut Context<Self>) {
        let Some((input, _)) = self.projects_page.name.take() else { return };
        let name = input.read(cx).value().trim().to_owned();
        if let Some(project) = self.open_project()
            && !name.is_empty()
            && name != project.name
        {
            let id = project.id;
            self.edit_project(id, ProjectEdit { name: Some(name), ..ProjectEdit::default() }, cx);
        }
        cx.notify();
    }

    fn start_date(&mut self, field: DateField, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.open_project() else { return };
        let current = match field {
            DateField::Start => project.start,
            DateField::Target => project.target,
        };
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("2027-01-15");
            if let Some(date) = current {
                input.set_value(date.to_string(), window, cx);
            }
            input
        });
        let events = cx.subscribe_in(&input, window, move |this, input, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let text = input.read(cx).value().trim().to_owned();
                this.projects_page.date = None;
                this.set_date_text(field, &text, cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.projects_page.date = Some((field, input, events));
        cx.notify();
    }

    /// Sets a date from what was typed: empty clears it.
    fn set_date_text(&mut self, field: DateField, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            self.set_date(field, None, cx);
            return;
        }
        match text.parse::<Date>() {
            Ok(date) => self.set_date(field, Some(date), cx),
            Err(_) => super::notifications::toast(
                Notification::error(format!("A date is written 2027-01-15, not {text:?}")),
                cx,
            ),
        }
        cx.notify();
    }

    fn set_date(&mut self, field: DateField, date: Option<Date>, cx: &mut Context<Self>) {
        let Some(id) = self.open_project().map(|project| project.id) else { return };
        let mut edit = ProjectEdit::default();
        match field {
            DateField::Start => edit.start = Some(date),
            DateField::Target => edit.target = Some(date),
        }
        self.edit_project(id, edit, cx);
    }

    fn set_lead(&mut self, lead: Option<Party>, cx: &mut Context<Self>) {
        if let Some(id) = self.open_project().map(|project| project.id) {
            self.edit_project(id, ProjectEdit { lead: Some(lead), ..ProjectEdit::default() }, cx);
        }
    }

    fn set_status(&mut self, status: ProjectStatus, cx: &mut Context<Self>) {
        if let Some(id) = self.open_project().map(|project| project.id) {
            self.edit_project(id, ProjectEdit { status: Some(status), ..ProjectEdit::default() }, cx);
        }
    }

    fn archive_project(&mut self, archive: bool, cx: &mut Context<Self>) {
        let Some((id, name)) = self.open_project().map(|project| (project.id, project.name.clone())) else { return };
        let op = if archive { Op::Archive(id) } else { Op::Restore(id) };
        if self.project_op(op, cx).is_some() {
            let said = if archive { "Archived" } else { "Restored" };
            super::notifications::toast(Notification::success(format!("{said} {name}")), cx);
        }
    }

    /// Puts the description box on the open project: made for a project newly open, and brought up
    /// to date when the project changed elsewhere and nothing is being typed.
    fn sync_description(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, text)) = self.open_project().map(|project| (project.id, project.description.clone())) else {
            self.projects_page.description = None;
            return;
        };
        if let Some(held) = &mut self.projects_page.description
            && held.project == id
        {
            let typed = held.input.read(cx).value().to_string();
            if held.held != text && typed == held.held {
                held.held.clone_from(&text);
                held.input.update(cx, |input, cx| input.set_value(text, window, cx));
            }
            return;
        }
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 16).placeholder("Add description…");
            input.set_value(text.clone(), window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Blur) {
                this.commit_description(input, cx);
            }
        });
        self.projects_page.description = Some(Description { project: id, input, held: text, _events: events });
    }

    fn commit_description(&mut self, input: &Entity<TextareaState>, cx: &mut Context<Self>) {
        let text = input.read(cx).value().trim_end().to_owned();
        let Some(held) = &mut self.projects_page.description else { return };
        let id = held.project;
        if text == held.held.trim_end() {
            return;
        }
        held.held.clone_from(&text);
        self.edit_project(id, ProjectEdit { description: Some(text), ..ProjectEdit::default() }, cx);
    }

    // ---- updates ----

    /// Applies a project update change; a refusal is a toast. Whether it was made.
    fn update_op(&mut self, op: project_updates::Op, cx: &mut Context<Self>) -> bool {
        match self.tasks.apply_project_update(op) {
            Ok(_) => {
                cx.notify();
                true
            }
            Err(err) => {
                super::notifications::toast(Notification::error(err.to_string()), cx);
                false
            }
        }
    }

    /// Opens the box for a new update, or for `editing`: its text and health.
    fn open_composer(&mut self, editing: Option<ProjectUpdateId>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.open_project().map(|project| project.id) else { return };
        if let Some(composer) = &self.projects_page.composer
            && composer.editing == editing
        {
            composer.input.update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        let (body, health) = match editing {
            Some(id) => match self.tasks.project_updates(project).find(|update| update.id == id) {
                Some(update) => (update.body.clone(), update.health),
                None => return,
            },
            None => (String::new(), self.tasks.project_health(project).unwrap_or(Health::OnTrack)),
        };
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 16).placeholder("Write an update…");
            input.set_value(body, window, cx);
            input
        });
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { secondary: true, .. }) {
                this.commit_composer(cx);
            }
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.projects_page.composer = Some(Composer { editing, health, input, _events: events });
        cx.notify();
    }

    fn set_composer_health(&mut self, health: Health, cx: &mut Context<Self>) {
        if let Some(composer) = &mut self.projects_page.composer {
            composer.health = health;
            cx.notify();
        }
    }

    /// Posts the new update, or saves the edited one, and closes the box; a refusal leaves it open.
    fn commit_composer(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.open_project().map(|project| project.id) else { return };
        let Some(composer) = &self.projects_page.composer else { return };
        let body = composer.input.read(cx).value().to_string();
        let (editing, health) = (composer.editing, composer.health);
        let (op, said) = match editing {
            Some(id) => (project_updates::Op::Edit { id, body: Some(body), health: Some(health) }, "Saved update"),
            None => (project_updates::Op::Post { project, body, health }, "Posted update"),
        };
        if self.update_op(op, cx) {
            self.projects_page.composer = None;
            super::notifications::toast(Notification::success(said), cx);
        }
    }

    fn delete_update(&mut self, id: ProjectUpdateId, cx: &mut Context<Self>) {
        if self.update_op(project_updates::Op::Delete(id), cx) {
            if self.projects_page.composer.as_ref().is_some_and(|composer| composer.editing == Some(id)) {
                self.projects_page.composer = None;
            }
            let view = cx.weak_entity();
            let note = Notification::success("Deleted update").action(move |_, _, _| {
                let view = view.clone();
                Button::new("project-update-undo").label("Undo").small().ghost().on_click(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| this.restore_update(id, cx));
                    window.clear_notifications(cx);
                })
            });
            super::notifications::toast(note, cx);
        }
    }

    fn restore_update(&mut self, id: ProjectUpdateId, cx: &mut Context<Self>) {
        if self.update_op(project_updates::Op::Restore(id), cx) {
            super::notifications::toast(Notification::success("Restored update"), cx);
        }
    }

    /// The box an update is written or edited in.
    fn render_composer(composer: &Composer, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let view = cx.weak_entity();
        let current = composer.health;
        let (glyph, color) = health_icon(current, cx);
        let healths: Vec<(Health, IconName, Hsla)> = Health::ALL
            .into_iter()
            .map(|health| {
                let (glyph, color) = health_icon(health, cx);
                (health, glyph, color)
            })
            .collect();
        let editing = composer.editing.is_some();
        v_flex()
            .id("project-update-composer")
            .w_full()
            .gap_2()
            .p_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.projects_page.composer = None;
                    cx.notify();
                }
            }))
            .child(Textarea::new(&composer.input).appearance(false))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("project-update-health")
                            .ghost()
                            .small()
                            .accessibility_label(format!("Update health: {}", current.label()))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(icon(glyph, IconSize::Sm).text_color(color))
                                    .child(current.label()),
                            )
                            .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                                for (health, glyph, color) in &healths {
                                    let (view, health) = (view.clone(), *health);
                                    menu = menu.item(
                                        PopupMenuItem::new(health.label())
                                            .icon(icon(*glyph, IconSize::Sm).text_color(*color))
                                            .checked(health == current)
                                            .on_click(move |_, _, cx| {
                                                let _ =
                                                    view.update(cx, |this, cx| this.set_composer_health(health, cx));
                                            }),
                                    );
                                }
                                menu
                            }),
                    )
                    .child(div().flex_1())
                    .child(Button::new("project-update-cancel").label("Cancel").ghost().small().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.projects_page.composer = None;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("project-update-post")
                            .label(if editing { "Save" } else { "Post" })
                            .primary()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.commit_composer(cx))),
                    ),
            )
            .into_any_element()
    }

    /// One update: its health, who wrote it and when, a menu, and the text.
    fn render_update(&self, update: &ProjectUpdate, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = update.id;
        let (glyph, color) = health_icon(update.health, cx);
        let view = cx.weak_entity();
        let when = full_time(update.edited.unwrap_or(update.created));
        v_flex()
            .id(SharedString::from(format!("project-update-{}", id.key())))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(format!("{} update {}", update.health.label(), id)))
            .w_full()
            .gap_1()
            .p_2()
            .rounded_lg()
            .bg(theme.secondary)
            .child(
                h_flex()
                    .gap_2()
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(update.health.label()))
                    .child(
                        div()
                            .id(SharedString::from(format!("project-update-time-{}", id.key())))
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .tooltip(move |window, cx| Tooltip::new(when.clone()).build(window, cx))
                            .child(SharedString::from(format!(
                                "{} · {}",
                                self.party_name(&update.author),
                                update_time(update)
                            ))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("project-update-menu-{}", id.key())))
                            .icon(icon(IconName::Ellipsis, IconSize::Sm))
                            .ghost()
                            .small()
                            .accessibility_label(SharedString::from(format!("Options for {id}")))
                            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                                let (edit, delete) = (view.clone(), view.clone());
                                menu.item(
                                    PopupMenuItem::new("Edit").icon(icon(IconName::Pencil, IconSize::Sm)).on_click(
                                        move |_, window, cx| {
                                            let _ =
                                                edit.update(cx, |this, cx| this.open_composer(Some(id), window, cx));
                                        },
                                    ),
                                )
                                .item(
                                    PopupMenuItem::new("Delete").icon(icon(IconName::Trash, IconSize::Sm)).on_click(
                                        move |_, _, cx| {
                                            let _ = delete.update(cx, |this, cx| this.delete_update(id, cx));
                                        },
                                    ),
                                )
                            }),
                    ),
            )
            .child(
                div().w_full().line_height(gpui::relative(1.4)).child(
                    TextView::markdown(
                        SharedString::from(format!("project-update-body-{}", id.key())),
                        SharedString::from(update.body.clone()),
                    )
                    .selectable(true),
                ),
            )
            .into_any_element()
    }

    /// The Updates section: the heading with Post update, the box when open, the updates.
    fn render_updates(&self, project: ProjectId, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let updates: Vec<&ProjectUpdate> = self.tasks.project_updates(project).collect();
        let heading = SharedString::from(format!("Updates · {}", updates.len()));
        let composer = self.projects_page.composer.as_ref();
        let cards: Vec<AnyElement> = updates
            .into_iter()
            .map(|update| match composer {
                Some(composer) if composer.editing == Some(update.id) => Self::render_composer(composer, cx),
                _ => self.render_update(update, cx),
            })
            .collect();
        v_flex()
            .id("project-updates")
            .gap_2()
            .child(
                h_flex()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child(heading))
                    .child(
                        Button::new("project-post-update")
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .label("Post update")
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| this.open_composer(None, window, cx))),
                    ),
            )
            .children(
                composer
                    .filter(|composer| composer.editing.is_none())
                    .map(|composer| Self::render_composer(composer, cx)),
            )
            .children(cards)
            .into_any_element()
    }

    // ---- the sidebar ----

    fn archived_projects_open(&self) -> bool {
        self.group_open(&SidebarGroup::ProjectsArchived)
    }

    fn project_row(&self, project: &Project, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = project.id;
        let selected = self.open_project().is_some_and(|open| open.id == id);
        let (glyph, color) = project_icon(project.status, cx);
        let (all, done) = self.project_counts(id);
        // Where Linear is in play the mark's slot is always there, so a project made or moved there
        // doesn't shift its row.
        let host_slot = !self.linear_teams(cx).is_empty() || self.tasks.projects().iter().any(|p| p.remote.is_some());
        let mark = project.remote.as_ref().map(|remote| host_mark(remote.host, cx));
        let health = self.tasks.project_health(id).map(|health| {
            let (glyph, color) = health_icon(health, cx);
            div()
                .id(SharedString::from(format!("project-health-{}", id.key())))
                .flex_none()
                .role(gpui::Role::Image)
                .aria_label(SharedString::from(format!("Project health: {}", health.label())))
                .child(icon(glyph, IconSize::Sm).text_color(color))
        });
        h_flex()
            .id(SharedString::from(format!("project-row-{}", id.key())))
            .role(gpui::Role::ListItem)
            .aria_label(SharedString::from(project.name.clone()))
            .mx_1()
            .px_2()
            .min_h_8()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| this.select_project(id, cx)))
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(div().flex_1().min_w_0().truncate().child(SharedString::from(project.name.clone())))
            .when(host_slot, |row| row.child(mark_slot(div().children(mark))))
            .children(health)
            .when(all > 0, |row| {
                row.child(
                    div()
                        .flex_none()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(format!("{done}/{all}"))),
                )
            })
            .into_any_element()
    }

    /// The sidebar: the projects with a New project button, and the archived ones below.
    pub(super) fn render_projects_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (open, archived): (Vec<&Project>, Vec<&Project>) =
            self.tasks.projects().iter().partition(|project| !project.archived);
        let archived_open = self.archived_projects_open();
        let mut list: Vec<AnyElement> = open.iter().map(|project| self.project_row(project, cx)).collect();
        if !archived.is_empty() {
            let heading = SharedString::from(format!("Archived · {}", archived.len()));
            list.push(
                h_flex()
                    .id("projects-archived")
                    .mx_1()
                    .px_2()
                    .h_7()
                    .gap_1p5()
                    .rounded_md()
                    .tab_index(0)
                    .cursor_pointer()
                    .text(Text::Xs, cx)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .role(gpui::Role::Button)
                    .aria_label(heading.clone())
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_group(&SidebarGroup::ProjectsArchived, cx)))
                    .child(icon(chevron(archived_open), IconSize::Sm))
                    .child(heading)
                    .into_any_element(),
            );
            if archived_open {
                list.extend(archived.iter().map(|project| self.project_row(project, cx)));
            }
        }
        v_flex()
            .size_full()
            .gap_2()
            .child(
                h_flex()
                    .pl_3()
                    .pr_2()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child("Projects"))
                    .child(self.new_project_button(cx)),
            )
            .when_some(self.projects_page.new.as_ref(), |sidebar, (input, _)| {
                let team = self.projects_page.new_team.clone();
                sidebar.child(
                    h_flex()
                        .px_2()
                        .gap_1()
                        .children(team.as_ref().map(|team| {
                            div()
                                .id("project-new-host")
                                .flex_none()
                                .role(gpui::Role::Image)
                                .aria_label(SharedString::from(format!("Linear · {}", self.linear_team_key(team, cx))))
                                .child(host_icon(Host::Linear).size(IconSize::Md.px()))
                        }))
                        .child(div().flex_1().min_w_0().child(Input::new(input).small())),
                )
            })
            .child(
                v_flex()
                    .id("projects-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_0p5()
                    .overflow_y_scroll()
                    .children(list)
                    .when(open.is_empty() && archived.is_empty(), |list| {
                        list.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No projects"))
                    }),
            )
            .into_any_element()
    }

    /// The `+` of the sidebar: with Linear connected, a menu of where the project is made.
    fn new_project_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let teams = self.linear_teams(cx);
        let button = Button::new("projects-new")
            .icon(icon(IconName::Plus, IconSize::Sm))
            .ghost()
            .small()
            .accessibility_label("New project")
            .tooltip("New project");
        if teams.is_empty() {
            return button
                .on_click(cx.listener(|this, _, window, cx| this.start_new_project(None, window, cx)))
                .into_any_element();
        }
        let view = cx.weak_entity();
        button
            .dropdown_menu_with_anchor(gpui::Anchor::BottomRight, move |menu, _, _| {
                let local = view.clone();
                let menu = menu.item(PopupMenuItem::new("Local").on_click(move |_, window, cx| {
                    let _ = local.update(cx, |this, cx| this.start_new_project(None, window, cx));
                }));
                teams.iter().fold(menu, |menu, team| {
                    let (view, id) = (view.clone(), team.id.clone());
                    menu.item(PopupMenuItem::new(format!("Linear · {}", team.key)).on_click(move |_, window, cx| {
                        let _ = view.update(cx, |this, cx| this.start_new_project(Some(id.clone()), window, cx));
                    }))
                })
            })
            .into_any_element()
    }

    /// "Move to Linear…" in a local project's top bar: a menu of the teams that are on.
    fn move_project_button(&self, id: ProjectId, cx: &mut Context<Self>) -> AnyElement {
        let teams = self.linear_teams(cx);
        let view = cx.weak_entity();
        Button::new("project-move-to-linear")
            .icon(host_icon(Host::Linear).size(IconSize::Sm.px()))
            .ghost()
            .small()
            .accessibility_label("Move to Linear…")
            .tooltip("Move to Linear…")
            .dropdown_menu_with_anchor(gpui::Anchor::BottomRight, move |menu, _, _| {
                teams.iter().fold(menu, |menu, team| {
                    let (view, team_id) = (view.clone(), team.id.clone());
                    menu.item(PopupMenuItem::new(format!("{} · {}", team.key, team.name)).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.move_project_to_linear(id, &team_id, cx));
                    }))
                })
            })
            .into_any_element()
    }

    fn move_project_to_linear(&mut self, id: ProjectId, team: &str, cx: &mut Context<Self>) {
        if self.project_op(Op::MoveToLinear { id, team: team.to_owned() }, cx).is_some() {
            super::notifications::toast(Notification::success(format!("Moved {id} to Linear")), cx);
        }
    }

    // ---- the top bar and the page ----

    /// The top bar: the screen's name, then the open project's, with Archive or Restore.
    pub(super) fn render_projects_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let open = self.open_project().map(|project| (project.name.clone(), project.archived));
        // A hosted project is already there; a local one can move when Linear has a team on.
        let movable = self.open_project().filter(|project| project.remote.is_none() && !project.archived).map(|p| p.id);
        let movable = movable.filter(|_| !self.linear_teams(cx).is_empty());
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .pr_2()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::Boxes, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().flex_none().text_color(theme.muted_foreground).child("Projects"))
            .when_some(open.clone(), |bar, (name, _)| {
                bar.child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(name)))
            })
            .child(div().flex_1())
            .when_some(movable, |bar, id| bar.child(self.move_project_button(id, cx)))
            .when_some(open, |bar, (_, archived)| {
                bar.child(
                    Button::new("project-archive")
                        .icon(icon(if archived { IconName::ArchiveRestore } else { IconName::Archive }, IconSize::Sm))
                        .ghost()
                        .small()
                        .accessibility_label(if archived { "Restore project" } else { "Archive project" })
                        .tooltip(if archived { "Restore project" } else { "Archive project" })
                        .on_click(cx.listener(move |this, _, _, cx| this.archive_project(!archived, cx))),
                )
            })
            .into_any_element()
    }

    /// The open project's page, or a prompt to open one.
    pub(super) fn render_projects_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.sync_description(window, cx);
        let Some(project) = self.open_project().cloned() else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(empty_state(
                    IconName::Boxes,
                    "No project open",
                    "Pick one in the sidebar, or make one with +.",
                    None,
                    cx,
                ))
                .into_any_element();
        };
        let theme = cx.theme().clone();
        let id = project.id;
        let title = match &self.projects_page.name {
            Some((input, _)) => div()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.projects_page.name = None;
                        cx.notify();
                    }
                }))
                .child(Input::new(input).large())
                .into_any_element(),
            None => div()
                .id("project-title")
                .h_9()
                .truncate()
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_text()
                .on_click(cx.listener(|this, _, window, cx| this.start_name(window, cx)))
                .child(SharedString::from(project.name.clone()))
                .into_any_element(),
        };
        let chips = h_flex()
            .flex_wrap()
            .gap_2()
            .children(project.remote.as_ref().map(|remote| {
                host_chip(SharedString::from(format!("project-host-{}", id.key())).into(), remote, remote.host.label())
            }))
            .child(Self::status_chip(&project, cx))
            .children(self.tasks.project_health(id).map(|health| Self::health_chip(health, cx)))
            .child(self.lead_chip(&project, cx))
            .child(self.date_chip(DateField::Start, project.start, cx))
            .child(self.date_chip(DateField::Target, project.target, cx));
        let description =
            self.projects_page.description.as_ref().map(|held| {
                div().id("project-description").w_full().child(Textarea::new(&held.input).appearance(false))
            });
        let mut tickets: Vec<_> = self.tasks.tasks().all().filter(|task| task.project == Some(id)).collect();
        tickets.sort_by_key(|task| (!task.is_open(), std::cmp::Reverse(task.updated), task.id));
        let count = tickets.len();
        let rows: Vec<AnyElement> = tickets
            .into_iter()
            .map(|task| {
                let (glyph, color) = status_icon(task.status, cx);
                let task_id = task.id;
                h_flex()
                    .id(SharedString::from(format!("project-ticket-{}", task_id.0)))
                    .role(gpui::Role::ListItem)
                    .aria_label(SharedString::from(format!("{} {}", task.key(), task.title)))
                    .min_h_8()
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, window, cx| this.open_ticket(task_id, window, cx)))
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(div().flex_none().text_color(theme.muted_foreground).child(SharedString::from(task.key())))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                    .into_any_element()
            })
            .collect();
        let heading = SharedString::from(format!("Tickets · {count}"));
        let ticket_section = v_flex()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(theme.muted_foreground).child(heading))
                    .child(
                        Button::new("project-new-ticket")
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .label("New ticket")
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, window, cx| this.new_ticket_in(id, window, cx))),
                    ),
            )
            .children(rows)
            .when(count == 0, |section| {
                section.child(div().px_2().text_color(theme.muted_foreground).child("No tickets"))
            });
        div()
            .id("project-page")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .track_scroll(&self.projects_page.scroll)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(720.))
                    .mx_auto()
                    .px_6()
                    .py_8()
                    .gap_6()
                    .text(Text::Sm, cx)
                    .child(title)
                    .child(chips)
                    .children(description)
                    .child(self.render_updates(id, cx))
                    .child(ticket_section),
            )
            .into_any_element()
    }

    /// A chip that opens a menu: a mark and a label.
    fn chip_button(
        id: &'static str,
        mark: impl IntoElement,
        label: impl Into<SharedString>,
        muted: bool,
        cx: &mut Context<Self>,
    ) -> Button {
        let theme = cx.theme().clone();
        let label: SharedString = label.into();
        Button::new(id).ghost().small().accessibility_label(label.clone()).child(
            h_flex()
                .gap_1p5()
                .child(mark)
                .child(div().when(muted, |text| text.text_color(theme.muted_foreground)).child(label)),
        )
    }

    /// The project's health, as its latest update gave it: a mark and a label, nothing to open.
    fn health_chip(health: Health, cx: &mut Context<Self>) -> AnyElement {
        let (glyph, color) = health_icon(health, cx);
        h_flex()
            .id("project-health")
            .role(gpui::Role::Image)
            .aria_label(SharedString::from(format!("Project health: {}", health.label())))
            .h_6()
            .items_center()
            .px_2()
            .gap_1p5()
            .child(icon(glyph, IconSize::Sm).text_color(color))
            .child(health.label())
            .into_any_element()
    }

    fn status_chip(project: &Project, cx: &mut Context<Self>) -> AnyElement {
        let (glyph, color) = project_icon(project.status, cx);
        let view = cx.weak_entity();
        let current = project.status;
        let theme_icons: Vec<(ProjectStatus, IconName, Hsla)> = ProjectStatus::ALL
            .into_iter()
            .map(|status| {
                let (glyph, color) = project_icon(status, cx);
                (status, glyph, color)
            })
            .collect();
        Self::chip_button(
            "project-status",
            icon(glyph, IconSize::Sm).text_color(color),
            project.status.label(),
            false,
            cx,
        )
        .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
            for (status, glyph, color) in &theme_icons {
                let (view, status) = (view.clone(), *status);
                menu = menu.item(
                    PopupMenuItem::new(status.label())
                        .icon(icon(*glyph, IconSize::Sm).text_color(*color))
                        .checked(status == current)
                        .on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_status(status, cx));
                        }),
                );
            }
            menu
        })
        .into_any_element()
    }

    fn lead_chip(&self, project: &Project, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let view = cx.weak_entity();
        let label = project.lead.as_ref().map_or_else(|| "Lead".to_owned(), |lead| self.party_name(lead));
        let current = project.lead.clone();
        let people: Vec<(Party, String)> = self
            .people_and_bots()
            .into_iter()
            .map(|party| {
                let name = self.party_name(&party);
                (party, name)
            })
            .collect();
        Self::chip_button(
            "project-lead",
            icon(IconName::CircleUser, IconSize::Sm).text_color(theme.muted_foreground),
            label,
            project.lead.is_none(),
            cx,
        )
        .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
            let none = view.clone();
            menu = menu.item(PopupMenuItem::new("No lead").checked(current.is_none()).on_click(move |_, _, cx| {
                let _ = none.update(cx, |this, cx| this.set_lead(None, cx));
            }));
            for (party, name) in &people {
                let (view, chosen) = (view.clone(), party.clone());
                menu = menu.item(PopupMenuItem::new(name.clone()).checked(current.as_ref() == Some(party)).on_click(
                    move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.set_lead(Some(chosen.clone()), cx));
                    },
                ));
            }
            menu
        })
        .into_any_element()
    }

    fn date_chip(&self, field: DateField, date: Option<Date>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // The slot keeps its width while the date is typed, so nothing around it moves.
        let slot = || div().w(px(160.)).flex_none();
        if let Some((typing, input, _)) = &self.projects_page.date
            && *typing == field
        {
            return slot()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.projects_page.date = None;
                        cx.notify();
                    }
                }))
                .child(Input::new(input).small())
                .into_any_element();
        }
        let view = cx.weak_entity();
        let id = match field {
            DateField::Start => "project-start",
            DateField::Target => "project-target",
        };
        let label = date.map_or_else(|| field.label().to_owned(), |date| date.to_string());
        slot()
            .child(
                Self::chip_button(
                    id,
                    icon(IconName::CalendarDays, IconSize::Sm).text_color(theme.muted_foreground),
                    label,
                    date.is_none(),
                    cx,
                )
                .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                    // Local time: today is the date on the user's clock.
                    let now = today();
                    let presets =
                        [("Today", now), ("End of week", end_of_week(now)), ("End of month", end_of_month(now))];
                    for (name, preset) in presets {
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new(name).on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_date(field, Some(preset), cx));
                        }));
                    }
                    let typing = view.clone();
                    menu = menu.item(PopupMenuItem::new("Type a date…").on_click(move |_, window, cx| {
                        let _ = typing.update(cx, |this, cx| this.start_date(field, window, cx));
                    }));
                    if date.is_some() {
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new("Clear").on_click(move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_date(field, None, cx));
                        }));
                    }
                    menu
                }),
            )
            .into_any_element()
    }
}
