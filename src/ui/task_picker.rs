//! A task's properties as chips, each opening a searchable picker, as in
//! Linear: status, priority, assignee, agent with model and effort, project,
//! blockers and watchers. The same chips set the
//! properties of a task on its page and of a new task in its dialog.

use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_component::input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_component::popover::Popover;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use serde::{Deserialize, Serialize};

use super::board::status_icon;
use super::sidebar::{matches_query, path_name};
use super::workspace::WorkspaceView;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::AgentKind;
use ar_tasks::{AgentChange, AgentSpec, Assignee, Edit, Op, Party, Priority, ProjectId, Status, Task, TaskId};

/// A property a chip shows and its picker sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Status,
    Priority,
    Assignee,
    Agent,
    /// The agent and model that plans it.
    Planner,
    Repo,
    /// The project it's part of.
    Project,
    BlockedBy,
    Blocking,
    /// The people and bots who watch a task (on its page only).
    Watchers,
    /// Where a new ticket is made: here, or on Linear in a team (in its dialog only).
    Host,
}

impl Field {
    fn disabled_on(self, view: &WorkspaceView, task: &Task, cx: &App) -> Option<SharedString> {
        let remote = task.remote.as_ref()?;
        match self {
            Self::Agent | Self::Planner | Self::Repo | Self::Project => None,
            Self::BlockedBy | Self::Blocking | Self::Watchers => {
                Some(format!("Make this change on {}", remote.host.label()).into())
            }
            Self::Host => Some("Move to Linear… is in the ticket's menu".into()),
            Self::Status | Self::Priority | Self::Assignee => view.hosted_edit_reason(task, cx),
        }
    }

    /// The picker's search placeholder.
    fn prompt(self) -> &'static str {
        match self {
            Self::Status => "Change status…",
            Self::Priority => "Set priority…",
            Self::Assignee => "Assign to…",
            Self::Agent => "Choose agent…",
            Self::Planner => "Choose planner…",
            Self::Repo => "Move to repo…",
            Self::Project => "Add to project…",
            Self::BlockedBy => "Blocked by…",
            Self::Blocking => "Blocking…",
            Self::Watchers => "Change watchers…",
            Self::Host => "Create in…",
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
        matches!(self, Self::BlockedBy | Self::Blocking | Self::Watchers)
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
    /// The agent that plans it; none is Settings' planner.
    pub planner: Option<AgentSpec>,
    /// It runs its agent's strongest model.
    pub strongest: bool,
    pub repo: Option<PathBuf>,
    /// The project it's part of.
    pub in_project: Option<ProjectId>,
    pub blocked_by: Vec<TaskId>,
    pub parent: Option<TaskId>,
    /// A Linear team's id when it's made in Linear; none is local. Not remembered after a create.
    pub linear_team: Option<String>,
}

impl Default for Props {
    fn default() -> Self {
        Self {
            status: Status::ToDo,
            priority: Priority::Normal,
            assignee: Assignee::Unassigned,
            agent: None,
            planner: None,
            strongest: false,
            repo: None,
            in_project: None,
            blocked_by: Vec::new(),
            parent: None,
            linear_team: None,
        }
    }
}

/// What choosing an entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pick {
    Status(Status),
    Priority(Priority),
    Assignee(Assignee),
    DefaultAgent,
    /// Turns running the agent's strongest model on or off.
    Strongest,
    /// Shows the agent's models and effort.
    Agent(AgentKind),
    /// Back from an agent's models to the assignees.
    Back,
    Model(Option<String>),
    Effort(Option<String>),
    Repo(Option<PathBuf>),
    Project(Option<ProjectId>),
    BlockedBy(TaskId),
    Blocking(TaskId),
    /// Starts or stops `party` watching.
    Watcher(Party),
    /// Where a new ticket is made: a Linear team's id, or here.
    Host(Option<String>),
}

/// What an entry shows before its label.
enum Mark {
    Icon(IconName, Hsla),
    Agent(AgentKind),
    Operator,
    Host(ar_tasks::Host),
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

/// A slot of one width for the mark that leads a row or chip (an icon, avatar
/// or logo), so the labels after the marks start at one left edge.
pub fn mark_slot(mark: impl IntoElement) -> gpui::Div {
    div().flex_none().w(IconSize::Md.px()).flex().items_center().justify_center().child(mark)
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
            value["assignee"] = serde_json::to_value(Assignee::operator())?;
        }
        serde_json::from_value(value)
    }
}

