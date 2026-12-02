//! The parts of the settings tabs the app draws itself, after the tab's
//! declared settings: each project's own defaults and setup, every bot's
//! automations, the reviewed marks of each project, the deleted bots to
//! restore, and who the user is.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, Context, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use jiff::tz::TimeZone;

use super::page::{PageEvent, SettingsPage};
use super::store;
use crate::ui::icons::{IconName, icon};
use crate::ui::project_settings::ProjectSettingsView;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::AgentKind;
use ar_profiles::{Avatar, GithubStatus, Profile};
use ar_store::automations::{describe_trigger, store_of};
use ar_store::bots::BotStore;
use ar_store::settings::schema::Tab;
use ar_store::settings::{ProjectDefaults, bots_dir, bots_trash_dir};
use ar_store::threads::relative_time;

/// The widest the rows read, as the declared settings.
const COLUMN: f32 = 720.;

impl SettingsPage {
    /// What the app draws in `tab` after its settings.
    pub(super) fn render_sections(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        match self.tab {
            Tab::Projects => self.render_projects(window, cx),
            Tab::Automations => Self::render_automations(cx),
            Tab::Tasks => Self::render_reviewed(cx),
            Tab::Profile => self.render_profiles(cx),
            Tab::Storage => Self::render_deleted_bots(cx),
            _ => Vec::new(),
        }
    }

    /// The project chosen in the Projects tab: the one picked, or the first.
    fn chosen_project(&self) -> Option<PathBuf> {
        let projects = store().read(|settings| settings.projects.clone());
        self.project.clone().filter(|project| projects.contains(project)).or_else(|| projects.first().cloned())
    }

    /// Picks `project` in the Projects tab.
    fn choose_project(&mut self, project: PathBuf, cx: &mut Context<Self>) {
        self.project = Some(project);
        self.project_view = None;
        cx.notify();
    }

