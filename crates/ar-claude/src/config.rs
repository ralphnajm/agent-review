//! A project's Claude Code setup, read from its files, read-only.
//!
//! - Settings: `~/.claude/settings.json` (user), `.claude/settings.json`
//!   (project) and `.claude/settings.local.json` (local): hooks,
//!   permission rules, the default mode, environment variable names, model.
//! - Commands, skills and subagents: `commands/`, `skills/*/SKILL.md` and
//!   `agents/` under `~/.claude` and the project's `.claude`.
//! - MCP servers ([`own_servers`], for importing them into the app's own
//!   list, which is what its sessions are given): `.mcp.json` (project, used
//!   once the user approves them), and in `~/.claude.json` the user's
//!   (`mcpServers`) and the project's private ones
//!   (`projects.<path>.mcpServers`), with what's turned off. Their names
//!   ([`own_server_names`]) are what a session of the app's leaves out.
//!
//! Unreadable files count as missing: the app shows what it can. Nothing
//! here writes to Claude Code's files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use ar_agents::config::{Decision, Hook, PermissionRule, ProjectConfig, Scope};
use ar_agents::mcp::{Found, RemoteKind, Secret, Transport};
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
    let mut config = ProjectConfig::default();
    for (scope, settings) in &settings {
        read_settings(&mut config, *scope, settings);
    }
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

/// Claude Code's own files that can hold MCP servers, or say which are on:
/// the user's in `home`, and `project`'s when given.
pub fn mcp_files(project: Option<&Path>, home: &Path) -> Vec<PathBuf> {
    let mut files = vec![home.join(".claude.json"), home.join(".claude/settings.json")];
    if let Some(project) = project {
        files.extend(
            [".mcp.json", ".claude/settings.json", ".claude/settings.local.json"].map(|file| project.join(file)),
        );
    }
    files
}

/// The MCP servers set up in Claude Code's own files, whole: the user's in
/// `home` and, when `project` is given, its private ones and the ones it
/// shares in `.mcp.json`, each with whether Claude Code's sessions there used it.
pub fn own_servers(project: Option<&Path>, home: &Path) -> Vec<Found> {
    let state = read_json::<UserState>(&home.join(".claude.json"));
    let here = project.and_then(|project| state.projects.get(project));
    let disabled = |name: &str| here.is_some_and(|here| here.disabled_mcp_servers.iter().any(|off| off == name));
    let mut servers = Vec::new();
    for (name, server) in &state.mcp_servers {
        servers.extend(found(name, server, Scope::User, !disabled(name)));
    }
    let Some(project) = project else { return servers };
    if let Some(here) = here {
        for (name, server) in &here.mcp_servers {
            servers.extend(found(name, server, Scope::Local, !disabled(name)));
        }
    }
    // The project's servers run once the user approves them, all at once or by name.
    let settings = [
        read_json::<Settings>(&home.join(".claude/settings.json")),
        read_json::<Settings>(&project.join(".claude/settings.json")),
        read_json::<Settings>(&project.join(".claude/settings.local.json")),
    ];
    let lists = |pick: fn(&Settings) -> &Vec<String>, state: fn(&ProjectState) -> &Vec<String>| -> Vec<String> {
        settings.iter().flat_map(pick).chain(here.into_iter().flat_map(state)).cloned().collect()
    };
    let approved = lists(|s| &s.enabled_mcpjson_servers, |s| &s.enabled_mcpjson_servers);
    let refused = lists(|s| &s.disabled_mcpjson_servers, |s| &s.disabled_mcpjson_servers);
    let all = settings.iter().any(|settings| settings.enable_all_project_mcp_servers);
    for (name, server) in &read_json::<McpJson>(&project.join(".mcp.json")).mcp_servers {
        let enabled = (all || approved.contains(name)) && !refused.contains(name);
        servers.extend(found(name, server, Scope::Project, enabled));
    }
    servers
}

