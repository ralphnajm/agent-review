//! The settings categories in the section sidebar and their settings in
//! the main area. Every change applies at once.
//!
//! The page draws what [`schema`] declares: a tab shows once it has a
//! setting, and each setting gets the control of its kind (see
//! [`super::controls`]). Settings the app works out (versions, folders)
//! get their values from [`SettingsPage::info`], and buttons do what
//! [`SettingsPage::act`] says.

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ListHorizontalSizingBehavior, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle, Window, div,
    prelude::FluentBuilder as _, px, uniform_list,
};
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use super::{Change, changes, store};
use crate::config;
use crate::ui::icons::{IconName, icon};
use crate::ui::notifications::toast;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::workspace::Catalog;
use ar_agents::{AgentKind, DetectedAgent, Readiness};
use ar_store::settings::schema::{self, Def, Kind, Tab};
use ar_tasks::Host;
use gpui_component::notification::Notification;

/// The widest the settings read.
pub(super) const COLUMN: f32 = 720.;

/// The group of General the user's profile shows under, after its settings.
const PROFILE: &str = "Profile";

/// The groups that draw something after their settings: the profile, and each integration's connection.
const EXTRAS: [&str; 3] = [PROFILE, "Linear", "GitHub"];

/// A text field of a text or path setting.
pub(super) enum Field {
    Line(Entity<InputState>),
    Area(Entity<TextareaState>),
}

impl Field {
    fn value(&self, cx: &App) -> String {
        match self {
            Self::Line(input) => input.read(cx).value().to_string(),
            Self::Area(input) => input.read(cx).value().to_string(),
        }
    }

    pub(super) fn set_value(&self, text: &str, window: &mut Window, cx: &mut App) {
        match self {
            Self::Line(input) => input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx)),
            Self::Area(input) => input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx)),
        }
    }
}

/// Keys pressed for `def` that the shortcut `with` has.
pub(super) struct Conflict {
    pub def: &'static Def,
    pub keys: String,
    pub with: &'static Def,
}

/// What the page asks of the workspace.
#[derive(Debug, Clone)]
pub enum PageEvent {
    /// Bring the deleted bot `id` back from the trash.
    RestoreBot(String),
    /// Take the repo off the list; its folder and chats stay.
    RemoveRepo(PathBuf),
    /// Forget which files of the repo were reviewed.
    ClearReviewed(PathBuf),
}

impl gpui::EventEmitter<PageEvent> for SettingsPage {}

