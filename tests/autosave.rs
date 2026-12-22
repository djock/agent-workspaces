//! Crash recovery, through the hooks that actually drive it.
//!
//! The unit tests in `src/autosave.rs` cover the snapshot mechanism. These cover
//! the wiring: that a turn ending takes a snapshot at all, that a session ending
//! cleanly leaves nothing behind, and that a launch after a crash says so.

mod common;
use common::Env;
use predicates::prelude::*;

/// A workspace on a real git repo, with one commit so HEAD exists.
fn workspace(env: &Env, name: &str) -> std::path::PathBuf {
    let proj = env.home.path().join(name);
    std::fs::create_dir_all(&proj).unwrap();
    for args in
        [vec!["init", "-q"], vec!["config", "user.email", "t@t"], vec!["config", "user.name", "t"]]
    {
        std::process::Command::new("git").arg("-C").arg(&proj).args(&args).output().unwrap();
    }
    std::fs::write(proj.join("tracked.txt"), "committed\n").unwrap();
    for args in [vec!["add", "."], vec!["commit", "-q", "-m", "first"]] {
        std::process::Command::new("git").arg("-C").arg(&proj).args(&args).output().unwrap();
    }
    env.cmd().current_dir(&proj).args(["-adopt", name]).assert().success();
    proj
}

/// Drive one hook the way the agent does: payload on stdin, workspace in env.
fn hook(
    env: &Env,
    name: &str,
    root: &std::path::Path,
    handler: &str,
    session: &str,
) -> assert_cmd::Command {
    let mut c = env.cmd();
    c.env("WS_WORKSPACE", name)
        .env("WS_DIR", root)
        .env("WS_AGENT", "claude")
        .current_dir(root)
        .args(["internal", handler])
        .write_stdin(format!(r#"{{"session_id":"{session}"}}"#));
    c
}

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_turn_ending_saves_uncommitted_work_where_git_can_find_it() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("tracked.txt"), "an hour of edits\n").unwrap();
    std::fs::write(proj.join("untracked.txt"), "never added\n").unwrap();

    hook(&env, "proj", &proj, "stop", "conv-a").assert().success();

    let r = "refs/ws/session/conv-a";
    assert_eq!(git(&proj, &["show", &format!("{r}:tracked.txt")]), "an hour of edits");
    assert_eq!(git(&proj, &["show", &format!("{r}:untracked.txt")]), "never added");
}

/// The snapshot must be invisible to everything the user looks at. A save point
/// they have to notice is one they will trip over.
#[test]
fn snapshots_leave_the_users_git_state_untouched() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("staged.txt"), "staged on purpose\n").unwrap();
    std::process::Command::new("git")
        .arg("-C")
        .arg(&proj)
        .args(["add", "staged.txt"])
        .output()
        .unwrap();
    std::fs::write(proj.join("loose.txt"), "not staged\n").unwrap();
    let status_before = git(&proj, &["status", "--porcelain"]);
    let head_before = git(&proj, &["rev-parse", "HEAD"]);

    hook(&env, "proj", &proj, "stop", "conv-a").assert().success();

    assert_eq!(git(&proj, &["status", "--porcelain"]), status_before);
    assert_eq!(git(&proj, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(git(&proj, &["branch", "--list"]).matches('\n').count(), 0, "no new branch");
    assert_eq!(git(&proj, &["stash", "list"]), "", "the stash is not ws's to use");
}

#[test]
fn a_clean_session_end_leaves_nothing_to_recover() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();
    hook(&env, "proj", &proj, "stop", "conv-a").assert().success();
    assert!(!git(&proj, &["for-each-ref", "refs/ws/session"]).is_empty(), "snapshot taken");

    hook(&env, "proj", &proj, "session-end", "conv-a").assert().success();

    assert_eq!(
        git(&proj, &["for-each-ref", "refs/ws/session"]),
        "",
        "a session that ended on purpose is not a crash"
    );
}

