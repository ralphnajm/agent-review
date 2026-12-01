use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::{CommandError, CommandRunner};

pub(crate) struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn gh(&self, project: &Path, args: &[&str]) -> Result<Vec<u8>, CommandError> {
        run("gh", args, Some(project), in_container(), Command::output)
    }

    fn download_avatar(&self, url: &str) -> Option<Vec<u8>> {
        run(
            "curl",
            &[
                "-q",
                "--fail",
                "--silent",
                "--location",
                "--max-redirs",
                "3",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-time",
                "8",
                "--max-filesize",
                "1048576",
                "--",
                url,
            ],
            None,
            in_container(),
            Command::output,
        )
        .ok()
    }
}

fn in_container() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/run/.toolboxenv").exists() || Path::new("/.flatpak-info").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn run(
    program: &str,
    args: &[&str],
    project: Option<&Path>,
    container: bool,
    mut execute: impl FnMut(&mut Command) -> io::Result<Output>,
) -> Result<Vec<u8>, CommandError> {
    let mut local = Command::new(program);
    if let Some(project) = project.filter(|project| project.is_dir()) {
        local.current_dir(project);
    }
    let local = checked_output(program, args, &mut local, false, &mut execute);
    if !container || !matches!(local, Err(CommandError::NotFound | CommandError::NotSignedIn)) {
        return local;
    }

    let mut result = local;
    for launcher in ["flatpak-spawn", "host-spawn", "distrobox-host-exec"] {
        let mut host = Command::new(launcher);
        if launcher == "flatpak-spawn" {
            host.args(["--host", "--directory=/"]);
            if program == "gh" {
                host.args(["--env=GH_PROMPT_DISABLED=1", "--env=GH_NO_UPDATE_NOTIFIER=1"]);
            }
        }
        // The API calls specify the GitHub host and repository. No project
        // directory needs to be shared with the host for them to work.
        match checked_output(program, args, host.arg(program), true, &mut execute) {
            Err(CommandError::NotFound) => {}
            Err(CommandError::NotSignedIn) => result = Err(CommandError::NotSignedIn),
            other => return other,
        }
    }
    result
}

fn checked_output(
    program: &str,
    args: &[&str],
    command: &mut Command,
    host: bool,
    execute: &mut impl FnMut(&mut Command) -> io::Result<Output>,
) -> Result<Vec<u8>, CommandError> {
    command.args(args).stdin(Stdio::null()).env("LC_ALL", "C");
    if program == "gh" {
        command.env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1");
    }
    let output = execute(command).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound { CommandError::NotFound } else { CommandError::Failed }
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A launcher can exit successfully enough to return an exit status even
    // when it could not start the host command.
    if host
        && (stderr.starts_with("Portal call failed:")
            || stderr.starts_with("Can't find bus:")
            || stderr.contains("No such file or directory")
            || output.status.code() == Some(127))
    {
        return Err(CommandError::NotFound);
    }
    if program == "gh" {
        if output.status.code() == Some(4) || stderr.contains("(HTTP 401)") {
            return Err(CommandError::NotSignedIn);
        }
        // GraphQL can return usable data alongside field errors.
        if args.get(1) == Some(&"graphql") && !output.stdout.is_empty() {
            return Ok(output.stdout);
        }
    }
    Err(CommandError::Failed)
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;

    fn reply(code: i32, stdout: &[u8], stderr: &[u8]) -> Output {
        Output { status: ExitStatus::from_raw(code << 8), stdout: stdout.to_vec(), stderr: stderr.to_vec() }
    }

    #[test]
    fn local_gh_takes_precedence_and_no_host_commands_run_outside_a_container() {
        let args = ["api", "user", "--hostname", "github.com"];
        assert_eq!(
            run("gh", &args, None, true, |command| {
                assert_eq!(command.get_program(), "gh");
                Ok(reply(0, b"local", b""))
            }),
            Ok(b"local".to_vec())
        );
        assert_eq!(
            run("gh", &args, None, false, |command| {
                assert_eq!(command.get_program(), "gh");
                Err(io::ErrorKind::NotFound.into())
            }),
            Err(CommandError::NotFound)
        );
    }

    #[test]
    fn host_gh_serves_every_endpoint_when_local_gh_is_missing_or_signed_out() {
        for endpoint in ["user", "graphql", "repos/acme/demo/commits"] {
            for missing in [true, false] {
                let result = run("gh", &["api", endpoint, "--hostname", "github.com"], None, true, |command| {
                    if command.get_program() == "gh" {
                        return if missing { Err(io::ErrorKind::NotFound.into()) } else { Ok(reply(4, b"", b"")) };
                    }
                    assert_eq!(command.get_program(), "flatpak-spawn");
                    assert_eq!(
                        command.get_args().collect::<Vec<_>>(),
                        [
                            "--host",
                            "--directory=/",
                            "--env=GH_PROMPT_DISABLED=1",
                            "--env=GH_NO_UPDATE_NOTIFIER=1",
                            "gh",
                            "api",
                            endpoint,
                            "--hostname",
                            "github.com",
                        ]
                    );
                    Ok(reply(0, b"host", b""))
                });
                assert_eq!(result, Ok(b"host".to_vec()));
            }
        }
    }

    #[test]
    fn missing_curl_uses_the_next_available_host_launcher() {
        let mut calls = Vec::new();
        let url = "https://avatars.githubusercontent.com/u/42?s=64";
        assert_eq!(
            run("curl", &["--", url], None, true, |command| {
                let program = command.get_program().to_string_lossy().into_owned();
                calls.push(program.clone());
                match program.as_str() {
                    "flatpak-spawn" => Ok(reply(1, b"", b"Portal call failed: Failed to start command")),
                    "distrobox-host-exec" => {
                        assert_eq!(command.get_args().collect::<Vec<_>>(), ["curl", "--", url]);
                        Ok(reply(0, b"avatar", b""))
                    }
                    _ => Err(io::ErrorKind::NotFound.into()),
                }
            }),
            Ok(b"avatar".to_vec())
        );
        assert_eq!(calls, ["curl", "flatpak-spawn", "host-spawn", "distrobox-host-exec"]);
    }
}
