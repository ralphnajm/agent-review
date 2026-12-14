//! The MCP servers the app gives sessions (`ar_store::mcp`), in Settings, to
//! add, change, turn off and delete: one list, every server of which every
//! session gets (each chat, ticket worker and bot, in every repo). How each
//! is doing comes from what the agents' sessions last said
//! (`ar_data::catalog`); a change reaches new sessions and a thread's next
//! resume. Settings also imports servers from the agents' own files
//! ([`crate::ui::mcp_import`]), as the user chooses.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState};
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use crate::data::{self, Live};
use crate::ui::icons::{IconName, icon};
use crate::ui::mcp_import::{self, Choice};
use crate::ui::repo_settings::{list, mono, muted, name as name_label, row};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::mcp::RemoteKind;
use ar_agents::{AgentKind, McpStatus};
use ar_data::Actor;
use ar_data::Entity as _;
use ar_data::catalog::{AgentOffer, Asked, CatalogAction, CatalogRequest, RepoOffer};
use ar_store::mcp::{self as store, McpAction, McpServer, McpSignIn, Own, SignInStatus, Transport};

pub struct McpServersView {
    servers: Entity<Live<Vec<McpServer>>>,
    sign_ins: Entity<Live<Vec<McpSignIn>>>,
    /// What the agents' sessions last said they offer, by repo.
    offers: Entity<Live<Vec<RepoOffer>>>,
    /// What's asked of the agents and not answered yet.
    requests: Entity<Live<Vec<CatalogRequest>>>,
    /// The server being added or changed.
    form: Option<Form>,
    /// What's wrong with the form.
    error: Option<String>,
    /// The import from the agents' own files, while it's open.
    import: Option<Import>,
    /// When the view opened (Unix seconds): older failed sign-ins aren't shown,
    /// and no answer from before it counts for how a server is doing.
    opened: i64,
    /// When each server (by id) was last changed or switched here: no older answer counts for it.
    changed: HashMap<String, i64>,
    /// The sign-ins that went through, and when: a new one has the agents asked again.
    signed_in: Vec<(String, i64)>,
    _subscriptions: Vec<Subscription>,
}

/// The import from the agents' own files.
enum Import {
    Looking,
    Found(Vec<Choice>),
}

/// The fields of a server.
struct Form {
    /// The server being changed; none for a new one.
    original: Option<McpServer>,
    name: Entity<InputState>,
    /// A command, or a URL.
    target: Entity<InputState>,
    /// The folder a command starts in.
    folder: Entity<InputState>,
    /// Its environment variables, or headers.
    values: Vec<ValueRow>,
    /// Draws the form again as the target is typed: a command has a folder, a URL headers.
    _target_typed: Subscription,
}

struct ValueRow {
    name: Entity<InputState>,
    /// Hidden as typed; empty keeps the value the name had.
    value: Entity<InputState>,
}

/// How a server is doing in the sessions that said.
struct Doing {
    status: Option<McpStatus>,
    /// What each agent said, and why when it failed.
    said: Vec<(AgentKind, McpStatus, Option<String>)>,
    /// No agent has said since the server last changed, and one is being asked.
    checking: bool,
    tools: usize,
    /// An agent that says the user has to sign in first.
    sign_in: Option<AgentKind>,
}

