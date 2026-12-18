//! The worker side of home's grant broker (herdr-dash `grants.go`): a thread
//! on a swarm worker asks home for a file or a named credential.
//!
//! The thread writes `requests/<id>.json` under
//! `~/.herdr-grants/<slug>-<tid>/`. Home reads it over ssh, decides by fixed
//! rules (or asks the user), writes `decisions/<id>.json` and, on a grant,
//! the content under `files/<id>/` (folders 0700, files 0600). Nothing here
//! talks to home: home pulls. Which thread asks is the folder the request
//! sits in, and home checks that against its own thread record.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Overrides `~/.herdr-grants` (tests).
pub const DIR_ENV: &str = "HERDR_GRANTS_DIR";
const POLL: Duration = Duration::from_millis(500);

pub const GRANTED: i32 = 0;
pub const REFUSED: i32 = 1;
pub const PENDING: i32 = 3;

/// This thread, as its brief's folder names it.
#[derive(Debug, PartialEq)]
pub struct ThreadDir {
    pub name: String,
    pub slug: String,
    pub id: String,
}

/// Splits `<slug>-<tid>` (tid = `t-` and digits), as home does.
pub fn parse_dir(name: &str) -> Option<(String, String)> {
    let at = name.rfind("-t-")?;
    let (slug, id) = (&name[..at], &name[at + 1..]);
    let digits = &id[2..];
    let slug_ok = !slug.is_empty()
        && slug.len() <= 64
        && slug
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    let id_ok = (1..=6).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit());
    (slug_ok && id_ok).then(|| (slug.to_string(), id.to_string()))
}

/// Finds the thread from `cwd`: the nearest folder upward with exactly one
/// `.herdr-project/<slug>-<tid>/brief.md`.
pub fn find_thread(cwd: &Path) -> Result<ThreadDir> {
    for dir in cwd.ancestors() {
        let hp = dir.join(".herdr-project");
        let Ok(entries) = fs::read_dir(&hp) else {
            continue;
        };
        let mut found: Vec<ThreadDir> = entries
            .flatten()
            .filter(|e| e.path().join("brief.md").is_file())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                parse_dir(&name).map(|(slug, id)| ThreadDir { name, slug, id })
            })
            .collect();
        match found.len() {
            0 => continue,
            1 => return Ok(found.remove(0)),
            _ => bail!(
                "{} holds more than one thread brief; run this from your own thread's worktree",
                hp.display()
            ),
        }
    }
    bail!(
        "no thread brief (.herdr-project/<slug>-<id>/brief.md) above {}; `grant` is for a thread on a worker, run from its worktree",
        cwd.display()
    )
}

/// `$HERDR_GRANTS_DIR`, else `~/.herdr-grants`.
pub fn root() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(DIR_ENV).filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".herdr-grants"))
}

