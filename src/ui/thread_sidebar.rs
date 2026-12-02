//! Project and workspace groups, with a shared archive below the tree.

use std::{
    cmp::Reverse,
    path::{Path, PathBuf},
};

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled, Window, canvas, div,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, tooltip::Tooltip, v_flex};

use super::assets::agent_icon;
use super::sidebar::{DONE_PAGE_SIZE, chevron, matches_query, path_name};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::chat::activity_orb;
use crate::ui::icons::{IconName, icon};
use crate::ui::orb::orb;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_orbs::{OrbSize, OrbState};
use ar_repo::worktree::{self, Removal};
use ar_store::threads::{ThreadMeta, ThreadState, relative_time};
use ar_store::ui_state::SidebarGroup;

#[derive(Clone, PartialEq, Eq)]
struct Checkout {
    folder: Option<PathBuf>,
    branch: Option<String>,
}

fn group_checkouts(threads: Vec<(Checkout, &ThreadMeta)>) -> Vec<(Checkout, Vec<&ThreadMeta>)> {
    let mut groups: Vec<(Checkout, Vec<&ThreadMeta>)> = Vec::new();
    for (checkout, thread) in threads {
        if let Some((_, rows)) = groups.iter_mut().find(|(key, _)| *key == checkout) {
            rows.push(thread);
        } else {
            groups.push((checkout, vec![thread]));
        }
    }
    groups
}

fn open_thread_item(workspace: Entity<WorkspaceView>, project: PathBuf, id: String) -> PopupMenuItem {
    PopupMenuItem::new("Open").on_click(move |_, window, cx| {
        workspace.update(cx, |this, cx| this.open_thread(&project, &id, window, cx));
    })
}

fn add_worktree_action(
    workspace: Entity<WorkspaceView>,
    project: PathBuf,
    id: String,
    folder: PathBuf,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) {
    cx.spawn_in(window, async move |menu, cx| {
        let checked_folder = folder.clone();
        let removal = cx.background_spawn(async move { worktree::removal(&checked_folder) }).await;
        if let Removal::Safe(landed) = removal {
            let _ = menu.update_in(cx, |menu, window, cx| {
                menu.rebuild(window, cx, |menu, _, _| {
                    menu.item(open_thread_item(workspace.clone(), project.clone(), id.clone())).item(
                        PopupMenuItem::new("Remove worktree").on_click(move |_, _, cx| {
                            workspace.update(cx, |this, cx| {
                                if let Some(runner) = this.load_runner(&project, &id, cx) {
                                    runner.update(cx, |runner, cx| {
                                        runner.remove_checked_worktree(&folder, landed.clone(), cx);
                                    });
                                }
                            });
                        }),
                    )
                });
            });
        }
    })
    .detach();
}

impl Checkout {
    fn label(&self) -> String {
        match (&self.folder, &self.branch) {
            (Some(folder), Some(branch)) if folder.file_name().is_none_or(|name| name != branch.as_str()) => {
                format!("{} · {branch}", path_name(folder))
            }
            (_, Some(branch)) => branch.clone(),
            (Some(folder), None) => path_name(folder),
            (None, None) => "Local workspace".into(),
        }
    }

    fn group(&self, project: &Path) -> SidebarGroup {
        SidebarGroup::Workspace {
            project: project.to_path_buf(),
            folder: self.folder.clone(),
            branch: self.branch.clone(),
        }
    }
}

impl WorkspaceView {
    pub(super) fn thread_state(&self, thread: &ThreadMeta, cx: &App) -> ThreadState {
        self.runners.get(&thread.id).map_or(thread.state, |runner| runner.read(cx).state())
    }