/// Launch `name` and hand back what it printed.
fn launch(env: &Env, name: &str, root: &std::path::Path) -> String {
    let claude = env.fake_claude();
    let out = env
        .cmd()
        .env("WS_CLAUDE_BIN", &claude)
        .env("WS_NO_EXEC", "1")
        .current_dir(root)
        .arg(name)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// A session that died after saving: pid 0 is never a running process.
fn crash(env: &Env, name: &str, root: &std::path::Path, session: &str) {
    hook(env, name, root, "stop", session).env("WS_SESSION_PID", "0").assert().success();
}

fn commit_all(root: &std::path::Path) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "saved"]);
}

/// The whole point: work that exists nowhere but in a backup is announced, in
/// one line, with the command that gets it back and no git to copy.
#[test]
fn a_launch_reports_lost_work_in_one_line() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "an hour of unsaved work\n").unwrap();
    for i in 0..5 {
        crash(&env, "proj", &proj, &format!("conv-{i}"));
    }
    std::fs::remove_file(proj.join("a.txt")).unwrap();

    let out = launch(&env, "proj", &proj);
    let lines: Vec<&str> = out.lines().filter(|l| l.contains("recover")).collect();
    assert_eq!(lines.len(), 1, "{out}");
    assert!(lines[0].contains("1 file") && lines[0].contains("ws proj -recover"), "{out}");
    assert!(!out.contains("refs/") && !out.contains("HEAD"), "{out}");
}

/// A crash does not touch the disk. While the files are still there, there is
/// nothing to recover and nothing to say.
#[test]
fn a_crash_that_lost_nothing_is_silent() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();
    crash(&env, "proj", &proj, "conv-a");
    assert!(!launch(&env, "proj", &proj).contains("recover"));

    // Edited further since: the disk is ahead of the backup.
    std::fs::write(proj.join("a.txt"), "work\nand more\n").unwrap();
    assert!(!launch(&env, "proj", &proj).contains("recover"));
}

#[test]
fn work_committed_since_is_silent() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("same.txt"), "work\n").unwrap();
    std::fs::write(proj.join("draft.txt"), "first draft\n").unwrap();
    crash(&env, "proj", &proj, "conv-a");
    std::fs::write(proj.join("draft.txt"), "final\n").unwrap();
    commit_all(&proj);
    // Committed and later removed on purpose: still in history, not lost.
    std::fs::remove_file(proj.join("same.txt")).unwrap();
    commit_all(&proj);
    assert!(!launch(&env, "proj", &proj).contains("recover"));
}

/// `git checkout -- file` over uncommitted edits: the file exists, the work does not.
#[test]
fn edits_that_were_reverted_are_reported() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("tracked.txt"), "an hour of edits\n").unwrap();
    crash(&env, "proj", &proj, "conv-a");
    git(&proj, &["checkout", "--", "tracked.txt"]);
    assert!(launch(&env, "proj", &proj).contains("ws proj -recover"));
}

#[test]
fn recover_lists_the_files_in_plain_words() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    let recover = |args: &[&str]| {
        let out = env.cmd().current_dir(&proj).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    assert!(recover(&["proj", "-recover"]).contains("Nothing to recover"));

    std::fs::write(proj.join("lost note.txt"), "one\ntwo\n").unwrap();
    std::fs::write(proj.join("kept.txt"), "draft\n").unwrap();
    crash(&env, "proj", &proj, "conv-a");
    std::fs::remove_file(proj.join("lost note.txt")).unwrap();
    std::fs::write(proj.join("kept.txt"), "final\n").unwrap();

    let out = recover(&["proj", "-recover"]);
    assert!(out.contains("lost note.txt") && out.contains("2 lines"), "{out}");
    assert!(!out.contains("kept.txt") && out.contains("--all"), "{out}");
    assert!(!out.contains("refs/"), "{out}");
    assert!(recover(&["proj", "-recover", "--all"]).contains("kept.txt"));
}