impl McpServersView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let servers = Live::new(store::KINDS, store::all, cx);
        let sign_ins = Live::new(store::KINDS, store::sign_ins, cx);
        let offers = Live::new(&[RepoOffer::KIND], data::all::<RepoOffer>, cx);
        let requests = Live::new(&[CatalogRequest::KIND], data::all::<CatalogRequest>, cx);
        let found = crate::mcp::changes(cx);
        let subscriptions = vec![
            cx.observe(&servers, |_, _, cx| cx.notify()),
            cx.observe(&sign_ins, |this: &mut Self, sign_ins, cx| {
                // Signed in since: the agents say again how the servers are doing.
                let done = Self::signed_in(sign_ins.read(cx).get());
                if done != this.signed_in {
                    this.signed_in = done;
                    Self::ask(cx);
                }
                cx.notify();
            }),
            cx.observe(&offers, |_, _, cx| cx.notify()),
            cx.observe(&requests, |_, _, cx| cx.notify()),
            cx.observe(&found, |_, _, cx| cx.notify()),
        ];
        let signed_in = Self::signed_in(sign_ins.read(cx).get());
        let view = Self {
            signed_in,
            servers,
            sign_ins,
            offers,
            requests,
            changed: HashMap::new(),
            form: None,
            error: None,
            import: None,
            opened: crate::clock::now(),
            _subscriptions: subscriptions,
        };
        // New servers in the agents' own files show up as rows to import.
        crate::mcp::scan(Self::repos(), cx);
        // How the servers are doing now: what the agents said before doesn't count.
        Self::ask(cx);
        view
    }

    fn signed_in(sign_ins: &[McpSignIn]) -> Vec<(String, i64)> {
        let mut done: Vec<(String, i64)> = sign_ins
            .iter()
            .filter(|sign_in| sign_in.status == SignInStatus::Done)
            .map(|sign_in| (sign_in.id(), sign_in.at))
            .collect();
        done.sort();
        done
    }

    /// The agents whose sessions say how the servers are doing: those on and installed.
    fn agents(cx: &mut App) -> Vec<AgentKind> {
        let enabled = data::settings().read(|settings| settings.agents.clone());
        let known: Vec<AgentKind> = data::hub(cx)
            .read(data::all::<AgentOffer>)
            .map_or_default(|offers| offers.into_iter().map(|offer| offer.agent).collect());
        enabled.into_iter().filter(|kind| known.contains(kind)).collect()
    }

    /// The folder sessions are asked about, and signed in from: the first repo's.
    fn asked_folder() -> Option<PathBuf> {
        data::settings().read(|settings| settings.repos.first().cloned())
    }

    /// Has the agents say, from a short session, how the servers are doing now.
    fn ask(cx: &mut App) {
        let Some(repo) = Self::asked_folder() else { return };
        for agent in Self::agents(cx) {
            data::apply(Actor::App, CatalogAction::Ask { agent, repo: repo.clone(), asked: Asked::Offer }, cx);
        }
    }

    /// How `server` is doing, from what the agents' sessions said since the screen
    /// opened and the server last changed (a sign-in counts), in the folder they're asked about.
    fn doing(&self, server: &McpServer, agents: &[AgentKind], cx: &App) -> Doing {
        let folder = Self::asked_folder();
        let since = self.since(server, cx);
        let said: Vec<(AgentKind, McpStatus, usize, Option<String>)> = self
            .offers
            .read(cx)
            .get()
            .iter()
            .filter(|offer| agents.contains(&offer.agent) && Some(&offer.repo) == folder.as_ref())
            .filter(|offer| offer.answered >= since)
            .filter_map(|offer| {
                let live = offer.capabilities.mcp_servers.iter().find(|live| live.name == server.name)?;
                Some((offer.agent, live.status, live.tools.len(), live.error.clone()))
            })
            .collect();
        let has = |status: McpStatus| said.iter().any(|(_, said, _, _)| *said == status);
        // What needs the user first, then what works.
        let order = [McpStatus::NeedsSignIn, McpStatus::Failed, McpStatus::Connected, McpStatus::Pending];
        let waiting = |agent: &AgentKind| {
            self.requests.read(cx).get().iter().any(|request| {
                request.agent == *agent && request.asked == Asked::Offer && Some(&request.repo) == folder.as_ref()
            })
        };
        Doing {
            status: order.into_iter().find(|status| has(*status)),
            checking: said.is_empty() && agents.iter().any(waiting),
            tools: said.iter().map(|(_, _, tools, _)| *tools).max().unwrap_or(0),
            // A remote server that failed may only need a new sign-in (an expired token answers 401).
            sign_in: said
                .iter()
                .find(|(_, status, _, _)| *status == McpStatus::NeedsSignIn)
                .or_else(|| {
                    said.iter().find(|(_, status, _, _)| {
                        *status == McpStatus::Failed && matches!(server.transport, Transport::Remote { .. })
                    })
                })
                .map(|(agent, _, _, _)| *agent),
            said: said.into_iter().map(|(agent, status, _, error)| (agent, status, error)).collect(),
        }
    }

    /// The time before which no answer counts for `server`.
    fn since(&self, server: &McpServer, cx: &App) -> i64 {
        let signed_in = self
            .sign_ins
            .read(cx)
            .get()
            .iter()
            .filter(|sign_in| sign_in.server == server.id && sign_in.status == SignInStatus::Done)
            .map(|sign_in| sign_in.at);
        signed_in.chain(self.changed.get(&server.id).copied()).fold(self.opened, i64::max)
    }

    fn open_form(&mut self, original: Option<McpServer>, window: &mut Window, cx: &mut Context<Self>) {
        let field = |placeholder: &'static str, value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(placeholder);
                if !value.is_empty() {
                    input.set_value(value, window, cx);
                }
                input
            })
        };
        let (name, target, folder, names) = match &original {
            Some(server) => {
                let (target, folder) = match &server.transport {
                    Transport::Stdio { command, args, cwd, .. } => (
                        join_words(std::iter::once(command).chain(args)),
                        cwd.as_ref().map_or_default(|cwd| cwd.display().to_string()),
                    ),
                    Transport::Remote { url, .. } => (url.clone(), String::new()),
                };
                (server.name.clone(), target, folder, server.transport.secret_names().to_vec())
            }
            None => Default::default(),
        };
        let name = field("Name", name, window, cx);
        let target = field("Command, or URL", target, window, cx);
        let folder = field("Folder it starts in", folder, window, cx);
        let kept = original.as_ref().map_or_default(|server| crate::mcp::valued(&server.id));
        let values = names
            .into_iter()
            .map(|name| {
                let kept = kept.contains(&name);
                Self::value_row(name, kept, window, cx)
            })
            .collect();
        if original.is_none() {
            name.update(cx, |name, cx| name.focus(window, cx));
        }
        let typed = cx.observe(&target, |_, _, cx| cx.notify());
        self.form = Some(Form { original, name, target, folder, values, _target_typed: typed });
        self.import = None;
        self.error = None;
        cx.notify();
    }

    fn value_row(name: String, kept: bool, window: &mut Window, cx: &mut Context<Self>) -> ValueRow {
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Name");
            if !name.is_empty() {
                input.set_value(name, window, cx);
            }
            input
        });
        let placeholder = if kept { "Unchanged" } else { "Value" };
        let value = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(true));
        ValueRow { name, value }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let (mut names, mut values) = (Vec::new(), BTreeMap::new());
        for row in &form.values {
            let (name, value) = (text(&row.name), row.value.read(cx).value().to_string());
            if name.is_empty() && value.is_empty() {
                continue;
            }
            if !value.is_empty() {
                values.insert(name.clone(), value);
            }
            names.push(name);
        }
        let original = form.original.as_ref();
        let Some(transport) = transport_of(&text(&form.target), names, &text(&form.folder), original) else {
            self.error = Some("A server needs a name, and a command or a URL.".into());
            cx.notify();
            return;
        };
        let server = McpServer {
            id: original.map_or_else(store::new_id, |server| server.id.clone()),
            name: text(&form.name),
            transport,
            enabled: original.is_none_or(|server| server.enabled),
            created: original.map_or_else(crate::clock::now, |server| server.created),
            imported_from: original.and_then(|server| server.imported_from),
        };
        if let Err(err) = store::validate(&server, self.servers.read(cx).get()) {
            self.error = Some(err);
            cx.notify();
            return;
        }
        self.changed.insert(server.id.clone(), crate::clock::now());
        crate::mcp::save(server, values, cx);
        self.form = None;
        self.error = None;
        Self::ask(cx);
        cx.notify();
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(server) = self.form.take().and_then(|form| form.original) else { return };
        crate::mcp::delete(&server.id, cx);
        self.error = None;
        Self::ask(cx);
        cx.notify();
    }

    fn set_enabled(&mut self, id: String, enabled: bool, cx: &mut App) {
        self.changed.insert(id.clone(), crate::clock::now());
        data::apply(Actor::Operator, McpAction::SetEnabled { id, enabled }, cx);
        Self::ask(cx);
    }

    fn sign_in(server: String, agent: AgentKind, cx: &mut App) {
        let Some(repo) = Self::asked_folder().or_else(std::env::home_dir) else { return };
        data::apply(Actor::Operator, McpAction::SignIn { agent, server, repo }, cx);
    }

    /// The repos whose agents' files are read: every repo's.
    fn repos() -> Vec<PathBuf> {
        data::settings().read(|settings| settings.repos.clone())
    }

    /// Opens the import: looks in the agents' files for what it could bring in.
    fn open_import(&mut self, cx: &mut Context<Self>) {
        self.import = Some(Import::Looking);
        self.form = None;
        cx.notify();
        let found = crate::mcp::candidates(Self::repos(), cx);
        cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(import) = &mut this.import {
                    *import = Import::Found(mcp_import::choices(found));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_choice(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(Import::Found(choices)) = &mut self.import
            && let Some(choice) = choices.get_mut(index)
            && !choice.candidate.listed
        {
            choice.chosen = !choice.chosen;
            cx.notify();
        }
    }

    fn import_chosen(&mut self, cx: &mut Context<Self>) {
        let Some(Import::Found(choices)) = self.import.take() else { return };
        let (chosen, shown) = mcp_import::chosen(&choices);
        crate::mcp::import_chosen(&chosen, &shown, &Self::repos(), cx);
        if !chosen.is_empty() {
            Self::ask(cx);
        }
        cx.notify();
    }

    fn render_import(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let import = self.import.as_ref()?;
        let theme = cx.theme().clone();
        let count = match import {
            Import::Found(choices) => choices.iter().filter(|choice| choice.chosen).count(),
            Import::Looking => 0,
        };
        // Found some, and every one is in Agent Hub already: nothing to import.
        let all_in = matches!(import, Import::Found(choices) if !choices.is_empty() && !mcp_import::any_new(choices));
        let body: Vec<AnyElement> = match import {
            Import::Looking => {
                vec![row(cx).child(muted("Looking in Claude Code and Codex…".into(), cx)).into_any_element()]
            }
            Import::Found(choices) if choices.is_empty() => vec![
                row(cx).child(muted("No MCP servers found in Claude Code or Codex.".into(), cx)).into_any_element(),
            ],
            Import::Found(choices) => mcp_import::rows(choices, Self::toggle_choice, cx),
        };
        Some(
            v_flex()
                .py_1()
                .border_b_1()
                .border_color(theme.border.opacity(0.5))
                .child(
                    row(cx)
                        .pb_1()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Import from Claude Code and Codex")),
                )
                .children(body)
                .child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_1()
                        .child(div().flex_1().min_w_0().when(all_in, |this| {
                            this.child(muted(
                                "Everything from Claude Code and Codex is already in Agent Hub.".into(),
                                cx,
                            ))
                        }))
                        .child(
                            Button::new("cancel-import")
                                .label(if all_in { "Close" } else { "Cancel" })
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import = None;
                                    cx.notify();
                                })),
                        )
                        .when(!all_in, |this| {
                            this.child(
                                Button::new("import-chosen")
                                    .label(if count > 0 { format!("Import {count}") } else { "Import".to_owned() })
                                    .primary()
                                    .small()
                                    .disabled(count == 0)
                                    .on_click(cx.listener(|this, _, _, cx| this.import_chosen(cx))),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    /// The servers of the agents' own files to offer: the user's, and every repo's.
    fn found() -> Vec<Own> {
        let mut found = crate::mcp::found();
        let mut keys = std::collections::BTreeSet::new();
        found.retain(|own| keys.insert(own.key()));
        found
    }

    fn render_found(index: usize, own: &Own, cx: &mut Context<Self>) -> AnyElement {
        let (import, ignore) = (own.key(), own.key());
        let name = &own.found.name;
        row(cx)
            .child(icon(IconName::Plug, IconSize::Sm).text_color(cx.theme().muted_foreground))
            .child(muted(format!("New MCP server found in {}'s config:", own.agent.name()), cx))
            .child(name_label(&own.found.name))
            .child(div().flex_1())
            .child(
                Button::new(("import-found", index))
                    .label("Import")
                    .accessibility_label(SharedString::from(format!("Import {name}")))
                    .small()
                    .on_click(cx.listener(move |_, _, _, cx| crate::mcp::import_found(&import, cx))),
            )
            .child(
                Button::new(("ignore-found", index))
                    .icon(icon(IconName::X, IconSize::Sm))
                    .ghost()
                    .small()
                    .tooltip("Leave it there")
                    .accessibility_label(SharedString::from(format!("Leave {name} there")))
                    .on_click(cx.listener(move |_, _, _, cx| crate::mcp::ignore_found(&ignore, cx))),
            )
            .into_any_element()
    }

    fn render_form(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let form = self.form.as_ref()?;
        let theme = cx.theme().clone();
        let remote = is_url(form.target.read(cx).value().trim());
        let values = form.values.iter().enumerate().map(|(index, value)| {
            h_flex()
                .gap_2()
                .child(div().w(px(200.)).flex_none().child(Input::new(&value.name)))
                .child(div().flex_1().child(Input::new(&value.value)))
                .child(
                    Button::new(("remove-value", index))
                        .icon(icon(IconName::X, IconSize::Sm))
                        .ghost()
                        .small()
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(form) = &mut this.form
                                && index < form.values.len()
                            {
                                form.values.remove(index);
                            }
                            cx.notify();
                        })),
                )
        });
        Some(
            v_flex()
                .px_3()
                .py_2p5()
                .gap_2()
                .border_b_1()
                .border_color(theme.border.opacity(0.5))
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().w(px(200.)).flex_none().child(Input::new(&form.name)))
                        .child(div().flex_1().child(Input::new(&form.target))),
                )
                .when(!remote, |this| this.child(Input::new(&form.folder)))
                .children(values)
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new("add-value")
                                .icon(icon(IconName::Plus, IconSize::Sm))
                                .label(if remote { "Header" } else { "Variable" })
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let row = Self::value_row(String::new(), false, window, cx);
                                    row.name.update(cx, |name, cx| name.focus(window, cx));
                                    if let Some(form) = &mut this.form {
                                        form.values.push(row);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .when(form.original.is_some(), |this| {
                            this.child(
                                Button::new("delete-server")
                                    .icon(icon(IconName::Trash, IconSize::Sm))
                                    .label("Delete")
                                    .danger()
                                    .ghost()
                                    .small()
                                    .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
                            )
                        })
                        .child(Button::new("cancel-server").label("Cancel").ghost().small().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.form = None;
                                this.error = None;
                                cx.notify();
                            },
                        )))
                        .child(
                            Button::new("save-server")
                                .label(if form.original.is_some() { "Save" } else { "Add" })
                                .primary()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_server(
        &self,
        index: usize,
        server: &McpServer,
        agents: &[AgentKind],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let doing = self.doing(server, agents, cx);
        let (status, color) = match (server.enabled, doing.status) {
            (true, None) if doing.checking => ("Checking", theme.muted_foreground),
            (false, _) | (true, Some(McpStatus::Disabled)) => ("Off", theme.muted_foreground),
            (true, Some(McpStatus::Connected)) => ("Connected", theme.success),
            (true, Some(McpStatus::NeedsSignIn)) => ("Needs sign-in", theme.warning),
            (true, Some(McpStatus::Failed)) => ("Failed", theme.danger),
            (true, Some(McpStatus::Pending)) => ("Starting", theme.muted_foreground),
            (true, None) => ("On", theme.muted_foreground),
        };
        let signing_in = |agent: AgentKind| {
            self.sign_ins.read(cx).get().iter().any(|sign_in| {
                sign_in.server == server.id && sign_in.agent == agent && sign_in.status == SignInStatus::Pending
            })
        };
        let sign_in = doing.sign_in.filter(|_| server.enabled).map(|agent| (agent, signing_in(agent)));
        let tools = Some(doing.tools).filter(|count| *count > 0 && server.enabled);
        let edited = server.clone();
        // What each agent said, and why one failed: a tooltip, and in the row's name.
        let said: Vec<String> = doing
            .said
            .iter()
            .filter(|_| server.enabled)
            .map(|(agent, status, error)| match error {
                Some(error) => format!("{}: {}: {error}", agent.name(), status_name(*status)),
                None => format!("{}: {}", agent.name(), status_name(*status)),
            })
            .collect();
        let reasons = doing
            .said
            .iter()
            .filter(|_| server.enabled)
            .filter_map(|(agent, _, error)| Some(format!("{}: {}", agent.name(), error.as_ref()?)))
            .collect::<Vec<_>>()
            .join("; ");
        let named = if reasons.is_empty() {
            format!("{} · {status}", server.name)
        } else {
            format!("{} · {status} · {reasons}", server.name)
        };
        let tip = SharedString::from(said.join("\n"));
        row(cx)
            .id(("server", index))
            .role(gpui::Role::ListItem)
            // Its name and how it's doing, to find it by.
            .aria_label(SharedString::from(named))
            .cursor_pointer()
            .hover(|this| this.bg(theme.secondary.opacity(0.5)))
            .on_click(cx.listener(move |this, _, window, cx| this.open_form(Some(edited.clone()), window, cx)))
            .child(div().size(px(8.)).flex_none().rounded_full().bg(color))
            .child(name_label(&server.name))
            .child(div().flex_1().min_w_0().child(mono(server.transport.summary(), cx)))
            .when_some(tools, |this, tools| {
                this.child(muted(if tools == 1 { "1 tool".into() } else { format!("{tools} tools") }, cx))
            })
            .child(div().id(("server-status", index)).flex_none().text_color(color).child(status).when(
                !tip.is_empty(),
                |this| {
                    this.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                },
            ))
            .when_some(sign_in, |this, (agent, busy)| {
                let id = server.id.clone();
                this.child(
                    Button::new(("sign-in", index))
                        .label(if busy { "Signing in" } else { "Sign in" })
                        .small()
                        .disabled(busy)
                        .tooltip(format!("In your browser, with {}", agent.name()))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            // Otherwise the row opens its form too.
                            cx.stop_propagation();
                            Self::sign_in(id.clone(), agent, cx);
                        })),
                )
            })
            .child({
                let id = server.id.clone();
                Switch::new(("server-on", index))
                    .checked(server.enabled)
                    .tooltip("For new sessions")
                    .accessibility_label(SharedString::from(format!("Use {}", server.name)))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        // Otherwise the row opens its form too.
                        cx.stop_propagation();
                        this.set_enabled(id.clone(), *on, cx);
                        cx.notify();
                    }))
            })
            .into_any_element()
    }
}

