use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // Resolve the per-worktree HEAD and the shared branch ref through Git.
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for name in ["HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && (name != "packed-refs" || Path::new(&path).exists())
        {
            println!("cargo::rerun-if-changed={path}");
        }
    }

    let revision = git(&["rev-parse", "--short", "HEAD"]).map_or_else(String::new, |sha| format!(" ({sha})"));
    println!("cargo::rustc-env=AGENT_HUB_REVISION={revision}");
}