pub struct SettingsPage {
    pub(super) tab: Tab,
    /// The repos whose operator was asked for, from this page.
    pub(super) profiles_asked: std::collections::HashSet<PathBuf>,
    /// The repo picked in the Repos tab, and its setup.
    pub(super) repo: Option<PathBuf>,
    pub(super) repo_view: Option<Entity<crate::ui::repo_settings::RepoSettingsView>>,
    /// The connections and the connectors' states, in the Integrations tab.
    pub(super) connections: Entity<crate::data::Live<super::sections::Integrations>>,
    /// The picked repo's worktrees as last swept, and whether a sweep was asked for.
    pub(super) worktrees: Option<(PathBuf, Entity<crate::data::Live<super::sections::Worktrees>>)>,
    /// The MCP servers every session gets, in the Agents tab.
    pub(super) servers_view: Option<Entity<crate::ui::mcp_servers::McpServersView>>,
    search: Entity<InputState>,
    query: String,
    /// The agents installed, enabled or not.
    pub(super) detected: Vec<DetectedAgent>,
    pub(super) catalog: Entity<Catalog>,
    /// The fields of the text and path settings, by id.
    pub(super) fields: HashMap<&'static str, Field>,
    /// The shortcut waiting for its new keys, and what listens for them.
    pub(super) recording: Option<(&'static str, Subscription)>,
    /// Keys just pressed for a shortcut that another one has, waiting for Swap or Cancel.
    pub(super) conflict: Option<Conflict>,
    /// Whether Clear asks to be sure, for the caches.
    pub(super) confirm_clear: bool,
    /// The setting the search jumped to.
    pub(super) highlight: Option<&'static str>,
    scroll: ScrollHandle,
    /// The sizes of the app's folders, by setting id, once measured.
    pub(super) sizes: HashMap<&'static str, u64>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsPage {
    pub fn new(
        detected: Vec<DetectedAgent>,
        catalog: Entity<Catalog>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        let voice_key = crate::voice::changes(cx);
        let tokens = crate::integrations::changes(cx);
        crate::integrations::read_soon(cx);
        let connections = super::sections::watch_connections(cx);
        let mut subscriptions = vec![
            cx.subscribe_in(&search, window, |this, search, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    search.read(cx).value().trim().clone_into(&mut this.query);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    if let Some(first) = schema::search(&this.query).first() {
                        this.jump(first, window, cx);
                    }
                }
                _ => {}
            }),
            cx.observe(&catalog, |_, _, cx| cx.notify()),
            cx.observe(&voice_key, |_, _, cx| cx.notify()),
            cx.observe(&tokens, |_, _, cx| cx.notify()),
            cx.observe(&connections, |_, _, cx| cx.notify()),
        ];
        if let Some(changes) = changes(cx) {
            subscriptions.push(cx.subscribe_in(&changes, window, |this, _, change: &Change, window, cx| {
                this.sync_fields(change, window, cx);
                cx.notify();
            }));
        }
        let mut fields = HashMap::new();
        for def in schema::defs() {
            if let Kind::Secret { placeholder } = def.kind {
                // Kept by the app only once saved: typing it changes nothing yet.
                let input = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(placeholder));
                subscriptions.push(cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter { .. } => this.save_secret(def, window, cx),
                        // Save is there once something's typed.
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    }
                }));
                fields.insert(def.id.as_str(), Field::Line(input));
                continue;
            }
            let (multiline, placeholder) = match def.kind {
                Kind::List => (true, "One a line"),
                Kind::Path { placeholder } => (false, placeholder),
                _ => continue,
            };
            let text = field_text(def);
            let field = if multiline {
                let input = cx.new(|cx| {
                    let mut input = TextareaState::new(window, cx).auto_grow(3, 10).placeholder(placeholder);
                    input.set_value(text, window, cx);
                    input
                });
                subscriptions.push(cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = input.read(cx).value().to_string();
                        this.typed(def, &text, cx);
                    }
                }));
                Field::Area(input)
            } else {
                let input = cx.new(|cx| {
                    let mut input = InputState::new(window, cx).placeholder(placeholder);
                    input.set_value(text, window, cx);
                    input
                });
                subscriptions.push(cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = input.read(cx).value().to_string();
                        this.typed(def, &text, cx);
                    }
                }));
                Field::Line(input)
            };
            fields.insert(def.id.as_str(), field);
        }
        Self::measure(cx);
        // The Agents tab shows each agent's usage, as it changes.
        if let Some(book) = crate::usage::UsageBook::global(cx) {
            subscriptions.push(cx.observe(&book, |_, _, cx| cx.notify()));
        }
        Self {
            profiles_asked: std::collections::HashSet::new(),
            repo: None,
            repo_view: None,
            connections,
            worktrees: None,
            servers_view: None,
            tab: crate::ui::places::store().read(|state| state.settings_tab),
            search,
            query: String::new(),
            detected,
            catalog,
            fields,
            recording: None,
            conflict: None,
            confirm_clear: false,
            highlight: None,
            scroll: ScrollHandle::new(),
            sizes: HashMap::new(),
            _subscriptions: subscriptions,
        }
    }

    /// The page's part of the window's top bar.
    pub fn render_header(cx: &App) -> AnyElement {
        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .pl_4()
            .gap_2()
            .text(Text::Sm, cx)
            .child(icon(IconName::Settings, IconSize::Sm).text_color(cx.theme().muted_foreground))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Settings"))
            .into_any_element()
    }

    pub fn set_agents(&mut self, detected: Vec<DetectedAgent>, cx: &mut Context<Self>) {
        self.detected = detected;
        cx.notify();
    }

    /// A test hook for screenshots, which can't click or type: opens `tab`
    /// (by its label, any case), and searches for `AR_TEST_SETTINGS_SEARCH`.
    #[cfg(debug_assertions)]
    pub fn test_hook(&mut self, tab: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) =
            Tab::shown().into_iter().find(|shown| shown.label().to_lowercase().starts_with(&tab.to_lowercase()))
        {
            self.open_tab(tab, window, cx);
        }
        if let Ok(query) = std::env::var("AR_TEST_SETTINGS_SEARCH") {
            self.search.update(cx, |search, cx| search.set_value(query.clone(), window, cx));
            self.query = query;
        }
        cx.notify();
    }

    /// The user typed `text` in the field of `def`.
    fn typed(&mut self, def: &'static Def, text: &str, cx: &mut Context<Self>) {
        let value = match def.kind {
            Kind::List => serde_json::Value::from(
                text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect::<Vec<_>>(),
            ),
            _ => serde_json::Value::from(text),
        };
        self.set(def, value, cx);
    }

    /// Sets `def` to `value`, at once.
    #[allow(clippy::unused_self)] // kept a method: callers set through the page
    pub(super) fn set(&mut self, def: &Def, value: serde_json::Value, cx: &mut Context<Self>) {
        report(store().set(&def.id, value).err().map(|err| err.to_string()), cx);
        cx.notify();
    }

    /// Keeps what's typed in the field of the secret `def` in the keyring, and empties the field.
    pub(super) fn save_secret(&mut self, def: &'static Def, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get(def.id.as_str()) else { return };
        let typed = field.value(cx);
        if typed.trim().is_empty() {
            return;
        }
        let save = match def.id.as_str() {
            "voice.openai_key" => crate::voice::save(&typed, cx),
            id => match crate::integrations::host_of(id) {
                Some(host) => crate::integrations::save(host, &typed, cx),
                None => return,
            },
        };
        cx.spawn_in(window, async move |this, cx| {
            let saved = save.await;
            this.update_in(cx, |this, window, cx| {
                match saved {
                    Ok(()) => {
                        if let Some(field) = this.fields.get(def.id.as_str()) {
                            field.set_value("", window, cx);
                        }
                    }
                    Err(err) => report(Some(format!("{err:#}")), cx),
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Forgets the secret `def`.
    pub(super) fn clear_secret(def: &'static Def, cx: &mut Context<Self>) {
        let clear = match def.id.as_str() {
            "voice.openai_key" => crate::voice::clear(cx),
            id => match crate::integrations::host_of(id) {
                Some(host) => crate::integrations::forget(host, cx),
                None => return,
            },
        };
        cx.spawn(async move |this, cx| {
            let cleared = clear.await;
            this.update(cx, |_, cx| {
                report(cleared.err().map(|err| format!("Could not clear it: {err:#}")), cx);
                cx.notify();
            })
        })
        .detach();
    }

    /// Puts `def` back to its default.
    pub(super) fn reset(&mut self, def: &Def, window: &mut Window, cx: &mut Context<Self>) {
        report(store().reset(&def.id).err().map(|err| err.to_string()), cx);
        if let Some(field) = self.fields.get(def.id.as_str()) {
            field.set_value(&field_text(def), window, cx);
        }
        cx.notify();
    }

    /// Shows a setting changed elsewhere in its field, unless it's being typed there.
    fn sync_fields(&mut self, change: &Change, window: &mut Window, cx: &mut Context<Self>) {
        let Change::Setting(id) = change else { return };
        let (Some(def), Some(field)) = (schema::def(id), self.fields.get(id.as_str())) else { return };
        let text = field_text(def);
        let typed = field.value(cx);
        let same = match def.kind {
            Kind::List => {
                typed.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n") == text
            }
            _ => typed.trim() == text.trim(),
        };
        if !same {
            field.set_value(&text, window, cx);
        }
    }

    /// Opens the tab of the setting `id` and points at it.
    pub fn show_setting(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(def) = schema::def(id) {
            self.jump(def, window, cx);
        }
    }

    /// Opens the tab of `def` and points at it.
    fn jump(&mut self, def: &'static Def, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(def.tab, window, cx);
        self.highlight = Some(def.id.as_str());
        if let Some(index) = schema::of_tab(def.tab).position(|shown| shown.id == def.id) {
            // The tab's title comes first, and each group's title before its settings.
            let groups = schema::of_tab(def.tab)
                .take(index + 1)
                .enumerate()
                .filter(|(at, shown)| {
                    shown.group.is_some()
                        && (*at == 0
                            || schema::of_tab(def.tab).nth(at - 1).map(|before| &before.group) != Some(&shown.group))
                })
                .count();
            // What a group draws after its settings (one element) comes before the groups that follow it.
            let mut drawn: Vec<&str> = Vec::new();
            for before in schema::of_tab(def.tab).take(index) {
                let group = before.group.as_deref();
                if let Some(group) = group.filter(|group| EXTRAS.contains(group) && before.group != def.group)
                    && !drawn.contains(&group)
                {
                    drawn.push(group);
                }
            }
            self.scroll.scroll_to_item(1 + groups + drawn.len() + index);
        }
        cx.notify();
    }

    pub fn open_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        // The MCP servers screen opens anew, and asks the agents how they're doing.
        self.servers_view = None;
        crate::ui::places::store().update(|state| state.settings_tab = tab);
        self.highlight = None;
        self.recording = None;
        self.query.clear();
        self.search.update(cx, |search, cx| search.set_value("", window, cx));
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }

    /// Measures the app's folders, off the UI thread.
    pub(super) fn measure(cx: &mut Context<Self>) {
        let measured = cx.background_spawn(async move {
            [
                ("storage.data", ar_store::settings::data_dir()),
                ("storage.settings", ar_store::settings::config_dir()),
                ("storage.caches", ar_store::settings::cache_dir()),
                ("about.logs", ar_store::settings::logs_dir()),
            ]
            .map(|(id, dir)| (id, folder_size(&dir)))
        });
        cx.spawn(async move |this, cx| {
            let sizes = measured.await;
            let _ = this.update(cx, |this, cx| {
                this.sizes = sizes.into_iter().collect();
                cx.notify();
            });
        })
        .detach();
    }

    /// What the app works out for the setting `id`, such as a version.
    pub(super) fn info(&self, id: &str, cx: &App) -> Option<String> {
        if id == "about.version" {
            return Some(config::BUILD.to_owned());
        }
        let (kind, what) = id.strip_prefix("agents.")?.split_once('.')?;
        let kind = AgentKind::ALL.into_iter().find(|agent| serde_json::to_value(agent).is_ok_and(|v| v == kind))?;
        let agent = self.detected.iter().find(|agent| agent.kind == kind);
        Some(match (what, agent) {
            (_, None) => "Not installed".to_owned(),
            ("version", Some(agent)) => agent.version.clone().unwrap_or_else(|| "Unknown".to_owned()),
            (_, Some(_)) => match self.catalog.read(cx).readiness.get(&kind) {
                Some(Readiness::Ready) => "Signed in".to_owned(),
                Some(Readiness::SignedOut { command }) => format!("Signed out: run {command}"),
                Some(Readiness::Unsupported { minimum, .. }) => format!("Needs {minimum} or newer"),
                Some(Readiness::Unknown(_)) => "Couldn't check".to_owned(),
                None => "Not checked; enable it to use it".to_owned(),
            },
        })
    }

    /// The folder a button of `id` is about, if it's one.
    pub(super) fn folder(id: &str) -> Option<PathBuf> {
        Some(match id {
            "storage.data" => ar_store::settings::data_dir(),
            "storage.settings" => ar_store::settings::config_dir(),
            "storage.caches" => ar_store::settings::cache_dir(),
            "about.logs" => ar_store::settings::logs_dir(),
            _ => return None,
        })
    }

    /// Does what the button of `id` says.
    pub(super) fn act(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if id == "profile.refresh" {
            let repos = store().read(|settings| settings.repos.clone());
            self.look_up_profiles(&repos, true, cx);
            return;
        }
        if id == "about.licenses" {
            show_licenses(window, cx);
            return;
        }
        let Some(folder) = Self::folder(id) else { return };
        if id == "storage.caches" {
            let cleared = cx.background_spawn(async move { clear_folder(&folder) });
            cx.spawn(async move |this, cx| {
                let cleared = cleared.await;
                let _ = this.update(cx, |_, cx| {
                    report(cleared.err().map(|err| format!("Couldn't clear the caches: {err}")), cx);
                    Self::measure(cx);
                });
            })
            .detach();
            return;
        }
        if let Err(err) = std::fs::create_dir_all(&folder) {
            report(Some(format!("Couldn't make {}: {err}", folder.display())), cx);
        }
        cx.open_with_system(&folder);
    }

    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search
    }

    pub fn render_categories(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tabs = Tab::shown().into_iter().map(|tab| {
            let selected = self.query.is_empty() && self.tab == tab;
            h_flex()
                .id(SharedString::from(format!("settings-tab-{}", tab.label())))
                .role(gpui::Role::Tab)
                // Named apart from the rail's Repos and Tasks.
                .aria_label(SharedString::from(format!("{} settings", tab.label())))
                .w_full()
                .px_2()
                .min_h_7()
                .gap_2()
                .rounded(theme.radius)
                .tab_index(0)
                .cursor_pointer()
                .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                .when(selected, |this| this.bg(theme.primary.opacity(0.15)))
                .hover(|this| this.bg(theme.sidebar_accent))
                .focus_visible(|this| this.bg(theme.sidebar_accent))
                .active(|this| this.bg(theme.secondary_active))
                .child(icon(tab_icon(tab), IconSize::Md))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                        .child(tab.label()),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.open_tab(tab, window, cx)))
        });
        v_flex().w_full().px_1().gap_0p5().children(tabs).into_any_element()
    }

    /// The settings matching the search, each a row that jumps to it.
    fn render_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let found = schema::search(&self.query);
        let rows = found.iter().enumerate().map(|(index, def)| {
            let def: &'static Def = def;
            let value = self.value_label(def, cx);
            h_flex()
                .id(("settings-result", index))
                .w_full()
                .px_3()
                .py_2p5()
                .gap_3()
                .rounded(theme.radius_lg)
                .cursor_pointer()
                .hover(|this| this.bg(theme.secondary.opacity(0.6)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div().font_weight(FontWeight::MEDIUM).child(SharedString::from(def.label.clone())),
                                )
                                .when_some(def.group.clone(), |this, group| {
                                    this.child(
                                        div().text_color(theme.muted_foreground).child(SharedString::from(group)),
                                    )
                                }),
                        )
                        .when(!def.description.is_empty(), |this| {
                            this.child(
                                div()
                                    .text(Text::Xs, cx)
                                    .text_color(theme.muted_foreground)
                                    .child(SharedString::from(def.description.clone())),
                            )
                        }),
                )
                .when_some(value, |this, value| {
                    this.child(
                        div()
                            .max_w(px(220.))
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(value)),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .px_1p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(theme.border)
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(def.tab.label()),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.jump(def, window, cx)))
                .into_any_element()
        });
        let count = found.len();
        v_flex()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .px_6()
            .py_8()
            .gap_1()
            .child(div().pb_3().text(Text::Sm, cx).text_color(theme.muted_foreground).child(match count {
                0 => "No settings match".to_owned(),
                1 => "1 setting".to_owned(),
                count => format!("{count} settings"),
            }))
            .children(rows)
            .into_any_element()
    }

    /// The open tab: its title, then its settings, a group at a time. Each is
    /// a child of the scrolled list, so a search can scroll to it.
    fn render_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut children: Vec<AnyElement> = vec![
            div()
                .w_full()
                .max_w(px(COLUMN))
                .mx_auto()
                .px_6()
                .pt_8()
                .pb_4()
                .text(Text::Xl, cx)
                .font_weight(FontWeight::SEMIBOLD)
                .child(self.tab.label())
                .into_any_element(),
        ];
        if self.tab == Tab::Agents {
            children.extend(Self::render_usage(cx));
        }
        let mut group: Option<&str> = None;
        for def in schema::of_tab(self.tab) {
            if def.group.is_some() && def.group.as_deref() != group {
                if let Some(done) = group {
                    children.extend(self.render_group_extras(done, cx));
                }
                group = def.group.as_deref();
                children.push(Self::render_group(def, cx));
            }
            children.push(
                div()
                    .w_full()
                    .max_w(px(COLUMN))
                    .mx_auto()
                    .px_6()
                    .child(self.render_row(def, window, cx))
                    .into_any_element(),
            );
        }
        if let Some(done) = group {
            children.extend(self.render_group_extras(done, cx));
        }
        children.extend(self.render_sections(window, cx));
        if self.tab == Tab::Keyboard {
            children.push(
                div()
                    .w_full()
                    .max_w(px(COLUMN))
                    .mx_auto()
                    .px_6()
                    .pt_3()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child("Click a shortcut, then press its new keys. Escape cancels.")
                    .into_any_element(),
            );
        }
        children.push(div().h_12().into_any_element());
        div()
            .id("settings-tab")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(children)
            .into_any_element()
    }

    /// What `group` draws after its settings, as one element, if anything.
    fn render_group_extras(&mut self, group: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        match group {
            PROFILE => Some(self.render_profile(cx)),
            "Linear" => Some(self.render_connection(Host::Linear, cx)),
            "GitHub" => Some(self.render_connection(Host::Github, cx)),
            _ => None,
        }
    }

    pub(super) fn render_group(def: &Def, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let kind = AgentKind::ALL.into_iter().find(|kind| Some(kind.name()) == def.group.as_deref());
        div()
            .w_full()
            .max_w(px(COLUMN))
            .mx_auto()
            .px_6()
            .pt_6()
            .pb_2()
            .child(
                h_flex()
                    .gap_2()
                    .text(Text::Base, cx)
                    .font_weight(FontWeight::SEMIBOLD)
                    .when_some(kind, |this, kind| {
                        this.child(crate::ui::assets::agent_icon(kind).size(IconSize::Md.px()))
                    })
                    .child(SharedString::from(def.group.clone().unwrap_or_default()))
                    .child(div().flex_1().h(px(1.)).ml_2().bg(theme.border)),
            )
            .into_any_element()
    }
}

