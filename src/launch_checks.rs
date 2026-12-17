//! Read-only launch evidence from the machine that runs the harness.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::{Ctx, Env};

pub fn requested_model(kind: &str, args: &[String]) -> String {
    args.iter()
        .enumerate()
        .take_while(|(_, arg)| *arg != "--")
        .filter_map(|(index, arg)| {
            if arg == "--model" || (matches!(kind, "codex" | "opencode") && arg == "-m") {
                args.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix("--model=").or_else(|| {
                    arg.strip_prefix("-m=")
                        .filter(|_| matches!(kind, "codex" | "opencode"))
                })
            }
        })
        .last()
        .unwrap_or_default()
        .to_string()
}

fn merge_config(base: &mut Value, next: Value) {
    match (base, next) {
        (Value::Object(base), Value::Object(next)) => {
            for (key, value) in next {
                merge_config(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, next) => *base = next,
    }
}

pub fn check_opencode(env: &Env, cwd: &Path, model: &str) -> Result<()> {
    let (provider, id) = model
        .split_once('/')
        .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
        .with_context(|| format!("OpenCode model `{model}` must use provider/model"))?;
    let global = env
        .var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| env.home.join(".config"))
        .join("opencode");
    let ancestors: Vec<_> = cwd.ancestors().collect();
    let mut dirs = vec![global];
    if !matches!(
        env.var("OPENCODE_DISABLE_PROJECT_CONFIG"),
        Some("1" | "true")
    ) {
        dirs.extend(ancestors.iter().rev().map(PathBuf::from));
        dirs.extend(ancestors.iter().rev().map(|dir| dir.join(".opencode")));
    }
    dirs.extend(env.var("OPENCODE_CONFIG_DIR").map(PathBuf::from));

    let files = dirs
        .iter()
        .flat_map(|dir| [dir.join("opencode.json"), dir.join("opencode.jsonc")])
        .chain(env.var("OPENCODE_CONFIG").map(PathBuf::from));
    let mut merged = Value::Null;
    for file in files {
        let file = cwd.join(file);
        let text = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
        };
        let config = jsonc_parser::parse_to_serde_value(&text, &Default::default())
            .with_context(|| format!("parse OpenCode config {}", file.display()))?;
        merge_config(&mut merged, config);
    }
    if let Some(text) = env.var("OPENCODE_CONFIG_CONTENT") {
        let config = jsonc_parser::parse_to_serde_value(text, &Default::default())
            .context("parse OPENCODE_CONFIG_CONTENT")?;
        merge_config(&mut merged, config);
    }
    let lists = |key: &str, value: &str| {
        merged[key]
            .as_array()
            .map(|entries| entries.iter().any(|entry| entry.as_str() == Some(value)))
    };
    if lists("disabled_providers", provider) == Some(true)
        || lists("enabled_providers", provider) == Some(false)
    {
        bail!("OpenCode provider `{provider}` is disabled by its configuration");
    }
    let provider_config = &merged["provider"][provider];
    if !provider_config["models"][id].is_object() {
        bail!(
            "OpenCode model `{model}` is missing from the merged global and project configuration"
        );
    }
    let listed = |key: &str| {
        provider_config[key]
            .as_array()
            .map(|models| models.iter().any(|model| model.as_str() == Some(id)))
    };
    if listed("blacklist") == Some(true) || listed("whitelist") == Some(false) {
        bail!("OpenCode model `{model}` is disabled by its provider configuration");
    }
    Ok(())
}

#[derive(Default, Deserialize, Serialize)]
pub struct CodexRollout {
    pub session: String,
    pub model: String,
}

fn sorted_children(dir: &Path, dirs: bool) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|ty| {
                if dirs {
                    ty.is_dir()
                } else {
                    ty.is_file()
                        && entry.file_name().to_str().is_some_and(|name| {
                            name.starts_with("rollout-") && name.ends_with(".jsonl")
                        })
                }
            })
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort_unstable_by(|a, b| b.cmp(a));
    paths
}

