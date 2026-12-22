use anyhow::Result;
use std::path::PathBuf;

use crate::actors;
use crate::contract;
use crate::hookio;
use crate::limits;
use crate::readme;
use crate::timeline;
use crate::workspace::Workspace;

/// The workspace a hook is running inside, or None when not in a ws launch.
pub fn current_ws() -> Option<Workspace> {
    let name = std::env::var("WS_WORKSPACE").ok().filter(|s| !s.is_empty())?;
    let root = std::env::var("WS_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    Some(Workspace { name, root })
}

pub fn run(args: Vec<String>) -> Result<()> {
    let handler = args.first().map(String::as_str).unwrap_or("");
    match handler {
        "hook-payload" => hook_payload(args.get(1).map(String::as_str).unwrap_or("")),
        // The hook handlers. stdin is read once here and the answer printed
        // here, so the agent's dialect is handled in one place: agy's payload
        // comes in camelCase and its answer goes back as `injectSteps` (see
        // `hookio::render`), and the handlers never need to know.
        "session-start" | "user-prompt" | "stop" | "bash-audit" | "session-end"
        | "secret-redact" => {
            let h = hookio::read_stdin();
            // Before the per-turn gate below: the first call of a resumed agy
            // conversation is what confirms its launch.
            if handler == "user-prompt" {
                confirm_agy_resume(&h);
            }
            // A session ws turned away at its start is not this workspace's at any
            // later point either. Redaction still runs: it only protects.
            let foreign = !matches!(handler, "session-start" | "secret-redact")
                && current_ws().is_some_and(|ws| foreign_sessions(&ws).contains(&h.session_id));
            let out = match handler {
                _ if foreign => None,
                "session-start" => session_start(&h),
                // agy runs this hook before every model call of a turn, not
                // once per prompt; only the turn's first call is a prompt.
                "user-prompt" if h.invocation_num.unwrap_or(0) > 0 => None,
                "user-prompt" => user_prompt(&h),
                "stop" => stop(&h),
                "bash-audit" => {
                    bash_audit(&h);
                    None
                }
                "session-end" => {
                    session_end(&h);
                    None
                }
                _ => {
                    secret_redact(&h);
                    None
                }
            };
            if let Some(o) = hookio::render(&h, out) {
                println!("{o}");
            }
        }
        // The $EDITOR shim behind ctrl+g. Takes the file Claude Code wrote the
        // composer buffer to; see `rewrite`.
        "rewrite" => {
            return crate::rewrite::run(args.get(1).map(String::as_str).unwrap_or(""));
        }
        // real handlers are added in later tasks:
        _ => {} // unknown → silent no-op (never break the agent)
    }
    Ok(())
}

fn session_start(h: &hookio::HookInput) -> Option<String> {
    // subagents don't drive session lifecycle
    if h.agent_id.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
        return None;
    }
    let ws = current_ws()?;
    if started_outside(&ws, h) {
        let _ = append_log(
            &ws,
            &format!(
                "ignored a session started outside the workspace (cwd {}, session {})",
                h.cwd, h.session_id
            ),
        );
        // Only a start. `/clear` in our own session reports wherever the agent
        // happens to stand, and turning that away would stop its backups.
        if h.source == "startup" {
            let _ = set_foreign(&ws, &h.session_id, true);
        }
        return None;
    }
    let _ = set_foreign(&ws, &h.session_id, false);

    // audit log
    let _ = append_log(&ws, &format!("session started (source: {})", h.source));

    // timeline: opened (only on a real start/resume, not clear/compact)
    if h.source == "startup" || h.source == "resume" {
        let _ = timeline::record(
            &ws.timeline(),
            "opened",
            &actors::actor_slug(),
            serde_json::json!({}),
        );
    }

    // Record which agent session this is, and the lineage if it replaced one.
    // This is the only place either agent's real session id is observable:
    // Claude mints its own at launch, but Codex assigns one itself, and the
    // hook payload is where it surfaces. See `record_session_identity`.
    // Read the prior id first: recording overwrites it.
    let prior_session = std::env::var("WS_AGENT")
        .ok()
        .filter(|a| !a.is_empty())
        .and_then(|a| contract::read_session_id(&ws.state_toml(), &a));
    // The launch that started this agent, if ws started it and it has not
    // reported in yet. Read before recording the identity, then committed.
    // An id that is not the one the launch asked for is not recorded: the
    // previous conversation stays the one a bare launch resumes.
    let attempt = crate::attempt::for_hook(&ws);
    if attempt.as_ref().is_none_or(|a| crate::attempt::accepts(a, &h.session_id)) {
        record_session_identity(&ws, h);
    }
    if let Some(a) = &attempt {
        confirm_launch(&ws, a, &h.session_id);
    }

    // Keep the notebook this agent is about to reread small. Only the actor's
    // own: a teammate's is theirs to roll when they start. A second live agent
    // of the same actor can still be appending; `roll_over` re-reads the file
    // before writing and stands down if it changed.
    // `actor_slug_in(root)`, not `actor_slug()`: the hook's cwd is not ours to
    // rely on. A failure is logged and the launch goes on.
    if h.source == "startup" || h.source == "resume" {
        match crate::rollover::roll_over(&ws, &actors::actor_slug_in(&ws.root)) {
            Ok(0) => {}
            Ok(n) => {
                let _ = append_log(
                    &ws,
                    &format!("notebook rolled: {n} entries moved to .ws/notebook-archive/"),
                );
            }
            Err(e) => {
                let _ = append_log(&ws, &format!("notebook roll failed: {e:#}"));
            }
        }
    }

    let mut ctx = build_context(&ws);
    // A handoff armed by `ws -rotate` is offered to the next conversation:
    // after /clear, on a new launch, or when the other agent opens. Offered,
    // not followed: the user answers y or n. Never on a compaction (same
    // conversation), and never to the conversation that armed it resuming.
    // A launch from a terminal already asked before the agent started: a yes
    // was committed just above (disarmed), a no disarmed it at the terminal, so
    // a marker still here means nobody has been asked yet.
    let armed = crate::handoff::armed(&ws);
    let held = armed.is_some();
    let offered =
        armed.filter(|a| h.source != "compact" && a.by.as_deref() != Some(h.session_id.as_str()));
    let mut banner = None;
    if let Some(a) = &offered {
        crate::handoff::disarm(&ws, a);
        ctx.push_str(&crate::handoff::ask_directive(a));
        banner = Some(crate::handoff::ask_banner(a));
        let _ = timeline::record(
            &ws.timeline(),
            "handoff-offered",
            &actors::actor_slug(),
            serde_json::json!({ "file": a.name(), "source": h.source }),
        );
    } else if !held && fresh_start(h, prior_session.as_deref()) {
        banner = crate::handoff::notice(&ws);
    }
    let rotated = offered.is_some();
    // `/clear` is where the user says "this task is finished". Only then does ws
    // raise the finished-worktree question — never at startup or resume, when
    // nothing has just finished. A rotation `/clear` is the exception: it is
    // mid-work by definition, and asking there invites marking an unfinished
    // feature done.
    if h.source == "clear" && !rotated {
        if let Some(note) = crate::done::clear_note(&ws.name, &ws.root) {
            ctx.push_str("\n\n");
            ctx.push_str(&note);
        }
    }
    let out = match banner {
        Some(b) => hookio::additional_context_with_message("SessionStart", &ctx, &b),
        None => hookio::additional_context("SessionStart", &ctx),
    };
    Some(out)
}

fn confirm_launch(ws: &Workspace, a: &crate::attempt::Attempt, session_id: &str) {
    if let Err(e) = crate::attempt::confirm(ws, a, session_id) {
        // Kept, not cleared: the next matching event or launch retries it.
        let _ = append_log(ws, &format!("could not confirm launch {}: {e:#}", a.id));
        eprintln!("ws: warning: could not record that {} started: {e:#}", a.agent);
    }
}

/// agy skips SessionStart when it resumes a conversation (seen on 1.5.17, in
/// print mode and in its own terminal); the first model call of the resumed
/// conversation is the earliest sign it is running. Only an exact resume is
/// confirmed here, only with the id it asked for, and only from inside the
/// workspace. A fresh agy conversation still confirms on SessionStart.
/// Nothing else happens on this path: no handoff offer, no context.
fn confirm_agy_resume(h: &hookio::HookInput) {
    if h.dialect != hookio::Dialect::Agy {
        return;
    }
    let Some(ws) = current_ws() else { return };
    let Some(a) = crate::attempt::for_hook(&ws).filter(|a| a.resume_id.is_some()) else {
        return;
    };
    if started_outside(&ws, h) {
        let _ = append_log(
            &ws,
            &format!(
                "launch {} not confirmed: agy reported cwd {} outside the workspace",
                a.id, h.cwd
            ),
        );
        return;
    }
    confirm_launch(&ws, &a, &h.session_id);
}

