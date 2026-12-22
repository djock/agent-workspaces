//! What a crash actually lost, and getting it back.
//!
//! `autosave` keeps a backup per conversation. Most backups left behind hold
//! nothing the user lacks: a crash does not touch the disk, and the work is
//! usually committed soon after. Listing the backups themselves therefore
//! printed screens of refs about nothing. This module asks the question the
//! user has instead — is there work that exists *only* in a backup? — and says
//! nothing at launch when there is none.

use crate::autosave::{self, Snapshot};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// One file whose backed-up content is neither on disk nor in a commit.
#[derive(Debug, Clone, PartialEq)]
pub struct Lost {
    /// Relative to the top of the repository.
    pub path: String,
    /// The backup holding it.
    commit: String,
    blob: String,
    when: String,
    /// Something is at that path today, so restoring replaces it.
    on_disk: bool,
}

#[derive(Debug, Default)]
pub struct Survey {
    top: PathBuf,
    /// Work that exists only in a backup, newest backup first.
    pub lost: Vec<Lost>,
    /// Backed-up versions the user has since moved past: the file was edited
    /// further, or committed later. Not news, but not deleted either.
    pub older: Vec<Lost>,
    backups: Vec<Snapshot>,
}

/// What git knows was saved since a backup's base commit.
#[derive(Default)]
struct Saved {
    blobs: HashSet<String>,
    /// When each path was last committed.
    paths: HashMap<String, i64>,
}

pub fn survey(root: &Path) -> Survey {
    let mut backups = autosave::orphans(root, None);
    if backups.is_empty() {
        return Survey::default();
    }
    let Some(top) = crate::git::maybe(root, &["rev-parse", "--show-toplevel"]) else {
        return Survey::default();
    };
    backups.sort_by_key(|b| std::cmp::Reverse(b.when_unix));
    let mut out = Survey { top: PathBuf::from(top), ..Survey::default() };
    let mut sessions = HashSet::new();
    let mut seen = HashSet::new();
    let mut saved: HashMap<Option<String>, Saved> = HashMap::new();
    for b in &backups {
        // Every backup holds the whole tree, so a session's newest one stands
        // for all of them.
        if let (Some(pid), Some(start)) = (b.pid, &b.start) {
            if !sessions.insert((pid, start.clone())) {
                continue;
            }
        }
        let base = b.base.clone().filter(|c| {
            crate::git::maybe(&out.top, &["rev-parse", "--verify", &format!("{c}^{{commit}}")])
                .is_some()
        });
        let changed: Vec<_> = changed(&out.top, base.as_deref(), &b.commit)
            .into_iter()
            .filter(|(path, _)| seen.insert(path.clone()))
            .collect();
        let saved =
            saved.entry(base.clone()).or_insert_with(|| saved_since(&out.top, base.as_deref()));
        let on_disk = disk_blobs(&out.top, &changed);
        for (path, blob) in changed {
            let there = std::fs::symlink_metadata(out.top.join(&path)).is_ok();
            let disk = on_disk.get(&path);
            if saved.blobs.contains(&blob) || disk == Some(&blob) {
                continue;
            }
            let committed_later = saved.paths.get(&path).is_some_and(|t| {
                // Without a base the history also holds commits from before the
                // backup, so a tie in the same second proves nothing.
                *t > b.when_unix || (base.is_some() && *t == b.when_unix)
            });
            // Different from the backup and from the last commit: somebody
            // edited it after the backup was taken. Equal to the last commit
            // means the edits were thrown away, which is a loss.
            let edited_later = there
                && disk.is_none_or(|d| {
                    crate::git::maybe(&out.top, &["rev-parse", &format!("HEAD:{path}")]).as_ref()
                        != Some(d)
                });
            let file = Lost {
                path,
                commit: b.commit.clone(),
                blob,
                when: when_label(&b.when),
                on_disk: there,
            };
            if committed_later || edited_later {
                out.older.push(file);
            } else {
                out.lost.push(file);
            }
        }
    }
    out.backups = backups;
    out
}