impl WorkspaceView {
    /// The properties of `target`, as a new task would have them.
    pub(super) fn props_of(&self, target: Target) -> Option<Props> {
        match target {
            Target::Task(id) => {
                let task = self.tasks.tasks().get(id)?;
                Some(Props {
                    status: task.status,
                    priority: task.priority,
                    assignee: task.handler(),
                    agent: task.agent.clone(),
                    planner: task.planner.clone(),
                    strongest: task.strongest,
                    repo: task.repo.clone(),
                    in_project: task.project,
                    blocked_by: task.blocked_by.clone(),
                    parent: task.parent,
                    linear_team: None,
                })
            }
            Target::Draft => self.board.new_task.as_ref().map(|form| form.props.clone()),
        }
    }

    pub(super) fn assignee_name(&self, assignee: &Assignee) -> String {
        assignee.party().map_or_else(|| "No assignee".into(), |party| self.party_name(&party))
    }

    /// A person's or bot's name: "You" for the operator.
    pub(super) fn party_name(&self, party: &Party) -> String {
        match party {
            Party::Person { .. } if party.is_operator() => "You".into(),
            Party::Person { id } => self
                .tasks
                .people()
                .iter()
                .find(|person| person.id == *id)
                .map_or_else(|| id.clone(), |person| person.name.clone()),
            Party::Bot { id } => self.bot_name(id),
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

    /// A model as its agent reported running it (`claude-opus-5-5`), by its
    /// name in the catalog when it's there.
    pub(super) fn reported_model_name(&self, kind: AgentKind, model: &str, cx: &App) -> String {
        self.catalog_models(kind, cx)
            .into_iter()
            .filter(|option| option.model.as_deref() == Some(model) || option.id == model)
            .min_by_key(|option| (option.id == "default", option.id.contains('['), option.id.len()))
            .map_or_else(|| model.to_owned(), |option| option.name)
    }

    pub(super) fn model_name(&self, kind: AgentKind, id: &str, cx: &App) -> String {
        self.catalog_models(kind, cx)
            .into_iter()
            .find(|option| option.id == id)
            .map_or_else(|| id.to_owned(), |option| option.name)
    }

    /// The mark of `assignee`: your avatar, another person's or a bot.
    pub(super) fn assignee_avatar(&self, assignee: &Assignee, size: IconSize, cx: &App) -> AnyElement {
        match assignee.party() {
            None => icon(IconName::CircleDashed, size).text_color(cx.theme().muted_foreground).into_any_element(),
            Some(party) => self.party_mark(&party, size, cx),
        }
    }

    /// The mark of a person or bot: your avatar, another person's, or a bot.
    pub(super) fn party_mark(&self, party: &Party, size: IconSize, cx: &App) -> AnyElement {
        match party {
            Party::Person { .. } if party.is_operator() => self.operator_face(size, cx),
            Party::Person { .. } => crate::ui::avatar::avatar(None, size, cx),
            Party::Bot { .. } => icon(IconName::Bot, size).text_color(cx.theme().muted_foreground).into_any_element(),
        }
    }

    /// A person or bot as a round face at `size`, to stack: a bot's icon on a disc.
    pub(super) fn party_face(&self, party: &Party, size: IconSize, cx: &App) -> AnyElement {
        let theme = cx.theme();
        match party {
            Party::Bot { .. } => div()
                .size(size.px())
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(theme.sidebar_accent)
                .text_color(theme.sidebar_accent_foreground)
                .child(icon(IconName::Bot, IconSize::Sm))
                .into_any_element(),
            Party::Person { .. } => self.party_mark(party, size, cx),
        }
    }

    /// Your face, as you are in the open repo.
    pub(super) fn operator_face(&self, size: IconSize, cx: &App) -> AnyElement {
        crate::ui::avatar::avatar(crate::ui::avatar::operator(self.workspace.active(), cx).as_ref(), size, cx)
    }

    /// How many open tasks each assignee has.
    fn open_count(&self, assignee: &Assignee) -> usize {
        self.tasks.tasks().all().filter(|task| task.is_open() && task.handler() == *assignee).count()
    }

    pub(super) fn hosted_edit_reason(&self, task: &Task, cx: &App) -> Option<SharedString> {
        super::linear_sync::edit_reason(task, self.linear_connection.read(cx).get().as_ref())
    }

    /// Opens the picker of `field` for `target`, with its search focused.
    pub(super) fn open_picker(&mut self, field: Field, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if self.props_of(target).is_none() {
            return;
        }
        if let Target::Task(id) = target
            && self
                .tasks
                .tasks()
                .get_including_deleted(id)
                .is_some_and(|task| field.disabled_on(self, task, cx).is_some())
        {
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
        let Some(props) = self.props_of(picker.target) else { return Vec::new() };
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
            Field::Assignee => {
                let linear = match picker.target {
                    Target::Task(id) => self
                        .tasks
                        .tasks()
                        .get(id)
                        .and_then(|task| task.remote.as_ref())
                        .is_some_and(|remote| remote.host == ar_tasks::Host::Linear),
                    Target::Draft => props.linear_team.is_some(),
                };
                self.assignee_choices(&props.assignee, linear, cx)
            }
            Field::Agent => match picker.agent {
                Some(kind) => self.agent_choices(kind, props.agent.as_ref(), cx),
                None => self.agent_kinds(&props, cx),
            },
            Field::Planner => match picker.agent {
                Some(kind) => self.agent_choices(kind, props.planner.as_ref(), cx),
                None => self.planner_kinds(&props, cx),
            },
            Field::Repo => std::iter::once(Choice::new(
                "No repo",
                Mark::Icon(IconName::FolderX, theme.muted_foreground),
                props.repo.is_none(),
                Pick::Repo(None),
            ))
            .chain(self.workspace.repos().iter().map(|repo| {
                Choice::new(
                    path_name(repo),
                    Mark::Icon(IconName::Folder, theme.muted_foreground),
                    props.repo.as_deref() == Some(repo.as_path()),
                    Pick::Repo(Some(repo.clone())),
                )
            }))
            .collect(),
            Field::Project => std::iter::once(Choice::new(
                "No project",
                Mark::Icon(IconName::CircleDashed, theme.muted_foreground),
                props.in_project.is_none(),
                Pick::Project(None),
            ))
            .chain(
                self.tasks
                    .projects()
                    .iter()
                    // An archived project shows only while the ticket is still in it.
                    .filter(|project| !project.archived || props.in_project == Some(project.id))
                    .map(|project| {
                        Choice::new(
                            project.name.clone(),
                            Mark::Icon(IconName::Boxes, theme.muted_foreground),
                            props.in_project == Some(project.id),
                            Pick::Project(Some(project.id)),
                        )
                    }),
            )
            .collect(),
            Field::Host => self.host_choices(&props, cx),
            Field::BlockedBy | Field::Blocking => self.relation_choices(picker, &props, cx),
            Field::Watchers => match picker.target {
                Target::Task(id) => self.watcher_choices(id, cx),
                Target::Draft => Vec::new(),
            },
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

    /// No assignee, you, the other people and the bots.
    fn assignee_choices(&self, current: &Assignee, linear: bool, cx: &App) -> Vec<Choice> {
        let theme = cx.theme();
        let mut choices = vec![
            Choice::new(
                "No assignee",
                Mark::Icon(IconName::CircleDashed, theme.muted_foreground),
                *current == Assignee::Unassigned,
                Pick::Assignee(Assignee::Unassigned),
            )
            .count(self.open_count(&Assignee::Unassigned)),
        ];
        // On a Linear ticket the teammates are who has it there; the bots are kept here, as its delegate.
        let parties = if linear {
            self.tasks
                .people()
                .iter()
                .filter(|person| person.accounts.contains_key(&ar_tasks::Host::Linear))
                .map(ar_tasks::people::Person::party)
                .chain(self.bots.iter().map(|bot| Party::Bot { id: bot.id.clone() }))
                .collect()
        } else {
            self.people_and_bots()
        };
        for party in parties {
            let assignee = Assignee::from(party.clone());
            let choice = Choice::new(
                self.party_name(&party),
                Self::party_choice_mark(&party, cx),
                *current == assignee,
                Pick::Assignee(assignee.clone()),
            )
            .count(self.open_count(&assignee));
            choices.push(match party {
                Party::Bot { .. } => choice.group("Bots"),
                Party::Person { .. } if linear => choice.group("Teammates"),
                Party::Person { .. } => choice,
            });
        }
        choices
    }

    /// The Linear teams that are on, as the places a new ticket can be made besides here.
    pub(super) fn linear_teams(&self, cx: &App) -> Vec<ar_tasks::connection::Team> {
        let connection = self.linear_connection.read(cx).get();
        let Some(conn) = connection.as_ref().filter(|conn| conn.on) else { return Vec::new() };
        conn.teams.iter().filter(|team| conn.scope.teams.contains(&team.id)).cloned().collect()
    }

    /// A team's key (`WW`) by its id; the id itself when it isn't known.
    pub(super) fn linear_team_key(&self, id: &str, cx: &App) -> String {
        self.linear_teams(cx).into_iter().find(|team| team.id == id).map_or_else(|| id.to_owned(), |team| team.key)
    }

    /// Here, then each team of Linear that's on.
    fn host_choices(&self, props: &Props, cx: &App) -> Vec<Choice> {
        let mut choices = vec![Choice::new(
            "Local",
            Mark::Icon(IconName::Folder, cx.theme().muted_foreground),
            props.linear_team.is_none(),
            Pick::Host(None),
        )];
        for team in self.linear_teams(cx) {
            choices.push(Choice::new(
                format!("Linear · {} {}", team.key, team.name),
                Mark::Host(ar_tasks::Host::Linear),
                props.linear_team.as_deref() == Some(team.id.as_str()),
                Pick::Host(Some(team.id)),
            ));
        }
        choices
    }

    /// The people, you first, then the bots.
    pub(super) fn people_and_bots(&self) -> Vec<Party> {
        let people = self.tasks.people().iter().map(ar_tasks::people::Person::party);
        let bots = self.bots.iter().map(|bot| Party::Bot { id: bot.id.clone() });
        people.chain(bots).collect()
    }

    fn party_choice_mark(party: &Party, cx: &App) -> Mark {
        match party {
            Party::Person { .. } if party.is_operator() => Mark::Operator,
            Party::Person { .. } => Mark::Icon(IconName::CircleUser, cx.theme().muted_foreground),
            Party::Bot { .. } => Mark::Icon(IconName::Bot, cx.theme().muted_foreground),
        }
    }

    /// The people and bots, each checked when it watches task `id`.
    fn watcher_choices(&self, id: TaskId, cx: &App) -> Vec<Choice> {
        let Some(task) = self.tasks.tasks().get(id) else { return Vec::new() };
        self.people_and_bots()
            .into_iter()
            .map(|party| {
                let choice = Choice::new(
                    self.party_name(&party),
                    Self::party_choice_mark(&party, cx),
                    task.watchers.contains(&party),
                    Pick::Watcher(party.clone()),
                );
                match party {
                    Party::Bot { .. } => choice.group("Bots"),
                    Party::Person { .. } => choice.group("People"),
                }
            })
            .collect()
    }

    /// The default assignment, each agent, and the strongest model option.
    fn agent_kinds(&self, props: &Props, cx: &App) -> Vec<Choice> {
        let muted = cx.theme().muted_foreground;
        let current = props.agent.as_ref();
        let mut choices = vec![Choice::new(
            "Default agent",
            Mark::Icon(IconName::CircleDashed, muted),
            current.is_none(),
            Pick::DefaultAgent,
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
        choices.push(
            Choice::new(
                "Use the strongest model",
                Mark::Icon(IconName::Crown, muted),
                props.strongest,
                Pick::Strongest,
            )
            .group("Model"),
        );
        choices
    }

    /// The default planner, and each agent.
    fn planner_kinds(&self, props: &Props, cx: &App) -> Vec<Choice> {
        let current = props.planner.as_ref();
        let mut choices = vec![Choice::new(
            "Default planner",
            Mark::Icon(IconName::CircleDashed, cx.theme().muted_foreground),
            current.is_none(),
            Pick::DefaultAgent,
        )];
        // It reads the code in a worktree of its own: the agents that can start in one.
        for agent in self.agents.iter().filter(|agent| super::tasks::supports_worktrees(agent.kind)) {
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
            .filter(|task| props.repo.is_none() || task.repo == props.repo || chosen(task))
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
        let Some(props) = self.props_of(target) else { return };
        let mut stays = field.stays_open();
        let reset_search = |this: &mut Self, agent: Option<AgentKind>, window: &mut Window, cx: &mut Context<Self>| {
            if let Some(picker) = &mut this.board.picker {
                picker.agent = agent;
                picker.highlighted = 0;
                picker.search.update(cx, |search, cx| search.set_value("", window, cx));
            }
        };
        // The agent being set: the planner's, or the one that works.
        let chosen = if field == Field::Planner { props.planner.as_ref() } else { props.agent.as_ref() };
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
            Pick::DefaultAgent => Some(None),
            Pick::Strongest => {
                stays = true;
                None
            }
            Pick::Model(model) => {
                stays = true;
                agent.map(|kind| {
                    // An effort carries over when the new model takes it.
                    let effort = chosen.filter(|spec| spec.kind == kind).and_then(|spec| spec.effort.clone());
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
                    let model = chosen.filter(|spec| spec.kind == kind).and_then(|spec| spec.model.clone());
                    Some(AgentSpec { kind, model, effort: effort.clone() })
                })
            }
            _ => None,
        };
        match target {
            Target::Task(id) => {
                let op = match pick {
                    // Blocking asks someone first, in the comment box.
                    Pick::Status(Status::Blocked) if props.status != Status::Blocked => {
                        self.board.picker = None;
                        self.start_blocking(id, window, cx);
                        return;
                    }
                    Pick::Status(status) if status != props.status => Some(Op::SetStatus { id, status, comment: None }),
                    Pick::Priority(priority) if priority != props.priority => {
                        Some(Op::Edit { id, edit: Edit { priority: Some(priority), ..Edit::default() } })
                    }
                    Pick::Repo(repo) if repo != props.repo => {
                        Some(Op::Edit { id, edit: Edit { repo: Some(repo), ..Edit::default() } })
                    }
                    Pick::Project(project) if project != props.in_project => {
                        Some(Op::Edit { id, edit: Edit { project: Some(project), ..Edit::default() } })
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
                    Pick::Watcher(party) => {
                        let watching = self.tasks.tasks().get(id).is_some_and(|task| task.watchers.contains(&party));
                        Some(Op::SetWatcher { id, party, watch: !watching })
                    }
                    Pick::Strongest => {
                        Some(Op::Edit { id, edit: Edit { strongest: Some(!props.strongest), ..Edit::default() } })
                    }
                    _ if field == Field::Planner => agent_change
                        .filter(|planner| *planner != props.planner)
                        .map(|planner| Op::Edit { id, edit: Edit { planner: Some(planner), ..Edit::default() } }),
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
                        Pick::Repo(repo) => form.props.repo = repo,
                        Pick::Host(team) => {
                            form.props.linear_team = team;
                            // A teammate or bot is a choice of the other place: start over.
                            form.props.assignee = Assignee::Unassigned;
                        }
                        Pick::Project(project) => form.props.in_project = project,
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
                        Pick::Strongest => form.props.strongest = !form.props.strongest,
                        _ if field == Field::Planner => {
                            if let Some(planner) = agent_change {
                                form.props.planner = planner;
                            }
                        }
                        _ => {
                            if let Some(agent) = agent_change {
                                if agent.is_some() && form.props.assignee == Assignee::Unassigned {
                                    form.props.assignee = Assignee::operator();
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
        // A wide chip is a row of the properties sidebar: its height, inset and hover.
        let row = ButtonCustomVariant::new(cx).hover(cx.theme().secondary).active(cx.theme().secondary);
        let task = match target {
            Target::Task(id) => self.tasks.tasks().get_including_deleted(id),
            Target::Draft => None,
        };
        let disabled = task.and_then(|task| field.disabled_on(self, task, cx));
        let state = task.and_then(|task| task.remote_state.as_ref()).filter(|_| field == Field::Status);
        let hint = field.prompt().trim_end_matches('…');
        let tooltip = if let Some(why) = &disabled {
            why.to_string()
        } else if let Some(state) = state {
            format!("{hint} · {} in Linear", state.name)
        } else {
            field.key().map_or_else(|| hint.to_owned(), |key| format!("{hint} ({key})"))
        };
        let trigger = Button::new(id.clone())
            .small()
            .disabled(disabled.is_some())
            .when(wide, |button| button.custom(row).w_full().h_8().px_2())
            .when(!wide, |button| button.outline().rounded_full())
            .child(h_flex().w_full().gap_2().child(content))
            .tooltip(tooltip);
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
                    Mark::Host(host) => crate::ui::assets::host_icon(host).size(IconSize::Md.px()).into_any_element(),
                };
                let (hover, chosen) = (view.clone(), view.clone());
                let pick = choice.pick.clone();
                let row = h_flex()
                    .id(("picker-choice", index))
                    .role(gpui::Role::Button)
                    .aria_label(SharedString::from(choice.label.clone()))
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
            .child(mark_slot(mark))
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
            assignee: Assignee::operator(),
            agent: Some(AgentSpec { kind: AgentKind::Codex, model: Some("o3".into()), effort: Some("high".into()) }),
            planner: Some(AgentSpec { kind: AgentKind::Claude, model: Some("sonnet".into()), effort: None }),
            strongest: true,
            repo: Some("/work/demo".into()),
            in_project: Some(ProjectId(2)),
            blocked_by: vec![TaskId(3)],
            parent: Some(TaskId(1)),
            linear_team: Some("team-ww".into()),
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
        assert_eq!(props.assignee, Assignee::operator());
        assert_eq!(props.agent.unwrap().model.as_deref(), Some("opus"));
        assert_eq!(props.status, Status::InDevelopment);
    }
}
