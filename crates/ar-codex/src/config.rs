//! Codex settings declared on disk, read-only: nothing here writes to
//! Codex's files. Its MCP servers are read whole ([`own_servers`]) to import
//! them into the app's own list, which is what its sessions are given
//! (`crate::mcp`). Live connection status comes from the session.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ar_agents::config::{Hook, ProjectConfig, Scope};
use ar_agents::mcp::{Found, Plan, Planned, PlannedTransport, RemoteKind, Secret, Server, Transport};
use ar_agents::{DetectedAgent, SlashCommand, Source};
use serde_json::Value as Json;
use toml_edit::{DocumentMut, Item, TableLike, Value};

const PROJECT_CONFIG: &str = ".codex/config.toml";
const MCP_SERVERS: &str = "mcp_servers";

pub(crate) fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME").filter(|dir| !dir.is_empty()).map_or_else(|| home.join(".codex"), PathBuf::from)
}

pub fn project_config(project: &Path, home: &Path) -> ProjectConfig {
    read_project(project, home, &codex_home(home))
}

fn read_project(project: &Path, home: &Path, codex: &Path) -> ProjectConfig {
    let user = read_document(&codex.join("config.toml")).unwrap_or_default();
    let repo = read_document(&project.join(PROJECT_CONFIG)).unwrap_or_default();
    let profile = user
        .get("profile")
        .and_then(Item::as_str)
        .and_then(|name| table(user.as_table(), "profiles")?.get(name))
        .and_then(Item::as_table_like);
    let layers: [(Scope, &dyn TableLike); 2] = [(Scope::User, user.as_table()), (Scope::Project, repo.as_table())];
    let setting = |key| {
        repo.get(key).map(|item| (item, Scope::Project)).or_else(|| {
            profile.and_then(|table| table.get(key)).or_else(|| user.get(key)).map(|item| (item, Scope::User))
        })
    };
    let text = |key| setting(key).and_then(|(item, scope)| Some((item.as_str()?.to_owned(), scope)));
    let approval = setting("approval_policy").and_then(|(item, scope)| {
        let policy = item.as_str().map(str::to_owned).or_else(|| {
            let options = table(item.as_table_like()?, "granular")?;
            let allowed = options
                .iter()
                .filter(|(_, value)| value.as_bool() == Some(true))
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
                .join(", ");
            Some(if allowed.is_empty() { "granular".to_owned() } else { format!("granular ({allowed})") })
        })?;
        Some((policy, scope))
    });
    let sandbox = text("sandbox_mode").or_else(|| text("default_permissions"));
    let mut config = ProjectConfig {
        model: paired_setting(text("model"), text("model_reasoning_effort"), "reasoning effort"),
        default_mode: paired_setting(approval, sandbox, "sandbox"),
        ..ProjectConfig::default()
    };
    for (scope, settings) in layers {
        if let Some(vars) = table(settings, "shell_environment_policy").and_then(|policy| table(policy, "set")) {
            config.env.extend(vars.iter().map(|(name, _)| (name.to_owned(), scope)));
        }
        config.hooks.extend(toml_hooks(settings, scope));
    }
    let mut seen = HashSet::new();
    config.env.sort_by(|(name, _), (other, _)| name.cmp(other));
    config.env.retain(|(name, scope)| seen.insert((name.clone(), *scope as u8)));
    config.hooks.extend(file_hooks(&codex.join("hooks.json"), Scope::User));
    config.hooks.extend(file_hooks(&project.join(".codex/hooks.json"), Scope::Project));
    for (dir, source) in [
        (home.join(".agents/skills"), Source::User),
        (codex.join("skills"), Source::User),
        (project.join(".agents/skills"), Source::Project),
        (project.join(".codex/skills"), Source::Project),
    ] {
        config.commands.extend(skills(&dir, source));
    }
    // A skill found in two folders shows once.
    let mut seen = HashSet::new();
    config.commands.retain(|command| seen.insert((command.name.clone(), command.source)));
    // ProjectConfig has no instruction-file field. Check presence without opening the documents.
    tracing::debug!(
        user_instructions = has_instructions(codex),
        project_instructions = has_instructions(project),
        "Checked Codex instruction files"
    );
    config
}

fn has_instructions(dir: &Path) -> bool {
    ["AGENTS.override.md", "AGENTS.md"].iter().any(|name| dir.join(name).is_file())
}