/// Files a backup added or changed relative to `base`, with their content id.
/// Deletions lose nothing, and a nested repository's entry is only a pointer.
fn changed(top: &Path, base: Option<&str>, commit: &str) -> Vec<(String, String)> {
    let empty;
    let from = match base {
        Some(b) => b,
        None if crate::git::maybe(top, &["rev-parse", "--verify", "HEAD"]).is_some() => "HEAD",
        None => {
            empty = crate::git::maybe(top, &["hash-object", "-t", "tree", "/dev/null"])
                .unwrap_or_default();
            &empty
        }
    };
    let Ok(raw) = crate::git::ok(
        top,
        &["diff-tree", "-r", "-z", "--raw", "--no-abbrev", "--no-renames", from, commit],
    ) else {
        return Vec::new();
    };
    let mut fields = raw.split('\0');
    let mut out = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        // ":<old mode> <new mode> <old id> <new id> <status>"
        let m: Vec<&str> = meta.split(' ').collect();
        if let [_, mode, old, new, status] = m[..] {
            if status != "D" && mode != "160000" && old != new {
                out.push((path.to_string(), new.to_string()));
            }
        }
    }
    out
}

/// Everything committed since `base`, on any branch or in the latest stash.
fn saved_since(top: &Path, base: Option<&str>) -> Saved {
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "log",
        "-m",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "--format=@%ct",
        "--branches",
    ];
    for r in ["HEAD", "refs/stash"] {
        if crate::git::maybe(top, &["rev-parse", "--verify", "--quiet", r]).is_some() {
            args.push(r);
        }
    }
    match base {
        Some(b) => args.extend(["--not", b]),
        // No starting point to count from; recent history has to do.
        None => args.push("--max-count=1000"),
    }
    args.push("--");
    let mut out = Saved::default();
    let mut at = 0;
    for line in crate::git::maybe(top, &args).unwrap_or_default().lines() {
        if let Some(t) = line.strip_prefix('@') {
            at = t.parse().unwrap_or(0);
        } else if let Some((meta, path)) = line.split_once('\t') {
            if let Some(blob) = meta.split(' ').nth(3) {
                out.blobs.insert(blob.to_string());
            }
            let t = out.paths.entry(path.to_string()).or_insert(at);
            *t = at.max(*t);
        }
    }
    out
}

/// The content id of each path as it is on disk now; absent when it is not a
/// regular file.
fn disk_blobs(top: &Path, files: &[(String, String)]) -> HashMap<String, String> {
    let paths: Vec<&String> = files
        .iter()
        .map(|(p, _)| p)
        .filter(|p| !p.contains('\n'))
        .filter(|p| std::fs::symlink_metadata(top.join(p)).is_ok_and(|m| m.is_file()))
        .collect();
    let mut out = HashMap::new();
    // As arguments in batches: feeding stdin while git writes stdout can fill
    // both pipes and hang the launch.
    for batch in paths.chunks(200) {
        let mut args = vec!["hash-object", "--"];
        args.extend(batch.iter().map(|p| p.as_str()));
        let ids = crate::git::maybe(top, &args).unwrap_or_default();
        if ids.lines().count() == batch.len() {
            out.extend(batch.iter().map(|p| p.to_string()).zip(ids.lines().map(String::from)));
        }
    }
    out
}