/// A new conversation rather than one coming back. `/clear` always is. Claude
/// reports `resume` when resumed; Codex has only been seen reporting
/// `startup`, so a kept session id is what marks a resume. A fresh Claude
/// launch's id is only pending until this hook confirms it, so comparing ids
/// works for Claude too.
fn fresh_start(h: &hookio::HookInput, prior_session: Option<&str>) -> bool {
    match h.source.as_str() {
        "clear" => true,
        "startup" => prior_session != Some(h.session_id.as_str()),
        _ => false,
    }
}

/// Whether a session that carries this workspace's env actually started somewhere
/// else. The env is inherited, so it reaches sessions ws never launched: VS Code
/// opened from a shell inside `ws hunger` hands `WS_WORKSPACE=hunger` to every
/// window, and a Codex session opened there on keystone recorded its id into
/// hunger — the next `ws hunger -codex` resumed the keystone conversation.
///
/// Only a cwd that resolves outside the root counts. A payload with no cwd, or
/// one that cannot be resolved, is given the benefit of the doubt, so a launch
/// ws made itself is never turned away.
fn started_outside(ws: &Workspace, h: &hookio::HookInput) -> bool {
    if h.cwd.trim().is_empty() {
        return false;
    }
    match (std::fs::canonicalize(&ws.root), std::fs::canonicalize(&h.cwd)) {
        (Ok(root), Ok(cwd)) => !cwd.starts_with(root),
        _ => false,
    }
}

/// Sessions that carry this workspace's env but started outside it, one id per
/// line. Recorded at the start because later hooks cannot tell: an agent's cwd
/// moves during a session, so only where it *started* says whose it is.
fn foreign_sessions(ws: &Workspace) -> Vec<String> {
    std::fs::read_to_string(foreign_path(ws))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

fn foreign_path(ws: &Workspace) -> PathBuf {
    ws.local_dir().join("foreign-sessions")
}

fn set_foreign(ws: &Workspace, id: &str, foreign: bool) -> Result<()> {
    /// A script can start dozens at once; far more than that is history.
    const KEEP: usize = 500;
    let id = id.trim();
    if id.is_empty() || foreign_sessions(ws).iter().any(|s| s == id) == foreign {
        return Ok(());
    }
    let path = foreign_path(ws);
    crate::txn::transaction(&path, || {
        let mut ids = foreign_sessions(ws);
        ids.retain(|s| s != id);
        if foreign {
            ids.push(id.to_string());
        }
        let from = ids.len().saturating_sub(KEEP);
        crate::atomic::atomic_write(&path, ids[from..].join("\n") + "\n")
    })
}

/// Record which agent session this workspace is now on, and the lineage if it
/// replaced a previous one.
///
/// This is the only place either agent's real session id is observable from one
/// code path. Claude mints its own id at launch (`--session-id`), but Codex
/// assigns one itself and the hook payload is the only place it surfaces —
/// verified against Codex CLI 0.145.0, whose SessionStart payload carries
/// `session_id` (see `docs/2026-07-27-codex-hook-contract-verified.md`). With the
/// id recorded here, `codex resume <uuid>` addresses a session exactly, which
/// replaced an ownership-marker heuristic and a 32 MiB rollout-directory scan.
///
/// Recording lineage here rather than at launch is what finally gives
/// `conversations::record_rotation` a caller: it had **zero**, so every `rotated`
/// row in `ws -conversations` described a shape production never wrote. One hook
/// now serves both agents, so neither can drift.
///
/// `$WS_AGENT` is exported by both agents' launch. Without it there is nothing to
/// file the id under, so the function does nothing rather than guessing.
fn record_session_identity(ws: &Workspace, h: &hookio::HookInput) {
    let agent = match std::env::var("WS_AGENT") {
        Ok(a) if !a.is_empty() => a,
        _ => return,
    };
    if h.session_id.trim().is_empty() {
        return;
    }
    let prior = contract::read_session_id(&ws.state_toml(), &agent);
    if prior.as_deref() == Some(h.session_id.as_str()) {
        return; // same session resuming; nothing changed
    }
    if let Err(e) = contract::write_session_id(&ws.state_toml(), &agent, &h.session_id) {
        // Losing the id means a later launch cannot resume this session. That is
        // worth a line the user can act on, not silence.
        eprintln!(
            "ws: warning: could not record the {agent} session id in {}: {e:#}",
            ws.state_toml().display()
        );
        return;
    }
    let _ = append_log(
        ws,
        &format!("{agent} session {} recorded (source: {})", h.session_id, h.source),
    );
    crate::conversations::record_rotation(ws, &agent, prior.as_deref(), &h.session_id, &h.source);
}

fn user_prompt(h: &hookio::HookInput) -> Option<String> {
    let ws = current_ws()?;
    if h.prompt.trim().is_empty() {
        return None;
    }
    let _ = readme::capture_objective(&ws.readme(), &h.prompt);
    // Phase 2: capture only, no context injection → no stdout.

    // One answer, not one JSON object per note: a hook's stdout is parsed as
    // a single document.
    let mut notes: Vec<String> = Vec::new();
    let agent = active_agent(h);
    if ws.limit_guard_for(&agent).exists() {
        let notice = format!(
            "Note: the ws rate-limit guard is active for {} (a handoff was already saved). \
             Continuing spends more of the current budget — that's fine, but it's your call.",
            agent_label(&agent)
        );
        notes.push(notice);
    }

    // Unread mail rides every prompt until it is read, rather than being
    // announced once and then going quiet while it is still unread — the
    // surface-once shape means a message that arrives mid-turn is mentioned at a
    // moment nobody is looking and never again. Keyed on the mailbox itself, so
    // the awareness stops exactly when `ws -msg` moves the mail to `cur/`.
    if let Some(digest) = crate::mail::digest(&ws.root) {
        notes.push(digest);
    }
    (!notes.is_empty()).then(|| hookio::additional_context("UserPromptSubmit", &notes.join("\n\n")))
}

/// How recently a notebook must have been written for the reminder to consider
/// this turn's findings already recorded.
const NOTEBOOK_FRESH_SECS: u64 = 300;

/// How long the reminder stays quiet after it fires. Deliberately much longer
/// than [`NOTEBOOK_FRESH_SECS`]: at five minutes, a long autonomous run was
/// interrupted for notebook bookkeeping every five minutes, which is the
/// opposite of what a lab notebook is for. Half an hour is roughly "once a work
/// phase".
const REMINDER_COOLDOWN_SECS: u64 = 1800;

fn stop(h: &hookio::HookInput) -> Option<String> {
    let ws = current_ws()?;

    // Snapshot the working tree before anything can block the turn, and whatever
    // this hook decides. A turn end is the natural save point — the agent has
    // just finished writing — and the cost is one commit only when something
    // actually changed. Failures are ignored on purpose: losing a snapshot is
    // recoverable next turn, failing the turn is not.
    let _ = crate::autosave::snapshot(&ws.root, &conversation_id(&ws, h));

    // The agent is only stopping because a previous stop was blocked. Blocking
    // again is how a Stop hook turns into an infinite loop, so every directive
    // below waits for a turn the user actually ended.
    if h.stop_hook_active {
        return None;
    }

    // Limit-aware handoff: check before the notebook reminder.
    if let Some(directive) = limit_check(&ws, h) {
        return Some(hookio::decision_block(&directive));
    }

    // Context before the notebook: the rotation directive asks for the
    // notebook update itself, so both firing on one stop would ask twice.
    if let Some(directive) = rotate_check(&ws, h) {
        return Some(hookio::decision_block(&directive));
    }

    if let Some(reason) = notebook_check(&ws) {
        return Some(hookio::decision_block(&reason));
    }

    // Tasks come last: a turn's findings get recorded before the agent is asked
    // what to do next. When both are due they fire on consecutive stops.
    if let Some(directive) = task_check(&ws) {
        return Some(hookio::decision_block(&directive));
    }

    // Finished worktrees last of all: the user's own queue and the notebook
    // come first, and this question is only worth an extra turn once nothing
    // more pressing is due.
    if let Some(directive) = done_check(&ws) {
        return Some(hookio::decision_block(&directive));
    }
    None
}

/// Returns Some(directive) when the Stop hook should ask about finished
/// worktrees (see `done::stop_prompt`). The stamp holds every question already
/// asked, one per line, so the same question is not repeated until something new
/// is due. Every error reads as "nothing to ask".
fn done_check(ws: &Workspace) -> Option<String> {
    if !crate::config::load().done_prompt {
        return None;
    }
    let stamp = ws.local_dir().join("done-prompt.stamp");
    let asked: std::collections::BTreeSet<String> = std::fs::read_to_string(&stamp)
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    let (next, directive) = crate::done::stop_prompt(&ws.name, &ws.root, &asked)?;
    let body = next.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
    // A question that cannot be recorded would be asked again every turn.
    std::fs::create_dir_all(ws.local_dir()).ok()?;
    std::fs::write(&stamp, body).ok()?;
    Some(directive)
}

/// Returns Some(reason) when the Stop hook should ask for a notebook update.
///
/// Silent when no notebook has ever been written (nothing to nag about yet),
/// when one was written recently enough to count as this turn's record, or
/// while the cooldown from the last reminder is still running. `notebook_prompt
/// = false` opts out of it entirely.
fn notebook_check(ws: &Workspace) -> Option<String> {
    if !crate::config::load().notebook_prompt {
        return None;
    }
    let nb_age = newest_mtime_secs(&ws.notebook_dir())?; // never written → silent
    if nb_age < NOTEBOOK_FRESH_SECS {
        return None; // just updated
    }
    let stamp = ws.local_dir().join("notebook-reminder.stamp");
    if age_secs(&stamp).is_some_and(|a| a < REMINDER_COOLDOWN_SECS) {
        return None; // reminded recently
    }
    let _ = std::fs::create_dir_all(ws.local_dir());
    let _ = std::fs::write(&stamp, crate::now_iso());
    Some(
        "Notebook check. Append any new findings to your own notebook \
        (.ws/notebook/notebook.<actor>.md — run `ws -whoami` if unsure which actor \
        you are; never edit a teammate's). If a prior note was disproven by your recent \
        work, correct it. Keep it to one append and add at most one line afterwards: \
        your previous message is the answer the user is reading, and the edit already \
        pushes it up. Next time, write the notebook before your final reply. If nothing \
        needs changing, say so in one line and stop."
            .to_string(),
    )
}

/// Returns Some(directive) once per conversation when its context reading has
/// passed `rotate_nudge`. The stamp holds the session ids already nudged, one
/// per line: a `/compact` keeps the id and lowers the reading, and must not
/// re-arm it; a `/clear` brings a new id, which gets its own nudge. It is a list
/// rather than one id so two conversations in one checkout do not take turns
/// re-arming each other.
fn rotate_check(ws: &Workspace, h: &hookio::HookInput) -> Option<String> {
    /// Enough for every conversation a checkout plausibly has open at once.
    const KEEP: usize = 20;
    let threshold = crate::config::load().rotate_nudge;
    if threshold == 0 {
        return None;
    }
    let pct = crate::rotation::reading_for(ws, &h.session_id, limits::now_epoch())?;
    if pct < threshold {
        return None;
    }
    let id = h.session_id.trim();
    let stamp = ws.local_dir().join("rotate-nudge.stamp");
    let raw = std::fs::read_to_string(&stamp).unwrap_or_default();
    let mut nudged: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if nudged.contains(&id) {
        return None;
    }
    nudged.push(id);
    let start = nudged.len().saturating_sub(KEEP);
    let _ = std::fs::create_dir_all(ws.local_dir());
    let _ = std::fs::write(&stamp, nudged[start..].join("\n") + "\n");
    Some(format!(
        "Context check: this conversation is at {pct}% of its context window. Finish \
         only the step you are on and start nothing new. Then rotate: run /ws:rotate \
         (it writes and arms a handoff), and tell the user to type /clear, which \
         continues from the handoff in a fresh conversation. If the work has reached \
         a natural end, say that in one line instead and stop."
    ))
}

/// Returns Some(directive) when the Stop hook should surface captured tasks.
///
/// Fires once per *change* to the queue, not once per turn: the stamp holds the
/// id of the newest pending task at the last prompt, so declining is durable and
/// the next prompt waits for something new to be captured. A turn-by-turn nag
/// would make `/ws:task` unusable — the whole point of capturing is that it does
/// not derail the current thread.
fn task_check(ws: &Workspace) -> Option<String> {
    if !crate::config::load().task_prompt {
        return None;
    }
    let pending = crate::queue::pending(&ws.queue_tasks()).ok()?;
    let (first, newest) = (pending.first()?, pending.last()?);
    let stamp = ws.local_dir().join("task-prompt.stamp");
    if std::fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == newest.id) {
        return None; // already asked about this queue; nothing new since
    }
    let _ = std::fs::create_dir_all(ws.local_dir());
    let _ = std::fs::write(&stamp, &newest.id);

    let n = pending.len();
    let plural = if n == 1 { "task" } else { "tasks" };
    // `ws -task rm` takes the 1-based position in `ws -task list`, not the task
    // id. The oldest pending task is always position 1, which is the one this
    // directive is about.
    Some(format!(
        "This workspace has {n} captured {plural} waiting. The oldest is: \"{}\"\n\n\
         Show the pending list (`ws -task list`), then ask whether to start on that \
         first one. Do NOT start it, plan it, or begin research on it unless the user \
         says yes — they may have captured it for later on purpose. If they decline, \
         drop the subject and stop; this will not ask again until a new task is \
         captured. If they accept, run `ws -task rm 1` once it is actually done.",
        first.text
    ))
}