fn paired_setting(
    primary: Option<(String, Scope)>,
    secondary: Option<(String, Scope)>,
    label: &str,
) -> Option<(String, Scope)> {
    match (primary, secondary) {
        (Some((value, scope)), Some((extra, other_scope))) => {
            let origin = if other_scope == scope {
                ""
            } else if other_scope == Scope::User {
                ", user"
            } else {
                ", project"
            };
            Some((format!("{value} ({label} {extra}{origin})"), scope))
        }
        (Some(primary), None) => Some(primary),
        (None, Some((extra, scope))) => Some((format!("{label} {extra}"), scope)),
        (None, None) => None,
    }
}

fn table<'a>(parent: &'a dyn TableLike, key: &str) -> Option<&'a dyn TableLike> {
    parent.get(key)?.as_table_like()
}

fn strings(item: Option<&Item>) -> impl Iterator<Item = &str> {
    item.and_then(Item::as_array).into_iter().flatten().filter_map(Value::as_str)
}

/// Codex's own files that can hold MCP servers: the user's in `home`, and
/// `project`'s when given.
pub fn mcp_files(project: Option<&Path>, home: &Path) -> Vec<PathBuf> {
    let mut files = vec![codex_home(home).join("config.toml")];
    files.extend(project.map(|project| project.join(PROJECT_CONFIG)));
    files
}

/// The MCP servers set up in Codex's own files, whole: the user's in `home`
/// and, when `project` is given, those its `.codex/config.toml` adds or changes.
pub fn own_servers(project: Option<&Path>, home: &Path) -> Vec<Found> {
    read_servers(project, &codex_home(home))
}

/// The names of the MCP servers Codex's own files set up for a session in
/// any of `folders`: what a session given only the app's servers turns off.
pub fn own_server_names(folders: &[&Path], home: &Path) -> Vec<String> {
    server_names(folders, &codex_home(home))
}

fn server_names(folders: &[&Path], codex: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    let files = std::iter::once(codex.join("config.toml")).chain(folders.iter().map(|dir| dir.join(PROJECT_CONFIG)));
    for file in files {
        let document = read_document(&file).unwrap_or_default();
        names.extend(
            table(document.as_table(), MCP_SERVERS)
                .into_iter()
                .flat_map(TableLike::iter)
                .map(|(name, _)| name.to_owned()),
        );
    }
    names.into_iter().collect()
}

fn read_servers(project: Option<&Path>, codex: &Path) -> Vec<Found> {
    let user = read_document(&codex.join("config.toml")).unwrap_or_default();
    let repo = project.map(|project| read_document(&project.join(PROJECT_CONFIG)).unwrap_or_default());
    let layers = std::iter::once((Scope::User, user.as_table() as &dyn TableLike))
        .chain(repo.as_ref().map(|repo| (Scope::Project, repo.as_table() as &dyn TableLike)));
    // A project's file can change one of the user's servers: a later layer's fields win.
    let mut servers: Vec<(String, Scope, Vec<&dyn TableLike>)> = Vec::new();
    for (scope, settings) in layers {
        for (name, server) in table(settings, MCP_SERVERS).into_iter().flat_map(TableLike::iter) {
            let Some(server) = server.as_table_like() else { continue };
            if let Some((_, origin, layers)) = servers.iter_mut().find(|(key, _, _)| key == name) {
                *origin = scope;
                layers.push(server);
            } else {
                servers.push((name.to_owned(), scope, vec![server]));
            }
        }
    }
    let mut found = Vec::new();
    for (name, scope, layers) in servers {
        let field = |key| layers.iter().rev().find_map(|server| server.get(key));
        let pairs = |key| -> Vec<(String, String)> {
            field(key).and_then(Item::as_table_like).map_or_default(|values| {
                values.iter().filter_map(|(name, value)| Some((name.to_owned(), value.as_str()?.to_owned()))).collect()
            })
        };
        let transport = if let Some(command) = field("command").and_then(Item::as_str) {
            // `env` holds values; `env_vars` names variables of Codex's own to pass on.
            let mut env: Vec<(String, Secret)> =
                pairs("env").into_iter().map(|(name, value)| (name, Secret::new(value))).collect();
            env.extend(strings(field("env_vars")).map(|name| (name.to_owned(), Secret::new(format!("${{{name}}}")))));
            Transport::Stdio {
                command: command.to_owned(),
                args: strings(field("args")).map(str::to_owned).collect(),
                env,
                cwd: field("cwd").and_then(Item::as_str).map(PathBuf::from),
            }
        } else if let Some(url) = field("url").and_then(Item::as_str) {
            // `http_headers` holds values; `env_http_headers` and the token name variables.
            let mut headers: Vec<(String, Secret)> =
                pairs("http_headers").into_iter().map(|(name, value)| (name, Secret::new(value))).collect();
            headers.extend(
                pairs("env_http_headers")
                    .into_iter()
                    .map(|(name, variable)| (name, Secret::new(format!("${{{variable}}}")))),
            );
            if let Some(variable) = field("bearer_token_env_var").and_then(Item::as_str) {
                headers.push(("Authorization".to_owned(), Secret::new(format!("Bearer ${{{variable}}}"))));
            }
            Transport::Remote { kind: RemoteKind::Http, url: url.to_owned(), headers }
        } else {
            continue;
        };
        let enabled = field("enabled").and_then(Item::as_bool).unwrap_or(true);
        found.push(Found { name, scope, transport, enabled });
    }
    found
}