/// `2026-12-17T18:07:40+02:00` as `17 Dec, 18:07`.
fn when_label(iso: &str) -> String {
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let label = || {
        let month = MONTHS.get(iso.get(5..7)?.parse::<usize>().ok()?.checked_sub(1)?)?;
        let day: u8 = iso.get(8..10)?.parse().ok()?;
        Some(format!("{day} {month}, {}", iso.get(11..16)?))
    };
    label().unwrap_or_else(|| iso.to_string())
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// The launch's one line, or `None` when nothing was lost.
pub fn notice(root: &Path, name: &str) -> Option<String> {
    let s = survey(root);
    let newest = s.lost.first()?;
    let color = std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal();
    let (y, dim, off) = if color { ("\x1b[33m", "\x1b[2m", "\x1b[0m") } else { ("", "", "") };
    Some(format!(
        "{y}▌{off} {y}Unsaved work can be recovered:{off} {} from {} {dim}(ws {name} -recover){off}\n",
        plural(s.lost.len(), "file"),
        newest.when,
    ))
}

/// `ws <name> -recover [--all]`
pub fn run(name: String, all: bool) -> Result<()> {
    let (name, root) = crate::commands::current_or_named(Some(name))?;
    let s = survey(&root);
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut stdin = std::io::stdin().lock();
    session(&root, &name, &s, all, tty.then_some(&mut stdin as &mut dyn BufRead), &mut {
        std::io::stdout()
    })
}

/// The whole exchange, over any reader and writer. No `input` means nobody is
/// there to ask, so it only lists.
fn session(
    root: &Path,
    name: &str,
    s: &Survey,
    all: bool,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> Result<()> {
    let mut files = s.lost.clone();
    if all {
        files.extend(s.older.iter().cloned());
    }
    if files.is_empty() {
        writeln!(out, "Nothing to recover in {name}: no work exists only in a backup.")?;
    } else {
        let title =
            if all { "Backed-up versions that differ from" } else { "Unsaved work missing from" };
        writeln!(out, "{title} your files and commits in {name}:\n")?;
        let shown: Vec<String> = files.iter().map(|f| crate::term::display_safe(&f.path)).collect();
        let width = shown.iter().map(|p| p.chars().count()).max().unwrap_or(0).min(60);
        for (i, (f, path)) in files.iter().zip(&shown).enumerate() {
            let state = if f.on_disk { "differs from your file" } else { "missing" };
            let size = lines_in(&s.top, &f.blob);
            writeln!(out, "  {:>2}  {path:<width$}  {state}, {size}, {}", i + 1, f.when)?;
        }
        writeln!(out)?;
    }
    if !all && !s.older.is_empty() {
        writeln!(
            out,
            "{} of files you have changed or committed since: ws {name} -recover --all\n",
            plural(s.older.len(), "older version"),
        )?;
    }
    if s.backups.is_empty() {
        return Ok(());
    }
    let Some(input) = input else {
        writeln!(out, "Run this in a terminal to restore files or clear the backups.")?;
        return Ok(());
    };
    let backups = plural(s.backups.len(), "backup");
    loop {
        if files.is_empty() {
            write!(out, "Type clear to delete {backups}, or Enter to leave: ")?;
        } else {
            write!(
                out,
                "Restore which? Numbers, all, clear (delete {backups}), or Enter to leave: "
            )?;
        }
        let Some(answer) = ask(input, out)? else { return Ok(()) };
        match pick(&answer, files.len()) {
            Pick::Nothing => return Ok(()),
            Pick::Clear => {
                write!(out, "Delete {backups} for good? [y/N] ")?;
                if yes(ask(input, out)?) {
                    s.backups.iter().for_each(|b| autosave::forget(root, b));
                    writeln!(out, "Deleted {backups}.")?;
                }
                return Ok(());
            }
            Pick::Files(which) => {
                for i in which {
                    restore(&s.top, &files[i], input, out)?;
                }
                return Ok(());
            }
            Pick::Unclear => writeln!(out, "Not one of the choices: {}", answer.trim())?,
        }
    }
}

fn restore(top: &Path, f: &Lost, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    let path = crate::term::display_safe(&f.path);
    // Asked of the disk now, not when the list was drawn.
    if std::fs::symlink_metadata(top.join(&f.path)).is_ok() {
        write!(out, "Replace your current {path}? [y/N] ")?;
        if !yes(ask(input, out)?) {
            writeln!(out, "  kept your {path}")?;
            return Ok(());
        }
    }
    // The working tree only: what the user has staged stays as it is.
    let source = format!("--source={}", f.commit);
    let spec = format!(":(top,literal){}", f.path);
    match crate::git::ok(top, &["restore", &source, "--worktree", "--", &spec]) {
        Ok(_) => writeln!(out, "  restored {path}")?,
        Err(e) => writeln!(out, "  could not restore {path}: {e:#}")?,
    }
    Ok(())
}

/// One line of input; `None` at end of input.
fn ask(input: &mut dyn BufRead, out: &mut dyn Write) -> Result<Option<String>> {
    out.flush()?;
    let mut line = String::new();
    Ok((input.read_line(&mut line)? > 0).then_some(line))
}

fn yes(answer: Option<String>) -> bool {
    answer.is_some_and(|a| matches!(a.trim().to_lowercase().as_str(), "y" | "yes"))
}

#[derive(Debug, PartialEq)]
enum Pick {
    Nothing,
    Clear,
    /// Zero-based, in the order typed.
    Files(Vec<usize>),
    Unclear,
}

fn pick(answer: &str, count: usize) -> Pick {
    let answer = answer.trim().to_lowercase();
    match answer.as_str() {
        "" => return Pick::Nothing,
        "clear" => return Pick::Clear,
        "all" if count > 0 => return Pick::Files((0..count).collect()),
        _ => {}
    }
    let mut out = Vec::new();
    for word in answer.split([' ', ',']).filter(|w| !w.is_empty()) {
        match word.parse::<usize>() {
            Ok(n) if (1..=count).contains(&n) => {
                if !out.contains(&(n - 1)) {
                    out.push(n - 1);
                }
            }
            // One bad number means the rest may not be what was meant either.
            _ => return Pick::Unclear,
        }
    }
    if out.is_empty() {
        Pick::Unclear
    } else {
        Pick::Files(out)
    }
}

fn lines_in(top: &Path, blob: &str) -> String {
    match crate::git::raw(top, &["cat-file", "blob", blob]) {
        Ok(o) if o.status.success() && !o.stdout.contains(&0) => {
            plural(String::from_utf8_lossy(&o.stdout).lines().count(), "line")
        }
        _ => "binary".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A repo with `lost.txt` only in a backup and `edited.txt` reverted to its
    /// committed content after a backup of newer edits.
    fn crashed() -> TempDir {
        let d = TempDir::new().unwrap();
        let p = d.path();
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "dev@example.com"],
            &["config", "user.name", "Dev"],
        ] {
            crate::git::ok(p, args).unwrap();
        }
        std::fs::write(p.join("edited.txt"), "committed\n").unwrap();
        crate::git::ok(p, &["add", "."]).unwrap();
        crate::git::ok(p, &["commit", "-q", "-m", "first"]).unwrap();
        std::fs::write(p.join("edited.txt"), "an hour of edits\n").unwrap();
        std::fs::write(p.join("lost.txt"), "only here\n").unwrap();
        autosave::snapshot(p, "conv").unwrap().unwrap();
        // Hand the backup to a process that cannot be running.
        let r = autosave::ref_name("conv");
        let body = crate::git::ok(p, &["log", "-1", "--format=%B", &r]).unwrap();
        let body: Vec<&str> = body.lines().filter(|l| !l.starts_with("ws-pid")).collect();
        let msg = format!("{}\nws-pid: 0\n", body.join("\n").trim());
        let c = crate::git::ok(p, &["commit-tree", &format!("{r}^{{tree}}"), "-m", &msg]).unwrap();
        crate::git::ok(p, &["update-ref", &r, c.trim()]).unwrap();
        std::fs::remove_file(p.join("lost.txt")).unwrap();
        crate::git::ok(p, &["checkout", "--", "edited.txt"]).unwrap();
        d
    }

    fn answer(root: &Path, typed: &str) -> String {
        let mut out = Vec::new();
        let mut input = typed.as_bytes();
        session(root, "proj", &survey(root), false, Some(&mut input), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn read(root: &Path, f: &str) -> String {
        std::fs::read_to_string(root.join(f)).unwrap_or_default()
    }

    #[test]
    fn restoring_a_missing_file_asks_nothing_more_and_stages_nothing() {
        let d = crashed();
        // Listed in path order: 1 edited.txt, 2 lost.txt.
        let out = answer(d.path(), "2\n");
        assert!(out.contains("restored lost.txt"), "{out}");
        assert_eq!(read(d.path(), "lost.txt"), "only here\n");
        assert_eq!(read(d.path(), "edited.txt"), "committed\n");
        assert_eq!(crate::git::maybe(d.path(), &["diff", "--cached", "--name-only"]), None);
    }

    #[test]
    fn a_file_on_disk_is_replaced_only_after_a_yes() {
        let d = crashed();
        assert!(answer(d.path(), "1\n\n").contains("kept your edited.txt"));
        assert_eq!(read(d.path(), "edited.txt"), "committed\n");
        answer(d.path(), "1\ny\n");
        assert_eq!(read(d.path(), "edited.txt"), "an hour of edits\n");
    }

    #[test]
    fn once_everything_is_back_there_is_nothing_to_say() {
        let d = crashed();
        assert!(notice(d.path(), "proj").unwrap().contains("2 files"));
        answer(d.path(), "all\ny\n");
        assert_eq!(notice(d.path(), "proj"), None);
    }

    #[test]
    fn clearing_needs_a_yes_and_removes_every_backup() {
        let d = crashed();
        answer(d.path(), "clear\nn\n");
        assert_eq!(autosave::all(d.path()).len(), 1);
        answer(d.path(), "clear\ny\n");
        assert!(autosave::all(d.path()).is_empty());
    }

    #[test]
    fn leaving_or_an_unclear_answer_changes_nothing() {
        let d = crashed();
        answer(d.path(), "\n");
        let out = answer(d.path(), "1 9\n");
        assert!(out.contains("Not one of the choices: 1 9"), "{out}");
        assert_eq!(survey(d.path()).lost.len(), 2);
    }

    #[test]
    fn answers_are_read_strictly() {
        assert_eq!(pick("3, 1 3", 3), Pick::Files(vec![2, 0]));
        assert_eq!(pick("all", 2), Pick::Files(vec![0, 1]));
        assert_eq!(pick("0", 3), Pick::Unclear);
        assert_eq!(pick("all", 0), Pick::Unclear);
        assert_eq!(pick(" , ", 3), Pick::Unclear);
    }

    /// A rebase or a prune can remove the commit a backup sat on.
    #[test]
    fn a_backup_whose_base_is_gone_is_still_understood() {
        let d = crashed();
        let p = d.path();
        let r = autosave::ref_name("conv");
        let msg = format!("ws autosave\n\nws-base: {}\nws-pid: 0\n", "0".repeat(40));
        let c = crate::git::ok(p, &["commit-tree", &format!("{r}^{{tree}}"), "-m", &msg]).unwrap();
        crate::git::ok(p, &["update-ref", &r, c.trim()]).unwrap();
        assert_eq!(survey(p).lost.len(), 2);
    }

    /// Stashed work is saved work.
    #[test]
    fn stashed_work_is_not_lost() {
        let d = crashed();
        let p = d.path();
        std::fs::write(p.join("edited.txt"), "an hour of edits\n").unwrap();
        std::fs::write(p.join("lost.txt"), "only here\n").unwrap();
        crate::git::ok(p, &["stash", "-u", "-q"]).unwrap();
        assert_eq!(survey(p).lost, vec![]);
    }

    #[test]
    fn dates_read_like_dates() {
        assert_eq!(when_label("2026-12-17T18:07:40+02:00"), "17 Dec, 18:07");
        assert_eq!(when_label("garbage"), "garbage");
    }
}
