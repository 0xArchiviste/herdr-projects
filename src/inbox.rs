//! Inbox items: events the ticker leaves for the coordinator, and notes people
//! drop into the folder by hand.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::project::{self, Project};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub created: String,
    pub summary: String,
    /// What happened, in a few words this binary chose ("merged", "blocked on
    /// a prompt"). The nudge line is built from subjects and events only, never
    /// from summaries, which may quote text from reports or GitHub.
    pub event: String,
    /// Empty except for `routine` items, and for notes, where it is the start
    /// of the file for the popup. `context` never prints a note's body.
    #[serde(skip)]
    pub body: String,
    /// Where to read a note, on one line. Empty for items with a header.
    #[serde(skip)]
    pub path: String,
}

/// The kind of a Markdown file without a usable item header.
const NOTE: &str = "note";
/// How much of a note is read, for its summary and the popup.
const NOTE_HEAD: u64 = 16 * 1024;
const NOTE_SUMMARY_CHARS: usize = 120;

fn inbox_dir(project: &Project) -> PathBuf {
    project.dir().join("inbox")
}

fn parse(text: &str) -> Option<Item> {
    let rest = text.strip_prefix("+++\n")?;
    let (front, body) = rest
        .split_once("\n+++\n")
        .or_else(|| Some((rest.strip_suffix("\n+++")?, "")))?;
    let mut item: Item = toml::from_str(front).ok()?;
    item.body = body.trim_matches('\n').to_string();
    Some(item)
}

/// File-name-safe form of a subject (a thread id, routine name, machine label).
pub fn safe_subject(subject: &str) -> String {
    let cleaned: String = subject
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "item".to_string()
    } else {
        cleaned
    }
}

/// Writes one item. The id is `<UTC timestamp>-<kind>-<subject>-<n>`, where
/// `<n>` is a counter allocated under the project lock, so two events in one
/// tick never share a name. `event` is a fixed phrase from this binary. `body`
/// is empty except for `routine` items.
pub fn write(
    project: &Project,
    kind: &str,
    subject: &str,
    event: &str,
    summary: &str,
    body: &str,
) -> Result<String> {
    let _lock = project.lock()?;
    let counter_path = project.state_dir().join("inbox-counter.json");
    let n: u64 = project::read_json::<u64>(&counter_path).unwrap_or(0) + 1;
    project::write_json(&counter_path, &n)?;
    let stamp = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    let id = format!("{stamp}-{kind}-{}-{n}", safe_subject(subject));
    let item = Item {
        id: id.clone(),
        kind: kind.to_string(),
        subject: subject.to_string(),
        created: project::now(),
        // One line, no control characters: summaries are printed in the digest.
        summary: summary
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        event: event.to_string(),
        body: String::new(),
        path: String::new(),
    };
    let mut text = format!("+++\n{}+++\n", toml::to_string(&item)?);
    if !body.is_empty() {
        text.push('\n');
        text.push_str(body.trim_end());
        text.push('\n');
    }
    project::write_atomic(
        &inbox_dir(project).join(format!("{id}.md")),
        text.as_bytes(),
    )?;
    Ok(id)
}

/// Deletes handled items older than `days`.
pub fn prune_done(project: &Project, days: u64) {
    let Ok(entries) = std::fs::read_dir(inbox_dir(project).join("done")) else {
        return;
    };
    let limit = std::time::Duration::from_secs(days * 24 * 3600);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Characters that could break a line or reorder and hide text on it.
fn is_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// Outside text on one line: no control or invisible characters, single spaces.
fn one_line(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| if is_unsafe(c) { ' ' } else { c })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first heading, else the first line with text, cut to a short summary.
fn note_summary(text: &str) -> String {
    let heading = text.lines().map(str::trim_start).find_map(|line| {
        let title = line.trim_start_matches('#');
        let level = line.len() - title.len();
        ((1..=6).contains(&level) && title.starts_with([' ', '\t'])).then(|| one_line(title))
    });
    let line = heading
        .filter(|h| !h.is_empty())
        .or_else(|| {
            text.lines()
                .map(one_line)
                .find(|l| l.chars().any(char::is_alphanumeric))
        })
        .unwrap_or_else(|| "(no text)".to_string());
    if line.chars().count() > NOTE_SUMMARY_CHARS {
        let cut: String = line.chars().take(NOTE_SUMMARY_CHARS).collect();
        format!("{}…", cut.trim_end())
    } else {
        line
    }
}

/// A note's id: its file name without `.md` when that is a valid id, else a
/// safe name with a hash of the real one, which `done` maps back to the file.
fn note_id(name: &OsStr) -> String {
    if let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".md"))
        && !stem.starts_with('-') // would read as an option of `inbox done`
        && validate_id(stem).is_ok()
    {
        return stem.to_string();
    }
    let stem = Path::new(name).file_stem().unwrap_or(name);
    let hash = crate::thread::sha256_hex(name.as_encoded_bytes());
    format!(
        "{NOTE}-{}-{}",
        safe_subject(&stem.to_string_lossy()),
        &hash[..12]
    )
}

