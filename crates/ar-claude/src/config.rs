//! A project's Claude Code setup, read from its files, read-only.
//!
//! - Settings: `~/.claude/settings.json` (user), `.claude/settings.json`
//!   (project) and `.claude/settings.local.json` (local): hooks,
//!   permission rules, the default mode, environment variable names, model.
//! - MCP servers: `.mcp.json` (project, used once the user approves them),
//!   and in `~/.claude.json` the user's (`mcpServers`) and the project's
//!   private ones (`projects.<path>.mcpServers`), with what's turned off.
//! - Commands, skills and subagents: `commands/`, `skills/*/SKILL.md` and
//!   `agents/` under `~/.claude` and the project's `.claude`.
//!
//! Unreadable files count as missing: the app shows what it can.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use ar_agents::config::{ConfiguredServer, Decision, Hook, PermissionRule, ProjectConfig, Scope, Transport};
use ar_agents::{SlashCommand, Source, Subagent};

/// How `project` sets Claude Code up, from the files of the user in `home`
/// and of the project.
pub fn project_config(project: &Path, home: &Path) -> ProjectConfig {
    let user_dir = home.join(".claude");
    let settings = [
        (Scope::User, read_json::<Settings>(&user_dir.join("settings.json"))),
        (Scope::Project, read_json::<Settings>(&project.join(".claude/settings.json"))),
        (Scope::Local, read_json::<Settings>(&project.join(".claude/settings.local.json"))),
    ];
    let state = read_json::<UserState>(&home.join(".claude.json"));
    let mut config = ProjectConfig::default();
    for (scope, settings) in &settings {
        read_settings(&mut config, *scope, settings);
    }
    config.mcp_servers = mcp_servers(project, &settings, &state);
    config.commands = [(user_dir.clone(), Source::User), (project.join(".claude"), Source::Project)]
        .iter()
        .flat_map(|(dir, source)| commands(dir, *source))
        .collect();
    config.subagents = [(user_dir, Source::User), (project.join(".claude"), Source::Project)]
        .iter()
        .flat_map(|(dir, source)| subagents(&dir.join("agents"), *source))
        .collect();
    config
}