/// A request id: 10 lowercase hex characters (home accepts [a-z0-9]{8,32}).
pub fn new_id() -> String {
    let mut bytes = [0u8; 5];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    if !random {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mixed = nanos ^ (u128::from(std::process::id()) << 64);
        bytes.copy_from_slice(&mixed.to_le_bytes()[..5]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn valid_id(id: &str) -> bool {
    (8..=32).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

fn valid_credential(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("could not create {}", path.display()))
}

/// Writes the request (a temporary file, then a rename, so home never reads
/// half of one) and returns its id.
pub fn write_request(
    root: &Path,
    thread: &ThreadDir,
    kind: &str,
    name: &str,
    reason: &str,
) -> Result<String> {
    match kind {
        "file" => {
            if !(name.starts_with('/') || name.starts_with("~/")) {
                bail!("give the file's absolute path on home (or ~/…): {name}");
            }
        }
        "credential" => {
            if !valid_credential(name) {
                bail!("a credential name is A-Z a-z 0-9 . _ - only: {name}");
            }
        }
        other => bail!("kind is file or credential, not {other}"),
    }
    if reason.trim().is_empty() {
        bail!("--reason is required: home and the user read it");
    }
    let dir = root.join(&thread.name).join("requests");
    private_dir(root)?;
    private_dir(&dir)?;
    let id = new_id();
    let created = jiff::Timestamp::now().to_string();
    let body = serde_json::json!({
        "v": 1,
        "id": id,
        "kind": kind,
        "name": name,
        "reason": reason.trim(),
        "project": thread.slug,
        "thread": thread.id,
        "created": created,
    });
    let tmp = dir.join(format!(".{id}.tmp"));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(body.to_string().as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, dir.join(format!("{id}.json")))?;
    Ok(id)
}

/// Home's answer (decisions/<id>.json).
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Decision {
    pub status: String,
    pub rule: String,
    pub message: String,
    pub file: String,
    pub expires: String,
    pub ask_until: String,
}

pub fn read_decision(root: &Path, thread: &ThreadDir, id: &str) -> Option<Decision> {
    let path = root
        .join(&thread.name)
        .join("decisions")
        .join(format!("{id}.json"));
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// What `grant` prints and exits with.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Waits up to `wait` for a final answer and says what it is.
pub fn await_decision(root: &Path, thread: &ThreadDir, id: &str, wait: Duration) -> Outcome {
    let start = Instant::now();
    let mut said_pending = String::new();
    loop {
        let decision = read_decision(root, thread, id);
        match decision.as_ref().map(|d| d.status.as_str()) {
            Some("granted") => {
                let d = decision.unwrap();
                // The decision names a path under this thread's folder;
                // nothing else is ever printed as the granted file.
                let rel = Path::new(&d.file);
                let safe = !d.file.is_empty()
                    && rel.is_relative()
                    && rel
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)));
                if !safe {
                    return Outcome {
                        code: REFUSED,
                        stdout: String::new(),
                        stderr: format!("request {id}: home's answer names no usable file"),
                    };
                }
                let path = root.join(&thread.name).join(rel);
                return Outcome {
                    code: GRANTED,
                    stdout: format!("{}\n", path.display()),
                    stderr: format!(
                        "granted ({}): readable only by you{}. Do not copy it into the repository, the report or the library.",
                        d.rule,
                        if d.expires.is_empty() {
                            String::new()
                        } else {
                            format!(", removed at {}", d.expires)
                        }
                    ),
                };
            }
            Some("pending") => {
                let d = decision.unwrap();
                if said_pending.is_empty() {
                    said_pending = format!("request {id} waits for the user ({})", d.message);
                }
            }
            Some(status) => {
                let d = decision.as_ref().unwrap();
                return Outcome {
                    code: REFUSED,
                    stdout: String::new(),
                    stderr: format!("{status} ({}): {}", d.rule, d.message),
                };
            }
            None => {}
        }
        if start.elapsed() >= wait {
            let why = if said_pending.is_empty() {
                format!("home has not answered request {id} yet")
            } else {
                said_pending
            };
            return Outcome {
                code: PENDING,
                stdout: format!("{id}\n"),
                stderr: format!(
                    "{why}. Carry on with other work and check later: herdr-projects grant status {id}"
                ),
            };
        }
        std::thread::sleep(
            POLL.min(
                wait.saturating_sub(start.elapsed())
                    .max(Duration::from_millis(10)),
            ),
        );
    }
}

fn finish(out: Outcome) -> Result<()> {
    print!("{}", out.stdout);
    if !out.stderr.is_empty() {
        eprintln!("{}", out.stderr);
    }
    std::io::stdout().flush().ok();
    if out.code != 0 {
        std::process::exit(out.code);
    }
    Ok(())
}

pub fn request(kind: &str, name: &str, reason: &str, wait: u64) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let thread = find_thread(&cwd)?;
    let root = root()?;
    let id = write_request(&root, &thread, kind, name, reason)?;
    eprintln!("asked home for {kind} {name} (request {id})");
    finish(await_decision(
        &root,
        &thread,
        &id,
        Duration::from_secs(wait),
    ))
}

pub fn status(id: &str, wait: u64) -> Result<()> {
    if !valid_id(id) {
        bail!("not a request id: {id}");
    }
    let cwd = std::env::current_dir()?;
    let thread = find_thread(&cwd)?;
    let root = root()?;
    if !root
        .join(&thread.name)
        .join("requests")
        .join(format!("{id}.json"))
        .is_file()
    {
        bail!("this thread made no request {id}");
    }
    finish(await_decision(
        &root,
        &thread,
        id,
        Duration::from_secs(wait),
    ))
}

#[cfg(test)]
mod tests {
    // Ways the worker side could fail, written before it:
    //  1. it files a request under another thread (a parent's brief, two
    //     briefs side by side, a folder name that is not <slug>-<tid>);
    //  2. home reads half a request, or another user can read it;
    //  3. an id home refuses, or a kind or name home would refuse anyway,
    //     is sent instead of failing here;
    //  4. it reports a grant for a pending or refused answer, or the exit
    //     code does not tell them apart;
    //  5. a decision naming a path outside the thread's folder is printed as
    //     the granted file.
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn thread_tree() -> (tempfile::TempDir, PathBuf, ThreadDir) {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir_all(wt.join(".herdr-project/alpha-x-t-0042/library")).unwrap();
        fs::write(wt.join(".herdr-project/alpha-x-t-0042/brief.md"), "brief").unwrap();
        fs::create_dir_all(wt.join("src/deep")).unwrap();
        let t = find_thread(&wt.join("src/deep")).unwrap();
        (tmp, wt, t)
    }

    #[test]
    fn finds_its_own_thread_from_any_subfolder() {
        let (_tmp, wt, t) = thread_tree();
        assert_eq!(
            t,
            ThreadDir {
                name: "alpha-x-t-0042".into(),
                slug: "alpha-x".into(),
                id: "t-0042".into()
            }
        );
        // Two briefs side by side: ambiguous, refused.
        fs::create_dir_all(wt.join(".herdr-project/beta-t-0001")).unwrap();
        fs::write(wt.join(".herdr-project/beta-t-0001/brief.md"), "b").unwrap();
        assert!(find_thread(&wt).is_err());
        // No brief anywhere above.
        let other = tempfile::tempdir().unwrap();
        assert!(find_thread(other.path()).is_err());
    }