    fn render_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(project) = self.chosen_project() else {
            return vec![column(muted("No projects yet. Add one from the sidebar.", cx)).into_any_element()];
        };
        let projects = store().read(|settings| settings.projects.clone());
        let defaults = store().read(|settings| settings.project_defaults.get(&project).cloned()).unwrap_or_default();
        let entity = cx.entity();
        let picker = menu(
            "project-pick",
            path_name(&project),
            projects
                .iter()
                .map(|other| {
                    let (entity, other) = (entity.clone(), other.clone());
                    (
                        path_name(&other),
                        *other == project,
                        Box::new(move |cx: &mut App| {
                            entity.update(cx, |this, cx| this.choose_project(other.clone(), cx));
                        }) as Action,
                    )
                })
                .collect(),
        );
        let mut rows = vec![
            column(row("Project", &project.display().to_string(), picker.into_any_element(), cx).into_any_element())
                .into_any_element(),
            group("New threads", cx),
        ];
        let enabled = store().read(|settings| settings.agents.clone());
        let agent_label = defaults.agent.map_or("The first enabled", AgentKind::name);
        let agents = std::iter::once(None).chain(enabled.iter().copied().map(Some));
        let agent_menu = menu(
            "project-agent",
            agent_label.to_owned(),
            agents
                .map(|agent| {
                    let project = project.clone();
                    let label = agent.map_or("The first enabled", AgentKind::name).to_owned();
                    (
                        label,
                        agent == defaults.agent,
                        Box::new(move |_: &mut App| {
                            change_project(&project, |defaults| {
                                if defaults.agent != agent {
                                    defaults.model = None;
                                    defaults.effort = None;
                                }
                                defaults.agent = agent;
                            });
                        }) as Action,
                    )
                })
                .collect(),
        );
        rows.push(
            column(row("Agent", "The agent new threads here start with", agent_menu.into_any_element(), cx))
                .into_any_element(),
        );
        if let Some(kind) = defaults.agent {
            let models = self.catalog.read(cx).models.get(&kind).cloned().unwrap_or_default();
            let current = defaults.model.clone();
            let model_label = current
                .as_ref()
                .and_then(|id| models.iter().find(|model| model.id == *id).map(|model| model.name.clone()))
                .or_else(|| current.clone())
                .unwrap_or_else(|| "The agent's own".to_owned());
            let model_menu = menu(
                "project-model",
                model_label,
                std::iter::once((None, "The agent's own".to_owned()))
                    .chain(models.iter().map(|model| (Some(model.id.clone()), model.name.clone())))
                    .map(|(id, label)| {
                        let project = project.clone();
                        let checked = id == current;
                        (
                            label,
                            checked,
                            Box::new(move |_: &mut App| {
                                change_project(&project, |defaults| defaults.model.clone_from(&id));
                            }) as Action,
                        )
                    })
                    .collect(),
            );
            rows.push(
                column(row("Model", "The model new threads here start with", model_menu.into_any_element(), cx))
                    .into_any_element(),
            );
            let mut efforts: Vec<String> = Vec::new();
            for effort in models.iter().flat_map(|model| model.efforts.iter()) {
                if !efforts.contains(effort) {
                    efforts.push(effort.clone());
                }
            }
            let current = defaults.effort.clone();
            let effort_menu = menu(
                "project-effort",
                current.clone().unwrap_or_else(|| "The agent's own".to_owned()),
                std::iter::once(None)
                    .chain(efforts.into_iter().map(Some))
                    .map(|effort| {
                        let project = project.clone();
                        let label = effort.clone().unwrap_or_else(|| "The agent's own".to_owned());
                        let checked = effort == current;
                        (
                            label,
                            checked,
                            Box::new(move |_: &mut App| {
                                change_project(&project, |defaults| defaults.effort.clone_from(&effort));
                            }) as Action,
                        )
                    })
                    .collect(),
            );
            rows.push(
                column(row("Effort", "How hard new threads here think", effort_menu.into_any_element(), cx))
                    .into_any_element(),
            );
        }
        let worktree_project = project.clone();
        let worktree = Switch::new("project-worktree").checked(defaults.worktree).on_click(move |checked, _, _| {
            let checked = *checked;
            change_project(&worktree_project, |defaults| defaults.worktree = checked);
        });
        rows.push(
            column(row(
                "Start in a worktree",
                "New threads here work in a git worktree of their own",
                worktree.into_any_element(),
                cx,
            ))
            .into_any_element(),
        );
        // The project's setup, as its agent reads it: MCP servers to turn on
        // and off, skills and hooks.
        let agent = defaults
            .agent
            .and_then(|kind| self.detected.iter().find(|agent| agent.kind == kind))
            .or_else(|| enabled.first().and_then(|kind| self.detected.iter().find(|agent| agent.kind == *kind)))
            .cloned();
        if let Some(agent) = agent {
            let stale = self.project_view.as_ref().is_none_or(|view| {
                let view = view.read(cx);
                view.project() != project.as_path() || view.agent_kind() != agent.kind
            });
            if stale {
                let view = cx.new(|cx| {
                    let mut view = ProjectSettingsView::new(project.clone(), agent.clone(), cx);
                    view.embed();
                    view
                });
                self.project_view = Some(view);
            }
            rows.push(group(&format!("{}'s setup", agent.kind.name()), cx));
            if let Some(view) = &self.project_view {
                rows.push(column(div().child(view.clone())).into_any_element());
            }
        }
        let _ = window;
        rows
    }

    fn render_automations(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let zone = TimeZone::system();
        let bots = BotStore::new(bots_dir(), bots_trash_dir());
        let mut rows = vec![group("Automations", cx)];
        let mut any = false;
        for bot in bots.list() {
            let automations = store_of(&bots.home(&bot.id));
            for automation in automations.list() {
                any = true;
                let (bot_id, home, id) = (bot.id.clone(), bots.home(&bot.id), automation.id.clone());
                let switch = Switch::new(SharedString::from(format!("automation-{}-{}", bot.id, automation.id)))
                    .checked(automation.enabled)
                    .on_click(cx.listener(move |_, checked: &bool, _, cx| {
                        let enabled = *checked;
                        if let Err(err) = store_of(&home).update(&id, |automation| automation.enabled = enabled) {
                            tracing::error!("Could not change the automation: {err}");
                        }
                        cx.notify();
                    }));
                let open = Button::new(SharedString::from(format!("automation-bot-{}-{}", bot.id, automation.id)))
                    .label(SharedString::from(bot.name.clone()))
                    .icon(icon(IconName::Bot, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Open the bot")
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(PageEvent::OpenBot(bot_id.clone()))));
                let detail = format!("{} · ran {}", describe_trigger(&automation.trigger, &zone), automation.runs);
                rows.push(
                    column(
                        h_flex()
                            .gap_3()
                            .px_3()
                            .py_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(SharedString::from(automation.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .text(Text::Xs, cx)
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(SharedString::from(detail)),
                                    ),
                            )
                            .child(open)
                            .child(switch),
                    )
                    .into_any_element(),
                );
            }
        }
        if !any {
            rows.push(column(muted("No automations. Bots set them up themselves.", cx)).into_any_element());
        }
        rows
    }

    /// The deleted bots, kept for a while to restore. Nothing when there are none.
    fn render_deleted_bots(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let now = crate::clock::now();
        let deleted = BotStore::new(bots_dir(), bots_trash_dir()).deleted(now);
        if deleted.is_empty() {
            return Vec::new();
        }
        let mut rows = vec![group("Deleted bots", cx)];
        for bot in deleted {
            let days_left = bot.purged_at().map_or(0, |at| u64::try_from(at - now).unwrap_or(0).div_ceil(24 * 60 * 60));
            let description = format!(
                "Deleted {} · removed in {days_left} {}",
                match relative_time(now, bot.deleted.unwrap_or(now)).as_str() {
                    "now" => "just now".to_owned(),
                    ago => format!("{ago} ago"),
                },
                if days_left == 1 { "day" } else { "days" },
            );
            let id = bot.id.clone();
            let restore = Button::new(SharedString::from(format!("restore-bot-{}", bot.id)))
                .icon(icon(IconName::RotateCcw, IconSize::Sm))
                .label("Restore")
                .small()
                .outline()
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PageEvent::RestoreBot(id.clone()));
                    cx.notify();
                }));
            rows.push(column(row(&bot.name, &description, restore.into_any_element(), cx)).into_any_element());
        }
        rows
    }

    fn render_reviewed(cx: &mut Context<Self>) -> Vec<AnyElement> {
        let hub = crate::data::hub(cx);
        let projects = store().read(|settings| settings.projects.clone());
        let mut rows = vec![group("Reviewed files", cx)];
        for project in projects {
            let count = hub.read(|read| ar_tasks::reviews::marks(read, &project)).map_or(0, |marks| marks.files());
            let name = path_name(&project);
            let description = match count {
                0 => "No files marked reviewed".to_owned(),
                1 => "1 file marked reviewed".to_owned(),
                count => format!("{count} files marked reviewed"),
            };
            let clear = Button::new(SharedString::from(format!("reviewed-clear-{}", project.display())))
                .label("Clear")
                .small()
                .outline()
                .disabled(count == 0)
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PageEvent::ClearReviewed(project.clone()));
                    cx.notify();
                }));
            rows.push(column(row(&name, &description, clear.into_any_element(), cx)).into_any_element());
        }
        rows
    }

    fn render_profiles(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let projects = store().read(|settings| settings.projects.clone());
        self.look_up_profiles(&projects, false, cx);
        let project = projects.first().map_or_else(|| Path::new("."), PathBuf::as_path);
        let detail = match self.profiles_seen.get(project) {
            Some(profile) => match profile.github_status {
                GithubStatus::SignedIn => h_flex()
                    .gap_2()
                    .child(crate::ui::avatar::avatar(Some(profile), IconSize::Lg, cx))
                    .child(format!("Signed in as {}", profile.github_login.as_deref().unwrap_or(&profile.name)))
                    .into_any_element(),
                GithubStatus::CliNotFound => {
                    muted("GitHub CLI not found. Install gh or run Agent Hub from the host.", cx).into_any_element()
                }
                GithubStatus::NotSignedIn => muted("Not signed in (run gh auth login)", cx).into_any_element(),
                GithubStatus::Unavailable => muted("Couldn’t check GitHub sign-in", cx).into_any_element(),
                GithubStatus::Checking => muted("Checking…", cx).into_any_element(),
            },
            None => muted("Checking…", cx).into_any_element(),
        };
        let mut rows = vec![column(row("GitHub status", "", detail, cx)).into_any_element()];
        rows.push(group("Git identity, by project", cx));
        for project in projects {
            let detail = match self.profiles_seen.get(&project) {
                Some(profile) => person(profile, profile.email.as_deref().unwrap_or("No email set"), cx),
                None => muted("Reading…", cx).into_any_element(),
            };
            rows.push(
                column(row(&path_name(&project), "From git config, as commits here are made", detail, cx))
                    .into_any_element(),
            );
        }
        rows
    }

    /// Reads who the user is in each of `projects`, once, or again when `refresh`.
    pub(super) fn look_up_profiles(&mut self, projects: &[PathBuf], refresh: bool, cx: &mut Context<Self>) {
        let fallback = [PathBuf::from(".")];
        let projects = if projects.is_empty() { &fallback } else { projects };
        for (index, project) in projects.iter().enumerate() {
            if !refresh && self.profiles_seen.contains_key(project) {
                continue;
            }
            let refresh_account = refresh && index == 0;
            let lookup = if refresh_account {
                if let Some(Profile { avatar: Avatar::Image(path), .. }) = self.profiles_seen.get(project) {
                    gpui::ImageSource::from(path.clone()).remove_asset(cx);
                }
                self.profiles.refresh_operator(project)
            } else {
                self.profiles.operator(project)
            };
            self.profiles_seen.insert(project.clone(), lookup.initial);
            let (updates, project) = (lookup.updates, project.clone());
            let lookup_project = project.clone();
            let task = cx.spawn(async move |this, cx| {
                while let Ok(profile) = updates.recv().await {
                    let project = project.clone();
                    if this
                        .update(cx, |this, cx| {
                            if refresh_account && let Avatar::Image(path) = &profile.avatar {
                                gpui::ImageSource::from(path.clone()).remove_asset(cx);
                            }
                            this.profiles_seen.insert(project, profile);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
            self.profile_tasks.insert(lookup_project, task);
        }
    }
}

/// A menu item's label, whether it's checked, and what it does.
type Action = Box<dyn Fn(&mut App)>;

/// A button naming the current choice, opening the choices.
fn menu(id: &'static str, current: String, items: Vec<(String, bool, Action)>) -> impl IntoElement + use<> {
    let items = std::rc::Rc::new(items);
    Button::new(id)
        .label(SharedString::from(current))
        .icon(icon(IconName::ChevronDown, IconSize::Sm))
        .small()
        .outline()
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
            items.iter().enumerate().fold(menu, |menu, (index, (label, checked, _))| {
                let items = items.clone();
                menu.item(
                    PopupMenuItem::new(SharedString::from(label.clone()))
                        .checked(*checked)
                        .on_click(move |_, _, cx| (items[index].2)(cx)),
                )
            })
        })
}

/// Changes `project`'s defaults; defaults like the global ones are dropped.
fn change_project(project: &Path, change: impl FnOnce(&mut ProjectDefaults)) {
    store().update(|settings| {
        let defaults = settings.project_defaults.entry(project.to_path_buf()).or_default();
        change(defaults);
        if *defaults == ProjectDefaults::default() {
            settings.project_defaults.remove(project);
        }
    });
}

/// A labeled row, as the declared settings draw theirs.
fn row(label: &str, description: &str, control: AnyElement, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .gap_4()
        .px_3()
        .py_3()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().font_weight(FontWeight::MEDIUM).child(SharedString::from(label.to_owned())))
                .when(!description.is_empty(), |this| {
                    this.child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(SharedString::from(description.to_owned())),
                    )
                }),
        )
        .child(div().flex_none().child(control))
}

