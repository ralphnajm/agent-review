//! A task's properties as chips, each opening a searchable picker, as in
//! Linear: status, priority, assignee, agent with model and effort, project,
//! blockers and reviewer. The same chips set the
//! properties of a task on its page and of a new task in its dialog.

use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use serde::{Deserialize, Serialize};

use super::board::status_icon;
use super::sidebar::{matches_query, path_name};
use super::workspace::WorkspaceView;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::AgentKind;
use ar_tasks::{AgentChange, AgentSpec, Assignee, Edit, Op, Priority, Review, Status, Task, TaskId};

/// A property a chip shows and its picker sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Status,
    Priority,
    Assignee,
    Agent,
    Project,
    BlockedBy,
    Blocking,
    Review,
}

impl Field {
    /// The picker's search placeholder.
    fn prompt(self) -> &'static str {
        match self {
            Self::Status => "Change status…",
            Self::Priority => "Set priority…",
            Self::Assignee => "Assign to…",
            Self::Agent => "Choose agent…",
            Self::Project => "Move to project…",
            Self::BlockedBy => "Blocked by…",
            Self::Blocking => "Blocking…",
            Self::Review => "Reviewed by…",
        }
    }

    /// The key that opens the picker on a task's page.
    pub fn key(self) -> Option<&'static str> {
        match self {
            Self::Status => Some("S"),
            Self::Priority => Some("P"),
            Self::Assignee => Some("A"),
            Self::Agent => Some("G"),
            _ => None,
        }
    }

    /// Whether choosing leaves the picker open, for fields with several values.
    fn stays_open(self) -> bool {
        matches!(self, Self::BlockedBy | Self::Blocking)
    }
}

/// Whose properties a picker sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Task(TaskId),
    /// The new task being written.
    Draft,
}

/// An open picker.
pub struct Picker {
    pub field: Field,
    pub target: Target,
    search: Entity<InputState>,
    highlighted: usize,
    /// The agent whose models and effort show, in place of the assignees.
    agent: Option<AgentKind>,
}

/// The properties a new task starts with; kept in its draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Props {
    pub status: Status,
    pub priority: Priority,
    pub assignee: Assignee,
    pub agent: Option<AgentSpec>,
    pub project: Option<PathBuf>,
    pub blocked_by: Vec<TaskId>,
    pub parent: Option<TaskId>,
}

impl Default for Props {
    fn default() -> Self {
        Self {
            status: Status::ToDo,
            priority: Priority::Normal,
            assignee: Assignee::Unassigned,
            agent: None,
            project: None,
            blocked_by: Vec::new(),
            parent: None,
        }
    }
}

/// What choosing an entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pick {
    Status(Status),
    Priority(Priority),
    Assignee(Assignee),
    NoAgent,
    /// Shows the agent's models and effort.
    Agent(AgentKind),
    /// Back from an agent's models to the assignees.
    Back,
    Model(Option<String>),
    Effort(Option<String>),
    Project(Option<PathBuf>),
    BlockedBy(TaskId),
    Blocking(TaskId),
    Review(Review),
}

/// What an entry shows before its label.
enum Mark {
    Icon(IconName, Hsla),
    Agent(AgentKind),
    Operator,
}

/// An entry of a picker.
struct Choice {
    /// The heading of the group it starts, if any.
    group: Option<&'static str>,
    label: String,
    mark: Mark,
    /// The open tasks it has, for assignees.
    count: Option<usize>,
    checked: bool,
    /// Whether it leads to more choices.
    more: bool,
    pick: Pick,
}

impl Choice {
    fn new(label: impl Into<String>, mark: Mark, checked: bool, pick: Pick) -> Self {
        Self { group: None, label: label.into(), mark, count: None, checked, more: false, pick }
    }

    fn group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    fn count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }
}

pub fn priority_label(priority: Priority) -> &'static str {
    match priority {
        Priority::Urgent => "Urgent",
        Priority::High => "High",
        Priority::Normal => "Normal",
        Priority::Low => "Low",
    }
}