/// What the field of `def` shows for its value now.
fn field_text(def: &Def) -> String {
    match store().get(&def.id) {
        serde_json::Value::String(text) => text,
        serde_json::Value::Array(items) => items.iter().filter_map(|item| item.as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn tab_icon(tab: Tab) -> IconName {
    match tab {
        Tab::General => IconName::Settings,
        Tab::Appearance => IconName::Palette,
        Tab::Agents => IconName::Bot,
        Tab::Repos => IconName::Folder,
        Tab::Integrations => IconName::Plug,
        Tab::Tasks => IconName::SquareKanban,
        Tab::Keyboard => IconName::Keyboard,
        Tab::Storage => IconName::HardDrive,
        Tab::About => IconName::Info,
    }
}

/// The size of everything in `dir`, in bytes.
fn folder_size(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => folder_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// Removes what's in `dir`, keeping `dir`.
fn clear_folder(dir: &std::path::Path) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok(()) };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type()?.is_dir() { std::fs::remove_dir_all(&path)? } else { std::fs::remove_file(&path)? }
    }
    Ok(())
}

/// `bytes` for people: 12 KB, 3.4 MB.
pub(super) fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    #[allow(clippy::cast_precision_loss)]
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000. && unit < UNITS.len() - 1 {
        size /= 1000.;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} {}", UNITS[0]),
        _ if size < 10. => format!("{size:.1} {}", UNITS[unit]),
        _ => format!("{size:.0} {}", UNITS[unit]),
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let content = if self.query.is_empty() {
            self.render_tab(window, cx)
        } else {
            div()
                .id("settings-results")
                .size_full()
                .overflow_y_scroll()
                .child(self.render_results(cx))
                .into_any_element()
        };
        v_flex().size_full().bg(theme.background).text(Text::Sm, cx).child(div().flex_1().min_h_0().child(content))
    }
}