fn note(path: &Path, name: &OsStr, created: jiff::Timestamp, text: Result<String, &str>) -> Item {
    let stem = Path::new(name).file_stem().unwrap_or(name);
    // A name that would break the line is printed escaped.
    let shown = match path.to_str() {
        Some(p) if !p.contains(is_unsafe) => p.to_string(),
        _ => format!("{path:?}"),
    };
    let (summary, body) = match text {
        Ok(text) => (
            note_summary(&text),
            text.chars()
                .filter(|c| *c == '\n' || !is_unsafe(*c))
                .collect(),
        ),
        Err(why) => (format!("({why})"), String::new()),
    };
    Item {
        id: note_id(name),
        kind: NOTE.to_string(),
        subject: one_line(&stem.to_string_lossy()),
        created: created
            .round(jiff::Unit::Second)
            .unwrap_or(created)
            .to_string(),
        summary,
        event: "new note".to_string(),
        body,
        path: shown,
    }
}

/// The start of the file, or all of it when it opens like an item.
fn read_item_text(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    (&mut file).take(NOTE_HEAD).read_to_end(&mut bytes)?;
    if bytes.starts_with(b"+++\n") {
        file.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

/// One file of the inbox, with the time it sorts by. `None` for what is not an
/// item: other file types, folders, and hidden files, which is what every
/// writer of items stages them as before the rename.
fn load(entry: &std::fs::DirEntry) -> Option<(jiff::Timestamp, Item)> {
    let name = entry.file_name();
    let bytes = name.as_encoded_bytes();
    if bytes.starts_with(b".") || !bytes.to_ascii_lowercase().ends_with(b".md") {
        return None;
    }
    let path = entry.path();
    // Of the link itself, not of what it points to.
    let meta = entry.metadata().ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| jiff::Timestamp::try_from(t).ok())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    if meta.is_symlink() {
        let why = "a symbolic link; it was not followed";
        return Some((modified, note(&path, &name, modified, Err(why))));
    }
    if !meta.is_file() {
        return None;
    }
    let bytes = match read_item_text(&path) {
        Ok(bytes) => bytes,
        // Marked done since the folder was listed.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            let why = "the file could not be read";
            return Some((modified, note(&path, &name, modified, Err(why))));
        }
    };
    // An item names its own file. One that does not could never be marked done
    // (or would move another item), so its file is a note.
    if let Some(item) = std::str::from_utf8(&bytes).ok().and_then(parse)
        && name.to_str() == Some(&format!("{}.md", item.id))
        && validate_id(&item.id).is_ok()
    {
        return Some((id_time(&item.id).unwrap_or(modified), item));
    }
    let head = &bytes[..bytes.len().min(NOTE_HEAD as usize)];
    let text = String::from_utf8_lossy(head).into_owned();
    let mut item = note(&path, &name, modified, Ok(text));
    if bytes.starts_with(b"+++") {
        item.summary = format!("(unusable item header) {}", item.summary);
    }
    Some((modified, item))
}