/// The parts of a settings file the app shows.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    model: Option<String>,
    #[serde(default)]
    env: serde_json::Map<String, Value>,
    #[serde(default)]
    permissions: Permissions,
    #[serde(default)]
    hooks: std::collections::BTreeMap<String, Vec<HookGroup>>,
    #[serde(default)]
    enable_all_project_mcp_servers: bool,
    #[serde(default)]
    enabled_mcpjson_servers: Vec<String>,
    #[serde(default)]
    disabled_mcpjson_servers: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Permissions {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    default_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HookGroup {
    matcher: Option<String>,
    #[serde(default)]
    hooks: Vec<HookCommand>,
}

#[derive(Debug, Deserialize)]
struct HookCommand {
    #[serde(default)]
    command: String,
}

/// The parts of `~/.claude.json` about MCP servers.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserState {
    #[serde(default)]
    mcp_servers: serde_json::Map<String, Value>,
    #[serde(default)]
    projects: std::collections::HashMap<PathBuf, ProjectState>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectState {
    #[serde(default)]
    mcp_servers: serde_json::Map<String, Value>,
    #[serde(default)]
    enabled_mcpjson_servers: Vec<String>,
    #[serde(default)]
    disabled_mcpjson_servers: Vec<String>,
    /// The user's and the project's private servers turned off here.
    #[serde(default)]
    disabled_mcp_servers: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpJson {
    #[serde(default)]
    mcp_servers: serde_json::Map<String, Value>,
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn read_settings(config: &mut ProjectConfig, scope: Scope, settings: &Settings) {
    // A later file wins, as in Claude Code: local over project over user.
    if let Some(model) = &settings.model {
        config.model = Some((model.clone(), scope));
    }
    if let Some(mode) = &settings.permissions.default_mode {
        config.default_mode = Some((mode.clone(), scope));
    }
    config.env.extend(settings.env.keys().map(|name| (name.clone(), scope)));
    let rules = [
        (Decision::Allow, &settings.permissions.allow),
        (Decision::Ask, &settings.permissions.ask),
        (Decision::Deny, &settings.permissions.deny),
    ];
    for (decision, rules) in rules {
        config.permissions.extend(rules.iter().map(|rule| PermissionRule { decision, rule: rule.clone(), scope }));
    }
    for (event, groups) in &settings.hooks {
        for group in groups {
            for hook in group.hooks.iter().filter(|hook| !hook.command.is_empty()) {
                config.hooks.push(Hook {
                    event: event.clone(),
                    matcher: group.matcher.clone().filter(|matcher| !matcher.is_empty() && matcher != "*"),
                    command: hook.command.clone(),
                    scope,
                });
            }
        }
    }
}

fn mcp_servers(project: &Path, settings: &[(Scope, Settings); 3], state: &UserState) -> Vec<ConfiguredServer> {
    let here = state.projects.get(project);
    let disabled = |name: &str| here.is_some_and(|here| here.disabled_mcp_servers.iter().any(|off| off == name));
    let mut servers = Vec::new();
    for (name, server) in &state.mcp_servers {
        servers.extend(configured(name, server, Scope::User, !disabled(name)));
    }
    if let Some(here) = here {
        for (name, server) in &here.mcp_servers {
            servers.extend(configured(name, server, Scope::Local, !disabled(name)));
        }
    }
    // The project's servers run once the user approves them, all at once or by name.
    let settings = settings.iter().map(|(_, settings)| settings);
    let lists = |pick: fn(&Settings) -> &Vec<String>, state: fn(&ProjectState) -> &Vec<String>| -> Vec<String> {
        settings.clone().flat_map(pick).chain(here.into_iter().flat_map(state)).cloned().collect()
    };
    let approved = lists(|s| &s.enabled_mcpjson_servers, |s| &s.enabled_mcpjson_servers);
    let refused = lists(|s| &s.disabled_mcpjson_servers, |s| &s.disabled_mcpjson_servers);
    let all = settings.clone().any(|settings| settings.enable_all_project_mcp_servers);
    for (name, server) in &read_json::<McpJson>(&project.join(".mcp.json")).mcp_servers {
        let enabled = (all || approved.contains(name)) && !refused.contains(name);
        servers.extend(configured(name, server, Scope::Project, enabled));
    }
    servers
}

fn configured(name: &str, server: &Value, scope: Scope, enabled: bool) -> Option<ConfiguredServer> {
    let text = |key: &str| server.get(key).and_then(Value::as_str).map(str::to_owned);
    let transport = match (text("url"), text("command")) {
        (Some(url), _) => Transport::Remote { url },
        (None, Some(command)) => Transport::Stdio {
            command,
            args: server
                .get("args")
                .and_then(Value::as_array)
                .map_or_default(|args| args.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        },
        (None, None) => return None,
    };
    Some(ConfiguredServer { name: name.to_owned(), scope, transport, enabled })
}

/// The commands in `dir/commands` (a subfolder names a group: `group:name`)
/// and the skills in `dir/skills`.
fn commands(dir: &Path, source: Source) -> Vec<SlashCommand> {
    let mut commands = Vec::new();
    let mut files = Vec::new();
    markdown_files(&dir.join("commands"), &mut files);
    for file in files {
        let Ok(relative) = file.strip_prefix(dir.join("commands")) else { continue };
        let name = relative.with_extension("").to_string_lossy().replace(std::path::MAIN_SEPARATOR, ":");
        let front = front_matter(&std::fs::read_to_string(&file).unwrap_or_default());
        commands.push(SlashCommand {
            name,
            description: front.get("description").unwrap_or_default(),
            argument_hint: front.get("argument-hint").filter(|hint| !hint.is_empty()),
            skill: false,
            source,
        });
    }
    for skill in sorted_entries(&dir.join("skills")) {
        let Ok(text) = std::fs::read_to_string(skill.join("SKILL.md")) else { continue };
        let front = front_matter(&text);
        let folder = skill.file_name().unwrap_or_default().to_string_lossy().into_owned();
        commands.push(SlashCommand {
            name: front.get("name").filter(|name| !name.is_empty()).unwrap_or(folder),
            description: front.get("description").unwrap_or_default(),
            argument_hint: None,
            skill: true,
            source,
        });
    }
    commands
}

fn subagents(dir: &Path, source: Source) -> Vec<Subagent> {
    let mut files = Vec::new();
    markdown_files(dir, &mut files);
    files
        .into_iter()
        .map(|file| {
            let front = front_matter(&std::fs::read_to_string(&file).unwrap_or_default());
            let stem = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            Subagent {
                name: front.get("name").filter(|name| !name.is_empty()).unwrap_or(stem),
                description: front.get("description").unwrap_or_default(),
                source,
            }
        })
        .collect()
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> =
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    entries.sort();
    entries
}

/// The `.md` files under `dir`, in order.
fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for path in sorted_entries(dir) {
        if path.is_dir() {
            markdown_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "md") {
            found.push(path);
        }
    }
}

/// The `key: value` lines of a Markdown file's front matter, with folded
/// (`>`) and literal (`|`) values joined into one line.
struct FrontMatter(Vec<(String, String)>);

impl FrontMatter {
    fn get(&self, key: &str) -> Option<String> {
        self.0.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone())
    }
}

fn front_matter(text: &str) -> FrontMatter {
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return FrontMatter(fields);
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        // An indented line continues the value before it.
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = fields.last_mut() {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(line.trim());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let value = if matches!(value, ">" | "|" | ">-" | "|-") { "" } else { value };
        let unquoted = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|value| value.strip_suffix('\'')))
            .unwrap_or(value);
        fields.push((key.trim().to_owned(), unquoted.to_owned()));
    }
    FrontMatter(fields)
}