    pub(super) fn project_thread_order(&self, project: &Path, cx: &App) -> Vec<String> {
        let (mut done, active): (Vec<_>, Vec<_>) = self
            .workspace
            .threads(project)
            .iter()
            .partition(|thread| self.thread_state(thread, cx) == ThreadState::Done);
        let active = active.into_iter().map(|thread| (self.thread_checkout(project, thread, cx), thread)).collect();
        let mut order: Vec<_> = group_checkouts(active)
            .into_iter()
            .flat_map(|(_, threads)| threads.into_iter().map(|thread| thread.id.clone()))
            .collect();
        if self.sidebar.done_open {
            done.sort_by_key(|thread| (Reverse(thread.finished_at()), &thread.id));
            order.extend(done.into_iter().map(|thread| thread.id.clone()));
        }
        order
    }

    fn current_checkout(&self, project: &Path, cx: &App) -> Checkout {
        Checkout {
            folder: None,
            branch: self.folders.get(project).and_then(|folder| folder.read(cx).info.branch.clone()),
        }
    }

    fn thread_checkout(&self, project: &Path, thread: &ThreadMeta, cx: &App) -> Checkout {
        let saved = || Checkout { folder: thread.workspace.clone(), branch: thread.branch.clone() };
        if let Some(runner) = self.runners.get(&thread.id) {
            let folder = runner.read(cx).folder().read(cx);
            Checkout {
                folder: (folder.path() != project).then(|| folder.path().to_path_buf()),
                branch: folder.info.branch.clone().or_else(|| thread.branch.clone()),
            }
        } else {
            saved()
        }
    }

    fn thread_matches(project_name: &str, thread: &ThreadMeta, checkout: &Checkout, query: &str) -> bool {
        matches_query(
            query,
            &[
                project_name,
                &thread.title,
                checkout.branch.as_deref().unwrap_or_default(),
                checkout.folder.as_ref().map_or_else(String::new, |path| path_name(path)).as_str(),
                thread.agent.name(),
                thread.model.as_deref().unwrap_or_default(),
            ],
        )
    }