/// The UTC timestamp the ids of written items start with.
fn id_time(id: &str) -> Option<jiff::Timestamp> {
    jiff::civil::DateTime::strptime("%Y%m%dT%H%M%SZ", id.get(..16)?)
        .ok()?
        .to_zoned(jiff::tz::TimeZone::UTC)
        .ok()
        .map(|z| z.timestamp())
}

/// Unhandled items with their file names, oldest first: by the timestamp the
/// id starts with, or the file's modified time for notes and other ids.
fn entries(project: &Project) -> Vec<(OsString, Item)> {
    let Ok(dir) = std::fs::read_dir(inbox_dir(project)) else {
        return Vec::new();
    };
    let mut found: Vec<(i64, OsString, Item)> = dir
        .flatten()
        .filter_map(|e| load(&e).map(|(at, item)| (at.as_second(), e.file_name(), item)))
        .collect();
    found.sort_by(|a, b| (a.0, &a.2.id).cmp(&(b.0, &b.2.id)));
    found.into_iter().map(|(_, name, i)| (name, i)).collect()
}

/// Unhandled items, oldest first. A Markdown file without a usable header is
/// one too, of kind `note`: someone dropped it there for the coordinator.
pub fn unhandled(project: &Project) -> Vec<Item> {
    entries(project).into_iter().map(|(_, item)| item).collect()
}

pub fn seen(project: &Project) -> BTreeSet<String> {
    project::read_json(&project.state_dir().join("inbox-seen.json")).unwrap_or_default()
}

/// Records that `context` showed these items, so they are not nudged as new;
/// items still unhandled later get a reminder (see `steps::nudge`).
pub fn mark_seen(project: &Project, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let _lock = project.lock()?;
    let mut all = seen(project);
    all.extend(ids.iter().cloned());
    // Ids of items that no longer exist are dropped so the file stays small.
    let live: BTreeSet<String> = unhandled(project).into_iter().map(|i| i.id).collect();
    all.retain(|id| live.contains(id));
    project::write_json(&project.state_dir().join("inbox-seen.json"), &all)
}

/// An item id is also a file name, so it is checked before any path is built.
fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok || id.contains("..") {
        bail!("`{id}` is not an inbox item id");
    }
    Ok(())
}

/// Moves items to `inbox/done/`. Returns how many moved. An id is only ever
/// looked up among the files of the inbox, never made into a path.
pub fn done(project: &Project, ids: &[String], all: bool) -> Result<usize> {
    for id in ids {
        validate_id(id)?;
    }
    let _lock = project.lock()?;
    let mut waiting = entries(project);
    let ids: Vec<String> = if all {
        waiting.iter().map(|(_, i)| i.id.clone()).collect()
    } else {
        ids.to_vec()
    };
    let dir = inbox_dir(project);
    let mut moved = BTreeSet::new();
    let mut count = 0;
    let mut result = Ok(());
    for id in &ids {
        let Some(at) = waiting.iter().position(|(_, i)| i.id == *id) else {
            eprintln!("no unhandled item `{id}`");
            continue;
        };
        let (name, item) = waiting.remove(at);
        let from = dir.join(&name);
        let to = if item.path.is_empty() {
            dir.join("done").join(&name)
        } else {
            keep_from_pruning(&from);
            free_name(&dir.join("done"), &name)
        };
        if let Err(error) = std::fs::rename(&from, to) {
            result = Err(error.into());
            break;
        }
        moved.insert(id.clone());
        count += 1;
    }
    // A note's name can be used again; the next one with it is new.
    let mut seen = seen(project);
    let before = seen.len();
    seen.retain(|id| !moved.contains(id));
    if seen.len() != before {
        project::write_json(&project.state_dir().join("inbox-seen.json"), &seen)?;
    }
    result.map(|()| count)
}

