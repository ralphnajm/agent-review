use std::io::Cursor;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

type GhReply = dyn Fn(&[&str]) -> Option<Value> + Send + Sync;

#[derive(Clone)]
struct Fake {
    calls: Arc<Calls>,
    reply: Arc<GhReply>,
    avatar: Option<Vec<u8>>,
    failure: CommandError,
}

#[derive(Default)]
struct Calls {
    gh: Mutex<Vec<Vec<String>>>,
    avatars: Mutex<Vec<String>>,
}

impl Fake {
    fn new(reply: impl Fn(&[&str]) -> Option<Value> + Send + Sync + 'static) -> Self {
        Self { calls: Arc::default(), reply: Arc::new(reply), avatar: None, failure: CommandError::Failed }
    }

    fn with_avatar(mut self) -> Self {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(96, 96).write_to(&mut bytes, image::ImageFormat::Jpeg).unwrap();
        self.avatar = Some(bytes.into_inner());
        self
    }
}

impl CommandRunner for Fake {
    fn gh(&self, _project_dir: &Path, args: &[&str]) -> Result<Vec<u8>, CommandError> {
        self.calls.gh.lock().unwrap().push(args.iter().map(|arg| (*arg).to_owned()).collect());
        serde_json::to_vec(&(self.reply)(args).ok_or(self.failure)?).map_err(|_| CommandError::Failed)
    }

    fn download_avatar(&self, url: &str) -> Option<Vec<u8>> {
        self.calls.avatars.lock().unwrap().push(url.to_owned());
        self.avatar.clone()
    }
}