/// A name Codex takes for a server: letters, digits, `-` and `_`.
pub(crate) fn server_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// The arguments that have Codex sign in to `server`, which only its command
/// line names: `-c` settings for this run, then `mcp login`.
fn sign_in_args(server: &Planned) -> Result<Vec<String>> {
    let PlannedTransport::Remote { url, headers, .. } = &server.transport else {
        bail!("Only a server at a URL signs in.");
    };
    let name = server_name(&server.name);
    let quoted = |text: &str| Value::from(text).to_string();
    let mut args = vec!["-c".to_owned(), format!("mcp_servers.{name}.url={}", quoted(url))];
    // A setting's path is split at its dots, as written: a header's name goes in as it is.
    for (header, variable) in headers.iter().filter(|(header, _)| server_name(header) == *header) {
        let setting = format!("mcp_servers.{name}.env_http_headers.{header}={}", quoted(variable));
        args.extend(["-c".to_owned(), setting]);
    }
    args.extend(["-c".to_owned(), format!("mcp_servers.{name}.enabled=true")]);
    args.extend(["mcp", "login", "--"].map(str::to_owned));
    args.push(name);
    Ok(args)
}

/// Signs the user in to `server` (in their browser, which Codex opens), a
/// server the app gives Codex's sessions and its own files don't name.
/// Codex keeps the sign-in with its own, for every later session given it.
pub fn sign_in_mcp(agent: &DetectedAgent, project: &Path, server: &Server) -> Result<()> {
    let plan = Plan::from_env(std::slice::from_ref(server));
    let args = sign_in_args(&plan.servers[0])?;
    let mut help = Command::new(&agent.path);
    help.args(["mcp", "login", "--help"]).current_dir(project);
    if run_mcp(&mut help, Duration::from_secs(5), "Codex MCP login availability check").is_err() {
        bail!("This Codex CLI doesn't support MCP sign-in with `codex mcp login`.");
    }
    let mut command = Command::new(&agent.path);
    command.args(args).envs(plan.env.iter().map(|(name, value)| (name, value.expose()))).current_dir(project);
    run_mcp(&mut command, Duration::from_mins(5), "MCP sign-in")
}

fn file_hooks(path: &Path, scope: Scope) -> Vec<Hook> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    let Ok(file) = serde_json::from_slice::<Json>(&bytes) else { return Vec::new() };
    let mut hooks = Vec::new();
    for (event, groups) in file["hooks"].as_object().into_iter().flatten() {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group["matcher"].as_str();
            for handler in group["hooks"].as_array().into_iter().flatten() {
                let get = |key: &str| handler.get(key).and_then(Json::as_str);
                hooks.extend(hook(event, matcher, scope, get));
            }
        }
    }
    hooks
}

fn list(item: Option<&Item>) -> impl Iterator<Item = &dyn TableLike> {
    item.into_iter().flat_map(|item| {
        let regular = item.as_array_of_tables().into_iter().flatten().map(|table| table as &dyn TableLike);
        let inline = item
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_inline_table)
            .map(|table| table as &dyn TableLike);
        regular.chain(inline)
    })
}

fn toml_hooks(settings: &dyn TableLike, scope: Scope) -> Vec<Hook> {
    let mut hooks = Vec::new();
    for (event, groups) in table(settings, "hooks").into_iter().flat_map(TableLike::iter) {
        for group in list(Some(groups)) {
            let matcher = group.get("matcher").and_then(Item::as_str);
            for handler in list(group.get("hooks")) {
                let get = |key: &str| handler.get(key).and_then(Item::as_str);
                hooks.extend(hook(event, matcher, scope, get));
            }
        }
    }
    hooks
}