/// The arguments of `claude mcp add` for `server`.
pub fn add_args(server: &ar_agents::config::NewServer) -> Vec<String> {
    let scope = match server.scope {
        Scope::User => "user",
        Scope::Project => "project",
        Scope::Local => "local",
    };
    let mut args: Vec<String> = ["mcp", "add", "--scope", scope].map(str::to_owned).into();
    match &server.transport {
        Transport::Remote { url } => {
            let transport = if url.trim_end_matches('/').ends_with("/sse") { "sse" } else { "http" };
            args.extend(["--transport".into(), transport.into(), server.name.clone(), url.clone()]);
        }
        Transport::Stdio { command, args: rest } => {
            args.extend([server.name.clone(), "--".into(), command.clone()]);
            args.extend(rest.iter().cloned());
        }
    }
    args
}

/// Turns the MCP server `server` on or off for `project`, where Claude Code
/// reads it: a project's (`.mcp.json`) server in the project's private
/// settings (`.claude/settings.local.json`), the user's and the project's
/// private ones in `~/.claude.json`. Takes effect for sessions started after.
pub fn set_server_enabled(
    project: &Path,
    home: &Path,
    server: &ConfiguredServer,
    enabled: bool,
) -> std::io::Result<()> {
    let name = server.name.as_str();
    match server.scope {
        Scope::Project => {
            edit_json(&project.join(".claude/settings.local.json"), |settings| {
                set_listed(settings, "enabledMcpjsonServers", name, enabled);
                set_listed(settings, "disabledMcpjsonServers", name, !enabled);
            })?;
            // A choice the user made in Claude Code before would win over it.
            if enabled {
                edit_project_state(project, home, |state| set_listed(state, "disabledMcpjsonServers", name, false))?;
            }
            Ok(())
        }
        Scope::User | Scope::Local => {
            edit_project_state(project, home, |state| set_listed(state, "disabledMcpServers", name, !enabled))
        }
    }
}

/// Changes the entry of `project` in `~/.claude.json`, if the file is there.
fn edit_project_state(project: &Path, home: &Path, change: impl FnOnce(&mut Value)) -> std::io::Result<()> {
    let path = home.join(".claude.json");
    if !path.exists() {
        return Ok(());
    }
    edit_json(&path, |state| {
        let projects = object(state).entry("projects").or_insert_with(|| Value::Object(serde_json::Map::new()));
        let entry = object(projects)
            .entry(project.to_string_lossy().into_owned())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        change(entry);
    })
}