/// Which agent this hook is running under.
///
/// `$WS_AGENT` when ws launched it. A bare launch in a workspace directory still
/// fires the hooks (Codex's are registered globally), so without the variable
/// the transcript path decides: Codex names its rollouts `rollout-*.jsonl`
/// under `.codex/sessions`. agy is known by its camelCase payload. Anything
/// else is Claude.
fn active_agent(h: &hookio::HookInput) -> String {
    if let Ok(a) = std::env::var("WS_AGENT") {
        if !a.is_empty() {
            return a;
        }
    }
    // Only agy speaks this dialect, so the payload alone identifies it.
    if h.dialect == hookio::Dialect::Agy {
        return "agy".into();
    }
    let t = std::path::Path::new(&h.transcript_path);
    let is_rollout =
        t.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-"));
    if is_rollout || h.transcript_path.contains("/.codex/") {
        "codex".into()
    } else {
        "claude".into()
    }
}

fn agent_label(agent: &str) -> String {
    let mut c = agent.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => "the agent".into(),
    }
}

/// The active agent's own limits, or None when there is no reading for it.
///
/// `limits.json` is written by Claude's statusline and only ever describes
/// Claude. Applying it regardless of the agent is how a Codex turn got blocked
/// over Claude's weekly window while Codex itself sat at 1%.
fn active_limits(
    ws: &Workspace,
    agent: &str,
    h: &hookio::HookInput,
) -> Option<limits::LimitsSnapshot> {
    match agent {
        // agy reports no usage windows ws could read.
        "agy" => None,
        "codex" => {
            if h.transcript_path.is_empty() {
                return None;
            }
            limits::from_codex_rollout(std::path::Path::new(&h.transcript_path))
        }
        _ => {
            let snap = limits::read(&ws.local_dir().join("limits.json"))?;
            // An empty agent is a snapshot from before the field was filled.
            (snap.agent.is_empty() || snap.agent == agent).then_some(snap)
        }
    }
}

/// Returns Some(directive) when the Stop hook should block for a limit handoff.
/// Also manages the active agent's guard marker (write on first cross; clear on
/// reset) and a best-effort desktop notification. Returns None to fall through
/// to the notebook reminder (including in "warn" mode).
fn limit_check(ws: &Workspace, h: &hookio::HookInput) -> Option<String> {
    let cfg = crate::config::load();
    let agent = active_agent(h);
    let snap = active_limits(ws, &agent, h)?;
    let guard = ws.limit_guard_for(&agent);
    let label = agent_label(&agent);

    match limits::over_threshold(&snap, cfg.limit_warn_5h, cfg.limit_warn_week) {
        None => {
            // reset (or never crossed) → clear a stale guard
            let _ = std::fs::remove_file(&guard);
            None
        }
        Some(window) => {
            let first_time = !guard.exists();
            if first_time {
                let _ = std::fs::create_dir_all(ws.local_dir());
                let _ = std::fs::write(&guard, crate::now_iso());
                notify(&format!(
                    "ws: {label} {window} limit high in {} — work is being saved.",
                    ws.name
                ));
            }
            if cfg.limit_action == "warn" {
                return None; // warn-only: don't block
            }
            if !first_time {
                // already handed off once; let turns end normally afterwards
                return None;
            }
            Some(format!(
                "Rate-limit guard: the {label} {window} window is high. Finish only the \
                 current step — start no new work — update your notebook \
                 (.ws/notebook/notebook.<actor>.md), run `ws -rotate` and fill in the handoff it \
                 writes (it arms it, so the next conversation is asked whether to continue \
                 it), then stop and tell the user: work is saved, continue in a fresh window \
                 later or with another agent."
            ))
        }
    }
}

fn notify(msg: &str) {
    #[cfg(target_os = "macos")]
    {
        let script = format!("display notification {:?} with title \"ws\"", msg);
        let _ = std::process::Command::new("osascript").args(["-e", &script]).status();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = msg;
    }
}