    #[test]
    fn folder_names_split_like_home() {
        assert_eq!(
            parse_dir("herdr-dash-t-0136"),
            Some(("herdr-dash".into(), "t-0136".into()))
        );
        for bad in [
            "alpha",
            "-t-0001",
            "alpha-t-",
            "alpha-t-12x",
            "../x-t-0001",
            "a b-t-0001",
            "alpha-t-1234567",
        ] {
            assert_eq!(parse_dir(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_request_is_whole_private_and_names_its_thread() {
        let (tmp, _wt, t) = thread_tree();
        let root = tmp.path().join("grants");
        let id = write_request(&root, &t, "credential", "gh", "push the branch").unwrap();
        assert!(valid_id(&id), "{id}");
        let dir = root.join("alpha-x-t-0042/requests");
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            names,
            vec![std::ffi::OsString::from(format!("{id}.json"))],
            "a temporary file was left"
        );
        let body: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dir.join(format!("{id}.json"))).unwrap())
                .unwrap();
        assert_eq!(body["v"], 1);
        assert_eq!(body["id"], id.as_str());
        assert_eq!(body["kind"], "credential");
        assert_eq!(body["project"], "alpha-x");
        assert_eq!(body["thread"], "t-0042");
        for p in [root.clone(), dir.clone()] {
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o700,
                "{}",
                p.display()
            );
        }
        assert_eq!(
            fs::metadata(dir.join(format!("{id}.json")))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_ne!(new_id(), new_id());
    }

    #[test]
    fn requests_home_would_refuse_fail_here() {
        let (tmp, _wt, t) = thread_tree();
        let root = tmp.path().join("grants");
        assert!(write_request(&root, &t, "exec", "x", "r").is_err());
        assert!(write_request(&root, &t, "file", "relative/path", "r").is_err());
        assert!(write_request(&root, &t, "credential", "g/h", "r").is_err());
        assert!(write_request(&root, &t, "credential", "gh", "  ").is_err());
        assert!(write_request(&root, &t, "file", "~/data/x.csv", "fixture").is_ok());
    }

    fn decide(root: &Path, t: &ThreadDir, id: &str, body: &str) {
        let d = root.join(&t.name).join("decisions");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("{id}.json")), body).unwrap();
    }

    #[test]
    fn answers_map_to_exit_codes() {
        let (tmp, _wt, t) = thread_tree();
        let root = tmp.path().join("grants");
        let none = await_decision(&root, &t, "aaaa1111", Duration::ZERO);
        assert_eq!(none.code, PENDING);
        assert_eq!(none.stdout, "aaaa1111\n");

        decide(
            &root,
            &t,
            "bbbb2222",
            r#"{"v":1,"status":"pending","rule":"ask_credentials","message":"the user decides"}"#,
        );
        let pending = await_decision(&root, &t, "bbbb2222", Duration::from_millis(600));
        assert_eq!(pending.code, PENDING);
        assert!(
            pending.stderr.contains("waits for the user"),
            "{}",
            pending.stderr
        );

        decide(
            &root,
            &t,
            "cccc3333",
            r#"{"v":1,"status":"refused","rule":"outside","message":"not under a root"}"#,
        );
        let refused = await_decision(&root, &t, "cccc3333", Duration::from_secs(5));
        assert_eq!(refused.code, REFUSED);
        assert!(refused.stderr.contains("outside"));

        decide(
            &root,
            &t,
            "dddd4444",
            r#"{"v":1,"status":"granted","rule":"files","file":"files/dddd4444/x.csv","expires":"2026-12-18T20:00:00Z"}"#,
        );
        let granted = await_decision(&root, &t, "dddd4444", Duration::from_secs(5));
        assert_eq!(granted.code, GRANTED);
        assert_eq!(
            granted.stdout,
            format!(
                "{}\n",
                root.join("alpha-x-t-0042/files/dddd4444/x.csv").display()
            )
        );

        decide(
            &root,
            &t,
            "eeee5555",
            r#"{"v":1,"status":"expired","rule":"ttl","message":"removed"}"#,
        );
        assert_eq!(
            await_decision(&root, &t, "eeee5555", Duration::ZERO).code,
            REFUSED
        );
    }

    #[test]
    fn a_granted_path_outside_the_thread_folder_is_never_printed() {
        let (tmp, _wt, t) = thread_tree();
        let root = tmp.path().join("grants");
        for (id, file) in [
            ("ffff0001", "../../etc/passwd"),
            ("ffff0002", "/etc/passwd"),
            ("ffff0003", ""),
        ] {
            decide(
                &root,
                &t,
                id,
                &format!(r#"{{"status":"granted","rule":"files","file":"{file}"}}"#),
            );
            let out = await_decision(&root, &t, id, Duration::ZERO);
            assert_eq!(out.code, REFUSED, "{file}");
            assert!(out.stdout.is_empty());
        }
    }
}