/// Puts `name` in the list `key` of `value`, or takes it out.
fn set_listed(value: &mut Value, key: &str, name: &str, listed: bool) {
    let list = object(value).entry(key).or_insert_with(|| Value::Array(Vec::new()));
    if !list.is_array() {
        *list = Value::Array(Vec::new());
    }
    let Value::Array(items) = list else { return };
    items.retain(|item| item.as_str() != Some(name));
    if listed {
        items.push(Value::String(name.to_owned()));
    }
}

/// `value` as an object, made one if it isn't.
fn object(value: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(serde_json::Map::new());
    }
    value.as_object_mut().expect("made an object")
}

/// Changes the JSON file `path` in place: everything else in it stays as it
/// was, in its order, and it's replaced whole (a temporary file renamed
/// over it, with its permissions), so Claude Code never reads half of it.
fn edit_json(path: &Path, change: impl FnOnce(&mut Value)) -> std::io::Result<()> {
    let mut value = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| std::io::Error::other(format!("{} isn't valid JSON: {err}", path.display())))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Value::Object(serde_json::Map::new()),
        Err(err) => return Err(err),
    };
    change(&mut value);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(&value).map_err(std::io::Error::other)?;
    text.push('\n');
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".agent-hub.tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, text)?;
    if let Ok(metadata) = std::fs::metadata(path) {
        std::fs::set_permissions(&temporary, metadata.permissions())?;
    }
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture folders, copied so the user's state names the project where it is.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap().flatten() {
                let target = to.join(entry.file_name());
                if entry.path().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");
        let dir = tempfile::tempdir().unwrap();
        let (home, project) = (dir.path().join("home"), dir.path().join("project"));
        copy(&source.join("home"), &home);
        copy(&source.join("project"), &project);
        let state = std::fs::read_to_string(home.join(".claude.json")).unwrap();
        std::fs::write(home.join(".claude.json"), state.replace("/home/user/demo", &project.to_string_lossy()))
            .unwrap();
        (dir, home, project)
    }

    #[test]
    fn reads_settings_from_all_three_files() {
        let (_dir, home, project) = fixture();
        let config = project_config(&project, &home);
        assert_eq!(config.model, Some(("sonnet".into(), Scope::Local)));
        assert_eq!(config.default_mode, Some(("acceptEdits".into(), Scope::Project)));
        assert_eq!(config.env, [("GLOBAL_FLAG".into(), Scope::User), ("PROJECT_FLAG".into(), Scope::Project)]);
        let rules: Vec<(Decision, &str, Scope)> =
            config.permissions.iter().map(|rule| (rule.decision, rule.rule.as_str(), rule.scope)).collect();
        assert_eq!(
            rules,
            [
                (Decision::Allow, "Bash(git status:*)", Scope::User),
                (Decision::Deny, "Read(./.env)", Scope::User),
                (Decision::Ask, "Bash(git push:*)", Scope::Project),
                (Decision::Allow, "Bash(cargo test:*)", Scope::Local),
            ]
        );
        let hooks: Vec<(&str, Option<&str>, &str, Scope)> = config
            .hooks
            .iter()
            .map(|hook| (hook.event.as_str(), hook.matcher.as_deref(), hook.command.as_str(), hook.scope))
            .collect();
        assert_eq!(
            hooks,
            [
                ("PostToolUse", Some("Edit|Write"), "cargo fmt", Scope::User),
                ("SessionStart", None, "echo hello", Scope::User),
                ("PreToolUse", Some("Bash"), "./check-command.sh", Scope::Project),
            ]
        );
    }

    #[test]
    fn reads_mcp_servers_with_their_scope_and_whether_theyre_on() {
        let (_dir, home, project) = fixture();
        let config = project_config(&project, &home);
        let servers: Vec<(&str, Scope, bool)> =
            config.mcp_servers.iter().map(|server| (server.name.as_str(), server.scope, server.enabled)).collect();
        assert_eq!(
            servers,
            [
                ("search", Scope::User, false),
                ("db", Scope::Local, true),
                ("demo", Scope::Project, true),
                ("legacy", Scope::Project, false),
                ("pending", Scope::Project, false),
            ]
        );
        let db = &config.mcp_servers[1].transport;
        assert_eq!(*db, Transport::Stdio { command: "db-mcp".into(), args: vec!["--read-only".into()] });
        assert_eq!(config.mcp_servers[0].transport, Transport::Remote { url: "https://mcp.example.com/search".into() });
        // Another project's servers aren't this one's.
        assert!(!config.mcp_servers.iter().any(|server| server.name == "elsewhere"));
    }

    #[test]
    fn reads_commands_skills_and_subagents_with_their_source() {
        let (_dir, home, project) = fixture();
        let config = project_config(&project, &home);
        let commands: Vec<(&str, &str, Option<&str>, bool, Source)> = config
            .commands
            .iter()
            .map(|c| (c.name.as_str(), c.description.as_str(), c.argument_hint.as_deref(), c.skill, c.source))
            .collect();
        assert_eq!(
            commands,
            [
                ("notes", "Keeps a daily journal, one file per day.", None, true, Source::User),
                ("frontend:component", "", None, false, Source::Project),
                ("greet", "Greets someone", Some("<name>"), false, Source::Project),
                ("tidy", "Tidies a text file's whitespace.", None, true, Source::Project),
            ]
        );
        let subagents: Vec<(&str, &str, Source)> =
            config.subagents.iter().map(|s| (s.name.as_str(), s.description.as_str(), s.source)).collect();
        assert_eq!(
            subagents,
            [("writer", "Writes release notes.", Source::User), ("reviewer", "Reviews a change.", Source::Project)]
        );
    }

    #[test]
    fn servers_turn_on_and_off_where_claude_code_reads_it() {
        let (_dir, home, project) = fixture();
        let server =
            |name: &str| project_config(&project, &home).mcp_servers.into_iter().find(|s| s.name == name).unwrap();
        let state_before = std::fs::read_to_string(home.join(".claude.json")).unwrap();
        // A project server turned on, then off again.
        set_server_enabled(&project, &home, &server("pending"), true).unwrap();
        assert!(server("pending").enabled);
        set_server_enabled(&project, &home, &server("demo"), false).unwrap();
        assert!(!server("demo").enabled);
        // A user server turned on in the project, a private one off.
        set_server_enabled(&project, &home, &server("search"), true).unwrap();
        set_server_enabled(&project, &home, &server("db"), false).unwrap();
        assert!(server("search").enabled && !server("db").enabled);
        // The settings kept what they had, in order.
        let local: Value =
            serde_json::from_str(&std::fs::read_to_string(project.join(".claude/settings.local.json")).unwrap())
                .unwrap();
        let keys: Vec<&String> = local.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["permissions", "model", "enabledMcpjsonServers", "disabledMcpjsonServers"]);
        assert_eq!(local["model"], "sonnet");
        let state: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
        let before: Value = serde_json::from_str(&state_before).unwrap();
        assert_eq!(state["mcpServers"], before["mcpServers"]);
        assert_eq!(state["projects"]["/home/user/other"], before["projects"]["/home/user/other"]);
        assert!(!project.join(".claude/settings.local.json.agent-hub.tmp").exists());
    }

    #[test]
    fn adding_a_server_runs_claude_mcp_add() {
        let server = |transport| ar_agents::config::NewServer { name: "docs".into(), scope: Scope::Project, transport };
        let stdio =
            add_args(&server(Transport::Stdio { command: "npx".into(), args: vec!["-y".into(), "docs-mcp".into()] }));
        assert_eq!(stdio, ["mcp", "add", "--scope", "project", "docs", "--", "npx", "-y", "docs-mcp"]);
        let http = add_args(&server(Transport::Remote { url: "https://docs.example.com/mcp".into() }));
        assert_eq!(
            http,
            ["mcp", "add", "--scope", "project", "--transport", "http", "docs", "https://docs.example.com/mcp"]
        );
        let sse = add_args(&server(Transport::Remote { url: "http://localhost:9000/sse".into() }));
        assert!(sse.windows(2).any(|pair| pair == ["--transport", "sse"]));
    }

    #[test]
    fn a_project_without_files_has_an_empty_setup() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_config(&dir.path().join("p"), &dir.path().join("h")), ProjectConfig::default());
    }
}