/// The names of the MCP servers Claude Code's own files set up for a session
/// in any of `folders`: the user's, those of a `.mcp.json` in a folder or
/// above it, and every project's private ones, whichever folder Claude Code
/// takes for the session's project. What a session given the app's servers
/// leaves out.
pub fn own_server_names(folders: &[&Path], home: &Path) -> Vec<String> {
    let state = read_json::<UserState>(&home.join(".claude.json"));
    let mut names: BTreeSet<String> = state.mcp_servers.keys().cloned().collect();
    names.extend(state.projects.values().flat_map(|project| project.mcp_servers.keys().cloned()));
    for folder in folders.iter().flat_map(|folder| folder.ancestors()) {
        names.extend(read_json::<McpJson>(&folder.join(".mcp.json")).mcp_servers.keys().cloned());
    }
    names.into_iter().collect()
}

fn found(name: &str, server: &Value, scope: Scope, enabled: bool) -> Option<Found> {
    let text = |key: &str| server.get(key).and_then(Value::as_str).map(str::to_owned);
    // Values that aren't text (a number, say) are passed as Claude Code would write them.
    let pairs = |key: &str| -> Vec<(String, Secret)> {
        server.get(key).and_then(Value::as_object).map_or_default(|map| {
            map.iter()
                .map(|(name, value)| {
                    let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                    (name.clone(), Secret::new(value))
                })
                .collect()
        })
    };
    let transport = match (text("url"), text("command")) {
        (Some(url), _) => Transport::Remote {
            kind: match text("type").as_deref() {
                Some("sse") => RemoteKind::Sse,
                Some("http") => RemoteKind::Http,
                _ => RemoteKind::of_url(&url),
            },
            url,
            headers: pairs("headers"),
        },
        (None, Some(command)) => Transport::Stdio {
            command,
            args: server
                .get("args")
                .and_then(Value::as_array)
                .map_or_default(|args| args.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
            env: pairs("env"),
            cwd: None,
        },
        (None, None) => return None,
    };
    Some(Found { name: name.to_owned(), scope, transport, enabled })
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
        let before: Vec<_> = mcp_files(Some(&project), &home).iter().map(std::fs::read).map(Result::ok).collect();
        let found = own_servers(Some(&project), &home);
        let servers: Vec<(&str, Scope, bool)> =
            found.iter().map(|server| (server.name.as_str(), server.scope, server.enabled)).collect();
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
        // Whole, with the values of its environment, to import.
        assert_eq!(
            found[1].transport,
            Transport::Stdio {
                command: "db-mcp".into(),
                args: vec!["--read-only".into()],
                env: vec![("DB_TOKEN".into(), Secret::new("secret"))],
                cwd: None,
            }
        );
        assert_eq!(
            found[0].transport,
            Transport::Remote {
                kind: RemoteKind::Http,
                url: "https://mcp.example.com/search".into(),
                headers: Vec::new()
            }
        );
        assert!(matches!(found[4].transport, Transport::Remote { kind: RemoteKind::Sse, .. }));
        // Another project's servers aren't this one's.
        assert!(!found.iter().any(|server| server.name == "elsewhere"));
        // Without a project, the user's own, as on.
        let user = own_servers(None, &home);
        assert_eq!(
            user.iter().map(|server| (server.name.as_str(), server.enabled)).collect::<Vec<_>>(),
            [("search", true)]
        );
        // Reading changes nothing of Claude Code's.
        let after: Vec<_> = mcp_files(Some(&project), &home).iter().map(std::fs::read).map(Result::ok).collect();
        assert_eq!(before, after);
        assert_eq!(before.iter().filter(|file| file.is_some()).count(), 5);
    }

    #[test]
    fn names_the_servers_of_every_file_a_session_could_load() {
        let (_dir, home, project) = fixture();
        // From a folder inside the project: its `.mcp.json` is above.
        let inside = project.join("src/deep");
        assert_eq!(own_server_names(&[&inside], &home), ["db", "demo", "elsewhere", "legacy", "pending", "search"]);
        // Out of any project, the user's own files still count.
        assert_eq!(own_server_names(&[Path::new("/nowhere")], &home), ["db", "elsewhere", "search"]);
        assert_eq!(own_server_names(&[&project], Path::new("/no-home")), ["demo", "legacy", "pending"]);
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
    fn a_project_without_files_has_an_empty_setup() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project_config(&dir.path().join("p"), &dir.path().join("h")), ProjectConfig::default());
    }
}