fn hook<'a>(event: &str, matcher: Option<&str>, scope: Scope, get: impl Fn(&str) -> Option<&'a str>) -> Option<Hook> {
    let command = match get("type") {
        Some("command") | None => {
            let windows = get("command_windows").or_else(|| get("commandWindows"));
            if cfg!(windows) { windows.or_else(|| get("command"))? } else { get("command")? }.to_owned()
        }
        Some("mcp_tool") => format!("mcp__{}__{}", get("server")?, get("tool")?),
        _ => return None,
    };
    Some(Hook {
        event: event.to_owned(),
        matcher: matcher.filter(|value| !matches!(*value, "" | "*")).map(str::to_owned),
        command,
        scope,
    })
}

fn skills(root: &Path, source: Source) -> Vec<SlashCommand> {
    let mut visited = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    let mut skills = Vec::new();
    while let Some(dir) = pending.pop() {
        if !fs::canonicalize(&dir).is_ok_and(|dir| visited.insert(dir)) {
            continue;
        }
        if let Ok(text) = fs::read_to_string(dir.join("SKILL.md")) {
            skills.extend(skill(&text, source));
            continue;
        }
        let mut children: BTreeSet<PathBuf> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        while let Some(child) = children.pop_last() {
            pending.push(child);
        }
    }
    skills
}

fn skill(text: &str, source: Source) -> Option<SlashCommand> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut name = None;
    let mut description = None;
    let mut reading_description = false;
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if line.starts_with(char::is_whitespace) {
            if let Some(description) = description.as_mut().filter(|_| reading_description) {
                push_description(description, line.trim());
            }
            continue;
        }
        reading_description = false;
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let unquoted =
            ['"', '\''].iter().find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote)).unwrap_or(value);
        match key {
            "name" if !unquoted.is_empty() => name = Some(unquoted.to_owned()),
            "description" => {
                reading_description = true;
                description = Some(if matches!(value, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                    String::new()
                } else {
                    unquoted.to_owned()
                });
            }
            _ => {}
        }
    }
    Some(SlashCommand { name: name?, description: description?, argument_hint: None, skill: true, source })
}

fn push_description(description: &mut String, line: &str) {
    if !line.is_empty() {
        if !description.is_empty() {
            description.push(' ');
        }
        description.push_str(line);
    }
}

fn read_document(path: &Path) -> Result<DocumentMut> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(DocumentMut::new()),
        Err(err) => return Err(err).with_context(|| format!("Couldn't read {}", path.display())),
    };
    // TOML parser diagnostics can quote the source, including configuration values.
    text.parse().map_err(|_| anyhow::anyhow!("{} isn't valid TOML", path.display()))
}