/// A priority's icon and color.
pub fn priority_mark(priority: Priority, cx: &App) -> (IconName, Hsla) {
    let theme = cx.theme();
    match priority {
        Priority::Urgent => (IconName::TriangleAlert, theme.danger),
        Priority::High => (IconName::SignalHigh, theme.warning),
        Priority::Normal => (IconName::SignalMedium, theme.muted_foreground),
        Priority::Low => (IconName::SignalLow, theme.muted_foreground),
    }
}

impl Props {
    pub fn from_draft(mut value: serde_json::Value) -> serde_json::Result<Self> {
        if value["assignee"]["type"] == "agent" {
            value["agent"] = value["assignee"].take();
            value["assignee"] = serde_json::json!({"type": "operator"});
        }
        serde_json::from_value(value)
    }
}

impl WorkspaceView {
    /// The properties of `target`, as a new task would have them.
    pub(super) fn props_of(&self, target: Target) -> Option<(Props, Review)> {
        match target {
            Target::Task(id) => {
                let task = self.tasks.tasks().get(id)?;
                let props = Props {
                    status: task.status,
                    priority: task.priority,
                    assignee: task.assignee.clone(),
                    agent: task.agent.clone(),
                    project: task.project.clone(),
                    blocked_by: task.blocked_by.clone(),
                    parent: task.parent,
                };
                Some((props, task.review.clone()))
            }
            Target::Draft => self.board.new_task.as_ref().map(|form| (form.props.clone(), Review::None)),
        }
    }

    pub(super) fn assignee_name(&self, assignee: &Assignee) -> String {
        match assignee {
            Assignee::Unassigned => "No assignee".into(),
            Assignee::Operator => "You".into(),
            Assignee::Bot { id } => self.bot_name(id),
        }
    }

    pub(super) fn agent_spec_name(&self, spec: &AgentSpec, cx: &App) -> String {
        let mut name = spec.kind.name().to_owned();
        if let Some(model) = &spec.model {
            name.push_str(" · ");
            name.push_str(&self.model_name(spec.kind, model, cx));
        }
        if let Some(effort) = &spec.effort {
            name.push_str(" · ");
            name.push_str(&crate::ui::chat::effort_label(effort));
        }
        name
    }

    pub(super) fn agent_avatar(spec: Option<&AgentSpec>, size: IconSize, cx: &App) -> AnyElement {
        spec.map_or_else(
            || icon(IconName::Sparkles, size).text_color(cx.theme().muted_foreground).into_any_element(),
            |spec| agent_icon(spec.kind).size(size.px()).into_any_element(),
        )
    }

    pub(super) fn bot_name(&self, id: &str) -> String {
        self.bots.iter().find(|bot| bot.id == id).map_or_else(|| id.to_owned(), |bot| bot.name.clone())
    }

    pub(super) fn model_name(&self, kind: AgentKind, id: &str, cx: &App) -> String {
        self.catalog_models(kind, cx)
            .into_iter()
            .find(|option| option.id == id)
            .map_or_else(|| id.to_owned(), |option| option.name)
    }

    /// The mark of `assignee`: your avatar or a bot.
    pub(super) fn assignee_avatar(&self, assignee: &Assignee, size: IconSize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        match assignee {
            Assignee::Unassigned => {
                icon(IconName::CircleDashed, size).text_color(theme.muted_foreground).into_any_element()
            }
            Assignee::Operator => self.operator_face(size, cx),
            Assignee::Bot { .. } => icon(IconName::Bot, size).text_color(theme.muted_foreground).into_any_element(),
        }
    }

    /// Your face, as you are in the open project.
    pub(super) fn operator_face(&self, size: IconSize, cx: &App) -> AnyElement {
        crate::ui::avatar::avatar(crate::ui::avatar::operator(self.workspace.active(), cx).as_ref(), size, cx)
    }

    /// How many open tasks each assignee has.
    fn open_count(&self, assignee: &Assignee) -> usize {
        self.tasks.tasks().all().filter(|task| task.is_open() && task.assignee == *assignee).count()
    }

