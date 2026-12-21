//! Is an agent's pane showing a trust screen: a "trust this folder?" dialog,
//! a restricted-folder chooser, or a hooks or settings review? Such an answer
//! is saved by the harness for every later session in that folder, so text is
//! never typed into one: a brief or prompt ending in Enter would pick the
//! preselected "trust" option. Herdr does not always report these screens as
//! `blocked` (a new harness screen may read as `idle`), so the screen itself
//! is read right before any prompt is sent.

use crate::prompt_box::{self, Draft};

/// Lines that only a trust screen draws, from the harnesses' own strings.
const PHRASES: &[&str] = &[
    // Claude Code
    "Quick safety check: Is this a project you created or one you trust",
    "Do you trust the files in this folder?",
    "Yes, I trust this folder",
    "Yes, I trust these settings",
    // Codex
    "Trust this folder?",
    "Do you trust the contents of this directory?",
    "Hooks need review",
    "Trust all and continue",
    "Your trust decision will be saved",
    // Gemini CLI and Qwen Code
    "Do you trust this folder?",
    // Cursor
    "Workspace Trust Required",
    // Copilot CLI
    "Confirm folder trust",
    // Antigravity CLI
    "Do you trust the contents of this project?",
];

/// The trust-screen line on `screen` (`agent read --format ansi`), or `None`.
/// A screen whose input box is visible and empty is the agent's prompt, and a
/// phrase on it is only transcript text (an agent quoting a dialog); menus,
/// dialogs and unknown layouts have no empty box.
pub fn detect(kind: &str, screen: &str) -> Option<&'static str> {
    if prompt_box::check(kind, screen) == Draft::Empty {
        return None;
    }
    let plain = plain_text(screen);
    PHRASES
        .iter()
        .copied()
        .find(|phrase| plain.contains(phrase))
}

/// The screen's text with escape sequences dropped and runs of spaces joined,
/// so a phrase drawn with styled or padded words still matches.
fn plain_text(screen: &str) -> String {
    let mut out = String::new();
    let mut chars = screen.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
            continue;
        }
        if ch == '\n' {
            out.push('\n');
        } else if ch.is_whitespace() || ch.is_control() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Antigravity CLI's folder-trust question.
pub const AGY_QUESTION: &str = "Do you trust the contents of this project?";

/// Whether `screen` is exactly agy's folder-trust dialog with its cursor on
/// "Yes, I trust this folder", so Enter trusts the folder (and nothing
/// else): the question, then the selected Yes row, "No, exit" and the
/// dialog's own footer, each on a line of its own.
pub fn agy_trust_ready(screen: &str) -> bool {
    if detect("agy", screen).is_none() {
        return false;
    }
    let plain = plain_text(screen);
    let lines: Vec<&str> = plain
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let Some(question) = lines.iter().position(|l| *l == AGY_QUESTION) else {
        return false;
    };
    lines[question..].windows(3).any(|w| {
        w[0] == "> Yes, I trust this folder"
            && w[1] == "No, exit"
            && w[2].contains("Navigate · enter Confirm")
    })
}

/// In yolo mode, a launch answers agy's trust screen itself: presses Enter
/// in `pane` when it shows exactly that dialog with Yes selected
/// (`agy_trust_ready`). Returns whether it pressed. Other kinds and other
/// screens are left alone.
pub fn accept_agy(
    herdr: &crate::herdr::Herdr,
    pane: &str,
    kind: &str,
) -> Result<bool, crate::herdr::HerdrError> {
    if kind != "agy" || !agy_trust_ready(&herdr.agent_screen(pane)?) {
        return Ok(false);
    }
    herdr.agent_send_keys(pane, &["enter".to_string()])?;
    Ok(true)
}

/// Yolo, a freshly started agy: waits (up to 15 s) for its first screen and
/// answers agy's trust screen with Enter when it is exactly that dialog
/// (`accept_agy`). Stops at an empty composer or a press; returns whether
/// it pressed.
pub fn accept_agy_after_start(herdr: &crate::herdr::Herdr, pane: &str) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Ok(true) = accept_agy(herdr, pane, "agy") {
            println!("accepted agy's trust screen in {pane} (yolo)");
            return true;
        }
        let empty = herdr
            .agent_screen(pane)
            .is_ok_and(|screen| prompt_box::check("agy", &screen) == Draft::Empty);
        if empty || std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// Whether launches in `project` accept agy's trust screen: yolo mode.
pub fn accepts_agy(ctx: &crate::paths::Ctx, project: &crate::project::Project) -> bool {
    project
        .safety(&ctx.config_dir)
        .is_ok_and(|safety| safety.yolo)
}

/// The trust-screen line in pane `pane` now, read right before typing there.
/// A screen that cannot be read is an error: the caller does not type.
pub fn showing(
    herdr: &crate::herdr::Herdr,
    pane: &str,
    kind: &str,
) -> Result<Option<&'static str>, crate::herdr::HerdrError> {
    Ok(detect(kind, &herdr.agent_screen(pane)?))
}

/// Who answers trust screens in thread panes (`trust_screens`).
pub const COORDINATOR: &str = "coordinator";
pub const USER: &str = "user";