/// Age in seconds of the newest `notebook.*.md` in `dir`, or None if none exist.
fn newest_mtime_secs(dir: &std::path::Path) -> Option<u64> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut newest: Option<std::time::SystemTime> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with("notebook.") && name.ends_with(".md")) {
            continue;
        }
        if let Ok(m) = e.metadata().and_then(|m| m.modified()) {
            newest = Some(newest.map_or(m, |n| n.max(m)));
        }
    }
    newest.map(system_time_age_secs)
}

fn age_secs(path: &std::path::Path) -> Option<u64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(system_time_age_secs(m))
}

fn system_time_age_secs(t: std::time::SystemTime) -> u64 {
    std::time::SystemTime::now().duration_since(t).map(|d| d.as_secs()).unwrap_or(0)
}

fn build_context(ws: &Workspace) -> String {
    let mut s = format!("# ws workspace: {}\n\n", ws.name);

    if let Ok(readme) = std::fs::read_to_string(ws.readme()) {
        if let Some(obj) = crate::readme::objective_of(&readme) {
            s.push_str(&format!("Objective: {obj}\n\n"));
        }
    }

    // list notebook files so the agent knows where to read/append
    if let Ok(rd) = std::fs::read_dir(ws.notebook_dir()) {
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("notebook.") && n.ends_with(".md"))
            .collect();
        names.sort();
        if !names.is_empty() {
            s.push_str("Notebook files (append findings to your own): ");
            s.push_str(&names.join(", "));
            s.push_str("\n\n");
        }
    }

    s.push_str(
        "Protocol: read .ws/README.md and .ws/notebook/ on start; append findings to \
         your own notebook (ws -whoami for your actor) before your final reply, never \
         after it; write a handoff to .ws/handoffs/ \
         on rotate or agent switch; store secrets via ws -secrets, never in files.",
    );
    s
}

pub(crate) fn append_log(ws: &Workspace, msg: &str) -> std::io::Result<()> {
    let path = ws.session_log();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "[{}] {}", crate::now_iso(), msg)
}

fn bash_audit(h: &hookio::HookInput) {
    let ws = match current_ws() {
        Some(w) => w,
        None => return,
    };
    if h.tool_name != "Bash" {
        return;
    }
    let mut cmd = h.tool_input.command.clone();
    if cmd.is_empty() {
        return;
    }
    if cmd.chars().count() > 200 {
        cmd = format!("{}...", cmd.chars().take(200).collect::<String>());
    }
    let _ = append_log(&ws, &format!("BASH: {cmd}"));
}

fn session_end(h: &hookio::HookInput) {
    let ws = match current_ws() {
        Some(w) => w,
        None => return,
    };
    let _ =
        timeline::record(&ws.timeline(), "closed", &actors::actor_slug(), serde_json::json!({}));

    // This session ended on purpose, so its snapshot is not a crash to recover
    // from — and what is left behind is exactly what the next launch reports.
    // The sweep takes any snapshot older than a fortnight whose owner is gone
    // with it: without one, a machine keeps a ref per crashed conversation
    // forever, each holding a whole tree of objects reachable.
    let conversation = conversation_id(&ws, h);
    crate::autosave::discard(&ws.root, &conversation);
    crate::autosave::gc(&ws.root, Some(&conversation), 14);
}

/// Which conversation a hook payload belongs to.
///
/// The payload's own `session_id` where the agent sends one, falling back to
/// what the last `SessionStart` recorded for this agent — a payload that omits
/// it must not make every session share one snapshot ref, which is the shared-ref
/// failure the per-conversation design exists to avoid.
fn conversation_id(ws: &Workspace, h: &hookio::HookInput) -> String {
    if !h.session_id.trim().is_empty() {
        return h.session_id.clone();
    }
    // `$WS_AGENT` is exported by both agents' launch, the same source
    // `record_session_identity` reads.
    let agent = std::env::var("WS_AGENT").unwrap_or_default();
    contract::read_session_id(&ws.state_toml(), &agent).unwrap_or_else(|| "unknown".to_string())
}