fn run_mcp(command: &mut Command, timeout: Duration, operation: &str) -> Result<()> {
    let mut errors = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors.try_clone()?)
        .spawn()
        .with_context(|| format!("Couldn't start Codex for {operation}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            errors.rewind()?;
            let mut bytes = Vec::new();
            errors.take(8192).read_to_end(&mut bytes)?;
            let message = String::from_utf8_lossy(&bytes);
            bail!("{operation} failed ({status}). {}", message.trim());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{operation} timed out.");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        fn copy(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        copy(&source.join("home"), &home);
        copy(&source.join("project"), &project);
        (dir, home, project)
    }

    #[test]
    fn reads_project_and_user_settings_without_env_values() {
        let (_dir, home, project) = fixture();
        let codex = home.join(".codex");
        let config = read_project(&project, &home, &codex);
        assert_eq!(config.model, Some(("quartz-large (reasoning effort high, user)".into(), Scope::Project)));
        assert_eq!(config.default_mode, Some(("on-request (sandbox workspace-write, project)".into(), Scope::User)));
        let env: Vec<_> = config.env.iter().map(|(name, scope)| (name.as_str(), *scope)).collect();
        assert_eq!(env, [("PROJECT_FLAG", Scope::Project), ("USER_FLAG", Scope::User)]);
        assert!(!serde_json::to_string(&config).unwrap().contains("fake-"));
        assert_eq!(
            config.hooks,
            [
                Hook {
                    event: "SessionStart".into(),
                    matcher: Some("startup|resume".into()),
                    command: "/opt/example/bin/start".into(),
                    scope: Scope::User
                },
                Hook {
                    event: "PostToolUse".into(),
                    matcher: Some("^Bash$".into()),
                    command: "./scripts/record-demo".into(),
                    scope: Scope::Project
                },
            ]
        );
        assert_eq!(
            config.commands,
            [
                SlashCommand {
                    name: "outline".into(),
                    description: "Writes outlines.".into(),
                    argument_hint: None,
                    skill: true,
                    source: Source::User
                },
                SlashCommand {
                    name: "summarize".into(),
                    description: "Turns a worksheet into a short summary.".into(),
                    argument_hint: None,
                    skill: true,
                    source: Source::Project
                },
                SlashCommand {
                    name: "tidy".into(),
                    description: "Tidies the worksheet.".into(),
                    argument_hint: None,
                    skill: true,
                    source: Source::Project
                },
            ]
        );
        assert!(has_instructions(&project));
        assert!(!has_instructions(&codex));
    }

    #[test]
    fn missing_or_broken_config_keeps_readable_settings() {
        let (_dir, home, project) = fixture();
        let codex = home.join(".codex");
        assert_eq!(read_project(&project, &home, &home.join("missing")).env, [("PROJECT_FLAG".into(), Scope::Project)]);
        fs::write(project.join(PROJECT_CONFIG), "this isn't TOML").unwrap();
        let config = read_project(&project, &home, &codex);
        assert_eq!(config.model, Some(("quartz-small (reasoning effort high)".into(), Scope::User)));
        assert_eq!(config.hooks.len(), 2);
        // The user's servers still read; the broken file's don't.
        let names: Vec<_> = read_servers(Some(&project), &codex).into_iter().map(|server| server.name).collect();
        assert_eq!(names, ["indexer", "catalog"]);
    }

    #[test]
    fn reads_its_own_servers_whole_for_import_and_changes_nothing() {
        let (_dir, home, project) = fixture();
        let codex = home.join(".codex");
        let files = [codex.join("config.toml"), project.join(PROJECT_CONFIG)];
        let before: Vec<_> = files.iter().map(|file| fs::read_to_string(file).unwrap()).collect();
        let found = read_servers(Some(&project), &codex);
        let servers: Vec<_> = found.iter().map(|server| (server.name.as_str(), server.scope, server.enabled)).collect();
        assert_eq!(
            servers,
            [
                ("indexer", Scope::User, true),
                ("catalog", Scope::Project, false),
                ("worksheet", Scope::Project, false),
                ("reader", Scope::Project, true),
            ]
        );
        // A variable Codex passes on by name reads as that variable's value.
        assert_eq!(
            found[0].transport,
            Transport::Stdio {
                command: "/opt/example/bin/indexer".into(),
                args: vec!["--read-only".into(), "two words".into()],
                env: vec![
                    ("INDEXER_CONFIG".into(), Secret::new("fake-indexer-value")),
                    ("INDEXER_HOME".into(), Secret::new("${INDEXER_HOME}")),
                ],
                cwd: None,
            }
        );
        // So do a token and the headers it takes from variables.
        assert_eq!(
            found[1].transport,
            Transport::Remote {
                kind: RemoteKind::Http,
                url: "https://catalog.example.invalid/mcp".into(),
                headers: vec![
                    ("X-Example".into(), Secret::new("${CATALOG_HEADER}")),
                    ("Authorization".into(), Secret::new("Bearer ${CATALOG_TOKEN}")),
                ],
            }
        );
        // Without a project, the user's own.
        let user: Vec<_> = read_servers(None, &codex).into_iter().map(|server| (server.name, server.enabled)).collect();
        assert_eq!(user, [("indexer".to_owned(), true), ("catalog".to_owned(), true)]);
        assert_eq!(server_names(&[&project], &codex), ["catalog", "indexer", "reader", "worksheet"]);
        let after: Vec<_> = files.iter().map(|file| fs::read_to_string(file).unwrap()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn signing_in_gives_codex_the_server_on_its_command_line() {
        let plan = Plan::new(
            &[Server {
                name: "catalog".into(),
                transport: Transport::Remote {
                    kind: RemoteKind::Http,
                    url: "https://catalog.example.invalid/mcp?a=\"b\"".into(),
                    headers: vec![("X-Example".into(), Secret::new("h-secret"))],
                },
                trusted: false,
            }],
            &|_| None,
        );
        let args = sign_in_args(&plan.servers[0]).unwrap();
        assert_eq!(
            args,
            [
                "-c",
                "mcp_servers.catalog.url='https://catalog.example.invalid/mcp?a=\"b\"'",
                "-c",
                "mcp_servers.catalog.env_http_headers.X-Example=\"AGENT_HUB_MCP_SECRET_0\"",
                "-c",
                "mcp_servers.catalog.enabled=true",
                "mcp",
                "login",
                "--",
                "catalog"
            ]
        );
        assert!(!args.iter().any(|arg| arg.contains("h-secret")));
    }
}
