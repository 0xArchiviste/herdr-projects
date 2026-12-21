//! A guarded, same-pane replacement. Dash supplies the first prompt on stdin.

use anyhow::{Context, Result, bail};
use std::fs::OpenOptions;
use std::time::{Duration, Instant};

use crate::herdr::{Agent, Herdr};
use crate::paths::Ctx;
use crate::profiles::{self, Role};
use crate::project::{Project, Status as ProjectStatus};
use crate::thread::{self, Status};

#[derive(clap::Args)]
pub struct Target {
    #[arg(long)]
    pub profile: String,
    #[arg(long)]
    pub pane: String,
    #[arg(long)]
    pub source: String,
    #[arg(long, default_value = "")]
    pub destination: String,
    #[arg(long, default_value = "")]
    pub session_id: String,
    #[arg(long, default_value = "")]
    pub terminal: String,
    /// Queue and bulk requests only switch at an idle composer.
    #[arg(long)]
    pub idle_only: bool,
    /// Allow an idle same-harness profile change only from this recorded profile.
    #[arg(long, requires = "idle_only")]
    pub from_profile: Option<String>,
    /// Resume this native session of the same harness in the replacement
    /// (an idle profile change, e.g. agy's `--conversation <id>`); the
    /// handoff is still delivered. Without it the replacement starts fresh.
    #[arg(long, requires = "from_profile")]
    pub resume_session: Option<String>,
}

pub struct SwitchArgs {
    pub profile: String,
    pub pane: String,
    pub source: String,
    pub destination: String,
    pub session_id: String,
    pub terminal: String,
    pub idle_only: bool,
    pub from_profile: String,
    pub resume_session: String,
    pub handoff: String,
}

impl Target {
    pub fn with_handoff(self, handoff: String) -> SwitchArgs {
        let Self {
            profile,
            pane,
            source,
            destination,
            session_id,
            terminal,
            idle_only,
            from_profile,
            resume_session,
        } = self;
        SwitchArgs {
            profile,
            pane,
            source,
            destination,
            session_id,
            terminal,
            idle_only,
            from_profile: from_profile.unwrap_or_default(),
            resume_session: resume_session.unwrap_or_default(),
            handoff,
        }
    }
}

/// A native session id as harnesses print them: a UUID or a similar token.
fn valid_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

fn matches_composer(herdr: &Herdr<'_>, agent: &Agent) -> Result<()> {
    let screen = herdr.agent_screen(&agent.pane_id)?;
    if crate::trust_screen::detect(&agent.agent, &screen).is_some()
        || crate::prompt_box::check(&agent.agent, &screen) != crate::prompt_box::Draft::Empty
    {
        bail!("the agent needs a visible empty composer; check its pane");
    }
    Ok(())
}