/// The files a `PostToolUse` payload says were just written.
///
/// Claude's `Write`/`Edit` name one file in `tool_input.file_path`. Codex's
/// `apply_patch` names **zero or more** in an envelope inside
/// `tool_input.command`, and leaves `file_path` empty — verified against Codex
/// CLI 0.145.0, where the payload is
/// `{"tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\n*** Add File: /abs/p\n+x\n*** End Patch"}}`.
/// Reading only `file_path` therefore found nothing to redact on Codex even once
/// the matcher was fixed, so both halves are needed to close the gap.
///
/// `Delete File` is skipped: there is nothing left to scan. `Move to` is
/// followed, because the content lands at the new path. Relative paths are
/// resolved against the payload's `cwd`, which is where Codex ran the patch.
fn written_paths(h: &hookio::HookInput) -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    if !h.tool_input.file_path.is_empty() {
        return vec![PathBuf::from(&h.tool_input.file_path)];
    }
    // NotebookEdit carries its target as `notebook_path`; matching the tool
    // without reading this field would make notebook redaction a silent no-op.
    if !h.tool_input.notebook_path.is_empty() {
        return vec![PathBuf::from(&h.tool_input.notebook_path)];
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for line in h.tool_input.command.lines() {
        let t = line.trim();
        let rest = t
            .strip_prefix("*** Add File:")
            .or_else(|| t.strip_prefix("*** Update File:"))
            .or_else(|| t.strip_prefix("*** Move to:"));
        if let Some(raw) = rest {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let p = PathBuf::from(raw);
            let p = if p.is_absolute() { p } else { PathBuf::from(&h.cwd).join(p) };
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Tool names that mean "a file on disk just changed".
///
/// Claude's write side is `Write`, `Edit`, `MultiEdit` and `NotebookEdit`;
/// Codex's is the single `apply_patch`. The registered matcher should already
/// have filtered, but a handler that trusts the matcher blindly is how the
/// Codex gap stayed invisible for two releases — so it is re-checked here, and
/// this list has to stay in step with the matchers in `agents/claude.rs` and
/// `agents/codex.rs`.
/// agy's write tools are the ones in `agents/agy.rs`'s matcher.
const WRITE_TOOLS: &[&str] = &[
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "apply_patch",
    "write_file",
    "create_file",
    "edit_file",
    "replace_file_content",
    "multi_replace_file_content",
];

fn secret_redact(h: &hookio::HookInput) {
    let ws = match current_ws() {
        Some(w) => w,
        None => return,
    };
    if !WRITE_TOOLS.contains(&h.tool_name.as_str()) {
        return;
    }
    for path in written_paths(h) {
        if !path.is_file() {
            continue; // deleted, a directory, or never created — nothing to scan
        }
        match contained(&ws.root, &path) {
            Ok(real) => redact_file(&ws, &real),
            // Logged, not printed. An agent writing outside the workspace is
            // routine — a scratch file in /tmp, a dotfile in $HOME — and a
            // stderr line on every such tool call would teach the user to
            // ignore this hook's stderr, which is where the failures that
            // matter (below) are reported.
            Err(reason) => {
                let _ = append_log(&ws, &format!("redaction skipped: {reason}"));
            }
        }
    }
}

/// `path` resolved to a real location inside `root`, or the reason it is not.
///
/// Both sides are canonicalized before comparing, and that is not
/// belt-and-braces: on macOS `/tmp` is a symlink to `/private/tmp`, so a
/// workspace rooted at `/tmp/w` and a payload naming `/tmp/w/.env` compare
/// unequal until both are resolved — a textual check would reject every write
/// in a temp-rooted workspace, which is also every write in this crate's own
/// tests. Resolving closes the direction that matters too:
/// `<root>/../../.aws/credentials`, and a symlink pointing out of the tree,
/// both fail here instead of passing a prefix test on the unresolved string.
///
/// Fail-closed on purpose: a path that cannot be resolved is refused rather
/// than compared literally.
pub fn contained(root: &std::path::Path, path: &std::path::Path) -> Result<PathBuf, String> {
    let real_root = std::fs::canonicalize(root)
        .map_err(|e| format!("workspace root {} could not be resolved ({e})", root.display()))?;
    let real = std::fs::canonicalize(path)
        .map_err(|e| format!("{} could not be resolved ({e})", path.display()))?;
    if real.starts_with(&real_root) {
        Ok(real)
    } else {
        Err(format!("{} is outside the workspace root {}", path.display(), real_root.display()))
    }
}

/// Report that a credential was found and *not* captured.
///
/// Both channels, always. Stderr is the only one that reaches the operator in
/// the moment (a PostToolUse hook's stderr is surfaced without blocking the
/// tool call) and it is gone when the pane scrolls; the session log is the only
/// one that survives. The old code returned silently here, which left the
/// plaintext on disk with no record anywhere that redaction had been asked for
/// and declined — strictly worse than not having the feature, because the
/// README promised it. Never includes the value.
fn report_skipped(ws: &Workspace, path: &std::path::Path, reason: &str) {
    let msg = format!("redaction skipped: secret store unavailable ({reason})");
    eprintln!("ws: {msg} — {} still contains what the agent wrote.", path.display());
    let _ = append_log(ws, &msg);
}

/// Redact one file in place. Split out of `secret_redact` because a single
/// `apply_patch` can write several files and each must be handled independently
/// — one unreadable file must not abandon the rest.
fn redact_file(ws: &Workspace, path: &std::path::Path) {
    let text = match std::fs::read_to_string(path) {
        // Unreadable, or not UTF-8. Neither is evidence of a leak (binary
        // output is the common case) and neither is actionable here.
        Err(_) => return,
        Ok(t) => t,
    };
    // Cheap pre-scan (no store, no keyring, no password): is there any
    // secret-looking line at all? This runs on *every* file write the agent
    // makes, so nothing expensive or interactive may happen above this line.
    // It uses the same predicate as the rewrite below — one predicate, so the
    // two cannot drift into disagreeing about what a secret is.
    if !text.lines().any(|line| {
        parse_assignment(line).is_some_and(|(name, value)| is_secret_assignment(name, value))
    }) {
        return;
    }
    // A hook has no human attached: its stdin is the payload JSON. On the file
    // backend `secrets::open` calls rpassword, which opens /dev/tty — there is
    // nothing to read from here, and blocking the agent mid-turn on a password
    // nobody will type is the worst outcome available. "Would have to prompt"
    // is therefore the same case as "unavailable", decided before opening
    // rather than discovered by hanging.
    if crate::secrets::would_prompt_for_password() {
        report_skipped(
            ws,
            path,
            "no master password: $WS_SECRETS_PASSWORD is unset and a hook cannot prompt",
        );
        return;
    }
    let store = match crate::secrets::open(&ws.name) {
        Ok(s) => s,
        Err(e) => {
            report_skipped(ws, path, &format!("{e:#}"));
            return;
        }
    };

    // Two passes, and one store write.
    //
    // This used to call `store.get` + `store.set` **per secret-shaped line**, and
    // on the file backend each of those is a full Argon2id derivation plus a
    // re-encryption of the entire store — O(n) whole-store rewrites for one file.
    // The installer bounds every hook at 10 seconds (`hooksetup`), so a `.env`
    // with a few dozen credentials simply ran out of time, and the kill landed
    // *after* some values had been stored and *before* the file was rewritten:
    // credentials captured, plaintext still on disk, and the loud warning below
    // never reached. Deciding first and writing once removes the window.
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut collisions: Vec<String> = Vec::new();
    let existing = match store.list() {
        Ok(names) => names,
        Err(e) => {
            report_skipped(ws, path, &format!("cannot list the secret store: {e:#}"));
            return;
        }
    };

    for line in text.lines() {
        let Some((name, value)) = parse_assignment(line) else { continue };
        if !is_secret_assignment(name, value) {
            continue;
        }
        // One store, one namespace: if this NAME already holds a *different*
        // value (another file's credential), overwriting it would make
        // `ws -secrets restore` write this file's value into that file, and the
        // earlier one would be unrecoverable. Leave the line as plaintext and say
        // so. Same value, or absent, proceeds.
        if existing.iter().any(|n| n == name) {
            match store.get(name) {
                Ok(Some(v)) if v != value => {
                    collisions.push(name.to_string());
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    report_skipped(ws, path, &format!("cannot read {name} from the store: {e:#}"));
                    return;
                }
            }
        }
        pending.push((name.to_string(), value.to_string()));
    }

    for name in &collisions {
        eprintln!(
            "ws: redaction left {name} in {} alone: the secret store already holds a different \
             value under that name (from an earlier redaction); rename one of the variables or \
             store it manually.",
            path.display()
        );
        let _ = append_log(
            ws,
            &format!("redaction skipped: {name} already stored with a different value"),
        );
    }
    if pending.is_empty() {
        return;
    }

    // Store everything, then rewrite once. A failed store leaves the file
    // untouched, which is the safe direction: a placeholder for a value that was
    // never stored destroys the credential outright.
    if let Err(e) = store.set_many(&pending) {
        eprintln!(
            "ws: redaction could not store {} value(s) from {} ({e:#}); the file is unchanged.",
            pending.len(),
            path.display()
        );
        let _ = append_log(ws, &format!("redaction skipped: could not store ({e})"));
        return;
    }

    let redacted: Vec<String> = pending.iter().map(|(n, _)| n.clone()).collect();
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        match parse_assignment(line) {
            Some((name, _)) if redacted.iter().any(|n| n == name) => {
                // Preserve the original left-hand side and any surrounding quote.
                let (lhs, rhs) = line.split_once('=').unwrap(); // safe: parse_assignment matched
                let rhs_trim = rhs.trim();
                let quote = if (rhs_trim.starts_with('"') && rhs_trim.ends_with('"'))
                    || (rhs_trim.starts_with('\'') && rhs_trim.ends_with('\''))
                {
                    rhs_trim.chars().next().unwrap().to_string()
                } else {
                    String::new()
                };
                out.push_str(lhs);
                out.push('=');
                out.push_str(&quote);
                out.push_str(&placeholder_for(name));
                out.push_str(&quote);
                out.push('\n');
            }
            _ => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }

    // Every value in `redacted` is now in the store, so neither of these failures
    // may be swallowed. A failed rewrite leaves the file holding plaintext while
    // the store says it was captured — the most dangerous state this function can
    // reach — and a failed manifest write loses the record of what was captured.
    //
    // `mode_of` because this rewrites a file the *user* owns: a `.env` is often
    // 0600, and recreating it under the hook's umask would loosen it to 0644 —
    // and then `ws -secrets restore` would copy that 0644 back onto the restored
    // plaintext.
    if let Err(e) = crate::atomic::atomic_write_with_mode(path, &out, crate::atomic::mode_of(path))
    {
        eprintln!(
            "ws: redaction FAILED to rewrite {} ({e}). {} value(s) were stored but the \
             plaintext is still in that file — remove it by hand.",
            path.display(),
            redacted.len()
        );
        return;
    }
    if let Err(e) = note_manifest(ws, &redacted) {
        eprintln!(
            "ws: redacted {} value(s) from {} but could not record them in the manifest ({e}).",
            redacted.len(),
            path.display()
        );
    }
}

// The redaction rule itself lives in its own file so the population
// measurement in `tests/redact_population.rs` can include the *same* source
// rather than a copy of it. A copy is how a rule ends up measured in one place
// and shipped in another; `the_measured_rule_matches_the_shipped_one` fails if
// this include ever stops being the only definition.
include!("redact_rule.rs");

fn placeholder_for(name: &str) -> String {
    format!("{PLACEHOLDER_OPEN}{name}{PLACEHOLDER_CLOSE}")
}

/// Only names redaction could actually have written — the same charset
/// `secrets::validate_name` accepts. Anything else inside the braces is some
/// other templating system's business and is left byte-for-byte alone, rather
/// than handed to a store that would reject the name and turn one stray brace
/// into a hard failure over the whole file.
fn is_placeholder_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The result of resolving every placeholder in one file.
///
/// No `Debug`, deliberately: `text` is the file *with its credentials back in
/// it*, and a derived `Debug` is one `dbg!` or `{:?}` away from printing every
/// secret in the workspace into a log.
pub struct Restored {
    pub text: String,
    /// Placeholders replaced — occurrences, not distinct names.
    pub resolved: usize,
    /// Distinct names `lookup` had no value for, in first-seen order. Their
    /// placeholders are still in `text`, byte-for-byte.
    pub missing: Vec<String>,
}

/// Replace every `{{ws:secret:NAME}}` in `text` with `lookup(NAME)`.
///
/// A name the store does not have leaves its placeholder exactly as it was and
/// is reported: substituting an empty string, or dropping the line, silently
/// corrupts a config file, and the caller needs to be able to exit non-zero.
/// A `lookup` *error* (an unreadable or wrongly-keyed store) aborts the whole
/// file instead of degrading to "missing" — reporting "not in the store" for a
/// store nobody could read would send the user hunting for a secret that is
/// sitting right there.
pub fn resolve_placeholders(
    text: &str,
    mut lookup: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Restored> {
    let mut out = String::with_capacity(text.len());
    let mut resolved = 0usize;
    let mut missing: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(PLACEHOLDER_OPEN) {
        let (before, from_open) = rest.split_at(at);
        out.push_str(before);
        let body = &from_open[PLACEHOLDER_OPEN.len()..];
        // An unterminated or non-conforming marker is not ours: copy the opener
        // and resume scanning *after* it, so a stray `{{ws:secret:` cannot spin.
        let Some(end) = body.find(PLACEHOLDER_CLOSE) else {
            out.push_str(PLACEHOLDER_OPEN);
            rest = body;
            continue;
        };
        let name = &body[..end];
        if !is_placeholder_name(name) {
            out.push_str(PLACEHOLDER_OPEN);
            rest = body;
            continue;
        }
        match lookup(name)? {
            Some(value) => {
                out.push_str(&value);
                resolved += 1;
            }
            None => {
                out.push_str(&placeholder_for(name));
                if !missing.iter().any(|m| m == name) {
                    missing.push(name.to_string());
                }
            }
        }
        rest = &body[end + PLACEHOLDER_CLOSE.len()..];
    }
    out.push_str(rest);
    Ok(Restored { text: out, resolved, missing })
}

/// Record which credential names were captured.
///
/// Transacted: Claude issues tool calls in parallel, so two `secret-redact` hook
/// processes can be inside this read-modify-write at once, and the loser's entries
/// vanished. This file is the only record that a credential was moved into the
/// store, which makes a silently partial list the worst possible outcome.
fn note_manifest(ws: &Workspace, names: &[String]) -> std::io::Result<()> {
    let path = ws.ws_dir().join("artifacts").join("MANIFEST.json");
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::txn::transaction(&path, || note_manifest_locked(&path, names))
        .map_err(|e| std::io::Error::other(format!("{e:#}")))
}

fn note_manifest_locked(path: &std::path::Path, names: &[String]) -> anyhow::Result<()> {
    let path = path.to_path_buf();
    // Absent → start fresh; unreadable *or unparseable* → refuse. Defaulting on
    // either would write the new entry back over an empty object, losing every
    // `redacted_secrets` entry already recorded. A credential record is the one
    // thing that must never be silently dropped, so a corrupt manifest is an
    // error the caller reports rather than damage this function papers over.
    let mut val: serde_json::Value = match crate::io_read::read_or_absent(&path)? {
        Some(s) => serde_json::from_str(&s).map_err(|e| {
            anyhow::anyhow!("{} is not valid JSON ({e}); refusing to overwrite it", path.display())
        })?,
        None => serde_json::json!({}),
    };
    // Valid JSON that is not an object is corruption too, not a fresh start.
    if !val.is_object() {
        anyhow::bail!("{} is not a JSON object; refusing to overwrite it", path.display());
    }
    let arr = val
        .as_object_mut()
        .unwrap()
        .entry("redacted_secrets")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(a) = arr.as_array_mut() {
        for n in names {
            a.push(serde_json::json!({ "name": n, "at": crate::now_iso() }));
        }
    }
    crate::atomic::atomic_write(&path, serde_json::to_string_pretty(&val)?)
}

/// `ws internal hook-payload <field>` — print one field of the stdin hook JSON.
fn hook_payload(field: &str) {
    let h = hookio::read_stdin();
    let value = match field {
        "session_id" => h.session_id,
        "cwd" => h.cwd,
        "source" => h.source,
        "prompt" => h.prompt,
        "tool_name" => h.tool_name,
        "command" => h.tool_input.command,
        "agent_id" => h.agent_id.unwrap_or_default(),
        _ => String::new(),
    };
    println!("{value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    #[cfg(unix)]
    fn an_unreadable_manifest_is_never_replaced_by_one_missing_prior_entries() {
        use std::os::unix::fs::PermissionsExt;
        // Running as root defeats file permissions — the read would succeed.
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if uid == "0" {
            return;
        }

        let d = TempDir::new().unwrap();
        let ws = Workspace { name: "w".into(), root: d.path().to_path_buf() };
        let path = ws.ws_dir().join("artifacts").join("MANIFEST.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // an existing manifest already recording a prior redaction
        note_manifest(&ws, &["FIRST_SECRET".to_string()]).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        assert!(before.contains("FIRST_SECRET"), "sanity: the prior entry was recorded");

        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&path, perms).unwrap();

        let result = note_manifest(&ws, &["SECOND_SECRET".to_string()]);

        // Restore permissions before asserting so TempDir teardown works.
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).unwrap();

        assert!(result.is_err(), "note_manifest must refuse to overwrite an unreadable manifest");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "the original manifest must survive untouched, not be replaced by one missing FIRST_SECRET"
        );
    }

    /// M7. A manifest that is *readable but corrupt* used to map to `json!({})`
    /// and get written straight back, silently discarding every recorded
    /// `redacted_secrets` entry — the exact damage the unreadable-case test
    /// above pins, arriving through the other door. Truncated JSON is the
    /// realistic shape here: an interrupted write, not a hand edit.
    #[test]
    fn a_corrupt_manifest_is_refused_rather_than_silently_reset() {
        let d = TempDir::new().unwrap();
        let ws = Workspace { name: "w".into(), root: d.path().to_path_buf() };
        let path = ws.ws_dir().join("artifacts").join("MANIFEST.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        let corrupt = r#"{"redacted_secrets": [{"name": "FIRST_SECRET", "at": "2026-0"#;
        std::fs::write(&path, corrupt).unwrap();

        let result = note_manifest(&ws, &["SECOND_SECRET".to_string()]);

        assert!(result.is_err(), "a corrupt manifest must be an error, not a fresh start");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            corrupt,
            "the corrupt bytes must survive so the prior entry is recoverable by hand"
        );
        // Discriminating: the old behaviour left a *valid* file that parsed and
        // contained SECOND_SECRET but not FIRST_SECRET. Assert that shape is gone.
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("SECOND_SECRET"), "must not have written the new entry");
        assert!(after.contains("FIRST_SECRET"), "must not have dropped the prior entry");
    }

    /// Claude's shape: one file, named directly.
    #[test]
    fn a_claude_write_payload_names_exactly_the_one_file_it_wrote() {
        let h = hookio::parse(
            r#"{"tool_name":"Write","cwd":"/w","tool_input":{"file_path":"/w/.env"}}"#,
        );
        assert_eq!(written_paths(&h), vec![std::path::PathBuf::from("/w/.env")]);
    }

    /// Codex's shape, verbatim from a captured Codex CLI 0.145.0 payload: the
    /// target is inside the patch envelope and `file_path` is absent entirely.
    /// Before this, `written_paths` had nothing to return and redaction was a
    /// no-op on Codex even with the matcher fixed.
    #[test]
    fn a_codex_apply_patch_payload_names_the_file_inside_the_envelope() {
        let h = hookio::parse(
            r#"{"tool_name":"apply_patch","cwd":"/w","tool_input":{"command":"*** Begin Patch\n*** Add File: /w/.env\n+API_KEY=abc\n*** End Patch"}}"#,
        );
        assert_eq!(written_paths(&h), vec![std::path::PathBuf::from("/w/.env")]);
    }

    /// One patch can touch several files, and a single-path return would silently
    /// redact the first and leave credentials in the rest.
    #[test]
    fn a_multi_file_patch_names_every_written_file_and_skips_deletions() {
        let patch = "*** Begin Patch\n\
                     *** Add File: a.env\n+A_KEY=1\n\
                     *** Update File: /abs/b.env\n+B_TOKEN=2\n\
                     *** Delete File: c.env\n\
                     *** Move to: d.env\n\
                     *** End Patch";
        let raw = serde_json::json!({
            "tool_name": "apply_patch",
            "cwd": "/work",
            "tool_input": { "command": patch }
        })
        .to_string();
        let got = written_paths(&hookio::parse(&raw));

        // Relative paths resolve against cwd; absolute ones are left alone.
        assert!(got.contains(&std::path::PathBuf::from("/work/a.env")), "{got:?}");
        assert!(got.contains(&std::path::PathBuf::from("/abs/b.env")), "{got:?}");
        assert!(got.contains(&std::path::PathBuf::from("/work/d.env")), "Move to target: {got:?}");
        // A deleted file has no content left to scan, and scanning it would be an error.
        assert!(
            !got.contains(&std::path::PathBuf::from("/work/c.env")),
            "deletion must be skipped: {got:?}"
        );
        assert_eq!(got.len(), 3, "exactly the three written files: {got:?}");
    }

    /// A patch that writes nothing must produce no targets rather than, say, the
    /// workspace root — which `PathBuf::from(cwd).join("")` would have yielded.
    #[test]
    fn a_patch_with_no_file_headers_yields_no_targets() {
        let h = hookio::parse(
            r#"{"tool_name":"apply_patch","cwd":"/w","tool_input":{"command":"*** Begin Patch\n*** End Patch"}}"#,
        );
        assert!(written_paths(&h).is_empty());
    }

    /// Valid JSON of the wrong type is corruption too. `[]` used to be replaced
    /// by `{}` and written back, which is the same silent data loss.
    #[test]
    fn a_manifest_that_is_valid_json_but_not_an_object_is_refused() {
        let d = TempDir::new().unwrap();
        let ws = Workspace { name: "w".into(), root: d.path().to_path_buf() };
        let path = ws.ws_dir().join("artifacts").join("MANIFEST.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"["FIRST_SECRET"]"#).unwrap();

        assert!(note_manifest(&ws, &["SECOND".to_string()]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"["FIRST_SECRET"]"#);
    }

    // ---------- task 4: two-signal classification ----------

    /// The four false positives the name-only classifier produced, plus the
    /// credentials the two-signal one must still catch. One table, because the
    /// property being pinned is the *pair* of decisions: a change that fixes
    /// one column by breaking the other is not a fix.
    #[test]
    fn classification_needs_both_a_credential_name_and_a_credential_value() {
        for (name, value) in [
            // The advertised false positives: credential-shaped NAME, plainly
            // non-credential VALUE.
            ("PASSWORD_MIN_LENGTH", "8"),
            ("TOKENIZER", "gpt2"),
            ("TOKEN_BUDGET", "4096"),
            ("SECRET_SCAN_ENABLED", "true"),
            ("API_KEY_ENABLED", "FALSE"), // stop-word, case-insensitively
            ("SESSION_TOKEN_TTL", "3600000000"), // long but purely digits
            ("TOKEN_HEADER", "X-Auth Token"), // whitespace: prose, not a token
            ("API_KEY", ""),              // nothing to store
            // Instructional placeholders, found by measuring the rule against a
            // real tree: every `.env.example` in it fired on documentation.
            ("BOT_TOKEN", "your_discord_bot_token"),
            ("TMDB_API_KEY", "your_tmdb_api_key_here"),
            ("SIGNING_KEY", "<paste-the-signing-key-here>"),
            ("DB_PASSWORD", "${POSTGRES_PASSWORD}"),
            ("ADMIN_PASSWORD", "changeme-before-deploy"),
            // No name signal, however credential-shaped the value looks.
            ("PORT", "8080"),
            ("MONKEY", "banana"),
            ("HOMEPAGE_URL", "https://example.com/some/long/path"),
        ] {
            assert!(!is_secret_assignment(name, value), "{name}={value:?} must NOT be redacted");
        }

        for (name, value) in [
            ("AWS_ACCESS_KEY_ID", "AKIA0123456789EXAMPLE"),
            ("GITHUB_PAT", "github_pat_11ABCDEFG0123456789"),
            ("API_KEY", "supersecret123"),
            ("MY_PASSWORD", "correcthorsebatterystaple"),
            ("SENTRY_DSN", "https://abc123@o1.ingest.sentry.io/2"),
            ("SLACK_WEBHOOK", "https://hooks.slack.com/services/T0/B0/xxxxxxxx"),
            ("SIGNING_PASSPHRASE", "a-long-enough-passphrase"),
            ("SERVICE_CREDENTIAL", "abcdefghijkl"), // exactly the length floor
            ("AUTH_BEARER", "eyJhbGciOiJIUzI1NiJ9.e30.x"),
            // A known prefix wins on its own: `sk-abc` is under the length
            // floor and is still unmistakably an OpenAI key.
            ("OPENAI_TOKEN", "sk-abc"),
        ] {
            assert!(is_secret_assignment(name, value), "{name}={value:?} MUST be redacted");
        }
    }

    /// A line already redacted must never be a candidate again: re-storing the
    /// placeholder as if it were the value overwrites the real secret in the
    /// store with the literal text `{{ws:secret:NAME}}`, destroying it.
    #[test]
    fn an_already_redacted_line_is_not_a_candidate() {
        assert!(!is_secret_assignment("API_KEY", "{{ws:secret:API_KEY}}"));
    }

    /// `PAT` as a substring would redact half a build config. As a whole
    /// `_`-separated segment it catches exactly the thing it is for.
    #[test]
    fn pat_is_a_name_signal_only_as_a_whole_segment() {
        for yes in ["GITHUB_PAT", "PAT", "pat", "GH_PAT_OLD"] {
            assert!(name_looks_secret(yes), "{yes} is a personal access token name");
        }
        for no in ["PATH", "PATTERN_FILE", "XPATH_QUERY", "PATCH_LEVEL", "COMPATIBILITY"] {
            assert!(!name_looks_secret(no), "{no} must not match PAT");
        }
    }

    // ---------- task 4: path containment ----------

    /// Containment must survive a symlinked root, and this is not hypothetical:
    /// on macOS `/tmp` and `/var` are symlinks into `/private`, so a temp-rooted
    /// workspace — every workspace in this crate's own test suite — reaches this
    /// function with the two sides spelled differently. Canonicalizing only one
    /// side rejects every write in such a workspace.
    #[test]
    #[cfg(unix)]
    fn containment_holds_when_either_side_is_reached_through_a_symlink() {
        let d = TempDir::new().unwrap();
        let real = d.path().join("real-root");
        std::fs::create_dir_all(&real).unwrap();
        let link = d.path().join("link-root");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(real.join(".env"), "x").unwrap();

        assert!(contained(&link, &real.join(".env")).is_ok(), "root via symlink");
        assert!(contained(&real, &link.join(".env")).is_ok(), "file via symlink");
    }

    /// The hook redacted whatever path the payload named. Each of these is a
    /// different way to name a file the workspace has no business rewriting.
    #[test]
    fn a_path_outside_the_root_is_refused_however_it_is_spelled() {
        let d = TempDir::new().unwrap();
        let root = d.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(d.path().join("outside.env"), "API_KEY=x").unwrap();

        let err = contained(&root, &d.path().join("outside.env")).unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");

        // Spelled as a traversal from inside the root, resolving to that same file.
        let err = contained(&root, &root.join("../outside.env")).unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");

        // Fail-closed: an unresolvable path is refused, not compared literally.
        assert!(contained(&root, &root.join("never-existed.env")).is_err());
    }

    /// The case a textual prefix check passes and a resolved one catches: a
    /// symlink *inside* the workspace pointing at a credential file outside it.
    #[test]
    #[cfg(unix)]
    fn a_symlink_out_of_the_workspace_is_not_inside_it() {
        let d = TempDir::new().unwrap();
        let root = d.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let outside = d.path().join("credentials");
        std::fs::write(&outside, "API_KEY=realsecret123\n").unwrap();
        let bait = root.join("innocent.env");
        std::os::unix::fs::symlink(&outside, &bait).unwrap();

        let err = contained(&root, &bait).unwrap_err();
        assert!(err.contains("outside the workspace root"), "{err}");
    }

    // ---------- task 4: placeholder resolution ----------

    #[test]
    fn resolve_placeholders_replaces_every_occurrence_and_counts_them() {
        let text = "A={{ws:secret:A}}\nB={{ws:secret:A}} {{ws:secret:B}}\n";
        let got = resolve_placeholders(text, |n| Ok(Some(format!("<{n}>")))).unwrap();
        assert_eq!(got.text, "A=<A>\nB=<A> <B>\n");
        assert_eq!(got.resolved, 3, "occurrences, not distinct names");
        assert!(got.missing.is_empty());
    }

    /// An unknown name must keep its placeholder — substituting an empty string
    /// or dropping the line silently corrupts the file — and be reported once
    /// however many times it appears, so the caller's error message is readable.
    #[test]
    fn an_unknown_name_keeps_its_placeholder_and_is_reported_once() {
        let text = "A={{ws:secret:A}}\nB={{ws:secret:GONE}}\nC={{ws:secret:GONE}}\n";
        let got =
            resolve_placeholders(text, |n| Ok(if n == "A" { Some("v".to_string()) } else { None }))
                .unwrap();
        assert_eq!(got.text, "A=v\nB={{ws:secret:GONE}}\nC={{ws:secret:GONE}}\n");
        assert_eq!(got.resolved, 1);
        assert_eq!(got.missing, vec!["GONE".to_string()]);
    }

    /// A store error is not a missing secret. Degrading one to the other would
    /// tell the user their credential was never stored — sending them to
    /// re-create a value that is sitting in a store they mistyped the password
    /// for — and would write the half-resolved file back.
    #[test]
    fn a_lookup_error_aborts_the_file_rather_than_reading_as_missing() {
        // Matched rather than `unwrap_err`'d: `Restored` deliberately has no
        // `Debug`, because its `text` holds restored plaintext credentials and a
        // derived one would print them into any panic message.
        let err = match resolve_placeholders("A={{ws:secret:A}}\n", |_| {
            Err(anyhow::anyhow!("wrong password or corrupt secrets file"))
        }) {
            Err(e) => e,
            Ok(_) => panic!("a store error must not resolve to a rewritten file"),
        };
        assert!(err.to_string().contains("wrong password"), "{err}");
    }

    /// Braces this hook never wrote belong to somebody else's templating and
    /// must survive byte-for-byte — including a malformed one, which must not
    /// reach a store that validates names, and must not loop the scanner.
    #[test]
    fn markers_redaction_never_wrote_are_left_untouched() {
        let text = "x={{ws:secret:UNTERMINATED\ny={{ws:secret:not a name}}\nz={{ other }}\n";
        let got = resolve_placeholders(text, |_: &str| -> Result<Option<String>> {
            panic!("the store must not be consulted for a marker we did not write")
        })
        .unwrap();
        assert_eq!(got.text, text);
        assert_eq!(got.resolved, 0);
        assert!(got.missing.is_empty());
    }

    /// The round trip, at the level where both halves are visible: what
    /// `redact_file` writes is exactly what `resolve_placeholders` reads.
    #[test]
    fn the_placeholder_writer_and_reader_agree() {
        let written = placeholder_for("API_KEY");
        let got = resolve_placeholders(&written, |n| Ok(Some(format!("value-of-{n}")))).unwrap();
        assert_eq!(got.text, "value-of-API_KEY");
        assert_eq!(got.resolved, 1);
    }

    // ---- task_check -------------------------------------------------------
    //
    // `task_check` resolves `task_prompt` through `config::load()`, which reads
    // the process-global XDG_CONFIG_HOME. `.cargo/config.toml` pins
    // RUST_TEST_THREADS=1 today, which happens to serialize these, but that is a
    // project-wide default this module shouldn't depend on — under
    // `cargo test -- --test-threads=4` one test's config dir would leak into
    // another's. Serialize explicitly, as `registry`'s tests do.
    static TASK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn task_lock() -> std::sync::MutexGuard<'static, ()> {
        TASK_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A workspace whose config dir is a fresh temp dir, so `config::load()`
    /// yields defaults (`task_prompt = true`) rather than the developer's own
    /// config. The returned TempDir owns both and must outlive the guard.
    fn task_ws() -> (TempDir, Workspace) {
        let d = TempDir::new().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", d.path().join("cfg"));
        let root = d.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let ws = Workspace { name: "w".into(), root };
        (d, ws)
    }

    /// The queue is the normal state of a workspace: empty. A prompt here would
    /// fire on every single stop of every workspace that has never used tasks.
    #[test]
    fn an_empty_queue_is_silent_and_leaves_no_stamp() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();

        assert!(task_check(&ws).is_none(), "absent queue file");

        let id = crate::queue::add(&ws.queue_tasks(), "t", "a").unwrap();
        crate::queue::remove(&ws.queue_tasks(), &id).unwrap();
        assert!(task_check(&ws).is_none(), "drained queue");

        assert!(
            !ws.local_dir().join("task-prompt.stamp").exists(),
            "nothing was asked, so nothing may be recorded as asked"
        );
    }

    /// The core contract: fire once per *change* to the queue, not once per
    /// turn. A per-turn nag would make `/ws:task` unusable — the whole point of
    /// capturing is that it does not derail the current thread — so a decline
    /// has to be durable across stops.
    #[test]
    fn a_decline_is_durable_until_a_new_task_is_captured() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        crate::queue::add(&ws.queue_tasks(), "first thing", "a").unwrap();

        let first = task_check(&ws).expect("a pending task must be surfaced");
        assert!(first.contains("first thing"), "{first}");

        assert!(
            task_check(&ws).is_none(),
            "asking again about an unchanged queue is the nag this stamp exists to prevent"
        );

        crate::queue::add(&ws.queue_tasks(), "second thing", "a").unwrap();
        assert!(
            task_check(&ws).is_some(),
            "a newly captured task is a change, and must re-open the question"
        );
    }

    /// The directive names the *oldest* pending task while the stamp tracks the
    /// *newest*. Those are different tasks once the queue has more than one, and
    /// conflating them would break both halves: the stamp would stop suppressing
    /// repeats, and `ws -task rm 1` — which takes the 1-based position in
    /// `ws -task list`, not an id — would retire the wrong task.
    #[test]
    fn the_directive_names_the_oldest_task_while_the_stamp_tracks_the_newest() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        crate::queue::add(&ws.queue_tasks(), "oldest thing", "a").unwrap();
        let newest = crate::queue::add(&ws.queue_tasks(), "newest thing", "a").unwrap();

        let directive = task_check(&ws).unwrap();
        assert!(directive.contains("oldest thing"), "{directive}");
        assert!(!directive.contains("newest thing"), "{directive}");
        assert!(directive.contains("2 captured tasks"), "{directive}");
        assert!(directive.contains("ws -task rm 1"), "{directive}");

        let stamp = std::fs::read_to_string(ws.local_dir().join("task-prompt.stamp")).unwrap();
        assert_eq!(stamp.trim(), newest);
    }

    /// Retiring the task that was asked about, while a newer one is still
    /// pending, must re-open the question rather than stay suppressed: the
    /// stamped id is gone from the pending set, so the oldest is now a task the
    /// user has never been asked about.
    #[test]
    fn dropping_the_asked_about_task_re_opens_the_question_for_the_next_one() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        let first = crate::queue::add(&ws.queue_tasks(), "first thing", "a").unwrap();
        task_check(&ws).expect("first prompt");

        crate::queue::remove(&ws.queue_tasks(), &first).unwrap();
        crate::queue::add(&ws.queue_tasks(), "later thing", "a").unwrap();

        let directive = task_check(&ws).expect("the remaining task has never been surfaced");
        assert!(directive.contains("later thing"), "{directive}");
    }

    /// `task_prompt = false` is the opt-out for people who want the queue to
    /// stay a passive list. It must suppress the prompt without consuming the
    /// queue state, so turning it back on still surfaces what is waiting.
    #[test]
    fn the_task_prompt_config_key_switches_it_off_without_consuming_the_queue() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        crate::queue::add(&ws.queue_tasks(), "a thing", "a").unwrap();

        let cfg = crate::config::config_path();
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(&cfg, "task_prompt = false\n").unwrap();
        assert!(task_check(&ws).is_none(), "opted out");

        std::fs::write(&cfg, "task_prompt = true\n").unwrap();
        let directive = task_check(&ws).expect("opting back in surfaces the waiting task");
        assert!(directive.contains("a thing"), "{directive}");
    }

    /// Singular/plural on the count. Cosmetic, but the directive is read
    /// verbatim by the agent and "1 captured tasks" reads as a bug in ws.
    #[test]
    fn the_count_agrees_with_the_number_of_tasks() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        crate::queue::add(&ws.queue_tasks(), "only thing", "a").unwrap();
        assert!(task_check(&ws).unwrap().contains("1 captured task waiting"));

        crate::queue::add(&ws.queue_tasks(), "other thing", "a").unwrap();
        assert!(task_check(&ws).unwrap().contains("2 captured tasks waiting"));
    }

    // ---- notebook_check ---------------------------------------------------
    //
    // Shares `task_lock`/`task_ws` with the section above: `notebook_check`
    // reads `notebook_prompt` through the same process-global config path.

    /// Write a notebook whose mtime is old enough that the reminder considers
    /// this turn's findings unrecorded.
    fn stale_notebook(ws: &Workspace) {
        let dir = ws.notebook_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let nb = dir.join("notebook.a.md");
        std::fs::write(&nb, "# Notebook\n").unwrap();
        std::process::Command::new("touch").args(["-t", "200001010000"]).arg(&nb).status().unwrap();
    }

    /// A workspace nobody has written a notebook in has nothing to be reminded
    /// about, and a notebook written this turn is already the record the
    /// reminder is asking for.
    #[test]
    fn nothing_to_record_is_silent() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        assert!(notebook_check(&ws).is_none(), "no notebook has ever been written");

        let dir = ws.notebook_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notebook.a.md"), "# Notebook\n").unwrap();
        assert!(notebook_check(&ws).is_none(), "written just now");
    }

    /// The cooldown is what keeps the reminder from derailing a long run. It
    /// used to be five minutes, so a session that worked for an hour without
    /// touching its notebook was interrupted a dozen times.
    #[test]
    fn the_reminder_fires_once_then_holds_for_the_cooldown() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        stale_notebook(&ws);

        let first = notebook_check(&ws).expect("a stale notebook is worth one reminder");
        assert!(first.contains("Notebook check"), "{first}");
        assert!(notebook_check(&ws).is_none(), "the cooldown must suppress the next stop");

        // Age the stamp past the cooldown: the question re-opens.
        let stamp = ws.local_dir().join("notebook-reminder.stamp");
        std::process::Command::new("touch")
            .args(["-t", "200001010000"])
            .arg(&stamp)
            .status()
            .unwrap();
        assert!(notebook_check(&ws).is_some(), "a cooled-down stamp reminds again");
    }

    /// `notebook_prompt = false` is the full opt-out, and it must not leave a
    /// stamp behind: turning it back on should behave like a first stop, not
    /// like one already inside a cooldown.
    #[test]
    fn the_notebook_prompt_config_key_switches_it_off() {
        let _guard = task_lock();
        let (_d, ws) = task_ws();
        stale_notebook(&ws);

        let cfg = crate::config::config_path();
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(&cfg, "notebook_prompt = false\n").unwrap();
        assert!(notebook_check(&ws).is_none(), "opted out");
        assert!(
            !ws.local_dir().join("notebook-reminder.stamp").exists(),
            "nothing was asked, so nothing may be recorded as asked"
        );

        std::fs::write(&cfg, "notebook_prompt = true\n").unwrap();
        assert!(notebook_check(&ws).is_some(), "opting back in reminds again");
    }
}