fn run_git(project: &Path, args: &[&str]) {
    let output = Command::new("git").arg("-C").arg(project).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn repo(name: &str, email: &str, remote: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init", "--quiet"]);
    run_git(dir.path(), &["config", "--local", "user.name", name]);
    run_git(dir.path(), &["config", "--local", "user.email", email]);
    run_git(dir.path(), &["remote", "add", "origin", remote]);
    dir
}

fn finish<T>(lookup: Lookup<T>) -> T {
    let mut profile = lookup.initial;
    while let Ok(update) = lookup.updates.recv_blocking() {
        profile = update;
    }
    profile
}

fn author(sha: &str, name: &str, email: &str) -> CommitAuthor {
    CommitAuthor { sha: sha.to_owned(), name: name.to_owned(), email: email.to_owned() }
}

fn age_record(path: &Path) {
    let mut entry: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(entry["version"], 1);
    entry["saved_at"] = json!(SystemTime::UNIX_EPOCH);
    std::fs::write(path, serde_json::to_vec(&entry).unwrap()).unwrap();
}

fn user(login: &str, name: Option<&str>, avatar_url: Option<&str>) -> Value {
    json!({ "login": login, "name": name, "avatar_url": avatar_url })
}

#[test]
fn operator_publishes_git_identity_while_gh_is_busy_and_caches_image() {
    let first = repo("Git Name", "git@example.test", "https://github.com/acme/demo.git");
    let second = repo("Another Name", "another@example.test", "https://git.example.test/acme/demo");
    let no_name = repo("", "", "https://github.com/acme/demo.git");
    let cache = tempfile::tempdir().unwrap();
    let (release, gh_gate) = mpsc::channel();
    let gh_gate = Mutex::new(gh_gate);
    let fake = Fake::new(move |args| {
        assert_eq!(args, ["api", "user", "--hostname", "github.com"]);
        gh_gate.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        Some(user("OctoCat", Some("GitHub Name"), Some("https://avatars.githubusercontent.com/u/42?v=4&s=200")))
    })
    .with_avatar();
    let profiles = Profiles::with_runner(cache.path(), fake.clone());

    let lookup = profiles.operator(first.path());
    assert!(matches!(lookup.initial.avatar, Avatar::Initials { .. }));
    let git = lookup.updates.recv_blocking().unwrap();
    assert_eq!(git.name, "Git Name");
    assert_eq!(git.email.as_deref(), Some("git@example.test"));
    assert_eq!(git.github_login, None);
    release.send(()).unwrap();
    let resolved = finish(lookup);
    let png = cache.path().join("avatars/octocat.png");
    assert_eq!(resolved.github_login.as_deref(), Some("octocat"));
    assert_eq!(resolved.github_status, GithubStatus::SignedIn);
    assert_eq!(resolved.avatar, Avatar::Image(png.clone()));
    assert_eq!(image::open(&png).unwrap().width(), 64);
    assert_eq!(fake.calls.avatars.lock().unwrap().as_slice(), ["https://avatars.githubusercontent.com/u/42?v=4&s=64"]);
    assert_eq!(profiles.operator(first.path()).initial, resolved);
    let another = finish(profiles.operator(second.path()));
    assert_eq!(another.name, "Another Name");
    assert_eq!(another.email.as_deref(), Some("another@example.test"));
    assert_eq!(another.avatar, resolved.avatar);
    let github_name = finish(profiles.operator(no_name.path()));
    assert_eq!(github_name.name, "GitHub Name");
    assert_eq!(github_name.email, None);
    assert_eq!(fake.calls.gh.lock().unwrap().len(), 1);
}

#[test]
fn operator_distinguishes_missing_cli_signed_out_and_unavailable() {
    let project = repo("Git Name", "git@example.test", "https://github.com/acme/demo.git");
    for (failure, status) in [
        (CommandError::NotFound, GithubStatus::CliNotFound),
        (CommandError::NotSignedIn, GithubStatus::NotSignedIn),
        (CommandError::Failed, GithubStatus::Unavailable),
    ] {
        let cache = tempfile::tempdir().unwrap();
        let fake = Fake { failure, ..Fake::new(|_| None) };
        let profiles = Profiles::with_runner(cache.path(), fake.clone());
        let lookup = profiles.operator(project.path());
        assert_eq!(lookup.initial.github_status, GithubStatus::Checking);
        let resolved = finish(lookup);
        assert_eq!(resolved.github_status, status);
        assert_eq!(resolved.github_login, None);
        assert!(fake.calls.avatars.lock().unwrap().is_empty());
    }
}

#[test]
fn refresh_rechecks_a_fresh_account_and_retries_a_failed_avatar() {
    let project = repo("Git Name", "git@example.test", "https://github.com/acme/demo.git");
    let cache = tempfile::tempdir().unwrap();
    let fake = Fake::new(|_| Some(user("octocat", None, Some("https://avatars.githubusercontent.com/u/42"))));
    let profiles = Profiles::with_runner(cache.path(), fake.clone());
    let initial = finish(profiles.operator(project.path()));
    assert_eq!(initial.github_status, GithubStatus::SignedIn);
    assert!(matches!(initial.avatar, Avatar::Initials { .. }));

    let recovered = Profiles::with_runner(cache.path(), fake.clone().with_avatar());
    let refreshed = finish(recovered.refresh_operator(project.path()));
    assert_eq!(refreshed.github_status, GithubStatus::SignedIn);
    assert_eq!(refreshed.avatar, Avatar::Image(cache.path().join("avatars/octocat.png")));
    assert_eq!(fake.calls.gh.lock().unwrap().len(), 2);
    assert_eq!(fake.calls.avatars.lock().unwrap().len(), 2);
}

#[test]
fn stale_operator_and_avatar_survive_an_offline_restart() {
    let project = repo("Git Name", "git@example.test", "https://github.com/acme/demo.git");
    let cache = tempfile::tempdir().unwrap();
    let fake =
        Fake::new(|_| Some(user("octocat", None, Some("https://avatars.githubusercontent.com/u/42")))).with_avatar();
    let online = Profiles::with_runner(cache.path(), fake);
    let original = finish(online.operator(project.path()));
    age_record(&cache.path().join("operator.json"));
    let Avatar::Image(path) = &original.avatar else { panic!("expected downloaded image") };
    std::fs::File::options().write(true).open(path).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    let offline_fake = Fake::new(|_| None);
    let offline = Profiles::with_runner(cache.path(), offline_fake.clone());
    assert_eq!(finish(offline.operator(project.path())), original);
    assert_eq!(offline_fake.calls.gh.lock().unwrap().len(), 1);
    assert_eq!(offline_fake.calls.avatars.lock().unwrap().len(), 1);
}

#[test]
fn batches_unique_commits_and_preserves_input_order_and_noreply_logins() {
    let project = repo("Git Name", "git@example.test", "git@github.com:Acme/DEMO.git");
    let cache = tempfile::tempdir().unwrap();
    let fake = Fake::new(|args| {
        assert!(args[5].contains(r#"repository(owner: "acme", name: "demo")"#));
        assert_eq!(args[5].matches("object(expression:").count(), 2);
        assert!(args[5].contains(r#"c0: object(expression: "aaaa")"#));
        assert!(args[5].contains(r#"c1: object(expression: "bbbb")"#));
        Some(json!({"data": {"repository": {
            "c0": {"author": {"user": {"login": "Ada", "avatarUrl": "https://avatars.githubusercontent.com/u/10?s=64"}}},
            "c1": {"author": {"user": null}}
        }}}))
    }).with_avatar();
    let authors = [
        author("XX", "Build Bot", "12345+Build[bot]@users.noreply.github.com"),
        author("bbbb", "Other Person", "other@example.test"),
        author("aaaa", "Ada Commit", "ada@example.test"),
        author("bbbb", "Original Other", "other@example.test"),
        author("cccc", "Legacy", "legacy@users.noreply.github.com"),
    ];
    let profiles = Profiles::with_runner(cache.path(), fake.clone());
    let out = finish(profiles.resolve_authors(project.path(), &authors));
    assert_eq!(
        out.iter().map(|p| p.github_login.as_deref()).collect::<Vec<_>>(),
        [Some("build[bot]"), None, Some("ada"), None, Some("legacy")]
    );
    assert_eq!(out[2].name, "Ada Commit");
    assert_eq!(out[2].avatar, Avatar::Image(cache.path().join("avatars/ada.png")));
    assert_eq!(out[3].name, "Original Other");
    assert_eq!(fake.calls.gh.lock().unwrap().len(), 1);
    let mut avatar_urls = fake.calls.avatars.lock().unwrap().clone();
    avatar_urls.sort();
    assert_eq!(
        avatar_urls,
        [
            "https://avatars.githubusercontent.com/u/10?s=64",
            "https://avatars.githubusercontent.com/u/12345?s=64",
            "https://github.com/legacy.png?s=64",
        ]
    );

    let offline = Fake::new(|_| None);
    let restarted = Profiles::with_runner(cache.path(), offline.clone());
    assert_eq!(finish(restarted.resolve_authors(project.path(), &authors)), out);
    assert!(offline.calls.gh.lock().unwrap().is_empty());
    assert!(offline.calls.avatars.lock().unwrap().is_empty());
    let repo = github::repository(project.path()).unwrap();
    age_record(&cache.path().join(Cache::commit_path(&repo, "aaaa")));
    assert_eq!(finish(restarted.resolve_authors(project.path(), &authors)), out);
    assert_eq!(offline.calls.gh.lock().unwrap().len(), 1);

    run_git(project.path(), &["remote", "set-url", "origin", "https://github.com.example.test/acme/demo"]);
    let local = finish(restarted.resolve_authors(project.path(), &authors));
    assert!(local.iter().all(|p| p.github_login.is_none() && matches!(p.avatar, Avatar::Initials { .. })));
    assert_eq!(offline.calls.gh.lock().unwrap().len(), 1);
}

#[test]
fn history_batches_have_bounded_size_and_retry_partial_errors() {
    let project = repo("Git Name", "git@example.test", "ssh://git@ssh.github.com:443/acme/demo.git");
    let cache = tempfile::tempdir().unwrap();
    let fake = Fake::new(|args| {
        (args[5].contains(r#"c0: object(expression: "0019")"#)).then(|| {
            json!({
                "data": {"repository": {"c0": {"author": {"user": {"login": "octocat"}}}, "c1": null}},
                "errors": [{"message": "Temporary error", "path": ["repository", "c1"]}]
            })
        })
    });
    let authors: Vec<_> = (0..27).map(|i| author(&format!("{i:04x}"), "Name", "other@example.test")).collect();
    let profiles = Profiles::with_runner(cache.path(), fake.clone());
    let out = finish(profiles.resolve_authors(project.path(), &authors));
    assert_eq!(out[25].github_login.as_deref(), Some("octocat"));
    assert!(matches!(out[25].avatar, Avatar::Initials { .. }));
    assert!(out[26].github_login.is_none());
    let calls = fake.calls.gh.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0][5].matches("object(expression:").count(), 25);
    assert_eq!(calls[1][5].matches("object(expression:").count(), 2);
    drop(calls);

    let retry = Fake::new(|args| {
        assert_eq!(args[5].matches("object(expression:").count(), 1);
        assert!(args[5].contains(r#"c0: object(expression: "001a")"#));
        None
    });
    let online = Profiles::with_runner(cache.path(), retry.clone());
    assert_eq!(finish(online.resolve_authors(project.path(), &authors[25..])), out[25..]);
    assert_eq!(retry.calls.gh.lock().unwrap().len(), 1);
}

#[test]
fn initials_use_git_name_and_stable_email_color_for_non_github_remotes() {
    let project = repo("Git Name", "git@example.test", "https://gitlab.example.test/acme/demo");
    let cache = tempfile::tempdir().unwrap();
    let fake = Fake::new(|_| None);
    let profiles = Profiles::with_runner(cache.path(), fake.clone());
    let authors = [
        author("aaaa", "Éva von Berg", "a@Example.test"),
        author("bbbb", "Eva Doe", "a@example.test"),
        author("cccc", "Jane Doe", "123+jane@users.noreply.github.com"),
    ];
    let out = finish(profiles.resolve_authors(project.path(), &authors));
    let Avatar::Initials { text, color_index } = &out[0].avatar else { panic!("expected initials") };
    assert_eq!(text, "ÉB");
    assert!(*color_index < 12);
    assert_eq!(out[1].avatar, Avatar::Initials { text: "ED".to_owned(), color_index: *color_index });
    assert_eq!(out[2].github_login, None);
    assert!(fake.calls.gh.lock().unwrap().is_empty());
    assert!(fake.calls.avatars.lock().unwrap().is_empty());
}