pub fn codex_rollout(
    env: &Env,
    cwd: &Path,
    native: &str,
    since: &str,
    read_model: bool,
) -> Option<CodexRollout> {
    let home = env
        .var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| env.home.join(".codex"));
    let since = since.parse::<jiff::Timestamp>().ok();
    let files = sorted_children(&home.join("sessions"), true)
        .into_iter()
        .flat_map(|year| sorted_children(&year, true))
        .flat_map(|month| sorted_children(&month, true))
        .flat_map(|day| sorted_children(&day, false));
    for file in files {
        if !native.is_empty()
            && !file
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.ends_with(native))
        {
            continue;
        }
        if native.is_empty()
            && let Some(since) = since
            && file
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|mtime| {
                    jiff::Timestamp::try_from(mtime).is_ok_and(|mtime| mtime < since)
                })
        {
            continue;
        }
        let Ok(file) = File::open(file) else { continue };
        let mut reader = BufReader::new(file);
        let mut header = String::new();
        if (&mut reader)
            .take(1024 * 1024)
            .read_line(&mut header)
            .is_err()
        {
            continue;
        }
        let Ok(meta) = serde_json::from_str::<Value>(&header) else {
            continue;
        };
        let payload = &meta["payload"];
        let id = payload["session_id"]
            .as_str()
            .or_else(|| payload["id"].as_str());
        let Some(id) = id.filter(|id| !id.is_empty() && (native.is_empty() || *id == native))
        else {
            continue;
        };
        if meta["type"] != "session_meta"
            || payload["cwd"]
                .as_str()
                .is_none_or(|dir| Path::new(dir) != cwd)
            || native.is_empty()
                && (payload["source"].get("subagent").is_some() || payload["source"] == "exec")
            || native.is_empty() && before(&meta, since)
        {
            continue;
        }
        let model = if read_model {
            payload["model"]
                .as_str()
                .filter(|_| !before(&meta, since))
                .map(str::to_owned)
                .or_else(|| rollout_model(&mut reader, since))
                .unwrap_or_default()
        } else {
            String::new()
        };
        return Some(CodexRollout {
            session: id.into(),
            model,
        });
    }
    None
}

fn before(row: &Value, since: Option<jiff::Timestamp>) -> bool {
    let stamp = row["timestamp"]
        .as_str()
        .or_else(|| row["payload"]["timestamp"].as_str())
        .and_then(|stamp| stamp.parse::<jiff::Timestamp>().ok());
    stamp.zip(since).is_some_and(|(stamp, since)| stamp < since)
}

/// For long resumed sessions, check the recent turns without reading the
/// entire transcript. For fresh sessions this reads all records after the header.
fn rollout_model(reader: &mut BufReader<File>, since: Option<jiff::Timestamp>) -> Option<String> {
    const WINDOW: u64 = 2 * 1024 * 1024;
    let offset = reader
        .get_ref()
        .metadata()
        .ok()?
        .len()
        .saturating_sub(WINDOW);
    if offset > reader.stream_position().ok()? {
        reader.seek(SeekFrom::Start(offset)).ok()?;
    }
    reader
        .take(WINDOW)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(|row| row["type"] == "turn_context" && !before(row, since))
        .filter_map(|row| row["payload"]["model"].as_str().map(str::to_owned))
        .last()
}

pub fn codex_footer(screen: &str, cwd: &Path, home: &Path) -> Option<String> {
    let bottom = screen.lines().rev().find(|line| !line.trim().is_empty())?;
    let (settings, dir) = bottom.trim().split_once(" · ")?;
    let home_relative = cwd.strip_prefix(home).ok();
    if Path::new(dir) != cwd
        && dir
            .strip_prefix("~/")
            .zip(home_relative)
            .is_none_or(|(dir, rel)| Path::new(dir) != rel)
        && !(dir == "~" && cwd == home)
    {
        return None;
    }
    settings.split_whitespace().next().map(str::to_owned)
}

/// Run the same read-only checks under the worker's home and configuration.
pub fn worker_check(ctx: &Ctx, target: &str, args: &[&str]) -> Result<String> {
    let args = args
        .iter()
        .map(|arg| crate::remote::quote(arg))
        .collect::<Vec<_>>();
    let script = format!(
        "{}\nherdr-projects check-thread-agent {}",
        crate::remote::HP_PATH,
        args.join(" ")
    );
    let out = crate::remote::ssh(
        ctx.runner,
        target,
        &script,
        None,
        crate::remote::SSH_TIMEOUT,
    )?;
    if !out.success() {
        bail!("{}", out.error_text());
    }
    Ok(out.stdout)
}