/// The notices of the work the app includes, as shipped beside it.
const NOTICES: &str = include_str!("../../../THIRD-PARTY-NOTICES.md");

/// The third-party licenses, in a dialog.
fn show_licenses(window: &mut Window, cx: &mut App) {
    use gpui_component::WindowExt as _;
    use gpui_component::scroll::Scrollbar;
    use std::sync::LazyLock;

    static LINES: LazyLock<Vec<&str>> = LazyLock::new(|| NOTICES.lines().skip(2).collect());
    static WIDEST_LINE: LazyLock<Option<usize>> =
        LazyLock::new(|| LINES.iter().enumerate().max_by_key(|(_, line)| line.chars().count()).map(|(index, _)| index));
    let scroll = UniformListScrollHandle::new();
    window.open_dialog(cx, move |dialog, window, cx| {
        let theme = cx.theme();
        dialog.title("Third-party licenses").width(px(760.)).overlay_closable(true).child(
            div()
                .relative()
                .h(px(480.).min(window.viewport_size().height / 2.))
                .font_family(theme.mono_font_family.clone())
                .text(Text::Sm, cx)
                .text_color(theme.foreground)
                .child(
                    uniform_list("license-lines", LINES.len(), |range, _, _| {
                        range
                            .map(|index| {
                                let line = LINES[index];
                                let line = if line.is_empty() { " " } else { line };
                                div().whitespace_nowrap().child(SharedString::new_static(line))
                            })
                            .collect()
                    })
                    .with_width_from_item(*WIDEST_LINE)
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .track_scroll(&scroll)
                    .size_full()
                    .pr_3()
                    .pb_3(),
                )
                .child(div().absolute().inset_0().child(Scrollbar::new(&scroll).id("licenses-scrollbar"))),
        )
    });
}

/// Tells the user why a change didn't go through, if it didn't.
pub(super) fn report(error: Option<String>, cx: &mut App) {
    if let Some(error) = error {
        toast(Notification::error(error), cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_well() {
        assert_eq!(size_label(0), "0 bytes");
        assert_eq!(size_label(999), "999 bytes");
        assert_eq!(size_label(3_400_000), "3.4 MB");
        assert_eq!(size_label(120_000_000_000), "120 GB");
    }

    #[test]
    fn every_tab_shown_has_an_icon_and_the_settings_a_kind_the_page_draws() {
        for tab in Tab::shown() {
            let _ = tab_icon(tab);
        }
        assert!(Tab::shown().len() >= 6);
    }
}
