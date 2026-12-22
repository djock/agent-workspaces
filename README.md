# ws

`ws` gives each project a named, persistent workspace. The workspace keeps its code, notes, memory, handoffs, and agent state together so you can leave and return later.

Most importantly, the same workspace works with Claude Code, Codex and agy (Google's Antigravity CLI). If one agent's limit runs out, you can create a handoff and continue the work with another without starting the project again.

## What it does

- Creates and resumes named workspaces.
- Launches Claude Code, Codex or agy in the same workspace.
- Keeps durable notes and handoffs in the workspace.
- Switches agents while preserving the project context — including durable
  project rules in `.ws/conventions.md`, which every agent is told to read on
  start, so "this repo has no test suite" is stated once rather than once per
  agent.
- Lists, searches, tags, archives, and removes workspaces.
- Creates git worktree workspaces with `ws <base>@<feature>` and merges them back.
- Records who did what: actor identity (`-whoami`) and a per-actor summary of the
  workspace timeline (`-who`).
- Captures tasks without interrupting the agent — `ws -task add`, or `/ws:task`
  from inside a session.
- Rotates a conversation without leaving the agent: `/ws:rotate` writes and arms
  a handoff through `ws -rotate`, and `/clear` continues from it in a fresh
  conversation. On Claude, the end-of-turn hook asks once per conversation when
  context passes `rotate_nudge` (default 65%; `ws config set rotate_nudge 0`
  turns it off). Conversation lineage is in `ws -conversations`.
- Lets you define **your own hooks** in one file that apply to every agent
  (`hooks.toml`; see [User-defined hooks](#user-defined-hooks)).
- Stores secrets in your keyring or an encrypted file, and redacts
  `NAME=VALUE`-shaped credentials out of files the agent writes through its
  file-edit tools, scoped to the workspace root. Redacted values can be put
  back with `ws -secrets restore <file>`.
- Installs hooks and reusable prompts for every supported agent.
- Configures matching Claude and Codex status bars with model, branch, context,
  5-hour usage, and weekly usage. Claude's is drawn by ws as colored blocks, each
  gauge escalating to amber and red on its own value; Codex renders its own
  built-in segments, so ws only chooses which appear. agy has no status-line
  setting, so ws draws nothing there.
- Gives each workspace a color, drawn as the terminal tab background (iTerm2 and
  WezTerm) and as a chip at the head of the status bar, so panes are
  distinguishable at a glance. Allocated at creation and changed with
  `ws -color <color>`.
- Passes messages between workspaces with `ws -msg`, so two agents working on
  related things can tell each other something.
- Saves the working tree every turn, beside your branch, so a session that dies
  does not take an hour of uncommitted work with it.
- Shows available usage-limit information.

## Status and known limitations

`ws` is young and under active development. Back up important work and review
changes before relying on it for critical projects. Being specific about what
that means, because "under active development" is not an honest summary on its
own:

- **Most shared state is now transactionally locked, but not all of it.** The
  registry, config, `workspace.toml` (including tags), `state.toml`, and both
  secret-store backends (the encrypted file and the keyring name index) hold an
  interprocess lock across their whole read-modify-write. Append-only files
  (`timeline.jsonl`, the queue) rely on `O_APPEND` instead, which is correct for
  appends but means anything that ever needs to *rewrite* one of them would need
  a lock added first. Notebooks are not part of that append discipline at
  all — `ws` never appends to one itself, they are free-form files the agent
  edits directly — and are kept safe across a worktree merge only by
  `merge=union` in `.ws/.gitattributes`, which takes the union of both sides'
  lines rather than conflicting.
- **Secret redaction is a heuristic, not a scanner.** It only looks at
  `NAME=VALUE` lines in files an agent writes through a file-edit tool (Claude's
  `Write`/`Edit`/`MultiEdit`/`NotebookEdit`, Codex's `Write`/`Edit`/`apply_patch`,
  agy's `write_file`/`replace_file_content`/…), and only
  redacts when both the name and the value look credential-shaped. It does not
  see a secret embedded in a JSON or YAML value, in a URL
  (`DATABASE_URL=postgres://user:pw@host`), or in a file a Bash heredoc wrote
  instead of a file-edit tool. With the `file` secrets backend, a hook has no
  terminal to prompt on: if `$WS_SECRETS_PASSWORD` is not set, redaction reports
  itself unavailable (stderr and the session log) rather than skipping without a
  trace.
- **Secrets stored with the keyring backend before v0.6.3 are gone.** Up to and
  including v0.6.2, `ws` linked the `keyring` crate with no platform feature, and
  that crate then falls back to an in-memory mock: `ws -secrets set` reported
  success, the name was written to the on-disk index, and the value was discarded
  when the process exited. Nothing ever reached the OS vault, so nothing can be
  recovered. The symptom is a name that `ws -secrets list` shows but
  `ws -secrets get` cannot resolve — from v0.6.3 that case says so explicitly
  instead of reporting "no such secret". Store those values again. The encrypted
  `file` backend was never affected.
- **Codex session identity depends on Codex's hooks being trusted.** ws records
  the session id that Codex reports in its `SessionStart` hook payload and later
  resumes it with `codex resume <uuid>` — exact, not a `--last` guess. But Codex
  requires hooks to be trusted via `/hooks` before they fire, and until they are,
  ws has no id to record: every launch starts a fresh session and says so.
  `ws -doctor` reports this.
- **Linux is built and tested in CI but has had no human use.** Every
  macOS-specific call is `#[cfg]`-gated and the suite runs on `ubuntu-24.04`, and
  releases now ship a statically linked `x86_64-unknown-linux-musl` binary
  alongside Apple Silicon. Treat Linux as working-but-unproven; macOS arm64 is the
  platform that has actually been used. The **keyring backend specifically is
  covered by nothing on Linux**: its tests need a live Secret Service, the CI
  runner is headless, and they skip there rather than fail — so a regression in
  the Linux vault path can reach a tag with CI green. That is the shape of the
  bug fixed in v0.6.3, which is why it is called out rather than assumed rare.
- **Releases are attested but not signed.** The workflow generates GitHub build
  provenance, so `gh attestation verify <archive> --repo djock/agent-workspaces`
  confirms which workflow and commit built an artifact. What is missing is the
  minisign signature over `SHA256SUMS`: `MINISIGN_SECRET_KEY` is not set in the
  repository, so the workflow warns "this release will be UNSIGNED" and
  continues. Every release so far is unsigned, and the updater bootstrap is
  unverified. `install.sh` now *says* so on every install rather than skipping
  the check in silence — a run whose only verification output was a checksum
  pass read as verified — and refuses outright if a release ships a signature it
  holds no key to check.
- **A workspace whose name contains `@` cannot be launched by name**, because
  `@` means "worktree" in a bare argument.
- **The Codex hook contract is not covered by CI.** It was verified by hand
  against Codex CLI 0.145.0 (`docs/2026-07-27-codex-hook-contract-verified.md`);
  a Codex upgrade could break it silently.
- **The agy hook contract is not covered by CI either.** It was read from agy
  1.5.16's built-in hooks guide and three live payload captures
  (`docs/2026-11-25-agy-hook-contract-verified.md`). agy's edit
  tools (`replace_file_content` and friends) have not been seen in a live
  payload, and there is no status line, limit guard or `SessionEnd` for agy.

The refocus described in `docs/plans/2026-07-28-ws-refocus.md` deleted the
features ws had picked up rather than needed: the dashboard, the unattended
queue drain, tmux spawning and the session importer. Cross-workspace mail was
deleted there too and has since come back, in the maildir shape rather than the
shared-append-file one that made it fragile.

## User-defined hooks

ws ships six hooks of its own. To add your own, write
`~/.config/ws/hooks.toml` (or `$XDG_CONFIG_HOME/ws/hooks.toml`):

```toml
[[hook]]
event   = "PostToolUse"           # required
tool    = "file-write"            # optional: "shell" | "file-write"; omit = every tool
command = "~/bin/my-hook.sh"      # required; must exist and be executable
timeout = 30                      # optional, seconds, default 10
agents  = ["claude", "codex"]     # optional, default every agent (claude, codex, agy)
```

Then `ws setup`.

The point of declaring it here rather than editing each agent's config by hand is
that **`tool` is resolved per agent**: `"file-write"` becomes
`Write|Edit|MultiEdit|NotebookEdit` for Claude, `Write|Edit|apply_patch` for
Codex and `write_file|create_file|…` for agy. Written by hand you would have to know every vocabulary and keep them in
step; here you write it once.

Your command receives the hook payload on **stdin** and inherits
`WS_WORKSPACE`, `WS_DIR`, `WS_ROOT` and `WS_AGENT`. To read a payload field
without needing `jq`:

```sh
tool="$(ws internal hook-payload tool_name)"
```

Fields: `session_id`, `cwd`, `source`, `prompt`, `tool_name`, `command`,
`agent_id`.

- `ws hooks check` validates the file and prints exactly what would be
  registered, **writing nothing**.
- `ws hooks list` shows what is registered for each agent, built-in and yours.
- An event an agent cannot fire is skipped for that agent and reported, never
  silently written (Codex has no `PostToolUseFailure`; agy has no `SessionEnd`,
  and ws does not register `PreToolUse` on agy, where a hook that does not
  answer `allow` blocks the tool).
- On agy, ws's own hooks are translated to and from agy's hook format. Your
  hooks are not: their stdout reaches agy as you write it.
- An invalid entry refuses the whole install rather than half-registering it.

`hooks.toml` is read **only** from your config directory, never from a workspace
or repository — a hook runs a command on every matching event, so a repo-local
hook file would let a cloned project execute code the moment you opened it.

## Requirements

- macOS on Apple Silicon, or Linux x86_64, for the prebuilt release.
- Any of [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [Codex](https://developers.openai.com/codex/cli) or agy (Google's Antigravity CLI).
- [GitHub CLI](https://cli.github.com/), authenticated. The repository is public
  and `gh release download` works without a login, but `install.sh` checks
  `gh auth status` and stops if it fails — the check predates the repo going
  public and has not been relaxed yet.
- Rust and Cargo only if you choose to build from source.

## Install

Clone the repository and run the installer:

```sh
gh auth login
gh repo clone djock/agent-workspaces
cd agent-workspaces
./install.sh
```

The installer downloads the latest prebuilt release to `~/.local/bin/ws`, runs `ws setup`, and then runs `ws -doctor`.

If `~/.local/bin` is not on your `PATH`, add this to `~/.zshrc`:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

To build and install with Cargo instead:

```sh
./install.sh --build-from-source
```

You can also install directly from source:

```sh
cargo install --path . --locked
ws setup
```

## Use

Create a workspace and start with Codex:

```sh
ws my-project -codex
```

Return to it later:

```sh
ws my-project
```

Start a fresh Claude session in the same workspace and include the latest handoff:

```sh
ws my-project -claude --fresh --handoff
```

### Permission posture

`-loco` and `-sane` say how much the agent may do without asking, in one word
that means the same thing on every agent:

| | `-loco` | `-sane` |
|---|---|---|
| Claude | `--dangerously-skip-permissions` | `--permission-mode acceptEdits` |
| Codex | `--dangerously-bypass-approvals-and-sandbox` | `--sandbox workspace-write --ask-for-approval on-request` |
| agy | `--dangerously-skip-permissions` | `--mode accept-edits` |

Either flag is remembered: type it once and every later `ws <name>` opens in the
same posture, until the other flag is given. A workspace that has never been
told either keeps its agent's own default.

```sh
ws my-project -loco     # and every launch after this one is loco
ws my-project -sane     # back to asking before anything but edits
```

It is remembered in `.ws/workspace.toml`, which is **tracked and committed** —
so a recorded `loco` travels to whoever clones the workspace. A remembered loco
only applies on a machine where you typed `-loco` for that workspace yourself
(recorded in ws's own config directory, never in the repository). Elsewhere the
launch keeps the agent's own permission checks and says why; `ws <name> -loco`
once agrees, `-sane` withdraws it. Every loco launch still announces itself on
stderr. To stop a workspace being loco for everyone, launch it with `-sane` and
commit the change (or remove the `mode` line by hand to return to the agent's
default).

Switching from one agent to the other automatically points the new agent at the latest available handoff (newest by its timestamped file name).
The switch, and a handoff you accepted at the prompt, take effect when the new
agent's SessionStart hook reports that it started. If it never does (the binary
failed, or Codex's hooks are not trusted yet), the workspace stays on its
previous agent with the handoff still waiting, and the next launch says so. For the smoothest continuation, ask the current agent to write a concise handoff before switching.

Useful commands:

```text
ws                             Pick a workspace from a list (see the keys below)
ws -pick                       Same, explicitly
ws -list                       List active workspaces, most recently used first
ws <name> -claude              Open with Claude Code
ws <name> -codex               Open with Codex
ws <name> -agy                 Open with agy (Google's Antigravity CLI; -gemini works too)
ws <name> -loco                Bypass every permission check (remembered)
ws <name> -sane                Apply edits without asking (remembered)
ws <name> --fresh              Start a fresh agent session
ws <name> --handoff            Include the latest handoff
ws <name> --force              Take over a workspace another process holds
ws <name> -recover             Get back work a crashed session left unsaved
ws <base>@<feature>            Create a git worktree workspace, or open it
ws <base>@<feature> -codex     Same launch flags as ws <name>; with any flag, creates and opens
ws <base>@<feature> --merge    Merge it back and remove it
ws -search <text>              Search workspace content
ws -adopt [<name>]             Adopt the current directory
ws -dispatch [<tasks.md>]      Work several workspaces' tasks in one session
ws -rm | -archive | -unarchive Remove or hide workspaces
ws -tag | -status              Label a workspace
ws -color <color>              Set its tab and status-bar color
ws -whoami | -who [<name>]     Your actor slug; who did what, from the timeline
ws -conversations [<name>]     Conversation lineage: rotations and agent switches
ws -rotate [<name>]            Write and arm a handoff for the next session
ws -task add|list|rm           Capture tasks without interrupting the agent
                               (the agent is asked about them when a turn ends)
ws -secrets set|get|list|...   Manage workspace secrets (`ws -secrets help`)
ws -limits                     Show known usage limits
ws -doctor                     Check the installation
ws setup                       Install or refresh hooks, prompts, and status bars
ws config list|get|set         Read or change configuration
ws hooks list|check            Show or validate hook registration
ws -update | -uninstall        Update or remove ws
ws --version                   Show the installed version
```

`ws --help` documents the full surface, including every launch flag. A test reads
the command tokens straight out of the parser's match arms and fails if one of
them is missing from the help text, so a newly added command cannot ship
undocumented. (It used to compare against a hand-written list, which could only
check commands someone had remembered to add to it — `ws -secrets help` shipped
missing from the help exactly that way.)

In the picker, `enter` opens the highlighted workspace and the other keys act on
it too:

```text
↑↓ / j k    move            i    info page for this workspace
enter       open            d    delete it, after a confirmation
/           filter          a    archive or unarchive it
q / esc     quit            A    show or hide archived workspaces
```

The WHERE column shows the folder each workspace lives in. Run `ws` from inside
a project folder and its workspaces come first, under "in this folder", with the
cursor on the first one. That covers workspaces below the folder and the
workspace you are standing inside. From `~` or `/` nothing is grouped, since
every workspace is below those.

Deleting from the picker is the same operation as `ws -rm` without `--force`: a
workspace another process is running is refused rather than pulled out from
under it, and an adopted project loses only its `.ws/` — the source tree stays.
The confirmation says which of the two is about to happen.

`ws -task add` only records a task; nothing runs it for you. That is deliberate —
the point is to write a thought down without derailing the one you are having.
Inside a session, `/ws:task` does the same thing without you leaving the agent.

## Feature worktrees

```sh
ws api@retries          # create the worktree workspace, or open it
ws api -features        # what each of api's worktrees would do if merged
ws api@retries --merge  # merge it back (--no-ff) and remove the worktree
```

`-features` prints one line per worktree — ready or blocked, how many commits it
would bring in, and what is in the way:

```
✓ retries   merges 3 commit(s) with a merge commit (--no-ff)
✗ parser    blocked: 2 uncommitted change(s)
```

Readiness comes from the same computation `--merge` refuses through, so the
screen cannot promise a merge that then refuses. `--porcelain` emits one
tab-separated record per worktree instead.

### Finishing feature worktrees

```sh
ws api@retries -done            # mark this worktree finished (-done --undo to take it back)
ws api -done                    # review and merge everything that is marked done
ws api -done --porcelain        # the same classification, one tab-separated record per worktree
```

A worktree is *done* when it says so. After a `/clear` inside `api@retries`, if
it has commits `api` does not, the agent asks once whether to mark it done;
`ws api@retries -done` does the same by hand. The mark belongs to one commit: it
is kept in `.ws/local/done.json` beside the worktree and stops counting the
moment `HEAD` moves or the tree gets uncommitted changes, so nothing has to
clean it up. A "no" is remembered for that commit too, so you are not asked
twice.

When you `/clear` in `api` itself, the agent is told which worktrees are marked
done and asks whether to review them. `ws api -done` runs the sweep at any time.
On a terminal it shows each ready worktree's commits and diffstat and asks
`[m]erge / [s]kip / [o]pen`; `m` or `merge` merges and anything else, including
end of input, skips, so a stray key never merges. With no terminal (a script, or the agent's shell) it only prints the
report, with the `--merge` command for each, and never waits for input.

The question is also asked at the end of a turn, the way captured tasks are: the
Stop hook has the agent raise it, so you see it without having to `/clear`. A
worktree is asked about once per commit (clean, not marked, not declined, with
commits the base lacks). The base remembers every worktree-at-a-commit it has
already asked about and asks again only when a ready worktree it has not asked
about appears (a new one, or a new commit on one), so merging or skipping some of
them, or a worktree briefly blocked by a live session, does not repeat the
question. Sets that are only blocked are never asked about, since there is
nothing to act on. Firing costs one extra agent turn.
`ws config set done_prompt false` turns the end-of-turn question off; the
`/clear` note stays.

If your repo tracks `.ws/timeline.jsonl`, every launch leaves it modified, which
would otherwise block every mark and merge. An unstaged edit of that one file is
not counted as uncommitted work. In the base it is ignored only when the branch
being merged does not touch the file (a rename counts as touching it). In a
worktree it is always ignored; on merge ws restores the worktree's copy to its
committed state (the discarded lines are that worktree's own launch log) so the
worktree can be removed. A staged change, or any other modified file, still
blocks.

The status line shows `done N` while `N` worktrees are marked done. It is read
from a 20-second cache, so it can lag a mark by that long.

A worktree whose agent session is still open is listed as blocked, not offered:
removing a directory under a running agent is the harm `--merge` refuses to do.
Close that session and it becomes ready without being marked again. The base's
own session does not block the sweep it started.

## Prompt rewriting (opt-in)

```sh
ws config set rewrite true
```

With this on, a Claude launch points `$EDITOR` at a ws shim, so pressing
`ctrl+g` in the composer replaces your rough prompt with a sharpened one. You
review and send it yourself — nothing is submitted on your behalf.

`ctrl+g` is Claude Code's own `chat:externalEditor`: it writes the composer
buffer to a temp file, runs `$EDITOR`, and takes back whatever the file holds.
That round-trip is the only route by which anything can replace prompt text — a
hook can add context but never rewrite it.

The shim runs for every `$EDITOR` invocation in the session, so anything that is
not a composer buffer (a file `/memory` opened, say) is handed to the editor you
actually configured, recorded at launch. A buffer that is empty, starts with
`/`, `!` or `#`, or holds a paste/image placeholder is passed through untouched —
rewriting a placeholder would destroy the attachment it stands for.

Set `WS_REWRITE_CMD` to any command that reads the prompt on stdin and writes the
replacement on stdout to use your own rewriter. Otherwise `claude -p` does it,
run in a neutral directory with the session's context variables stripped so it
answers about your sentence rather than about your project. Every failure path —
no rewriter, non-zero exit, empty output, a 30-second timeout — leaves your text
exactly as typed.

## Messages between workspaces

Two agents working on related things can tell each other something:

```sh
ws -msg beta "the parser is ready — the 429 retry lives in client.rs now"
ws -msg beta - < handoff.md          # a body that size does not belong in argv
ws -msg beta "regenerate the fixtures" --kind task
ws -msg                              # read yours; reading clears them
ws -msg log                          # the whole exchange, read or not
```

The receiving workspace's agent is told on its next prompt, and keeps being told
until someone reads them — a message that arrives mid-turn is otherwise announced
at a moment nobody is looking and never again. The status line shows `✉ N` beside
the workspace name while anything is unread.

`--kind task` also queues the body where the work is: reading a message consumes
it, and work that survives being read is what a queue is for. Every message
carries a thread id, so `--reply <thread>` keeps an exchange together.

Each message is its own file, staged and renamed into place, so two senders
delivering at once cannot interleave. Mail lives in `.ws/local/mail/`, which is
gitignored: a message is addressed to a running agent on this machine, not to
whoever clones the repository next month.

## Dispatching tasks to several workspaces

```sh
ws -dispatch            # opens $EDITOR: paste the list, save, close
ws -dispatch tasks.md   # or read it from a file
```

```
@api
- retry 429s with backoff
- drop the v1 client

@web
- fix the header on mobile
```

A line starting with `@name` begins that workspace's tasks, and every non-blank
line under it is one task. The projects are worked in the order written, in
**one** agent session started outside all of them, with each named workspace
granted to it (`--add-dir`). Text above the first `@name` is not acted on; you
are asked about it at the end.

Every name is checked before anything starts. An unknown name (with a "did you
mean"), a duplicate, an empty section, an archived workspace, or one open in
another session (`--force` takes it over) refuses the whole run, and a list you
typed in the editor is kept so you can fix it and rerun.

The agent reads each workspace's `.ws/` notes and context files first, leaves
its changes **uncommitted**, ticks tasks off in the plan, writes a question
under any task it could not finish, and adds an entry to that workspace's
notebook before moving on. The plan is kept at
`~/.cache/ws/dispatch/<time>/tasks.md`; `ws -dispatch <that file>` reruns only
the unticked tasks. Plans untouched for two weeks are removed.

`-claude` / `-codex` / `-agy` and `-loco` / `-sane` apply to that run only. A Codex
dispatch with neither posture runs `-sane`: Codex only writes to added
directories under its `workspace-write` sandbox, and the dispatch directory
would otherwise start `read-only`.

## Crash recovery

Every turn a session ends, `ws` saves the working tree — tracked edits and
untracked files alike — as a git commit beside your branch, at
`refs/ws/session/<conversation>`. Nothing touches your index, HEAD, branches or
stash: the staged/unstaged split you set up is exactly as you left it, and the
snapshots never show up in `git log` or `git branch`.

A session that ends normally deletes its own snapshot. When one is left behind,
the next launch compares it with your files and your commits (every branch, and
the latest stash), and speaks up only if some work exists nowhere else:

```
▌ Unsaved work can be recovered: 2 files from 14 Aug, 18:02 (ws my-project -recover)
```

`ws my-project -recover` lists those files and restores the ones you pick. It
asks before replacing a file that is on disk, and leaves what you have staged
alone. `--all` also lists older versions of files you have edited or committed
since, and `clear` deletes the backups.

A snapshot whose recording process is still running belongs to a live session
(another terminal, or a `base@feature` worktree sharing the same ref namespace)
and is never reported. Agent runs started from another folder inside a session
are not backed up. Snapshots left by dead sessions are swept after a fortnight.
Only changed trees are written, so an idle turn costs nothing.

## Quiet notes in Claude Code (optional mod)

Agents append to `.ws/notebook/` all session, and Claude Code shows each append
as a full diff, which pushes the answer out of view. The `ws-quiet-notes` mod
(Claude Code 2.1.292 or later) cuts that back:

- in the transcript, a diff of a file under `.ws/` becomes one dim
  line, `.ws/notebook/notebook.me.md updated (+2 -0)`; the command's own output
  and other files' diffs still show;
- above the prompt, `✎ 3 notes · 1 new [ Read ]` counts this session's notes;
- **Read** (or `n` once the band has focus) and `/notes` open a pane with the
  notes, newest first; `j` and `k` page through older and newer ones.

Install it once from a terminal:

```
/plugin install ws-quiet-notes --marketplace djock/agent-workspaces
```

Answer `y` to add the marketplace, then pick the user scope. It is Claude-only:
Codex sessions keep showing full diffs. The source is in `plugins/ws-quiet-notes/`.

## Update and uninstall

```sh
ws -update
ws -uninstall
```

Opening a workspace also tells you when a newer `ws` has been released:

```
▌ Update available: 0.4.0 → 0.6.0 (ws -update)
▌   0.6.0  Opening a workspace now says when a newer ws exists.
▌   0.5.0  Every workspace now has a color.
```

One headline per release you would be getting, read from the changelog. The
lookups are cached in `~/.cache/ws/` (or `$XDG_CACHE_HOME/ws/`) — the release for
an hour, the notes until a newer release appears. A launch that is already
current prints nothing, and every failed lookup is silent. `ws -update --check`
prints the same list on demand; `WS_NO_UPDATE_CHECK=1` switches the check off.

Uninstalling removes the installed binary and integrations owned by `ws`. It does not remove your workspaces or their contents.

## Where data lives

- Workspaces: `~/.agent-workspaces/` by default
- Configuration and registry: the platform configuration directory under `ws/`
- Per-workspace metadata: `.ws/` inside each workspace

### What the two agents share

Everything in `.ws/` is one directory that both agents read, and the managed
block `ws` splices into `CLAUDE.local.md` and `AGENTS.md` points both at the same
files:

| | Shared |
|---|---|
| `.ws/README.md` — objective | yes |
| `.ws/conventions.md` — durable project rules | yes |
| `.ws/notebook/` — per-actor findings | yes |
| `.ws/notebook-archive/` — rolled-over notebook entries, not read on start | yes |
| `.ws/handoffs/` — seeded into the incoming agent on a switch | yes |
| `.ws/memory/` — Claude's memory tool writes it; both are told to read it | read by both, written by Claude |
| Conversation history | **no** — session ids are per agent in `.ws/local/state.toml` |
| Whatever you write *outside* the managed block | **no** — `CLAUDE.local.md` and `AGENTS.md` are separate files |
| MCP servers | **no** — `ws` does not configure MCP for either agent |

Agents reread their notebook at every start, so `ws` keeps it small. When a
session starts or resumes and your notebook is over 32 KB, its oldest `## `
entries move to `.ws/notebook-archive/notebook.<actor>.md`, until what's left
fits in 16 KB. A pointer line at the top of the notebook names the archive.
Only your own notebook rolls; a teammate's rolls when they next start.

So a lasting rule belongs in `.ws/conventions.md`, not in one agent's memory or
one agent's context file. MCP servers are set up per agent, outside `ws`.

The workspace root can be changed with:

```sh
ws config set sessions_root /absolute/path/to/workspaces
```

## Development

```sh
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo build --release --locked
```

Releases use semantic versioning. A tag such as `v0.1.0` runs the release
workflow, which builds both targets and creates a **draft** GitHub release
carrying `install.sh`, a `SHA256SUMS` file, and one archive per target
(`aarch64-apple-darwin` and `x86_64-unknown-linux-musl`). Drafts are published by
hand, so an unsigned or half-uploaded release is never public. `docs/releasing.md`
has the full procedure.

## License

MIT. See [LICENSE](LICENSE).