    /// Opens the picker of `field` for `target`, with its search focused.
    pub(super) fn open_picker(&mut self, field: Field, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.props_of(target).is_none() {
            return;
        }
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(field.prompt()));
        cx.subscribe_in(&search, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                if let Some(picker) = &mut this.board.picker {
                    picker.highlighted = 0;
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.pick_highlighted(window, cx),
            _ => {}
        })
        .detach();
        let focus = search.downgrade();
        window.defer(cx, move |window, cx| {
            let _ = focus.update(cx, |search, cx| search.focus(window, cx));
        });
        self.board.picker = Some(Picker { field, target, search, highlighted: 0, agent: None });
        cx.notify();
    }

    /// Closes the picker, giving the keyboard back to the page or the dialog.
    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.board.picker.take() else { return };
        match picker.target {
            Target::Draft => self.focus_new_task(window, cx),
            Target::Task(_) => self.focus_board(window, cx),
        }
        cx.notify();
    }

    fn picker_step(&mut self, by: isize, cx: &mut Context<Self>) {
        let count = self.picker_choices(cx).len();
        if let Some(picker) = &mut self.board.picker
            && count > 0
        {
            picker.highlighted = picker.highlighted.saturating_add_signed(by).min(count - 1);
        }
        cx.notify();
    }

    fn pick_highlighted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.board.picker.as_ref().map(|picker| picker.highlighted) else { return };
        if let Some(choice) = self.picker_choices(cx).into_iter().nth(index) {
            self.pick(choice.pick, window, cx);
        }
    }

    /// The open picker's entries, as its search narrows them.
    fn picker_choices(&self, cx: &App) -> Vec<Choice> {
        let Some(picker) = &self.board.picker else { return Vec::new() };
        let Some((props, review)) = self.props_of(picker.target) else { return Vec::new() };
        let query = picker.search.read(cx).value().trim().to_lowercase();
        let theme = cx.theme();
        let choices: Vec<Choice> = match picker.field {
            Field::Status => Status::ALL
                .into_iter()
                .map(|status| {
                    let (glyph, color) = status_icon(status, cx);
                    Choice::new(status.label(), Mark::Icon(glyph, color), props.status == status, Pick::Status(status))
                })
                .collect(),
            Field::Priority => [Priority::Urgent, Priority::High, Priority::Normal, Priority::Low]
                .into_iter()
                .map(|priority| {
                    let (glyph, color) = priority_mark(priority, cx);
                    Choice::new(
                        priority_label(priority),
                        Mark::Icon(glyph, color),
                        props.priority == priority,
                        Pick::Priority(priority),
                    )
                })
                .collect(),
            Field::Assignee => self.assignee_choices(&props.assignee, cx),
            Field::Agent => match picker.agent {
                Some(kind) => self.agent_choices(kind, props.agent.as_ref(), cx),
                None => self.agent_kinds(props.agent.as_ref(), cx),
            },
            Field::Project => std::iter::once(Choice::new(
                "No project",
                Mark::Icon(IconName::FolderX, theme.muted_foreground),
                props.project.is_none(),
                Pick::Project(None),
            ))
            .chain(self.workspace.projects().iter().map(|project| {
                Choice::new(
                    path_name(project),
                    Mark::Icon(IconName::Folder, theme.muted_foreground),
                    props.project.as_deref() == Some(project.as_path()),
                    Pick::Project(Some(project.clone())),
                )
            }))
            .collect(),
            Field::BlockedBy | Field::Blocking => self.relation_choices(picker, &props, cx),
            Field::Review => std::iter::once(Choice::new(
                "No review",
                Mark::Icon(IconName::CircleDashed, theme.muted_foreground),
                review == Review::None,
                Pick::Review(Review::None),
            ))
            .chain(std::iter::once(Choice::new(
                "You",
                Mark::Operator,
                review == Review::Operator,
                Pick::Review(Review::Operator),
            )))
            .chain(self.bots.iter().map(|bot| {
                let pick = Review::Bot { id: bot.id.clone() };
                Choice::new(
                    bot.name.clone(),
                    Mark::Icon(IconName::Bot, theme.muted_foreground),
                    review == pick,
                    Pick::Review(pick),
                )
                .group("Bots")
            }))
            .collect(),
        };
        let mut shown: Vec<Choice> = choices
            .into_iter()
            .filter(|choice| matches!(choice.pick, Pick::Back) || matches_query(&query, &[&choice.label]))
            .collect();
        // Each group's heading shows once, above its first entry left.
        let mut previous = None;
        for choice in &mut shown {
            let group = choice.group;
            if group == previous {
                choice.group = None;
            }
            previous = group;
        }
        shown
    }

    /// No assignee, you and the bots.
    fn assignee_choices(&self, current: &Assignee, cx: &App) -> Vec<Choice> {
        let theme = cx.theme();
        let mut choices = vec![
            Choice::new(
                "No assignee",
                Mark::Icon(IconName::CircleDashed, theme.muted_foreground),
                *current == Assignee::Unassigned,
                Pick::Assignee(Assignee::Unassigned),
            )
            .count(self.open_count(&Assignee::Unassigned)),
            Choice::new("You", Mark::Operator, *current == Assignee::Operator, Pick::Assignee(Assignee::Operator))
                .count(self.open_count(&Assignee::Operator)),
        ];
        for bot in &self.bots {
            let assignee = Assignee::Bot { id: bot.id.clone() };
            choices.push(
                Choice::new(
                    bot.name.clone(),
                    Mark::Icon(IconName::Bot, theme.muted_foreground),
                    *current == assignee,
                    Pick::Assignee(assignee.clone()),
                )
                .group("Bots")
                .count(self.open_count(&assignee)),
            );
        }
        choices
    }

    fn agent_kinds(&self, current: Option<&AgentSpec>, cx: &App) -> Vec<Choice> {
        let mut choices = vec![Choice::new(
            "No agent",
            Mark::Icon(IconName::CircleDashed, cx.theme().muted_foreground),
            current.is_none(),
            Pick::NoAgent,
        )];
        for agent in &self.agents {
            let mut choice = Choice::new(
                agent.kind.name(),
                Mark::Agent(agent.kind),
                current.is_some_and(|spec| spec.kind == agent.kind),
                Pick::Agent(agent.kind),
            );
            choice.more = true;
            choices.push(choice);
        }
        choices
    }

    /// An agent's models and the chosen model's effort levels.
    fn agent_choices(&self, kind: AgentKind, current: Option<&AgentSpec>, cx: &App) -> Vec<Choice> {
        let theme = cx.theme();
        let current = current.filter(|spec| spec.kind == kind);
        let (model, effort) = current.map_or((None, None), |spec| (spec.model.clone(), spec.effort.clone()));
        let is_agent = current.is_some();
        let models = self.catalog_models(kind, cx);
        let mut choices = vec![
            Choice::new(kind.name(), Mark::Icon(IconName::ChevronLeft, theme.muted_foreground), false, Pick::Back),
            Choice::new("Default model", Mark::Agent(kind), is_agent && model.is_none(), Pick::Model(None))
                .group("Model"),
        ];
        choices.extend(models.iter().map(|option| {
            Choice::new(
                option.name.clone(),
                Mark::Agent(kind),
                model.as_deref() == Some(option.id.as_str()),
                Pick::Model(Some(option.id.clone())),
            )
            .group("Model")
        }));
        let efforts = model
            .as_deref()
            .and_then(|model| models.iter().find(|option| option.id == model))
            .or_else(|| models.first())
            .map_or_default(|option| option.efforts.clone());
        if !efforts.is_empty() {
            choices.push(
                Choice::new(
                    "Default effort",
                    Mark::Icon(IconName::Brain, theme.muted_foreground),
                    is_agent && effort.is_none(),
                    Pick::Effort(None),
                )
                .group("Effort"),
            );
            choices.extend(efforts.into_iter().map(|level| {
                Choice::new(
                    crate::ui::chat::effort_label(&level).to_string(),
                    Mark::Icon(IconName::Brain, theme.muted_foreground),
                    effort.as_deref() == Some(level.as_str()),
                    Pick::Effort(Some(level)),
                )
                .group("Effort")
            }));
        }
        choices
    }

    /// The tasks `target` can wait for, or hold up: open ones other than itself, those chosen first.
    fn relation_choices(&self, picker: &Picker, props: &Props, cx: &App) -> Vec<Choice> {
        let tasks = self.tasks.tasks();
        let own = match picker.target {
            Target::Task(id) => Some(id),
            Target::Draft => None,
        };
        let chosen = |task: &Task| match picker.field {
            Field::BlockedBy => props.blocked_by.contains(&task.id),
            _ => own.is_some_and(|own| task.blocked_by.contains(&own)),
        };
        let mut candidates: Vec<&Task> = tasks
            .all()
            .filter(|task| Some(task.id) != own && (task.is_open() || chosen(task)))
            .filter(|task| props.project.is_none() || task.project == props.project || chosen(task))
            .collect();
        candidates.sort_by_key(|task| (!chosen(task), std::cmp::Reverse(task.id)));
        candidates
            .into_iter()
            .take(60)
            .map(|task| {
                let (glyph, color) = status_icon(task.status, cx);
                let pick = match picker.field {
                    Field::BlockedBy => Pick::BlockedBy(task.id),
                    _ => Pick::Blocking(task.id),
                };
                Choice::new(format!("{} {}", task.id, task.title), Mark::Icon(glyph, color), chosen(task), pick)
            })
            .collect()
    }

    /// Does what choosing `pick` does, and closes the picker unless it stays open.
    fn pick(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        let Some((field, target, agent)) =
            self.board.picker.as_ref().map(|picker| (picker.field, picker.target, picker.agent))
        else {
            return;
        };
        let Some((props, review)) = self.props_of(target) else { return };
        let mut stays = field.stays_open();
        let reset_search = |this: &mut Self, agent: Option<AgentKind>, window: &mut Window, cx: &mut Context<Self>| {
            if let Some(picker) = &mut this.board.picker {
                picker.agent = agent;
                picker.highlighted = 0;
                picker.search.update(cx, |search, cx| search.set_value("", window, cx));
            }
        };
        let agent_change = match &pick {
            Pick::Agent(kind) => {
                // Its models, asked now if they weren't yet (an agent not enabled, or still starting).
                if self.catalog_models(*kind, cx).is_empty()
                    && let Some(agent) = self.detected.iter().find(|agent| agent.kind == *kind).cloned()
                {
                    self.ask_models_of(&agent, cx);
                }
                reset_search(self, Some(*kind), window, cx);
                cx.notify();
                return;
            }
            Pick::Back => {
                reset_search(self, None, window, cx);
                cx.notify();
                return;
            }
            Pick::NoAgent => Some(None),
            Pick::Model(model) => {
                stays = true;
                agent.map(|kind| {
                    // An effort carries over when the new model takes it.
                    let effort =
                        props.agent.as_ref().filter(|spec| spec.kind == kind).and_then(|spec| spec.effort.clone());
                    let takes = |effort: &String| {
                        model.as_deref().is_none_or(|model| {
                            self.catalog_models(kind, cx)
                                .iter()
                                .find(|option| option.id == model)
                                .is_none_or(|option| option.efforts.contains(effort))
                        })
                    };
                    Some(AgentSpec { kind, model: model.clone(), effort: effort.filter(takes) })
                })
            }
            Pick::Effort(effort) => {
                stays = true;
                agent.map(|kind| {
                    let model =
                        props.agent.as_ref().filter(|spec| spec.kind == kind).and_then(|spec| spec.model.clone());
                    Some(AgentSpec { kind, model, effort: effort.clone() })
                })
            }
            _ => None,
        };
        match target {
            Target::Task(id) => {
                let op = match pick {
                    Pick::Status(status) if status != props.status => {
                        let comment = (status == Status::Blocked).then(|| "Blocked from the task".to_owned());
                        Some(Op::SetStatus { id, status, comment })
                    }
                    Pick::Priority(priority) if priority != props.priority => {
                        Some(Op::Edit { id, edit: Edit { priority: Some(priority), ..Edit::default() } })
                    }
                    Pick::Project(project) if project != props.project => {
                        Some(Op::Edit { id, edit: Edit { project: Some(project), ..Edit::default() } })
                    }
                    Pick::Review(choice) if choice != review => {
                        Some(Op::Edit { id, edit: Edit { review: Some(choice), ..Edit::default() } })
                    }
                    Pick::BlockedBy(by) if props.blocked_by.contains(&by) => Some(Op::Unblock { id, by }),
                    Pick::BlockedBy(by) => Some(Op::Block { id, by }),
                    Pick::Blocking(other) => {
                        let blocks = self.tasks.tasks().get(other).is_some_and(|task| task.blocked_by.contains(&id));
                        Some(if blocks { Op::Unblock { id: other, by: id } } else { Op::Block { id: other, by: id } })
                    }
                    Pick::Assignee(assignee) if assignee != props.assignee => {
                        Some(Op::Assign { id, assignee: Some(assignee), agent: AgentChange::Keep })
                    }
                    _ => agent_change.filter(|agent| *agent != props.agent).map(|agent| Op::Assign {
                        id,
                        assignee: None,
                        agent: AgentChange::Set(agent),
                    }),
                };
                if let Some(op) = op {
                    self.task_op(op, cx);
                }
            }
            Target::Draft => {
                if let Some(form) = &mut self.board.new_task {
                    match pick {
                        Pick::Status(status) => form.props.status = status,
                        Pick::Priority(priority) => form.props.priority = priority,
                        Pick::Project(project) => form.props.project = project,
                        Pick::BlockedBy(by) => {
                            if let Some(at) = form.props.blocked_by.iter().position(|known| *known == by) {
                                form.props.blocked_by.remove(at);
                            } else {
                                form.props.blocked_by.push(by);
                            }
                        }
                        Pick::Assignee(assignee) => {
                            if assignee == Assignee::Unassigned {
                                form.props.agent = None;
                            }
                            form.props.assignee = assignee;
                        }
                        _ => {
                            if let Some(agent) = agent_change {
                                if agent.is_some() && form.props.assignee == Assignee::Unassigned {
                                    form.props.assignee = Assignee::Operator;
                                }
                                form.props.agent = agent;
                            }
                        }
                    }
                }
            }
        }
        if !stays {
            self.close_picker(window, cx);
        }
        cx.notify();
    }

    /// A chip showing a property of `target`, which opens its picker.
    pub(super) fn property_chip(
        &self,
        field: Field,
        target: Target,
        content: AnyElement,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.board.picker.as_ref().is_some_and(|picker| picker.field == field && picker.target == target);
        let view = cx.entity();
        let id = SharedString::from(format!("chip-{field:?}-{target:?}"));
        let trigger = Button::new(id.clone())
            .small()
            .when(wide, |button| button.ghost().w_full())
            .when(!wide, |button| button.outline().rounded_full())
            .child(h_flex().w_full().gap_2().child(content))
            .tooltip(match field.key() {
                Some(key) => format!("{} ({key})", field.prompt().trim_end_matches('…')),
                None => field.prompt().trim_end_matches('…').to_owned(),
            });
        let on_change = view.clone();
        Popover::new(SharedString::from(format!("picker-{field:?}-{target:?}")))
            .anchor(gpui::Anchor::TopLeft)
            .appearance(false)
            .when(wide, |popover| popover.trigger_style(gpui::StyleRefinement::default().w_full()))
            .open(open)
            .on_open_change(move |opened, window, cx| {
                on_change.update(cx, |this, cx| {
                    if *opened {
                        this.open_picker(field, target, window, cx);
                    } else if this
                        .board
                        .picker
                        .as_ref()
                        .is_some_and(|picker| picker.field == field && picker.target == target)
                    {
                        this.close_picker(window, cx);
                    }
                });
            })
            .trigger(trigger)
            .content(move |_, _, cx| view.read(cx).render_picker(&view, cx))
            .into_any_element()
    }

    /// The open picker: its search, then its entries in groups.
    fn render_picker(&self, view: &Entity<Self>, cx: &App) -> AnyElement {
        let Some(picker) = &self.board.picker else { return div().into_any_element() };
        let theme = cx.theme();
        let choices = self.picker_choices(cx);
        let highlighted = picker.highlighted;
        let rows: Vec<AnyElement> = choices
            .into_iter()
            .enumerate()
            .flat_map(|(index, choice)| {
                let heading = choice.group.map(|group| {
                    div()
                        .px_2()
                        .pt_2()
                        .pb_1()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(group)
                        .into_any_element()
                });
                let mark = match choice.mark {
                    Mark::Icon(glyph, color) => icon(glyph, IconSize::Md).text_color(color).into_any_element(),
                    Mark::Agent(kind) => agent_icon(kind).size(IconSize::Md.px()).into_any_element(),
                    Mark::Operator => self.operator_face(IconSize::Md, cx),
                };
                let (hover, chosen) = (view.clone(), view.clone());
                let pick = choice.pick.clone();
                let row = h_flex()
                    .id(("picker-choice", index))
                    .h_8()
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(index == highlighted, |row| row.bg(theme.accent))
                    .on_mouse_move(move |_, _, cx| {
                        hover.update(cx, |this, cx| {
                            if let Some(picker) = &mut this.board.picker
                                && picker.highlighted != index
                            {
                                picker.highlighted = index;
                                cx.notify();
                            }
                        });
                    })
                    .on_click(move |_, window, cx| chosen.update(cx, |this, cx| this.pick(pick.clone(), window, cx)))
                    .child(div().flex_none().child(mark))
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(choice.label)))
                    .when(choice.checked, |row| {
                        row.child(icon(IconName::Check, IconSize::Sm).text_color(theme.foreground))
                    })
                    .children(choice.count.map(|count| {
                        div()
                            .w(px(20.))
                            .flex_none()
                            .text_right()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(count.to_string()))
                    }))
                    .when(choice.more, |row| {
                        row.child(icon(IconName::ChevronRight, IconSize::Sm).text_color(theme.muted_foreground))
                    })
                    .into_any_element();
                heading.into_iter().chain(std::iter::once(row))
            })
            .collect();
        let empty = rows.is_empty();
        let (up, down, escape) = (view.clone(), view.clone(), view.clone());
        v_flex()
            .w(px(280.))
            .occlude()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .text(Text::Sm, cx)
            .capture_action(move |_: &MoveUp, _, cx| {
                cx.stop_propagation();
                up.update(cx, |this, cx| this.picker_step(-1, cx));
            })
            .capture_action(move |_: &MoveDown, _, cx| {
                cx.stop_propagation();
                down.update(cx, |this, cx| this.picker_step(1, cx));
            })
            .capture_action(move |_: &Escape, window, cx| {
                cx.stop_propagation();
                escape.update(cx, |this, cx| this.close_picker(window, cx));
            })
            .child(
                h_flex()
                    .px_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().flex_1().child(Input::new(&picker.search).appearance(false)))
                    .children(picker.field.key().map(|key| {
                        div()
                            .px_1p5()
                            .mr_2()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.border)
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(key)
                    })),
            )
            .child(
                v_flex()
                    .id("picker-choices")
                    .max_h(px(360.))
                    .overflow_y_scroll()
                    .p_1()
                    .when(empty, |list| {
                        list.child(div().px_2().py_1p5().text_color(theme.muted_foreground).child("No matches"))
                    })
                    .children(rows),
            )
            .into_any_element()
    }

    /// The models `kind` offers, as last asked.
    pub(super) fn catalog_models(&self, kind: AgentKind, cx: &App) -> Vec<ar_agents::ModelOption> {
        self.catalog.read(cx).models.get(&kind).cloned().unwrap_or_default()
    }

    /// A chip's usual content: an icon or avatar and a label.
    pub(super) fn chip_content(mark: AnyElement, label: impl Into<SharedString>, muted: bool, cx: &App) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .gap_2()
            .min_w_0()
            .child(div().flex_none().child(mark))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(if muted { theme.muted_foreground } else { theme.foreground })
                    .child(label.into()),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_keeps_its_properties() {
        let props = Props {
            status: Status::InDevelopment,
            priority: Priority::High,
            assignee: Assignee::Operator,
            agent: Some(AgentSpec { kind: AgentKind::Codex, model: Some("o3".into()), effort: Some("high".into()) }),
            project: Some("/work/demo".into()),
            blocked_by: vec![TaskId(3)],
            parent: Some(TaskId(1)),
        };
        let saved = serde_json::to_value(&props).unwrap();
        assert_eq!(serde_json::from_value::<Props>(saved).unwrap(), props);
        assert_eq!(serde_json::from_value::<Props>(serde_json::Value::Null).unwrap_or_default(), Props::default());
    }

    #[test]
    fn restores_a_draft_from_before_agent_and_assignee_were_separate() {
        let props = Props::from_draft(serde_json::json!({
            "assignee": {"type": "agent", "kind": "claude", "model": "opus"},
            "status": "in_development",
        }))
        .unwrap();
        assert_eq!(props.assignee, Assignee::Operator);
        assert_eq!(props.agent.unwrap().model.as_deref(), Some("opus"));
        assert_eq!(props.status, Status::InDevelopment);
    }
}