/// An agent run started from another folder inherits this workspace's env. Its
/// start was ignored, but every turn it ended still backed up this workspace.
#[test]
fn a_session_started_elsewhere_leaves_no_backup() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();
    let start = |cwd: &std::path::Path, source: &str| {
        let body = serde_json::json!({
            "session_id": "conv-x", "source": source, "cwd": cwd.to_str().unwrap()
        });
        hook(&env, "proj", &proj, "session-start", "conv-x")
            .write_stdin(body.to_string())
            .assert()
            .success();
    };
    start(env.home.path(), "startup");
    hook(&env, "proj", &proj, "stop", "conv-x").assert().success();
    hook(&env, "proj", &proj, "session-end", "conv-x").assert().success();
    assert_eq!(git(&proj, &["for-each-ref", "refs/ws/session"]), "");
    let timeline = std::fs::read_to_string(proj.join(".ws/timeline.jsonl")).unwrap_or_default();
    assert!(!timeline.contains("\"closed\""), "{timeline}");

    // The same conversation opened here is this workspace's again.
    start(&proj, "resume");
    hook(&env, "proj", &proj, "stop", "conv-x").assert().success();
    assert!(git(&proj, &["for-each-ref", "refs/ws/session"]).contains("conv-x"));
}

/// `/clear` after the agent moved to another folder is still our session.
#[test]
fn a_cleared_session_keeps_its_backups_wherever_it_stands() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();
    let body = serde_json::json!({
        "session_id": "conv-x", "source": "clear", "cwd": env.home.path().to_str().unwrap()
    });
    hook(&env, "proj", &proj, "session-start", "conv-x")
        .write_stdin(body.to_string())
        .assert()
        .success();
    hook(&env, "proj", &proj, "stop", "conv-x").assert().success();
    assert!(git(&proj, &["for-each-ref", "refs/ws/session"]).contains("conv-x"));
}

/// A snapshot whose owner is still running belongs to a live session — a second
/// terminal, or a linked worktree sharing this ref namespace. Reporting it as a
/// crash would cry wolf on every launch for as long as that session lives.
#[test]
fn a_live_sessions_snapshot_is_not_reported_at_launch() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();
    // The launch hands the session's pid to its hooks; this test process stands
    // in for the agent, alive for as long as the test runs. The hook itself has
    // exited by the time the launch below looks, which is what the old snapshot
    // recorded — and what made every live session look crashed.
    hook(&env, "proj", &proj, "stop", "conv-live")
        .env("WS_SESSION_PID", std::process::id().to_string())
        .assert()
        .success();
    std::fs::remove_file(proj.join("a.txt")).unwrap();

    let claude = env.fake_claude();
    env.cmd()
        .env("WS_CLAUDE_BIN", &claude)
        .env("WS_NO_EXEC", "1")
        .current_dir(&proj)
        .arg("proj")
        .assert()
        .success()
        .stdout(predicate::str::contains("-recover").not());
}

/// Outside a git repo there is nothing to snapshot, and the hook must still
/// succeed — most of what ws manages is a git repo, but not all of it.
#[test]
fn a_workspace_that_is_not_a_repo_is_left_alone() {
    let env = Env::new();
    let proj = env.home.path().join("plain");
    std::fs::create_dir_all(&proj).unwrap();
    env.cmd().current_dir(&proj).args(["-adopt", "plain"]).assert().success();
    std::fs::write(proj.join("a.txt"), "work\n").unwrap();

    hook(&env, "plain", &proj, "stop", "conv-a").assert().success();
}

/// Linked worktrees share the ref namespace. A snapshot taken in one checkout
/// is not reported (or offered for restore) in another.
#[test]
fn a_snapshot_from_another_checkout_is_not_reported_here() {
    let env = Env::new();
    let proj = workspace(&env, "proj");
    let other = env.home.path().join("other-checkout");
    git(&proj, &["worktree", "add", "-q", "-b", "side", other.to_str().unwrap()]);
    std::fs::write(other.join("a.txt"), "work\n").unwrap();
    // A crashed session over there: pid 0 is never alive.
    hook(&env, "proj", &other, "stop", "conv-there").env("WS_SESSION_PID", "0").assert().success();
    assert!(!git(&proj, &["for-each-ref", "refs/ws/session"]).trim().is_empty());

    let claude = env.fake_claude();
    env.cmd()
        .env("WS_CLAUDE_BIN", &claude)
        .env("WS_NO_EXEC", "1")
        .current_dir(&proj)
        .arg("proj")
        .assert()
        .success()
        .stdout(predicate::str::contains("-recover").not());
}