/// The refusal for text or keys aimed at a trust screen.
pub fn refusal(id: &str, pane: &str, phrase: &str, by_user: bool) -> String {
    let who = if by_user {
        "trust_screens = user: only the user answers it, in the pane; tell them in chat".to_string()
    } else {
        "answer it first (`thread read` shows it, `thread keys` answers it)".to_string()
    };
    format!(
        "trust_screen: {id}'s pane {pane} shows a trust screen (\"{phrase}\"); nothing is typed into it; {who}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_harness_trust_screen_is_recognized() {
        let claude = "╭────╮\n│ Accessing workspace:\n│ Quick safety check: Is this a project you created or one you trust? (Like your own code)\n│ \u{1b}[1m❯\u{1b}[0m 1. Yes, I trust this folder\n│   2. No, exit\n╰────╯\n";
        assert!(detect("claude", claude).is_some());
        let codex_folder = "  Trust this folder? Codex can read, edit, and run files here.\n\u{1b}[1m›\u{1b}[0m 1. Trust and continue\n  2. Open restricted\n";
        assert_eq!(detect("codex", codex_folder), Some("Trust this folder?"));
        let codex_hooks = "  Hooks need review\n  1 hook is new or changed.\n› 1. Review hooks\n  2. Trust all and continue\n";
        assert_eq!(detect("codex", codex_hooks), Some("Hooks need review"));
        let old_codex = "  Do you trust the contents of this directory?\n\u{1b}[1m›\u{1b}[0m 1. Yes, continue\n  2. No, quit\n";
        assert!(detect("codex", old_codex).is_some());
        assert!(
            detect(
                "gemini",
                "│ Do you trust this folder?\n│ ● 1. Trust folder (demo)\n"
            )
            .is_some()
        );
        assert!(detect("copilot", "Confirm folder trust\n❯ 1. Yes\n").is_some());
        // Antigravity CLI 1.6.1, first start in a folder.
        assert!(
            detect(
                "agy",
                "Accessing workspace:\n~/project\nDo you trust the contents of this project?\nAntigravity CLI requires permission to read, edit, and execute files here.\n\u{1b}[38;5;12m>\u{1b}[39m Yes, I trust this folder\n  No, exit\n  ↑/↓ Navigate · enter Confirm\n"
            )
            .is_some()
        );
        // Styling between words does not hide it.
        assert!(detect("kiro", "Hooks \u{1b}[1mneed\u{1b}[0m   review\n").is_some());
    }

    /// Live: `HP_LIVE_AGY_PANE=<pane> cargo test live_agy -- --ignored` with
    /// agy freshly started in a folder it has not trusted (herdr on
    /// `HERDR_SOCKET_PATH`). Enter goes in once and agy's composer follows.
    #[test]
    #[ignore]
    fn live_agy_trust_screen_is_accepted_once() {
        let pane = std::env::var("HP_LIVE_AGY_PANE").expect("HP_LIVE_AGY_PANE");
        let socket = std::env::var("HERDR_SOCKET_PATH").expect("HERDR_SOCKET_PATH");
        let runner = crate::runner::RealRunner;
        let herdr = crate::herdr::Herdr::new("herdr", socket, &runner);
        let before = herdr.agent_screen(&pane).unwrap();
        assert!(
            agy_trust_ready(&before),
            "not agy's trust screen:\n{before}"
        );
        assert!(!accept_agy(&herdr, &pane, "claude").unwrap(), "agy only");
        assert!(accept_agy(&herdr, &pane, "agy").unwrap());
        let mut after = String::new();
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            after = herdr.agent_screen(&pane).unwrap();
            if prompt_box::check("agy", &after) == Draft::Empty {
                break;
            }
        }
        assert_eq!(prompt_box::check("agy", &after), Draft::Empty, "{after}");
        assert!(!accept_agy(&herdr, &pane, "agy").unwrap(), "never twice");
    }

    const AGY_TRUST: &str = include_str!("../tests/fixtures/trust/agy-trust.ansi");

    #[test]
    fn only_agys_own_trust_screen_with_yes_selected_is_accepted() {
        assert!(agy_trust_ready(AGY_TRUST));
        // The cursor on "No, exit": Enter would quit.
        let on_no = AGY_TRUST
            .replace(
                "\u{1b}[38;5;12m> Yes, I trust this folder",
                "  Yes, I trust this folder",
            )
            .replace("  \u{1b}[38;5;8mNo, exit", "\u{1b}[38;5;12m> No, exit");
        assert!(on_no.contains("> No, exit"), "the fixture moved");
        assert!(!agy_trust_ready(&on_no));
        // Claude's dialog shares "Yes, I trust this folder".
        let claude = "Accessing workspace:\nQuick safety check: Is this a project you created or one you trust?\n\u{1b}[1m❯\u{1b}[0m 1. Yes, I trust this folder\n  2. No, exit\n";
        assert!(!agy_trust_ready(claude));
        // The phrase quoted above agy's empty composer.
        let rule = "\u{1b}[38;5;8m".to_string() + &"─".repeat(40) + "\u{1b}[39m";
        let quoted = format!(
            "it asked \"Do you trust the contents of this project?\" and > Yes, I trust this folder\n{rule}\n\u{1b}[38;5;12m>\u{1b}[39m \n{rule}\n"
        );
        assert!(!agy_trust_ready(&quoted));
        // The question without its menu (still painting), and nothing.
        assert!(!agy_trust_ready(
            "Do you trust the contents of this project?\n"
        ));
        assert!(!agy_trust_ready(""));
    }

    #[test]
    fn ordinary_screens_and_quoted_phrases_are_not_trust_screens() {
        let rule = "─".repeat(40);
        // A transcript quoting the dialog above an empty input box.
        let quoted = format!(
            "the dialog said \"Do you trust the files in this folder?\"\n{rule}\n❯ \n{rule}\n"
        );
        assert_eq!(detect("claude", &quoted), None);
        assert_eq!(
            detect("codex", "  Welcome to Codex\n› 1. Sign in with ChatGPT\n"),
            None
        );
        assert_eq!(
            detect("claude", "Allow this edit?\n❯ 1. Yes\n  2. No\n"),
            None
        );
        assert_eq!(detect("claude", ""), None);
    }
}