    /// The project tree and a single archive, ordered by when the threads finished.
    pub(super) fn render_projects(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let query = self.sidebar_query();
        let mut project_rows = Vec::new();
        let mut archived = Vec::new();
        for project in self.workspace.projects() {
            let name = path_name(project);
            let mut active = Vec::new();
            for thread in self.workspace.threads(project) {
                let checkout = self.thread_checkout(project, thread, cx);
                if !query.is_empty() && !Self::thread_matches(&name, thread, &checkout, &query) {
                    continue;
                }
                if self.thread_state(thread, cx) == ThreadState::Done {
                    archived.push((project, thread));
                } else {
                    active.push((checkout, thread));
                }
            }
            if query.is_empty() || !active.is_empty() || matches_query(&query, &[&name]) {
                project_rows.push(self.render_project(project, name, active, query.is_empty(), cx));
            }
        }
        let no_results = !query.is_empty() && project_rows.is_empty() && archived.is_empty();
        archived.sort_by_key(|(_, thread)| (Reverse(thread.finished_at()), &thread.id));
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .pl_3()
                    .pr_2()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Projects"))
                    .child(
                        Button::new("add-project")
                            .icon(icon(IconName::FolderPlus, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Add project")
                            .on_click(cx.listener(|_, _, window, cx| Self::add_project(window, cx))),
                    ),
            )
            .when(no_results, |panel| {
                panel.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No matching threads"))
            })
            .children(project_rows)
            .when(query.is_empty() || !archived.is_empty(), |panel| panel.child(self.render_done(&archived, cx)))
            .into_any_element()
    }

    fn render_project(
        &self,
        project: &Path,
        name: String,
        threads: Vec<(Checkout, &ThreadMeta)>,
        show_draft: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let group = SidebarGroup::Project(project.to_path_buf());
        let open = self.group_open(&group);
        let selected = self.workspace.active() == Some(project);
        let settings_open =
            self.project_settings.as_ref().is_some_and(|settings| settings.read(cx).project() == project);
        let (select_project, new_project, settings_project, remove_project) =
            (project.to_path_buf(), project.to_path_buf(), project.to_path_buf(), project.to_path_buf());
        let id = SharedString::from(format!("project-{}", project.display()));
        // The bots with work running here, by a mark the names show on.
        let working: Vec<String> = self.bots_working_in(project).iter().map(|bot| bot.name.clone()).collect();
        let bots_here = (!working.is_empty()).then(|| {
            let names = format!("Bots working here: {}", working.join(", "));
            h_flex()
                .id("bots-here")
                .flex_none()
                .gap_0p5()
                .text(Text::Xs, cx)
                .text_color(theme.muted_foreground)
                .tooltip(move |window, cx| Tooltip::new(names.clone()).build(window, cx))
                .child(icon(IconName::Bot, IconSize::Sm))
                .child(SharedString::from(working.len().to_string()))
        });
        let mut workspaces = if open { group_checkouts(threads) } else { Vec::new() };
        let mut current = self.current_checkout(project, cx);
        let draft = show_draft
            && selected
            && self.open_chat(project).is_some_and(|chat| {
                let runner = chat.read(cx).runner().read(cx);
                if runner.meta(cx).is_some() {
                    return false;
                }
                let folder = runner.folder().read(cx);
                current = Checkout {
                    folder: (folder.path() != project).then(|| folder.path().to_path_buf()),
                    branch: folder.info.branch.clone(),
                };
                true
            });
        if open && draft && !workspaces.iter().any(|(key, _)| *key == current) {
            workspaces.insert(0, (current.clone(), Vec::new()));
        }
        v_flex()
            .id(id)
            .gap_0p5()
            .child(
                h_flex()
                    .mx_1()
                    .pr_1()
                    .gap_0p5()
                    .rounded_md()
                    .child(
                        Button::new("project-toggle")
                            .icon(icon(chevron(open), IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip(if open { "Collapse project" } else { "Expand project" })
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&group, cx))),
                    )
                    .child(
                        h_flex()
                            .id("open-project")
                            .tab_index(0)
                            .flex_1()
                            .min_w_0()
                            .h_8()
                            .gap_2()
                            .px_1()
                            .rounded_md()
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.sidebar_accent))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_project(&select_project, window, cx);
                            }))
                            .child(
                                icon(if selected { IconName::FolderOpen } else { IconName::Folder }, IconSize::Md)
                                    .text_color(theme.muted_foreground),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(name)),
                            )
                            .children(bots_here),
                    )
                    .child(
                        Button::new("project-settings")
                            .icon(icon(IconName::Settings, IconSize::Sm))
                            .ghost()
                            .small()
                            .selected(settings_open)
                            .tooltip("Project settings")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_settings(&settings_project, window, cx);
                            })),
                    )
                    .child(
                        Button::new("new-thread")
                            .icon(icon(IconName::Plus, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("New thread")
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.new_thread(&new_project, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("remove-project")
                            .icon(icon(IconName::X, IconSize::Sm))
                            .ghost()
                            .small()
                            .tooltip("Remove from the list")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_project(&remove_project, window, cx);
                            })),
                    ),
            )
            .children(workspaces.into_iter().map(|(checkout, threads)| {
                let is_draft = draft && checkout == current;
                self.render_checkout(project, &checkout, &threads, is_draft, cx)
            }))
            .into_any_element()
    }

    fn render_checkout(
        &self,
        project: &Path,
        checkout: &Checkout,
        threads: &[&ThreadMeta],
        draft: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let group = checkout.group(project);
        let open = self.group_open(&group);
        let id = SharedString::from(format!("{group:?}"));
        let header = h_flex()
            .id(id)
            .mx_1()
            .pl_6()
            .pr_2()
            .h_7()
            .gap_1p5()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .text_color(theme.muted_foreground)
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&group, cx)))
            .child(icon(chevron(open), IconSize::Sm))
            .child(icon(if checkout.branch.is_some() { IconName::GitBranch } else { IconName::Folder }, IconSize::Sm))
            .child(div().min_w_0().truncate().child(SharedString::from(checkout.label())));
        v_flex()
            .gap_0p5()
            .child(header)
            .when(open && draft, |panel| {
                panel.child(
                    h_flex()
                        .mx_1()
                        .pl_12()
                        .h_8()
                        .gap_2()
                        .rounded_md()
                        .bg(theme.sidebar_accent)
                        .child(icon(IconName::Circle, IconSize::Sm).text_color(theme.muted_foreground))
                        .child("New thread"),
                )
            })
            .when(open, |panel| {
                panel.children(threads.iter().map(|thread| self.render_thread_row(project, thread, None, cx)))
            })
            .into_any_element()
    }

    fn render_done(&self, threads: &[(&PathBuf, &ThreadMeta)], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let searching = !self.sidebar_query().is_empty();
        let open = self.sidebar.done_open || searching;
        let header = h_flex()
            .id("done-threads")
            .mx_1()
            .px_2()
            .h_8()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !searching {
                    this.sidebar.done_open = !this.sidebar.done_open;
                    this.done_limit = DONE_PAGE_SIZE;
                    this.save_settings();
                    cx.notify();
                }
            }))
            .child(icon(chevron(open), IconSize::Sm).text_color(theme.muted_foreground))
            .child(icon(IconName::Archive, IconSize::Sm).text_color(theme.muted_foreground))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Done"))
            .child(div().flex_1())
            .child(
                div()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(threads.len().to_string())),
            );
        v_flex()
            .mt_2()
            .pt_1()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .gap_0p5()
            .child(header)
            .when(open, |panel| {
                panel
                    .children(threads.iter().take(self.done_limit).map(|(project, thread)| {
                        let checkout = self.thread_checkout(project, thread, cx);
                        let base =
                            self.folders.get(*project).and_then(|folder| folder.read(cx).info.base_branch.clone());
                        let branch = checkout.branch.filter(|branch| match &base {
                            Some(base) => branch != base,
                            None => branch != "main" && branch != "master",
                        });
                        let project_name = path_name(project);
                        let context =
                            branch.map_or_else(|| project_name.clone(), |branch| format!("{project_name} · {branch}"));
                        self.render_thread_row(project, thread, Some(context), cx)
                    }))
                    .when(threads.len() > self.done_limit, |panel| panel.child(self.done_scroll_sentinel(cx)))
            })
            .into_any_element()
    }

    /// The next page is rendered when its placeholder enters the scroll view.
    fn done_scroll_sentinel(&self, cx: &Context<Self>) -> impl IntoElement {
        let workspace = cx.entity().downgrade();
        let limit = self.done_limit;
        canvas(
            move |bounds, window, cx| {
                if bounds.intersects(&window.content_mask().bounds) {
                    window.defer(cx, move |_, cx| {
                        let _ = workspace.update(cx, |this, cx| {
                            if this.done_limit == limit {
                                this.done_limit += DONE_PAGE_SIZE;
                                cx.notify();
                            }
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .h_4()
        .w_full()
    }

    fn render_thread_row(
        &self,
        project: &Path,
        thread: &ThreadMeta,
        archive_context: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let state = self.thread_state(thread, cx);
        let runner = self.runners.get(&thread.id);
        let activity = runner.and_then(|runner| runner.read(cx).activity());
        let selected =
            self.workspace.active() == Some(project) && self.open.get(project).is_some_and(|open| *open == thread.id);
        let project = project.to_path_buf();
        let id = thread.id.clone();
        let timestamp = if state == ThreadState::Done { thread.finished_at() } else { thread.updated };
        let agent = runner.and_then(|runner| runner.read(cx).agent_kind()).unwrap_or(thread.agent);
        let model = runner
            .and_then(|runner| runner.read(cx).current_model(cx))
            .map(|model| model.name)
            .or_else(|| thread.model.clone())
            .unwrap_or_else(|| agent.name().into());
        let marker = if state == ThreadState::Running {
            orb(
                SharedString::from(format!("thread-orb-{id}")),
                activity.map_or(OrbState::Working, |activity| activity_orb(activity).0),
                OrbSize::Small,
            )
            .tint(theme.primary)
            .into_any_element()
        } else {
            let (glyph, color, label) = match state {
                ThreadState::Interrupted => (IconName::CircleAlert, theme.warning, "Interrupted"),
                ThreadState::Failed => (IconName::CircleX, theme.danger, "Failed"),
                ThreadState::Paused => (IconName::CirclePause, theme.warning, "Paused: usage limit"),
                ThreadState::NeedsReview => (IconName::Eye, theme.warning, "Needs review"),
                ThreadState::Done => (IconName::CircleCheck, theme.success, "Done"),
                ThreadState::Idle => (IconName::Circle, theme.muted_foreground, "Idle"),
                ThreadState::Running => unreachable!(),
            };
            div()
                .id("thread-state")
                .flex_none()
                .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
                .child(icon(glyph, IconSize::Sm).text_color(color))
                .into_any_element()
        };
        let title = SharedString::from(thread.title.clone());
        let started_by = self
            .bot_starting(&project, &thread.id)
            .map(|bot| format!("started by {}", bot.name))
            .or_else(|| self.deleted_bot_starting(&project, &thread.id).map(|_| "bot deleted".to_owned()));
        let workspace = cx.entity();
        let open_project = project.clone();
        let open_id = id.clone();
        let worktree =
            (state == ThreadState::Done).then(|| self.thread_checkout(&project, thread, cx).folder).flatten();
        let row_id = SharedString::from(format!("thread-{id}"));
        h_flex()
            .id(row_id)
            .mx_1()
            .when(archive_context.is_none(), Styled::pl_12)
            .when(archive_context.is_some(), Styled::pl_6)
            .pr_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .tab_index(0)
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .hover(|style| style.bg(theme.sidebar_accent))
            .on_click(cx.listener(move |this, _, window, cx| this.open_thread(&open_project, &open_id, window, cx)))
            .child(marker)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().when(selected, |row| row.font_weight(FontWeight::SEMIBOLD)).child(title))
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .when_some(archive_context, |row, label| {
                                row.child(div().min_w_0().truncate().child(SharedString::from(label)))
                            })
                            .child(agent_icon(agent).size(IconSize::Sm.px()).flex_none())
                            .child(div().min_w_0().truncate().child(SharedString::from(model)))
                            // A bot's task thread says whose, or that its bot was deleted.
                            .when_some(started_by, |row, label| {
                                row.child(icon(IconName::Bot, IconSize::Sm).flex_none())
                                    .child(div().flex_none().child(SharedString::from(label)))
                            }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(relative_time(now(), timestamp))),
            )
            .when(super::notifications::thread_unread(&project, &id), |row| {
                row.child(super::notifications::unread_dot(cx))
            })
            .context_menu(move |menu, window, cx| {
                let menu = menu.item(open_thread_item(workspace.clone(), project.clone(), id.clone()));
                if matches!(state, ThreadState::Done) {
                    if let Some(folder) = worktree.clone() {
                        add_worktree_action(workspace.clone(), project.clone(), id.clone(), folder, window, cx);
                    }
                } else if state != ThreadState::Running {
                    let (project, id, workspace) = (project.clone(), id.clone(), workspace.clone());
                    return menu.item(PopupMenuItem::new("Mark done").on_click(move |_, window, cx| {
                        workspace.update(cx, |this, cx| {
                            if !this.runners.get(&id).is_some_and(|runner| runner.read(cx).is_busy()) {
                                this.mark_done(&project, &id, window, cx);
                            }
                        });
                    }));
                }
                menu
            })
            .into_any_element()
    }
}