/// Handled items are deleted by age, and a note may have been written long
/// before it was handled: its days in `done/` start now.
fn keep_from_pruning(path: &Path) {
    let regular = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    if regular && let Ok(file) = std::fs::File::open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// `name` in `done`, numbered when an earlier note with that name is there.
fn free_name(done: &Path, name: &OsStr) -> PathBuf {
    let mut to = done.join(name);
    let mut n = 1;
    while std::fs::symlink_metadata(&to).is_ok() {
        n += 1;
        let mut numbered = Path::new(name).file_stem().unwrap_or(name).to_os_string();
        numbered.push(format!("-{n}.md"));
        to = done.join(numbered);
    }
    to
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_item(project: &Project, id: &str, body: &str) {
        let text = format!(
            "+++\nid = \"{id}\"\nkind = \"routine\"\nsubject = \"r\"\ncreated = \"2026-09-17T00:00:00Z\"\nsummary = \"s\"\n+++\n{body}"
        );
        std::fs::write(inbox_dir(project).join(format!("{id}.md")), text).unwrap();
    }

    #[test]
    fn lists_marks_seen_and_moves_to_done() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", "", vec![]).unwrap();
        write_item(&project, "20260917T000002Z-routine-r-2", "\nbody text\n");
        write_item(&project, "20260917T000001Z-routine-r-1", "");
        let items = unhandled(&project);
        assert_eq!(items.len(), 2);
        assert!(items[0].id.ends_with("-1"));
        assert_eq!(items[1].body, "body text");

        mark_seen(&project, &[items[0].id.clone()]).unwrap();
        assert_eq!(seen(&project).len(), 1);

        assert_eq!(done(&project, &[items[0].id.clone()], false).unwrap(), 1);
        assert_eq!(unhandled(&project).len(), 1);
        assert!(
            inbox_dir(&project)
                .join("done")
                .join(format!("{}.md", items[0].id))
                .is_file()
        );
        assert_eq!(done(&project, &[], true).unwrap(), 1);
        assert!(unhandled(&project).is_empty());
    }

    #[test]
    fn two_events_in_one_tick_get_two_items() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", "", vec![]).unwrap();
        let a = write(&project, "thread-state", "t-0001", "idle", "first", "").unwrap();
        let b = write(
            &project,
            "thread-state",
            "t-0001",
            "idle",
            "second\nline",
            "",
        )
        .unwrap();
        assert_ne!(a, b);
        assert!(a.ends_with("-thread-state-t-0001-1"), "{a}");
        assert!(b.ends_with("-thread-state-t-0001-2"), "{b}");
        let items = unhandled(&project);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].summary, "second line");
        assert!(items.iter().all(|i| i.body.is_empty()));
        // A written item can be marked done by its id.
        assert_eq!(done(&project, &[a], false).unwrap(), 1);
    }

    #[test]
    fn routine_items_carry_a_body_and_subjects_are_made_file_safe() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", "", vec![]).unwrap();
        let id = write(
            &project,
            "outage",
            "Elias MacBook/../x",
            "unreachable",
            "down",
            "",
        )
        .unwrap();
        assert!(id.contains("-outage-elias-macbook----x-"), "{id}");
        write(
            &project,
            "routine",
            "nightly",
            "due",
            "due",
            "Check the build.\n\n```\nout\n```",
        )
        .unwrap();
        let routine = unhandled(&project)
            .into_iter()
            .find(|i| i.kind == "routine")
            .unwrap();
        assert!(routine.body.starts_with("Check the build."));
        assert!(routine.body.ends_with("```"));
    }

    fn demo() -> (tempfile::TempDir, Project) {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", "", vec![]).unwrap();
        (root, project)
    }

    fn drop_file(project: &Project, name: impl AsRef<Path>, text: &str) -> PathBuf {
        let path = inbox_dir(project).join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn set_age(path: &Path, days: u64) {
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
        std::fs::File::open(path)
            .unwrap()
            .set_modified(then)
            .unwrap();
    }

    fn done_names(project: &Project) -> BTreeSet<String> {
        std::fs::read_dir(inbox_dir(project).join("done"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// dcya, 20 Dec: a directive dropped into the inbox went unseen for days.
    #[test]
    fn a_hand_dropped_note_is_an_item_until_it_is_done() {
        let (_root, project) = demo();
        let name = "2026-12-20-forbid-torrent-execution";
        let path = drop_file(
            &project,
            format!("{name}.md"),
            "Some preamble\n\n# Never run\ttorrents\u{202e}\u{1b}[31m\n\nDetails.\n",
        );
        let items = unhandled(&project);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!((item.id.as_str(), item.kind.as_str()), (name, "note"));
        assert_eq!(item.summary, "Never run torrents [31m");
        assert_eq!(item.event, "new note");
        assert_eq!(item.path, path.to_str().unwrap());
        assert!(item.body.contains("Details.") && !item.body.contains('\u{1b}'));
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let modified = jiff::Timestamp::try_from(modified).unwrap();
        let created: jiff::Timestamp = item.created.parse().unwrap();
        assert!((created.as_second() - modified.as_second()).abs() <= 1);

        mark_seen(&project, &[name.to_string()]).unwrap();
        assert!(seen(&project).contains(name));
        assert_eq!(done(&project, &[name.to_string()], false).unwrap(), 1);
        assert!(unhandled(&project).is_empty());
        assert_eq!(done_names(&project), [format!("{name}.md")].into());

        // The same name again is a new note, and the handled one is kept.
        assert!(seen(&project).is_empty());
        drop_file(&project, format!("{name}.md"), "second");
        assert_eq!(done(&project, &[], true).unwrap(), 1);
        assert_eq!(
            done_names(&project),
            [format!("{name}.md"), format!("{name}-2.md")].into()
        );
        assert_eq!(
            std::fs::read_to_string(inbox_dir(&project).join(format!("done/{name}-2.md"))).unwrap(),
            "second"
        );
    }

    #[test]
    fn files_with_an_unusable_header_are_notes() {
        let (_root, project) = demo();
        let header = |id: &str| format!("+++\nid = \"{id}\"\nkind = \"pr\"\n+++\n");
        drop_file(&project, "a-broken.md", "+++\nid = oops\n+++\n\n# Title\n");
        drop_file(&project, "b-unclosed.md", "+++\nid = \"b-unclosed\"\n");
        drop_file(&project, "c-no-id.md", "+++\nkind = \"pr\"\n+++\n");
        // Marking this one done by its header's id would move another file.
        drop_file(&project, "d-other.md", &header("a-broken"));
        drop_file(&project, "e-path.md", &header("../../PROJECT"));
        drop_file(&project, "f-empty.md", "");
        std::fs::write(inbox_dir(&project).join("g-latin.md"), b"caf\xe9\n").unwrap();
        let mut items = unhandled(&project);
        items.sort_by(|a, b| a.id.cmp(&b.id));
        assert!(items.iter().all(|i| i.kind == "note"), "{items:?}");
        let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "a-broken",
                "b-unclosed",
                "c-no-id",
                "d-other",
                "e-path",
                "f-empty",
                "g-latin"
            ]
        );
        assert_eq!(items[0].summary, "(unusable item header) Title");
        assert_eq!(items[5].summary, "(no text)");
        assert_eq!(items[6].summary, "caf\u{fffd}");
        assert_eq!(done(&project, &["d-other".into()], false).unwrap(), 1);
        assert!(inbox_dir(&project).join("a-broken.md").is_file());
        assert_eq!(done(&project, &[], true).unwrap(), 6);
        assert!(project.project_md().is_file());
    }

    #[test]
    fn awkward_file_names_get_a_safe_id_that_finds_the_file() {
        use std::os::unix::ffi::OsStrExt;
        let (_root, project) = demo();
        let names: [&[u8]; 6] = [
            b"please read me.md",
            b"-rf.md",
            b"a..b.md",
            b"UPPER.MD",
            b"line\nbreak.md",
            b"\xff\xfe.md",
        ];
        for name in names {
            drop_file(&project, OsStr::from_bytes(name), "# Hello\n");
        }
        let items = unhandled(&project);
        assert_eq!(items.len(), names.len());
        for item in &items {
            validate_id(&item.id).unwrap();
            assert!(item.id.starts_with("note-"), "{}", item.id);
            assert!(!item.path.contains('\n') && !item.subject.contains('\n'));
        }
        let spaced = items.iter().find(|i| i.path.ends_with("read me.md"));
        let id = spaced.unwrap().id.clone();
        assert!(id.starts_with("note-please-read-me-"), "{id}");
        assert_eq!(done(&project, &[id], false).unwrap(), 1);
        assert_eq!(done_names(&project), ["please read me.md".into()].into());
        assert_eq!(done(&project, &[], true).unwrap(), names.len() - 1);
        assert!(unhandled(&project).is_empty());
    }

    #[test]
    fn links_are_listed_but_never_followed() {
        let (root, project) = demo();
        let outside = root.path().join("secret.md");
        std::fs::write(&outside, "# Secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, inbox_dir(&project).join("link.md")).unwrap();
        std::os::unix::fs::symlink("/nowhere", inbox_dir(&project).join("gone.md")).unwrap();
        std::fs::create_dir(inbox_dir(&project).join("folder.md")).unwrap();
        set_age(&outside, 40);
        let before = std::fs::metadata(&outside).unwrap().modified().unwrap();
        let items = unhandled(&project);
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(items.iter().all(|i| i.summary.contains("symbolic link")));
        assert!(items.iter().all(|i| i.body.is_empty()));
        assert_eq!(done(&project, &[], true).unwrap(), 2);
        // The link moved; its target was neither moved nor touched.
        let moved = inbox_dir(&project).join("done/link.md");
        assert!(std::fs::symlink_metadata(moved).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "# Secret\n");
        assert_eq!(
            std::fs::metadata(&outside).unwrap().modified().unwrap(),
            before
        );
    }

    #[test]
    fn notes_sort_by_modified_time_among_items() {
        let (_root, project) = demo();
        write_item(&project, "20260917T000002Z-routine-r-2", "");
        write_item(&project, "20260917T000001Z-routine-r-1", "");
        let days = |at: &str| {
            let at: jiff::Timestamp = at.parse().unwrap();
            (jiff::Timestamp::now().as_second() - at.as_second()) as u64 / 86_400
        };
        let old = drop_file(&project, "zz-old.md", "old");
        set_age(&old, days("2026-09-10T00:00:00Z"));
        drop_file(&project, "00-new.md", "new");
        let ids: Vec<String> = unhandled(&project).into_iter().map(|i| i.id).collect();
        assert_eq!(
            ids,
            [
                "zz-old",
                "20260917T000001Z-routine-r-1",
                "20260917T000002Z-routine-r-2",
                "00-new"
            ]
        );
    }

    /// Every writer stages an item under a hidden name and renames it.
    #[test]
    fn items_being_written_are_not_notes() {
        let (_root, project) = demo();
        for name in [
            ".20260917T000001Z-pr-t-0001-1.md.42.tmp", // project::write_atomic
            ".20260917T000001Z-idle-reaper-t-0001-1.pending", // Herdr Dash
            ".memory-guard-x1y2",                      // Memory Guard
            ".#lock.md",                               // editors
            "notes.txt",
        ] {
            drop_file(&project, name, "+++\nid = \"2026");
        }
        assert!(unhandled(&project).is_empty());
    }

    #[test]
    fn a_note_written_long_ago_is_kept_after_it_is_done() {
        let (_root, project) = demo();
        set_age(&drop_file(&project, "old.md", "old"), 60);
        assert_eq!(done(&project, &["old".into()], false).unwrap(), 1);
        prune_done(&project, 30);
        assert_eq!(done_names(&project), ["old.md".into()].into());
    }

    #[test]
    fn long_text_is_cut_and_a_long_item_is_read_whole() {
        let (_root, project) = demo();
        let id = "20260917T000001Z-routine-r-1";
        write_item(&project, id, &"x".repeat(100_000));
        drop_file(&project, "long.md", &"y".repeat(100_000));
        let items = unhandled(&project);
        assert_eq!(items[0].kind, "routine");
        assert_eq!(items[0].body.len(), 100_000);
        assert_eq!(items[1].body.len() as u64, NOTE_HEAD);
        assert_eq!(items[1].summary.chars().count(), NOTE_SUMMARY_CHARS + 1);
    }

    #[test]
    fn hostile_ids_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let project = project::create(root.path(), "demo", "", vec![]).unwrap();
        for bad in ["../PROJECT", "a/b", "", ".hidden", "x..y"] {
            assert!(done(&project, &[bad.to_string()], false).is_err(), "{bad}");
        }
    }
}
