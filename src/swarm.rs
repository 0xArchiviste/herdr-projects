//! Admission for the w1 worker. Only a checked Git commit and the task brief
//! are shipped. The worker receives neither the home checkout nor its config.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::herdr::Herdr;
use crate::paths::Ctx;
use crate::project::{self, Project, Settings};
use crate::remote;
use crate::runner::{Cmd, Runner};
use crate::thread::{self, Kind, Status};
use crate::threads::{self, StartArgs, ThreadProfile};

pub const WORKER: &str = "w1";
const DEFAULT_SLOTS: usize = 4;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default, Deserialize)]
#[serde(default)]
struct Fleet {
    swarm: Swarm,
    projects: BTreeMap<String, ProjectPolicy>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Swarm {
    workers: BTreeMap<String, Worker>,
    excluded_projects: BTreeSet<String>,
}

#[derive(Deserialize)]
#[serde(default)]
struct Worker {
    slots: usize,
    /// Project slug -> its checkout there, or a list of checkouts for a
    /// project with several repositories (matched by folder name).
    repos: BTreeMap<String, Repos>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum Repos {
    One(String),
    Many(Vec<String>),
}

impl Repos {
    fn paths(&self) -> &[String] {
        match self {
            Repos::One(path) => std::slice::from_ref(path),
            Repos::Many(paths) => paths,
        }
    }
}

/// The worker checkout for `requested` (a home repo, or a worker path
/// itself): the one with its folder name. A single configured checkout is
/// returned as is; `matching_repo` then checks the folder name.
fn worker_repo(repos: &Repos, requested: &str) -> Result<String> {
    let paths = repos.paths();
    if let [only] = paths {
        return Ok(only.clone());
    }
    let name = Path::new(requested).file_name();
    let mut found = paths
        .iter()
        .filter(|path| path.as_str() == requested || Path::new(path).file_name() == name);
    let path = found
        .next()
        .context("there is no worker checkout for this repository")?;
    if found.next().is_some() {
        bail!("several worker checkouts match this repository");
    }
    Ok(path.clone())
}

impl Default for Worker {
    fn default() -> Self {
        Self {
            slots: DEFAULT_SLOTS,
            repos: BTreeMap::new(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProjectPolicy {
    trading_keys: bool,
    offload: String,
    /// Home repo folder name -> exact repo-relative paths the history audit
    /// lets through for that repository only (a user's ruling, e.g. dcya).
    audit_allow: BTreeMap<String, Vec<String>>,
}

pub struct Placement {
    pub repo: String,
    pub commit: String,
    pub origin: String,
    pub profile: ThreadProfile,
}

/// Serialize capacity checks and reservations across projects under this root.
pub fn lock(root: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".swarm.lock"))?;
    file.lock()?;
    Ok(file)
}

pub fn prepare(
    ctx: &Ctx,
    project: &Project,
    settings: &Settings,
    herdr: &Herdr<'_>,
    args: &StartArgs,
    explicit: bool,
) -> Result<Placement> {
    let path = args
        .fleet_config
        .clone()
        .unwrap_or_else(|| ctx.config_dir.join("fleet.toml"));
    let config = fs::read_to_string(&path).context("fleet.toml is unavailable")?;
    let fleet: Fleet = toml::from_str(&config).context("fleet.toml could not be read")?;
    let policy = fleet.projects.get(&project.slug);
    if policy.is_some_and(|p| p.trading_keys) {
        bail!("{} is a trading-key project", project.slug);
    }
    if policy.is_some_and(|p| p.offload == "never")
        || (!explicit && fleet.swarm.excluded_projects.contains(&project.slug))
    {
        bail!("{} is excluded from {WORKER}", project.slug);
    }
    if !explicit && let Some(word) = brief_keyword(&format!("{}\n{}", args.title, args.task)) {
        bail!("warning: task brief mentions {word:?}");
    }
    if contains_secret_text(&args.title) || contains_secret_text(&args.task) {
        bail!("task brief appears to contain a credential");
    }

    let worker = fleet
        .swarm
        .workers
        .get(WORKER)
        .context("w1 is not configured in fleet.toml")?;
    if !explicit {
        let used = slots_used(&ctx.root);
        if used >= worker.slots {
            bail!("{WORKER} has no free slots ({used}/{})", worker.slots);
        }
    }
    let repos = worker
        .repos
        .get(&project.slug)
        .context("there is no worker checkout configured for this project")?;
    let requested_repo = args
        .repo
        .as_deref()
        .context("a worker thread needs --repo")?;
    let repo = &worker_repo(repos, requested_repo)?;
    if !matches!(args.kind, None | Some(Kind::Worktree)) {
        bail!("only worktree threads run on {WORKER}");
    }
    let home = matching_repo(settings, requested_repo, repo)?;
    herdr
        .on_machine(WORKER)
        .pane_list()
        .map_err(|_| anyhow::anyhow!("{WORKER} is unreachable"))?;
    let target = remote::ssh_target(ctx.runner, &ctx.env.herdr_bin(), &ctx.config_dir, WORKER)?;
    let local_profile = if explicit {
        None
    } else {
        Some(threads::thread_profile(
            ctx,
            project,
            "",
            args.profile.as_deref(),
        )?)
    };
    // The project's own profile on the worker too: an explicit --machine w1
    // without --profile takes the project's thread_profile, never the
    // worker's default.
    let requested = args
        .profile
        .as_deref()
        .or(local_profile.as_ref().map(|profile| profile.name.as_str()))
        .or(Some(settings.thread_profile.as_str()));
    let profile = threads::thread_profile(ctx, project, WORKER, requested).map_err(|_| {
        anyhow::anyhow!(
            "profile {} is unavailable on {WORKER}",
            requested.unwrap_or("(worker default)")
        )
    })?;
    if local_profile.is_some_and(|local| local.name != profile.name || local.agent != profile.agent)
    {
        bail!(
            "profile {} resolves to a different agent on {WORKER}",
            profile.name
        );
    }
    check_harness(ctx.runner, &target, &profile)?;
    let folder = Path::new(&home)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let allow = policy
        .and_then(|p| p.audit_allow.get(&folder))
        .cloned()
        .unwrap_or_default();
    let (commit, origin) = publish(
        ctx.runner,
        &home,
        &target,
        repo,
        args.base.as_deref(),
        &allow,
    )
    .context("repository cannot be published")?;
    Ok(Placement {
        repo: repo.clone(),
        commit,
        origin,
        profile,
    })
}

fn slots_used(root: &Path) -> usize {
    project::list_slugs(root)
        .into_iter()
        .filter_map(|slug| Project::load(root, &slug).ok())
        .flat_map(|project| thread::list(&project))
        .filter(|t| {
            t.machine == WORKER
                && (matches!(t.status, Status::Open | Status::Starting)
                    || (t.status == Status::Failed && !t.pane_id.is_empty()))
        })
        .count()
}

pub fn matching_repo(settings: &Settings, requested: &str, worker_repo: &str) -> Result<String> {
    let requested_home = fs::canonicalize(requested).ok();
    let worker_name = Path::new(worker_repo).file_name();
    let mut matches = settings
        .repos
        .iter()
        .filter(|r| r.machine.is_none())
        .filter_map(|r| fs::canonicalize(&r.path).ok())
        .filter(|path| {
            if requested == worker_repo {
                path.file_name() == worker_name
            } else {
                requested_home.as_ref() == Some(path) && path.file_name() == worker_name
            }
        });
    let path = matches
        .next()
        .context("worker checkout does not match a listed home repository")?;
    if matches.next().is_some() {
        bail!("worker checkout matches multiple home repositories");
    }
    Ok(path.to_string_lossy().into_owned())
}

fn brief_keyword(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .find(|word| {
            matches!(
                word.as_str(),
                "key"
                    | "keys"
                    | "wallet"
                    | "wallets"
                    | "password"
                    | "passwords"
                    | "mainnet"
                    | "trading"
            )
        })
}

fn contains_secret_text(text: &str) -> bool {
    text.lines()
        .any(|line| line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----"))
}

fn secret_path(path: &str) -> bool {
    path.to_ascii_lowercase().split('/').any(|part| {
        part.starts_with(".env")
            || part.starts_with("id_")
            || part.contains("credentials")
            || part.ends_with(".key")
            || part.ends_with(".pem")
            || part.ends_with(".p12")
            || part.ends_with(".pfx")
            || part.ends_with(".keystore")
            || matches!(
                part,
                ".ssh"
                    | ".gnupg"
                    | ".aws"
                    | ".kube"
                    | ".netrc"
                    | ".npmrc"
                    | ".git-credentials"
                    | "secrets"
                    | "secret"
                    | "wallet.json"
                    | "keystore"
            )
    })
}

fn git(runner: &dyn Runner, repo: &str, args: &[&str]) -> Result<String> {
    let out = runner.run(
        &Cmd::new("git", GIT_TIMEOUT)
            .args([
                "-C",
                repo,
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "push.pushOption=",
            ])
            .args(args.iter().copied())
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env(
                "GIT_SSH_COMMAND",
                "ssh -o BatchMode=yes -o ConnectTimeout=5 -o ForwardAgent=no",
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .own_group(),
    )?;
    if !out.success() {
        // A Git failure can include a remote URL with an embedded token.
        bail!("git {} failed", args[0]);
    }
    Ok(out.stdout)
}

/// Refuses a commit whose history ever held a secret-looking path, except
/// the exact repo-relative paths in `allow`.
fn audit(runner: &dyn Runner, repo: &str, commit: &str, allow: &[String]) -> Result<()> {
    let paths = git(
        runner,
        repo,
        &[
            "log",
            "--full-history",
            "--root",
            "-m",
            "--no-renames",
            "--format=",
            "--name-only",
            "-z",
            commit,
            "--",
        ],
    )?;
    let blocked: BTreeSet<_> = paths
        .split('\0')
        .map(|path| path.trim_start_matches('\n'))
        .filter(|path| secret_path(path) && !allow.iter().any(|a| a == path))
        .collect();
    if !blocked.is_empty() {
        let names: Vec<_> = blocked
            .into_iter()
            .map(|path| format!("{path:?}"))
            .collect();
        bail!(
            "skipped Git transfer because of blocked paths: {}",
            names.join(", ")
        );
    }
    Ok(())
}

fn publish(
    runner: &dyn Runner,
    home: &str,
    target: &str,
    repo: &str,
    base: Option<&str>,
    allow: &[String],
) -> Result<(String, String)> {
    // Git's SCP-like URL parser must only see a validated SSH host and an
    // absolute checkout path. No remote URL from the project is sent to w1.
    if !target
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "@._-".contains(c))
        || !remote::is_plain(target)
        || !repo.starts_with('/')
        || !remote::is_plain(repo)
    {
        bail!("invalid SSH target or worker checkout path");
    }
    let check = format!(
        "cd {} && git worktree list --porcelain >/dev/null && test \"$(git config --get core.bare)\" = false",
        remote::quote(repo)
    );
    if !remote::ssh(runner, target, &check, None, remote::SSH_TIMEOUT)?.success() {
        bail!("the configured worker checkout is unavailable");
    }
    if git(runner, home, &["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
        bail!("cannot audit history from a shallow home clone");
    }
    // A repository with no origin publishes its local main (or master); the
    // worker sees it as origin/<branch> all the same, and its branches come
    // home by fetch, not by PR.
    let origin = git(runner, home, &["remote", "get-url", "origin"]).ok();
    let (branch, source) = match &origin {
        Some(_) => {
            let default = git(runner, home, &["symbolic-ref", "refs/remotes/origin/HEAD"])?;
            let branch = default
                .trim()
                .strip_prefix("refs/remotes/origin/")
                .context("home checkout has no origin default branch")?
                .to_string();
            let source = format!("refs/remotes/origin/{branch}");
            (branch, source)
        }
        None => {
            let branch = ["main", "master"]
                .into_iter()
                .find(|b| {
                    git(
                        runner,
                        home,
                        &[
                            "rev-parse",
                            "--verify",
                            &format!("refs/heads/{b}^{{commit}}"),
                        ],
                    )
                    .is_ok()
                })
                .context("home checkout has no origin and no main or master branch")?;
            (branch.to_string(), format!("refs/heads/{branch}"))
        }
    };
    let default = format!("refs/remotes/origin/{branch}");
    if base.is_some_and(|base| base != format!("origin/{branch}")) {
        bail!("only origin/{branch} can be published for a worker thread");
    }
    if origin.is_some() {
        git(
            runner,
            home,
            &[
                "fetch",
                "--no-tags",
                "origin",
                &format!("refs/heads/{branch}:{default}"),
            ],
        )?;
    }
    let commit = git(
        runner,
        home,
        &["rev-parse", "--verify", &format!("{source}^{{commit}}")],
    )?;
    let commit = commit.trim();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("could not pin the default branch commit");
    }
    audit(runner, home, commit, allow)?;
    git(
        runner,
        home,
        &[
            "push",
            "--quiet",
            "--no-follow-tags",
            &format!("{target}:{repo}"),
            &format!("{commit}:{default}"),
        ],
    )?;
    Ok((
        commit.to_string(),
        origin.map(|o| o.trim().to_string()).unwrap_or_default(),
    ))
}

fn check_harness(runner: &dyn Runner, target: &str, profile: &ThreadProfile) -> Result<()> {
    let probe = match profile.agent.as_str() {
        "opencode" => format!(
            "command -v opencode >/dev/null && herdr-projects profile list --names | grep -Fx -- {}",
            remote::quote(&profile.name)
        ),
        "claude" => "claude auth status".into(),
        "codex" => "codex login status".into(),
        // herdr-dsh checks that dsh runs; the profile's own key travels with
        // the worker's OpenCode provider table.
        "dsh" => format!(
            "command -v herdr-dsh >/dev/null && herdr-dsh --check >/dev/null && herdr-projects profile list --names | grep -Fx -- {}",
            remote::quote(&profile.name)
        ),
        _ => bail!("profile {} uses an unsupported worker agent", profile.name),
    };
    let out = remote::ssh(
        runner,
        target,
        &format!("{}\n{probe}", remote::HP_PATH),
        None,
        remote::SSH_TIMEOUT,
    )?;
    if !out.success() {
        bail!(
            "profile {} is unavailable on {WORKER}: {} is missing or not signed in",
            profile.name,
            profile.agent
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_whole_words_in_task_and_title() {
        for word in [
            "key",
            "KEYS",
            "wallet",
            "wallets",
            "password",
            "passwords",
            "mainnet",
            "trading",
        ] {
            assert_eq!(
                brief_keyword(&format!("check {word}.")),
                Some(word.to_ascii_lowercase())
            );
        }
        assert_eq!(
            brief_keyword("delivery, monkey tests and living docs"),
            None
        );
        // "live" alone (the live Dash, a live preview) no longer blocks.
        assert_eq!(brief_keyword("check the live Dash and go live"), None);
        assert_eq!(brief_keyword("live trading"), Some("trading".into()));
    }

    #[test]
    fn refuses_common_secret_paths_at_any_depth() {
        for path in [
            "app/.ENV.local",
            ".env",
            "nested/foo.KEY",
            "foo/credentials.json",
            "mcp.key",
            "dir/id_ed25519",
            ".ssh/config",
            "tls/cert.p12",
            "dir/secrets/token",
            ".netrc",
            "wallet.json",
        ] {
            assert!(secret_path(path), "{path}");
        }
        for path in [
            "README.md",
            "internal/keys.rs",
            "testdata/env/example.txt",
            "identifiers.go",
        ] {
            assert!(!secret_path(path), "{path}");
        }
    }

    #[test]
    fn audit_refuses_even_secret_paths_deleted_from_the_tip() {
        use std::process::Command;
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.path().join("README.md"), "synthetic").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-qm", "clean"]);
        let runner = crate::runner::RealRunner;
        std::fs::write(repo.path().join(".env"), "synthetic").unwrap();
        assert!(audit(&runner, repo.path().to_str().unwrap(), "HEAD", &[]).is_ok());
        git(&["add", ".env"]);
        git(&["commit", "-qm", "tracked"]);
        git(&["rm", "-q", ".env"]);
        git(&["commit", "-qm", "deleted"]);
        let err = audit(&runner, repo.path().to_str().unwrap(), "HEAD", &[]).unwrap_err();
        assert!(err.to_string().contains(".env"), "{err:#}");
    }

    #[test]
    fn an_allowlist_lets_through_only_its_exact_paths() {
        // Failure modes: a listed name passes at another depth; one listed
        // path lets the rest through; a path is matched by prefix or case.
        use std::process::Command;
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(repo.path().join("certs/old")).unwrap();
        std::fs::write(repo.path().join("certs/app.pem"), "synthetic").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "one"]);
        let runner = crate::runner::RealRunner;
        let dir = repo.path().to_str().unwrap();
        let allow = vec!["certs/app.pem".to_string()];
        assert!(audit(&runner, dir, "HEAD", &allow).is_ok());
        assert!(audit(&runner, dir, "HEAD", &["certs/APP.pem".to_string()]).is_err());
        assert!(audit(&runner, dir, "HEAD", &["certs".to_string()]).is_err());
        std::fs::write(repo.path().join("certs/old/app.pem"), "synthetic").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "two"]);
        let err = audit(&runner, dir, "HEAD", &allow).unwrap_err();
        assert!(err.to_string().contains("certs/old/app.pem"), "{err:#}");
        assert!(!err.to_string().contains("\"certs/app.pem\""), "{err:#}");
    }

    #[test]
    fn worker_repos_take_one_path_or_a_list() {
        let fleet: Fleet = toml::from_str(
            "[swarm.workers.w1.repos]\none = '/w/one'\nmany = ['/w/a/inbox', '/w/a/suite']\n\n[projects.many.audit_allow]\nsuite = ['k.pem']\n",
        )
        .unwrap();
        let w = &fleet.swarm.workers["w1"];
        assert_eq!(w.repos["one"].paths(), ["/w/one"]);
        assert_eq!(w.repos["many"].paths(), ["/w/a/inbox", "/w/a/suite"]);
        assert_eq!(fleet.projects["many"].audit_allow["suite"], ["k.pem"]);
        assert_eq!(
            worker_repo(&w.repos["many"], "/home/x/suite").unwrap(),
            "/w/a/suite"
        );
        assert_eq!(
            worker_repo(&w.repos["many"], "/w/a/inbox").unwrap(),
            "/w/a/inbox"
        );
        assert!(worker_repo(&w.repos["many"], "/home/x/other").is_err());
        assert_eq!(
            worker_repo(&w.repos["one"], "/anything/else").unwrap(),
            "/w/one"
        );
    }
}
