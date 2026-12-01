//! Codex settings declared on disk. Live connection status comes from the session.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ar_agents::config::{ConfiguredServer, Hook, NewServer, ProjectConfig, Scope, Transport};
use ar_agents::{DetectedAgent, SlashCommand, Source};
use serde_json::Value as Json;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

const PROJECT_CONFIG: &str = ".codex/config.toml";
const MCP_SERVERS: &str = "mcp_servers";
const STAGED_TOKEN_ENV: &str = "AGENT_HUB_STAGED_MCP_TOKEN";
static CONFIG_EDIT: Mutex<()> = Mutex::new(());

fn codex_home(home: &Path) -> PathBuf {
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
    read_servers(&mut config, &layers);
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

fn read_servers(config: &mut ProjectConfig, layers: &[(Scope, &dyn TableLike)]) {
    let mut servers: Vec<(String, Scope, Vec<&dyn TableLike>)> = Vec::new();
    for &(scope, settings) in layers {
        for (name, server) in table(settings, MCP_SERVERS).into_iter().flat_map(TableLike::iter) {
            let Some(server) = server.as_table_like() else { continue };
            if let Some((_, origin, layers)) = servers.iter_mut().find(|(key, _, _)| key == name) {
                *origin = scope;
                layers.push(server);
            } else {
                servers.push((name.to_owned(), scope, vec![server]));
            }
            // `env` keys are variable names. `env_http_headers` maps header names to variable names.
            let names = table(server, "env")
                .into_iter()
                .flat_map(TableLike::iter)
                .map(|(key, _)| key)
                .chain(
                    table(server, "env_http_headers")
                        .into_iter()
                        .flat_map(TableLike::iter)
                        .filter_map(|(_, item)| item.as_str()),
                )
                .chain(strings(server.get("env_vars")))
                .chain(server.get("bearer_token_env_var").and_then(Item::as_str));
            config.env.extend(names.map(|name| (name.to_owned(), scope)));
        }
    }
    for (name, scope, layers) in servers {
        let field = |key| layers.iter().rev().find_map(|server| server.get(key));
        let transport = layers.iter().rev().find_map(|server| {
            if let Some(command) = server.get("command").and_then(Item::as_str) {
                Some(Transport::Stdio {
                    command: command.to_owned(),
                    args: strings(field("args")).map(str::to_owned).collect(),
                })
            } else {
                server.get("url").and_then(Item::as_str).map(|url| Transport::Remote { url: url.to_owned() })
            }
        });
        if let Some(transport) = transport {
            let enabled = field("enabled").and_then(Item::as_bool).unwrap_or(true);
            config.mcp_servers.push(ConfiguredServer { name, scope, transport, enabled });
        }
    }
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

pub fn set_server_enabled(project: &Path, home: &Path, server: &ConfiguredServer, enabled: bool) -> Result<()> {
    set_enabled(project, &codex_home(home), server, enabled)
}

fn set_enabled(project: &Path, codex: &Path, server: &ConfiguredServer, enabled: bool) -> Result<()> {
    let path = match server.scope {
        Scope::User => codex.join("config.toml"),
        Scope::Project => project.join(PROJECT_CONFIG),
        Scope::Local => bail!("Codex has no private per-project MCP configuration."),
    };
    edit_document(&path, |document| {
        let Some(entry) = document
            .get_mut(MCP_SERVERS)
            .and_then(Item::as_table_like_mut)
            .and_then(|servers| servers.get_mut(&server.name))
            .and_then(Item::as_table_like_mut)
        else {
            bail!("MCP server '{}' is missing from {}.", server.name, path.display());
        };
        let mut replacement = Value::from(enabled);
        if let Some(existing) = entry.get("enabled").and_then(Item::as_value) {
            *replacement.decor_mut() = existing.decor().clone();
        }
        if let Some(existing) = entry.get_mut("enabled") {
            *existing = Item::Value(replacement);
        } else {
            entry.insert("enabled", Item::Value(replacement));
        }
        Ok(())
    })
}

fn edit_document(path: &Path, edit: impl FnOnce(&mut DocumentMut) -> Result<()>) -> Result<()> {
    let _guard = CONFIG_EDIT.lock().unwrap();
    // Preserve a config symlink by replacing its destination.
    let resolved = fs::canonicalize(path);
    let path = resolved.as_deref().unwrap_or(path);
    let mut document = read_document(path)?;
    edit(&mut document)?;
    let dir = path.parent().context("Codex configuration has no parent directory")?;
    fs::create_dir_all(dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(document.to_string().as_bytes())?;
    if let Ok(metadata) = fs::metadata(path) {
        temporary.as_file().set_permissions(metadata.permissions())?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).with_context(|| format!("Couldn't update {}", path.display()))?;
    Ok(())
}

fn add_args(server: &NewServer) -> Vec<String> {
    let mut args = vec!["mcp".to_owned(), "add".to_owned(), server.name.clone()];
    match &server.transport {
        Transport::Stdio { command, args: rest } => {
            args.extend(["--".to_owned(), command.clone()]);
            args.extend(rest.iter().cloned());
        }
        Transport::Remote { url } => args.extend(["--url".to_owned(), url.clone()]),
    }
    args
}

pub fn add_mcp_server(agent: &DetectedAgent, project: &Path, server: &NewServer) -> Result<()> {
    if server.name.is_empty() || server.name.starts_with('-') {
        bail!("Enter a Codex MCP server name that doesn't start with a dash.");
    }
    let mut command = Command::new(&agent.path);
    match server.scope {
        Scope::User => {
            command.args(add_args(server)).current_dir(project);
            run_mcp(&mut command, Duration::from_secs(300), "MCP server addition")
        }
        Scope::Project => {
            // The CLI only writes its global config. Have it generate the entry in an isolated
            // home, then transfer just that entry to the shared project config.
            let staging = tempfile::tempdir()?;
            command.env("CODEX_HOME", staging.path()).current_dir(staging.path()).args(add_args(server));
            let remote = matches!(server.transport, Transport::Remote { .. });
            if remote {
                // Skip the CLI's automatic OAuth flow while using the temporary home.
                // Sign-in uses the real home after the server is in the project config.
                command.args(["--bearer-token-env-var", STAGED_TOKEN_ENV]).env_remove(STAGED_TOKEN_ENV);
            }
            run_mcp(&mut command, Duration::from_secs(30), "MCP server addition")?;
            let generated = read_document(&staging.path().join("config.toml"))?;
            let mut entry = table(generated.as_table(), MCP_SERVERS)
                .and_then(|servers| servers.get(&server.name))
                .cloned()
                .context("Codex didn't write the MCP server")?;
            if remote {
                let entry = entry.as_table_like_mut().context("Codex didn't write an MCP server table")?;
                entry.remove("bearer_token_env_var");
            }
            insert_project_server(project, &server.name, entry)
        }
        Scope::Local => bail!("Codex has no private per-project MCP configuration. Choose Project or User."),
    }
}

fn insert_project_server(project: &Path, name: &str, entry: Item) -> Result<()> {
    edit_document(&project.join(PROJECT_CONFIG), |document| {
        let servers = document.as_table_mut().entry(MCP_SERVERS).or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        });
        let servers = servers.as_table_like_mut().context("Codex mcp_servers must be a table")?;
        servers.insert(name, entry);
        Ok(())
    })
}

pub fn sign_in_mcp(agent: &DetectedAgent, project: &Path, name: &str) -> Result<()> {
    let mut help = Command::new(&agent.path);
    help.args(["mcp", "login", "--help"]).current_dir(project);
    if run_mcp(&mut help, Duration::from_secs(5), "Codex MCP login availability check").is_err() {
        bail!("This Codex CLI doesn't support MCP sign-in with `codex mcp login`.");
    }
    let mut command = Command::new(&agent.path);
    command.args(["mcp", "login", "--", name]).current_dir(project);
    run_mcp(&mut command, Duration::from_secs(300), "MCP sign-in")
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
        assert_eq!(
            env,
            [
                ("CATALOG_HEADER", Scope::User),
                ("CATALOG_TOKEN", Scope::User),
                ("INDEXER_CONFIG", Scope::User),
                ("INDEXER_HOME", Scope::User),
                ("PROJECT_FLAG", Scope::Project),
                ("USER_FLAG", Scope::User),
            ]
        );
        assert!(!serde_json::to_string(&config).unwrap().contains("fake-"));
        let servers: Vec<_> =
            config.mcp_servers.iter().map(|server| (server.name.as_str(), server.scope, server.enabled)).collect();
        assert_eq!(
            servers,
            [
                ("indexer", Scope::User, true),
                ("catalog", Scope::Project, false),
                ("worksheet", Scope::Project, false),
                ("reader", Scope::Project, true),
            ]
        );
        assert_eq!(
            config.mcp_servers[0].transport,
            Transport::Stdio {
                command: "/opt/example/bin/indexer".into(),
                args: vec!["--read-only".into(), "two words".into()],
            }
        );
        assert_eq!(
            config.mcp_servers[1].transport,
            Transport::Remote { url: "https://catalog.example.invalid/mcp".into() }
        );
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
    fn toggles_each_origin_and_keeps_comments_and_order() {
        let (_dir, home, project) = fixture();
        let codex = home.join(".codex");
        let user_path = codex.join("config.toml");
        let project_path = project.join(PROJECT_CONFIG);
        let user_before = fs::read_to_string(&user_path).unwrap();
        let project_before = fs::read_to_string(&project_path).unwrap();
        let config = read_project(&project, &home, &codex);
        let server = |name| config.mcp_servers.iter().find(|server| server.name == name).unwrap();
        set_enabled(&project, &codex, server("indexer"), false).unwrap();
        set_enabled(&project, &codex, server("worksheet"), true).unwrap();
        assert_eq!(fs::read_to_string(&user_path).unwrap(), user_before.replace("enabled = true", "enabled = false"));
        assert_eq!(
            fs::read_to_string(&project_path).unwrap(),
            project_before.replace(
                "enabled = false # Keep the trailing project comment.",
                "enabled = true # Keep the trailing project comment.",
            )
        );
        let changed = read_project(&project, &home, &codex);
        assert!(!changed.mcp_servers[0].enabled && changed.mcp_servers[2].enabled);
        set_enabled(&project, &codex, server("indexer"), true).unwrap();
        set_enabled(&project, &codex, server("worksheet"), false).unwrap();
        assert_eq!(fs::read_to_string(user_path).unwrap(), user_before);
        assert_eq!(fs::read_to_string(project_path).unwrap(), project_before);
        set_enabled(&project, &codex, server("reader"), false).unwrap();
        assert!(!read_project(&project, &home, &codex).mcp_servers[3].enabled);
    }

    #[test]
    fn missing_or_broken_config_keeps_readable_settings() {
        let (_dir, home, project) = fixture();
        let codex = home.join(".codex");
        assert_eq!(read_project(&project, &home, &home.join("missing")).env, [("PROJECT_FLAG".into(), Scope::Project)]);
        fs::write(project.join(PROJECT_CONFIG), "this isn't TOML").unwrap();
        let config = read_project(&project, &home, &codex);
        assert_eq!(config.model, Some(("quartz-small (reasoning effort high)".into(), Scope::User)));
        assert_eq!(config.mcp_servers.len(), 2);
        assert_eq!(config.hooks.len(), 2);
    }

    #[test]
    fn uses_codex_cli_arguments_and_inserts_only_the_generated_server() {
        let (_dir, home, project) = fixture();
        let mut server = NewServer {
            name: "sample".into(),
            scope: Scope::Project,
            transport: Transport::Remote { url: "https://sample.example.invalid/mcp".into() },
        };
        assert_eq!(add_args(&server), ["mcp", "add", "sample", "--url", "https://sample.example.invalid/mcp"]);
        server.transport =
            Transport::Stdio { command: "/opt/example/bin/sample".into(), args: vec!["two words".into()] };
        assert_eq!(add_args(&server), ["mcp", "add", "sample", "--", "/opt/example/bin/sample", "two words"]);

        let generated: DocumentMut =
            "[mcp_servers.sample]\ncommand = \"/opt/example/bin/sample\"\nargs = [\"two words\"]\n".parse().unwrap();
        let entry = table(generated.as_table(), MCP_SERVERS).unwrap().get(&server.name).unwrap().clone();
        insert_project_server(&project, &server.name, entry).unwrap();
        let codex = home.join(".codex");
        let config = read_project(&project, &home, &codex);
        let sample = config.mcp_servers.iter().find(|server| server.name == "sample").unwrap();
        assert_eq!(sample.transport, server.transport);
        assert!(!fs::read_to_string(codex.join("config.toml")).unwrap().contains("sample"));
        assert!(
            fs::read_to_string(project.join(PROJECT_CONFIG))
                .unwrap()
                .contains("# Preserve this comment between servers.")
        );
    }
}