impl Render for McpServersView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let servers = self.servers.read(cx).get().clone();
        let agents = Self::agents(cx);
        let editing = self.form.as_ref().and_then(|form| form.original.as_ref()).map(|server| server.id.clone());
        let mut rows: Vec<AnyElement> = Vec::new();
        rows.extend(self.render_import(cx));
        if editing.is_none() {
            rows.extend(self.render_form(cx));
        }
        // The import, while open, lists them already.
        let found = if self.import.is_some() { Vec::new() } else { Self::found() };
        for (index, own) in found.iter().enumerate() {
            rows.push(Self::render_found(index, own, cx));
        }
        for (index, server) in servers.iter().enumerate() {
            if editing.as_deref() == Some(server.id.as_str()) {
                rows.extend(self.render_form(cx));
                continue;
            }
            rows.push(self.render_server(index, server, &agents, cx));
        }
        // A sign-in that failed since the view opened, the latest.
        let failed = self
            .sign_ins
            .read(cx)
            .get()
            .iter()
            .filter(|sign_in| sign_in.at >= self.opened)
            .filter_map(|sign_in| match &sign_in.status {
                SignInStatus::Failed { message } => Some((sign_in.at, message.clone())),
                _ => None,
            })
            .max_by_key(|(at, _)| *at)
            .map(|(_, message)| message);
        let empty = rows.is_empty();
        let in_file = crate::mcp::kept() == crate::mcp::Kept::File;
        v_flex()
            .gap_2()
            .text(Text::Sm, cx)
            .child(
                h_flex()
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).text(Text::Base, cx).child("MCP servers"))
                    .when(self.form.is_none() && self.import.is_none(), |this| {
                        this.child(
                            Button::new("open-import")
                                .label("Import from Claude Code and Codex")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.open_import(cx))),
                        )
                    })
                    .when(self.form.is_none(), |this| {
                        this.child(
                            Button::new("open-add")
                                .icon(icon(IconName::Plus, IconSize::Sm))
                                .label("Add")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
                        )
                    }),
            )
            .when_some(self.error.clone().or(failed), |this, error| {
                this.child(div().text_color(theme.danger).child(SharedString::from(error)))
            })
            .child(list(empty, rows.into_iter(), cx))
            .child(mcp_import::connectors_note(cx))
            .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(if in_file {
                "Changes apply to new sessions and a thread's next resume. No keyring was found: secret values are kept in a file only you can read."
            } else {
                "Changes apply to new sessions and a thread's next resume."
            }))
    }
}