/// A heading within a tab.
fn group(title: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    column(
        h_flex()
            .pt_6()
            .pb_2()
            .gap_2()
            .text(Text::Base, cx)
            .font_weight(FontWeight::SEMIBOLD)
            .child(SharedString::from(title.to_owned()))
            .child(div().flex_1().h(px(1.)).ml_2().bg(theme.border)),
    )
    .into_any_element()
}

/// The column the settings read in.
fn column(child: impl IntoElement) -> gpui::Div {
    div().w_full().max_w(px(COLUMN)).mx_auto().px_6().child(child)
}

fn muted(text: &str, cx: &App) -> impl IntoElement {
    div()
        .px_3()
        .py_2()
        .text(Text::Sm, cx)
        .text_color(cx.theme().muted_foreground)
        .child(SharedString::from(text.to_owned()))
}

/// A person: their avatar or initials, name and `detail`.
fn person(profile: &Profile, detail: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let avatar = match &profile.avatar {
        Avatar::Image(path) => gpui::img(path.clone()).size(IconSize::Lg.px()).rounded_full().into_any_element(),
        Avatar::Initials { text, .. } => div()
            .size(IconSize::Lg.px())
            .rounded_full()
            .bg(theme.secondary)
            .flex()
            .items_center()
            .justify_center()
            .text(Text::Xs, cx)
            .child(SharedString::from(text.clone()))
            .into_any_element(),
    };
    h_flex()
        .gap_2()
        .child(avatar)
        .child(v_flex().child(div().text(Text::Sm, cx).child(SharedString::from(profile.name.clone()))).child(
            div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(SharedString::from(detail.to_owned())),
        ))
        .into_any_element()
}

fn path_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}
