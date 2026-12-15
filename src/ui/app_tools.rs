//! The tools that read and change the app's settings and integrations, for the agent of a thread.
//!
//! They're open to every agent and bot, and never reach a key: the tools themselves refuse one
//! (`ar_tools::settings`, `ar_tools::integrations`). What an agent changes is said to the user
//! as a toast, and in the log with who made it.

use gpui::{App, Context};
use gpui_component::notification::Notification;

use super::notifications::toast;
use super::workspace::WorkspaceView;
use ar_data::Actor;
use ar_tasks::{Host, ThreadRef};
use ar_tools::integrations::{self, Call as IntegrationCall, Effects};
use ar_tools::settings::{self, Call as SettingsCall, Options};

/// What the integration tools do outside the data layer, in the app.
struct AppEffects<'a>(&'a mut App);

impl Effects for AppEffects<'_> {
    fn sync_now(&mut self, host: Host, actor: &Actor) {
        crate::integrations::sync_now_as(host, actor, self.0);
    }

    fn disconnect(&mut self, host: Host, actor: &Actor) {
        let task = crate::integrations::disconnect_as(host, actor, self.0);
        self.0
            .spawn(async move |_| {
                if let Err(err) = task.await {
                    tracing::warn!("Could not disconnect from {host}: {err:#}");
                }
            })
            .detach();
    }
}

impl WorkspaceView {
    /// The answer of settings or integration tool `tool` called by the agent of `caller`.
    pub(super) fn app_tool(
        &mut self,
        caller: &ThreadRef,
        tool: &str,
        arguments: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let role = self.caller_role(caller);
        let actor = ar_tasks::data::actor(&role);
        let who = self.caller_name(caller);
        let changed = if settings::NAMES.contains(&tool) {
            let call = settings::parse(tool, arguments).map_err(|err| format!("{err}"))?;
            Self::settings_call(&actor, call, cx)?
        } else {
            let call = integrations::parse(tool, arguments).map_err(|err| format!("{err}"))?;
            self.integration_call(&actor, call, cx)?
        };
        let (text, what) = changed;
        if let Some(what) = what {
            // The setting's id or the action, never a value.
            let target = arguments.get("id").or_else(|| arguments.get("action")).and_then(|id| id.as_str());
            tracing::info!(%who, thread = %caller.id, tool, target = target.unwrap_or(""), "Changed {what}");
            toast(Notification::info(format!("{who} changed {what}")), cx);
        }
        Ok(text)
    }

    fn settings_call(actor: &Actor, call: SettingsCall, cx: &App) -> Result<(String, Option<String>), String> {
        let store = crate::data::settings();
        match call {
            SettingsCall::SettingsGet { id, search } => {
                let options = Self::setting_options(cx);
                Ok((settings::get(store, &options, id.as_deref(), search.as_deref())?, None))
            }
            SettingsCall::SettingsSet { id, value } => {
                let done = settings::set(store, actor, &id, value)?;
                Ok((done.text, done.what))
            }
        }
    }

    fn integration_call(
        &mut self,
        actor: &Actor,
        call: IntegrationCall,
        cx: &mut Context<Self>,
    ) -> Result<(String, Option<String>), String> {
        let hub = self.tasks.hub();
        match call {
            IntegrationCall::IntegrationList => Ok((integrations::list(hub)?, None)),
            IntegrationCall::IntegrationGet { service } => Ok((integrations::get(hub, &service)?, None)),
            IntegrationCall::IntegrationUpdate(update) => {
                let done = integrations::update(hub, actor, &update, &mut AppEffects(cx))?;
                Ok((done.text, done.what))
            }
        }
    }

    /// The repos and themes the settings that pick one offer, as the Settings page lists them.
    fn setting_options(cx: &App) -> Options {
        let repos = crate::data::settings()
            .read(|settings| settings.repos.clone())
            .into_iter()
            .map(|path| path.display().to_string())
            .collect();
        let mut themes: Vec<String> = gpui_component::ThemeRegistry::global(cx)
            .themes()
            .keys()
            .filter(|name| ![super::theme::DEFAULT, super::theme::LIGHT].contains(&name.as_ref()))
            .map(ToString::to_string)
            .collect();
        themes.sort();
        Options { repos, themes }
    }
}