/// How an agent's word for a server reads.
fn status_name(status: McpStatus) -> &'static str {
    match status {
        McpStatus::Connected => "Connected",
        McpStatus::Pending => "Starting",
        McpStatus::NeedsSignIn => "Needs sign-in",
        McpStatus::Failed => "Failed",
        McpStatus::Disabled => "Off",
    }
}

fn is_url(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

/// How the form's server is reached: a URL is a remote server, anything else
/// a command with its arguments (split on spaces, quotes kept together).
/// `names` are its headers or environment variables.
fn transport_of(target: &str, names: Vec<String>, folder: &str, original: Option<&McpServer>) -> Option<Transport> {
    if target.is_empty() {
        return None;
    }
    if is_url(target) {
        // The kind it had, unless it's another server now.
        let kind = match original.map(|server| &server.transport) {
            Some(Transport::Remote { kind, url, .. }) if url == target => *kind,
            _ => RemoteKind::of_url(target),
        };
        return Some(Transport::Remote { kind, url: target.to_owned(), headers: names });
    }
    let mut words = split_words(target).into_iter();
    let cwd = Some(folder).filter(|folder| !folder.is_empty()).map(PathBuf::from);
    Some(Transport::Stdio { command: words.next()?, args: words.collect(), env: names, cwd })
}

/// `text` split on whitespace, with quoted parts kept whole.
fn split_words(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut started) = (Vec::new(), String::new(), None, false);
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (_, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// `words` as one line [`split_words`] reads back: one with a space or a quote is quoted.
fn join_words<'a>(words: impl Iterator<Item = &'a String>) -> String {
    words
        .map(|word| {
            if word.is_empty() || word.contains(char::is_whitespace) || word.contains(['"', '\'']) {
                let quote = if word.contains('"') { '\'' } else { '"' };
                format!("{quote}{word}{quote}")
            } else {
                word.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_form_makes_a_server() {
        let stdio = transport_of("npx -y \"docs mcp\"", vec!["TOKEN".into()], "/work", None).unwrap();
        assert_eq!(
            stdio,
            Transport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "docs mcp".into()],
                env: vec!["TOKEN".into()],
                cwd: Some("/work".into()),
            }
        );
        let remote = transport_of("https://docs.example.com/sse", vec!["Authorization".into()], "", None).unwrap();
        assert_eq!(
            remote,
            Transport::Remote {
                kind: RemoteKind::Sse,
                url: "https://docs.example.com/sse".into(),
                headers: vec!["Authorization".into()],
            }
        );
        assert!(transport_of("", Vec::new(), "", None).is_none());
    }

    #[test]
    fn a_changed_server_reads_back_as_it_was() {
        let words: Vec<String> = ["npx", "-y", "docs mcp", "say \"hi\"", ""].map(String::from).to_vec();
        assert_eq!(split_words(&join_words(words.iter())), words);
        // A remote server keeps how it's spoken to while its URL stays.
        let server = McpServer {
            id: "m1".into(),
            name: "docs".into(),
            transport: Transport::Remote {
                kind: RemoteKind::Sse,
                url: "https://docs.example.com/mcp".into(),
                headers: Vec::new(),
            },
            enabled: true,
            created: 0,
            imported_from: None,
        };
        let same = transport_of("https://docs.example.com/mcp", Vec::new(), "", Some(&server)).unwrap();
        assert!(matches!(same, Transport::Remote { kind: RemoteKind::Sse, .. }));
        let moved = transport_of("https://other.example.com/mcp", Vec::new(), "", Some(&server)).unwrap();
        assert!(matches!(moved, Transport::Remote { kind: RemoteKind::Http, .. }));
    }
}