pub fn run(ctx: &Ctx, slug: &str, id: Option<&str>, request: &SwitchArgs) -> Result<()> {
    if request.handoff.trim().is_empty()
        || request.handoff.len() > 96 * 1024
        || request.handoff.contains('\0')
    {
        bail!("a handoff between 1 byte and 96 KiB is required");
    }
    let project = Project::load(&ctx.root, slug)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(project.state_dir().join("provider-switch.lock"))?;
    lock.try_lock()
        .context("another provider switch is already running for this project")?;
    if project.status() != ProjectStatus::Active {
        bail!("the project must be active");
    }
    let coordinator = project
        .coordinator()
        .context("no recorded project session")?;
    let record = id.map(|id| thread::load(&project, id)).transpose()?;
    let (pane, cwd, name, role) = if let Some(t) = &record {
        if t.status != Status::Open || t.prompt_pending {
            bail!("the thread must be open and have received its brief");
        }
        (
            t.pane_id.as_str(),
            t.cwd.as_str(),
            t.agent_name.as_str(),
            Role::Thread,
        )
    } else {
        (
            coordinator.pane_id.as_str(),
            coordinator.cwd.as_str(),
            coordinator.agent_name.as_str(),
            Role::Coordinator,
        )
    };
    if pane.is_empty() || cwd.is_empty() || pane != request.pane || coordinator.socket.is_empty() {
        bail!("pane_changed: the expected recorded pane is unavailable");
    }

    let config = profiles::load(&ctx.config_dir)?;
    let safety = project.safety(&ctx.config_dir)?;
    let (settings, _) = project.read_project_md()?;
    let machine = record.as_ref().map_or("", |t| t.machine.as_str());
    let (profile_name, kind, launch_args, remote_args) = if machine.is_empty() {
        let profile = profiles::resolve(
            &config,
            &safety,
            &settings,
            role,
            Some(&request.profile),
            slug,
        )?;
        let extra = if id.is_some() {
            &safety.thread_agent_args
        } else {
            &safety.coordinator_agent_args
        };
        let legacy = profiles::legacy_agent(&config, &settings, role);
        let args = profiles::expand_home(
            &profiles::launch_args(&profile, extra, &legacy),
            &ctx.env.home,
        );
        (
            profile.name.clone(),
            profile.agent().to_string(),
            args,
            None,
        )
    } else {
        let profile =
            crate::threads::thread_profile(ctx, &project, machine, Some(&request.profile))?;
        let args = profile
            .remote_args
            .clone()
            .context("the worker did not resolve its launch arguments")?;
        (profile.name, profile.agent, args, profile.remote_args)
    };
    let supported = |kind: &str| matches!(kind, "claude" | "codex" | "opencode" | "dsh" | "agy");
    if !request.from_profile.is_empty() {
        let recorded = record
            .as_ref()
            .map_or(coordinator.profile.as_str(), |t| t.profile.as_str());
        if !request.idle_only
            || !supported(&request.source)
            || request.source != kind
            || recorded != request.from_profile
            || profile_name == recorded
        {
            bail!(
                "profile_changed: expected a different idle profile from the recorded source on the same harness"
            );
        }
    } else if !supported(&kind) || !supported(&request.source) || kind == request.source {
        bail!(
            "choose a different Claude, Codex, OpenCode, DeepSeek Harness or Antigravity profile"
        );
    }
    if !request.destination.is_empty() && kind != request.destination {
        bail!("the chosen profile resolves to a different provider on this machine");
    }
    let mut args = safety.launch_args(&kind, &launch_args);
    if !request.resume_session.is_empty() {
        // Only the same harness can resume its own session.
        let resume = crate::agents::resume_args(&kind, &request.resume_session)
            .filter(|_| kind == request.source && valid_session_id(&request.resume_session))
            .context("resume_session: not a session this profile's harness can resume")?;
        args.extend(resume);
    }
    let herdr =
        Herdr::new(ctx.env.herdr_bin(), &coordinator.socket, ctx.runner).on_machine(machine);
    let old_agent = || -> Result<Agent> {
        let agent = herdr
            .agent_list()?
            .into_iter()
            .find(|a| a.pane_id == pane)
            .context("pane_changed: the source agent exited")?;
        if agent.agent != request.source
            || !agent.works_in(cwd)
            || agent.session_id() != request.session_id
            || agent.terminal_id != request.terminal
            || record
                .as_ref()
                .is_some_and(|t| !thread::agent_matches(t, &agent))
        {
            bail!("pane_changed: the source agent changed");
        }
        Ok(agent)
    };
    let old = old_agent()?;
    let allow_blocked = id.is_some() && !request.idle_only;
    if old.agent_status == "working" {
        bail!("agent_working: wait until the agent is idle");
    }
    if !(old.ready() || allow_blocked && old.agent_status == "blocked") {
        bail!("agent_not_idle: wait until the agent is idle");
    }
    if old.ready() {
        matches_composer(&herdr, &old)?;
    } else if crate::trust_screen::detect(&old.agent, &herdr.agent_screen(pane)?).is_some() {
        bail!("answer the trust screen before switching providers");
    }
    let latest = old_agent()?;
    if latest.agent_status != old.agent_status || latest.state_change_seq != old.state_change_seq {
        bail!("agent_working: the source changed state during switch preparation");
    }

    // Escape is the same non-destructive interrupt as `thread stop`.
    // The harness's exit command runs only after Escape returns it to an
    // empty input box. A blocked dialog that remains open needs the user.
    herdr.agent_send_keys(pane, &["esc".into()])?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let ready = loop {
        let old = old_agent()?;
        if latest.ready() && old.state_change_seq != latest.state_change_seq {
            bail!("agent_working: the source changed state after the switch preflight");
        }
        if old.ready() && matches_composer(&herdr, &old).is_ok() {
            break old;
        }
        if old.agent_status == "working" || Instant::now() >= deadline {
            bail!("agent_not_idle: the source did not return to an empty idle composer");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let final_check = old_agent()?;
    if !final_check.ready() || final_check.state_change_seq != ready.state_change_seq {
        bail!("agent_working: the source is no longer idle");
    }
    if old.agent == "opencode" {
        herdr.agent_send_keys(pane, &["ctrl+d".into()])?;
    } else {
        herdr.agent_prompt(pane, "/exit")?;
    }
    // Agents can take seconds to wind down: Claude Code runs hooks on exit
    // and a busy harness can finish one turn before honoring /exit.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if herdr.agent_list()?.iter().all(|a| a.pane_id != pane)
            && herdr.pane_idle_shell(pane)
            && herdr
                .pane_list()?
                .iter()
                .any(|p| p.pane_id == pane && p.cwd == cwd && p.terminal_id == request.terminal)
        {
            break;
        }
        if Instant::now() >= deadline {
            bail!("the original pane did not return to its shell after the graceful exit request");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if project.status() != ProjectStatus::Active {
        bail!("the source exited and the project is no longer active");
    }
    let generated;
    let name = if name.is_empty() {
        let taken = herdr
            .agent_list()?
            .into_iter()
            .map(|agent| agent.name)
            .collect::<Vec<_>>();
        generated = id
            .map(|id| thread::agent_name(slug, id))
            .unwrap_or_else(|| crate::names::free_coordinator(slug, &taken));
        &generated
    } else {
        name
    };
    let replacement = match herdr.agent_start(name, &kind, pane, &args) {
        Ok(agent) => agent,
        // agy on its trust screen reads as blocked during startup: in yolo
        // mode the screen is answered, then the agent is looked up again.
        Err(error) if error.code == "agent_not_ready" && safety.yolo && kind == "agy" => {
            crate::trust_screen::accept_agy_after_start(&herdr, pane);
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let found = herdr
                    .agent_list()?
                    .into_iter()
                    .find(|a| a.pane_id == pane && a.agent == kind && a.agent_status != "blocked");
                if let Some(agent) = found {
                    break agent;
                }
                if Instant::now() >= deadline {
                    return Err(anyhow::anyhow!("{error}"))
                        .context("the old agent exited; the replacement did not start");
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        Err(error) => {
            return Err(anyhow::anyhow!("{error}"))
                .context("the old agent exited; the replacement did not start");
        }
    };
    if replacement.pane_id != pane || replacement.agent != kind {
        bail!("the replacement was detected in an unexpected pane or harness");
    }
    if let Some(id) = id {
        thread::update(&project, id, |t| {
            t.profile = profile_name.clone();
            t.agent = kind.clone();
            t.agent_name = name.into();
            t.agent_args.clear();
            t.agent_session = replacement.session_id().into();
            t.expected_model.clear();
            t.observed_model.clear();
            t.model_warning = false;
            t.remote_profile = remote_args.is_some();
            t.profile_args = remote_args.unwrap_or_default();
        })?;
    } else {
        project.update_coordinator(|c| {
            c.profile = profile_name.clone();
            c.agent = kind.clone();
            c.agent_name = name.into();
            c.agent_session = replacement.session_id().into();
        })?;
        crate::settings::set(ctx, slug, "coordinator_profile", &profile_name)?;
    }
    // A freshly started agent needs seconds to paint its composer; a cold
    // TUI is not ready the instant agent_start returns. Poll the pane's
    // agent until the composer is visible and empty, then deliver.
    // In yolo mode agy's trust screen (a folder it has not trusted yet) is
    // answered with Enter, at most every few seconds while it repaints.
    let mut accepted: Option<Instant> = None;
    let mut accept_agy = |agent: &Agent| {
        if safety.yolo
            && accepted.is_none_or(|at| at.elapsed() >= Duration::from_secs(3))
            && matches!(
                crate::trust_screen::accept_agy(&herdr, &agent.pane_id, &agent.agent),
                Ok(true)
            )
        {
            accepted = Some(Instant::now());
            println!("accepted agy's trust screen in {} (yolo)", agent.pane_id);
        }
    };
    accept_agy(&replacement);
    let mut last = matches_composer(&herdr, &replacement);
    let composer_deadline = Instant::now() + Duration::from_secs(20);
    while last.is_err() && Instant::now() < composer_deadline {
        std::thread::sleep(Duration::from_millis(250));
        let current = herdr
            .agent_list()?
            .into_iter()
            .find(|agent| agent.pane_id == pane);
        last = match &current {
            Some(agent) => {
                accept_agy(agent);
                matches_composer(&herdr, agent)
            }
            None => Err(anyhow::anyhow!(
                "the replacement agent is no longer in the pane"
            )),
        };
    }
    last.context("replacement started; handoff needs manual delivery")?;
    if let Err(e) = herdr.agent_prompt_confirmed(pane, &request.handoff) {
        // The prompt wait can expire while a freshly painted agent is still
        // submitting a large handoff. Confirm by observation instead: the
        // handoff is delivered once the pane's composer is empty again or
        // the agent has started working.
        let mut delivered = false;
        let send_deadline = Instant::now() + Duration::from_secs(25);
        while !delivered {
            std::thread::sleep(Duration::from_millis(500));
            if let Some(agent) = herdr
                .agent_list()?
                .into_iter()
                .find(|agent| agent.pane_id == pane)
            {
                let screen = herdr.agent_screen(&pane)?;
                let empty = crate::prompt_box::check(&agent.agent, &screen)
                    == crate::prompt_box::Draft::Empty;
                delivered = empty || agent.agent_status == "working";
            }
            if delivered || Instant::now() >= send_deadline {
                break;
            }
        }
        if !delivered {
            bail!(
                "replacement started; handoff delivery unconfirmed ({})",
                e.code
            );
        }
    }
    println!("switched {slug} to {profile_name} in {pane}");
    Ok(())
}
