# Architecture

This is the conceptual map of the codebase, for anyone — human or agent — working **on** mmux.
For a file-by-file index, see the [Module Map](07-module-map.md). For conventions and the
documentation covenant, see [Contributing](08-contributing.md).

mmux has two halves: a thin **CLI / tmux outer shell**, and the **`app/` TUI** that runs inside
it.

## The Two Halves and the Inner/Outer Split

The same binary plays two roles, distinguished by the `MMUX_INNER` environment variable (or the
`--inner` flag):

- **Outer process** — the bare `mmux` you type. It does no TUI work: it finds (or creates) the
  per-directory tmux session and attaches to it. See `cli.rs` → `tmux.rs`.
- **Inner process** — launched *by tmux* with `MMUX_INNER=1` set. It reads the workspace config
  and runs the ratatui TUI (`app::run`). This is what you actually see.

```text
mmux                      cli::run() dispatch
  │
  ├─ ls/status/read/send/  → ctl.rs: one request to a running session's
  │  keys/new/start/…        control socket (see The Control Socket)
  │
  ├─ init/check/docs/      → wizard / config validation / printed guide
  │  attach
  │
  └─ (no subcommand)       → tmux::launch()
        │
        ├─ outer: tmux new-session -d … mmux --inner   (then attach-session)
        │
        └─ inner (MMUX_INNER set): Config::load_workspace → app::run(ws)
```

### The tmux Jail

The TUI runs inside an invisible, per-directory tmux session. This is what makes mmux persistent
and singleton-per-directory:

- **Session name** = a hash of the directory's *canonical* path, formatted `mmux-{:016x}`. Hex
  avoids tmux's illegal `.`/`:` characters; canonicalizing first means `dir`, `dir/`, and
  symlinks all map to the same session.
- **Singleton.** A second `mmux` in the same directory computes the same name and attaches
  instead of creating. If creation loses a race, mmux falls through to attaching to the winner.
- **Invisible & non-interfering.** `configure_session` sets UI/lifecycle options on *that session
  only* (never `-g`): status bar off, no tmux prefix (mmux owns its own `Ctrl-b` leader), `mouse on`
  (so tmux enables outer-terminal mouse reporting and forwards events to the TUI, which sets its
  own mouse mode — `off` silently drops wheel/clicks when attached over SSH), `destroy-unattached
  off` (survives detach),
  `allow-passthrough on` (lets [notification](05-notifications.md) escapes reach the outer
  terminal), and `set-clipboard on` (lets OSC 52 copies through). The outer terminal's tab title
  is set to the project name. The one server-level capability is extended keys: `configure_server`
  enables opt-in CSI-u reporting and marks the common `xterm*` terminal family capable. It does
  not force enhanced input on ordinary panes; a program must request it.
- Attaching runs with `TMUX` unset, so mmux works even when launched inside another tmux.
- Launching refuses without an interactive terminal (stdin and stdout). The tmux server adopts the
  environment of whatever starts it as the global environment every later session inherits; an
  agent's tool shell (`NO_COLOR=1`, `FORCE_COLOR=0`, `TERM=dumb`) once started it that way and every
  mmux on the machine rendered colourless, since crossterm honours `NO_COLOR`. For the same reason
  `cli.rs` errors on unknown arguments instead of falling through to a launch.
- The outer wrapper records the client's `TERM`, `COLORTERM`, `TERM_PROGRAM`, and terminal version
  in the session environment. `Pane::spawn` restores them for hosted programs instead of exposing
  the invisible tmux layer, so terminal-specific rendering (including Claude's activity animation)
  matches a direct launch. It also removes the jail's `TMUX`/`TMUX_PANE`; the program is attached
  to mmux's vt100 PTY and cannot negotiate directly with that tmux pane. Each attach refreshes the
  terminal values used by panes spawned afterward. `NO_COLOR`/`FORCE_COLOR` are recorded the same
  way, and the inner TUI adopts the client's values (or their absence) at startup, so a tmux server
  started from a colourless shell can't strip colour from mmux or its panes. The inner process's own `MMUX_INNER`/`MMUX_DIR`
  are stripped too (a bare `mmux` typed in a pane would otherwise start a nested TUI there); panes
  get their [control-socket identity](#the-control-socket) instead. A bare `mmux` for the very
  directory whose session it runs in (its `MMUX_SOCKET` names that session) is refused rather than
  attaching the session to itself.

`mmux attach` is a separate path: it lists running `mmux-*` sessions plus recent directories
(from `~/.mmux/history`) in a small picker. Workspace manifests form the first section regardless
of running state, followed by active standalone projects and then past standalone projects; each
section is MRU-ordered. Its always-on fuzzy search (reusing the file picker's scorer) searches all
three groups and attaches to or launches the chosen target. The picker can also delete a
non-running directory from `~/.mmux/history` (the next launch records it again), or gracefully quit
a running target: after confirmation it injects a private F20 control key through tmux, which the
inner app intercepts before normal input and routes through its ordinary save/teardown exit path.

## The Event Loop

`app::run` puts the terminal into raw mode + alternate screen + mouse capture + bracketed paste,
then `run_loop` cycles:

1. **draw** the frame (`App::draw`), which also writes the per-frame mouse hit-rects into
   `App.regions`;
2. **collect notifications** — drain every pane's captured events and write the resulting escape
   bytes straight to stdout (they're non-painting, so this is safe after the frame);
3. break if `should_quit`;
4. **poll** events for up to 50 ms (so live program output keeps redrawing at ~20 fps even with no
   input), dispatching `Key`/`Mouse`/`Paste`; each frame drains a bounded burst so a free-spinning
   wheel cannot leave seconds of stale input queued;
5. **tick** — housekeeping (below).

`tick()` runs every loop: it steps drag auto-scroll, prunes exited agent/terminal rows, makes the
selected row's project the **active** one (see [follow-active](#workspaces-and-projects)), drains
finished background git jobs from every project's panel, gives the *visible* git panel a throttled
full refresh, gives inactive panels a slower status-only refresh for their collapsed git summaries,
persists changed restore state, and advances the [self-updater](#self-update) (drains its worker
channel, runs the periodic re-check).

## The Unified Session Model

This is the core abstraction. An agent, a terminal, and a process are the same thing under the
hood: a `Recipe` (cmd/args/cwd/env) plus an optional live `Pane`. They live in **one** flat
`Vec<Session>` on `App`, distinguished only by a `Kind` tag and a `project` index.

```rust
enum Kind { Agent, Terminal, Process }   // exactly three — there is no Panel kind

struct Session {
    name, kind, project,        // identity + which sidebar bucket / project
    recipe,                     // everything needed to (re)spawn identically
    pending: Option<Recipe>,    // an edited config's recipe, adopted by the next spawn
    pane: Option<Pane>,         // the live PTY-backed terminal, if running
    error: Option<String>,
}
```

- **`Kind` drives presentation only** — sidebar grouping, the status badge, placeholder wording —
  **never the lifecycle.** Filter the one `Vec` by `project` + `Kind` to build each sidebar group.
- **One lifecycle for all three:**
  - `spawn(rows, cols)` kills any existing pane and spawns the recipe fresh — it is **both start
    and restart**; callers decide *when*.
  - `stop()` kills the process but keeps the now-exited pane (so it reads as `Status::Exited`).
  - `kill()` kills and drops the pane entirely (back to `Status::Stopped`).
  - `refresh(recipe)` is how a [live reload](04-configuration.md#live-reload) hands a row its
    edited config entry (matched by name): a stopped row adopts it, a running process restarts onto
    it, and a running agent stages it in `pending` (sidebar `↻`) for its next `spawn` instead of
    being cut off mid-turn. Agent instances are matched to their launcher by the `Name #N` prefix,
    and the launcher is diffed old-config-vs-new — not against the instance, whose restored cwd says
    nothing about the config.
- A config-defined **process** may carry an optional `stop:` **teardown** command
  (`Session.stop`, e.g. `docker compose down`) — a shell line run in its directory *after it
  stops*: on a manual `x` and, for every still-running process, at quit (`run_stop_commands_on_quit`
  in [`lifecycle.rs`](07-module-map.md), called from `run()`). It never runs on a restart (the
  process is coming right back). A manual stop backgrounds it; quit waits for it, so the teardown
  finishes before the inner tmux session — and mmux — go away. This is teardown *around* the
  lifecycle, not a fourth lifecycle method.
- `Status` (`Stopped`/`Running`/`Exited`/`Failed`) is derived from the `Option<Pane>` and whether
  the process is alive — it is not stored. `Failed` means it exited non-zero *on its own* (a
  deliberate `stop()`/`kill()` is flagged on the pane so it stays `Exited`, not `Failed`); it
  paints the row red for every kind — a process keeps its red badge, and a crashed agent/terminal
  stays put as a red `○` rather than being pruned.
- **Agents and terminals don't linger once they exit cleanly.** `tick()` calls `prune_exited` (in
  `lifecycle.rs`), which drops any agent/terminal that reached `Status::Exited` — so quitting an
  agent from inside it (`/quit`, Ctrl-D) or `exit`ing a terminal makes its sidebar row vanish
  rather than leaving an "exited" husk. A **crash** (`Status::Failed`) is deliberately kept and
  painted red so you notice it. Only **processes** keep their row on a clean stop too, because
  they're config-defined and meant to be restarted in place.

> Do **not** re-introduce per-kind collections or per-kind spawn/stop methods. That triplication
> was deliberately removed; the unified model is the point.

A `Pane` (in `pane.rs`) owns one PTY via `portable-pty`, parsed by `vt100` on a reader thread,
with a writer thread draining an input channel and a reaper thread waiting on the child. A
`Callbacks` impl captures the OSC window title (the sidebar subtitle), the bell, and notification
OSCs, and answers terminal capability queries (primary device attributes and Kitty keyboard mode)
through the pane's input queue. Scrollback is 5000 lines.
Commands containing `/` are resolved against the recipe's effective cwd before reaching
`portable-pty`, whose PATH search otherwise mistakes `scripts/task.sh` for a bare executable.
`Pane::exit_code()` exposes the reaper's status independently of reader EOF: process waits need
both to guarantee that the child has finished and final output has drained.

## Workspaces and Projects

`App.root` is the canonical launch directory, and `App.cfg` is that directory's effective config.
For an ordinary session, `App.projects: Vec<Project>` contains that one directory. For a
[workspace manifest](04-configuration.md#workspace-manifests), `root` remains the manifest
directory while `projects` contains only its listed member folders. Keeping those identities
separate makes the tmux/restore key, workspace name, notifications, and update settings belong to
the manifest rather than accidentally to `projects[0]`. Each `Project` owns:

- its merged `cfg`;
- per-agent-template instance `counts` and a `term_count` (for `Claude #3`, `Terminal #2`
  naming);
- **its own** git panel: `git: Option<GitPanel>`.

`App.active` is the selected row's project. **Follow-active:** `tick()` keeps `active` in sync
with the selection, so the visible git panel always belongs to the project you're working in; the
others stay alive in the background. `last_proj_sel` remembers each project's last-selected row so
`[`/`]` and clicking restore where you were. Inactive project boxes show a derived agent summary
row only when an agent is working, ready, or failed. Repositories with a panel also show a row with
the cached current branch on the left and changed-path count on the right; quiet non-git folders
collapse to their borders without wasting a blank row.
This leaves the useful sidebar height to the active project without hiding background state.
Rendering and `build_nav()` share a stable partition: projects with a running agent, a running
process, or Git changes come first. Gaining the first such signal promotes a project; losing the
last leaves the selected project sticky in that upper group until another project is selected.
Selecting an already-quiet project does not promote it. Both groups sort case-insensitively by
displayed project name (manifest order breaks equal-name ties); `[`/`]`, arrows, and mouse hit
regions follow the same visual order. A
single-project workspace renders exactly as it always did — no project header.

Compact mode deliberately narrows `build_nav()` to the active project's rows (plus its git-panel
row), so keyboard movement cannot disappear into a project that the phone drawer does not render.
The drawer shows only that active box and exposes a bottom `[projects]` chip. Its modal switcher
uses the same cross-project order and derives each project's live agent + git summary; choosing one
calls `focus_project()`, which restores that project's remembered row. Wide navigation continues
to contain and render every project directly.

`load_workspace` (in `config/mod.rs`) loads the launch config, then either returns it as a plain
single project or expands `workspace.folders` one level deep. Members are de-duplicated by
canonical path, with no cap; a nested member manifest is flattened to a plain project with a
warning. Missing/unreadable folders warn and skip, while an all-invalid manifest falls back to its
own directory as a plain project. The shared `WorkspaceManager` discovers and orders immediate
children for both `mmux init workspace` and the manifest-only `W` overlay, and holds the live
search filter both frontends type into (a purely visual filter over the rows). Its raw-text writer
owns only `name` and `workspace:`. `R` reload expands the manifest again and appends canonical member dirs
that are not already live; each new `Project` gets its process rows, git panel, launchers, and
autostarts. Removing a member kills its panes, drops its per-project runtime state, compacts project
indices throughout the unified session list, and immediately replaces the restore snapshot; Git
working-tree state is neither checked nor changed. Manifest reordering still needs a reopen.

## Worktrees Are Projects

A git worktree is a second checkout of a repository on its own branch. mmux loads one as an
ordinary [`Project`](#workspaces-and-projects) — same `Vec<Project>`, same sidebar box, same git
panel, same `spawn`/`stop` lifecycle for the agents, terminals and processes inside it. The only
additions are `Project.worktree: Option<Worktree>` (the parent's canonical dir + the branch) and
how the box is drawn.

That is the entire design, and it is what makes the feature small. Because launchers already carry
a project index and every session spawns in `projects[pi].cfg.dir`, a pane started from a worktree
box is *in* that worktree with no code aimed at the problem. Follow-active already points the git
panel at the project you're navigating, so staging and committing land in the right checkout too.

- **Discovered, never bookkept.** `git worktree list` is the only source of truth
  (`sync_worktree_projects` in [`lifecycle.rs`](07-module-map.md)). There is no state file to go
  stale, one deleted from a shell simply stops appearing, and adoption is idempotent. Only
  worktrees under `~/.mmux/worktrees/<repo-hash>/` are adopted — one you keep elsewhere is yours.
  It runs at startup **before** `restore_sessions`, because restored rows bind to a canonical
  project directory: an agent that was working in a worktree only finds its way home if that
  worktree is already a project.
- **Outside the repo on purpose.** A checkout inside the tree would need a `.gitignore` entry and
  would double the work of every watcher and indexer pointed at the project.
- **The base branch lives in git.** `git config branch.<name>.mmuxbase` — the repository config is
  shared by every checkout, so what a branch was cut from survives restarts and is readable from
  either side. `M` falls back to the main checkout's current branch when it's missing, so a branch
  made outside mmux still merges.
- **Only the main checkout adopts.** `worktrees()` lists the main worktree first; a project that
  isn't it (you opened a linked worktree directly) is left alone as a plain project. One level, no
  recursion.
- **Families order together.** `project_display_order` builds a sort key that leads with the family
  root, so a repository's checkouts are always one contiguous block with the parent on top, and it
  pools activity onto that root — a busy worktree lifts its parent's whole block rather than being
  torn out of it and stranded at the top of the sidebar. `arrange_families` then partitions those
  blocks by activity and nothing else — **selection never reorders**, so browsing can't reshuffle
  the list under the cursor, and a repository that happens to have a checkout hanging off it ranks
  exactly like a plain project would.

### One Checkout At A Time

Sibling checkouts would otherwise fight over ports. Rather than assigning each one its own, mmux
enforces that a repository never runs the same process in **two checkouts at once**, and makes the
*start* gesture the thing that moves it. Starting `Dev` in a worktree stops `Dev` in whichever
sibling was holding it, waits for that side's teardown, and brings yours up on the same port.

The enforcement point is `App::start_session` in [`app/worktrees.rs`](07-module-map.md), and it is
the **only** way a session row is started — sidebar `s`, ⏎ on a dead row, `r`, the process form's
"start automatically", and autostart for a project added by a manifest reload all route through
it. Because there is one door, the invariant is simply true rather than maintained.

It evicts by exact `(family, process name)`: siblings are `family_root`-equal projects, and only a
process of the same name is stopped, so mmux never stops something it has no way to start again
and never touches a process you didn't ask about. `Kind::Agent`/`Kind::Terminal` rows skip the
whole path — they don't bind ports and you want several.

`Swap` (in [`app/mod.rs`](07-module-map.md)) is what's left of the old state machine: the
**drain**. The evicted side is stopped immediately; its teardown (`stop:`) commands run in the
background, and the claimed copy starts only once they've exited (or `SWAP_DRAIN_WAIT` passes, so
a wedged `stop:` can't strand the stack). `poll_swap_drain` runs from `tick()`. It holds a *list*
of pending `(project, name)` starts so a second claim landing mid-drain joins the same wait, and a
row already queued is ignored rather than started twice.

Removing a worktree that holds processes hands them back to the parent through the same drain —
merging a branch shouldn't cost you your dev server. That is the one handover you don't ask for,
because the alternative is losing the stack outright. `remove_projects` remaps the drain's project
indices instead of dropping it, so that hand-back survives the removal that triggered it.

There is deliberately **no** timer, dwell, or selection-driven move: navigating the sidebar,
selecting a worktree, or sitting in one changes no running process.

### Reaping Finished Worktrees

`step_worktree_reaper` clears away checkouts that are done: nothing running in them, a clean tree,
and every commit already merged into its base **or** pushed to its upstream
(`git::Integration`). The per-worktree idle clock is refreshed every tick from memory (free); only
a candidate whose clock has run out costs the handful of `git` forks that decide whether it's
really finished, and that scan is paced at `REAP_SCAN_EVERY`.

"Running" means a live program (`holds_checkout`), not a row with a pane: a crashed agent keeps
its red row and a finished process keeps its output, but neither holds the checkout open.

The invariant that makes automatic deletion defensible: **it only ever removes a checkout whose
contents already exist somewhere else.** Branch deletion uses `-d`, never `-D`, so an unmerged
branch is kept and the checkout alone goes. The same `Integration` reading drives the manual `X`
confirmation, which is why that warning can be specific about what would actually be lost.

### Closing Idle Agents

`step_agent_reaper` (`app/lifecycle.rs`) is the agent-level counterpart, paced at
`AGENT_REAP_SCAN_EVERY`: an agent that isn't `busy`, isn't the selected row, and whose
`Session::idle_for` has passed [`close-idle-agents`](04-configuration.md#closing-idle-agents) is
closed — if `git::is_clean` holds for its project (one `git status` per candidate project per scan).
The clean tree is the safety argument, the same one the worktree reaper rests on: with nothing
uncommitted the agent's work is already in history, so only the row goes. `is_clean` treats a git
that fails as *dirty*, so a non-repo or a held lock can never read as permission.

`idle_for` is the time since the agent last worked or was sent input (`last_working_at` /
`last_input_at`), ignoring activity in the first `STARTUP_GRACE` after a launch — a resumed
conversation retitles its pane, which the title heuristic would otherwise read as work. It
survives a reopen through `Session::idle_carry`: the final save on a clean exit stamps each agent's
`quiet_since` (wall clock) into the [restore state](#session-restore), and `restore_sessions` turns it
back into a carry. Only that final save writes it, and the first save after a restore drops it, so
a crash can never resurrect a stale clock and close an agent that was busy since.

## The Git Panel and Overlays

The right column is a **native git panel** — mmux's own UI, not an embedded program. It is **not**
a `Session` and has no PTY: it is `Project.git: Option<GitPanel>`, created once in `Project::new`
when [`git-panel`](04-configuration.md#git-panel) is enabled and the directory is a repo. It draws
three boxes (Changes / Branches / Commits) and is driven by its own keymap — `Tab` cycles the
cursor through all three.

- **`git.rs`** (top level) is a stateless layer of synchronous shell-outs to the `git` CLI —
  status, log, branches, `show`, stage/discard/commit/switch/pull/push, and the commit ops
  (`revert`, soft `reset`, `commit_message`) — returning data or git's stderr as a plain string.
  Nothing is cached.
- **`app/git.rs`** is the `GitPanel` state machine plus the `impl App` git-action methods. It
  refreshes on a 1500 ms throttle while visible (and immediately after any mutation). Network ops
  block, so periodic fetch (five-minute cadence, per-repository startup stagger) and explicit
  pull/push run on a throwaway thread and report back over an `mpsc` channel drained in `tick()`.
  Fetch is quiet, skips repositories without remotes, and shares the per-panel network-op guard so
  it cannot overlap pull/push. Its diff-lifecycle bridges (`git_open_diff`/`git_show_commit`/
  `git_preview_follow`/`diff_upkeep`) drive the centre-pane `DiffView` pager — whose model lives in
  its own module, **`app/diff.rs`** — which serves both a live working-file preview (follows the
  Changes cursor, self-refreshes) and a static commit diff (`git show`, rendered with per-file
  dividers, chosen in the Commits box).
- **`app/commit.rs`** owns commit-message workers and scheduled commits. It detects the optional
  Claude/Codex CLIs (preferring Claude), sends the model a context assembled by top-level `git.rs` with aggregate,
  per-file, and file-count caps, and polls/kills the child from a worker thread. A job id connects a
  worker to the commit prompt, so the first edit cancels the exact process and a late response can
  never overwrite user text. The same channel drives empty-field deferred commits and timer-fired
  stage-all → generate → commit → push/merge chains. Timers are keyed by canonical project path,
  live in the persistent mmux process, and queued pushes wait behind the panel's current remote op.
  `mmux commit` drives the same machinery rather than a parallel one: `--in` arms the same
  `ScheduledCommit` (optionally carrying a fixed message, which skips generation), a message-less
  commit is the empty-field deferred commit with no prompt open, and `-m` calls the shared
  `commit_and_follow` synchronously so the caller gets the result.

Floating above the whole UI — independent of the git panel — is the **`Overlay`** enum, its own
module ([`app/overlay.rs`](07-module-map.md) for the state + key handling, [`view/overlay.rs`](07-module-map.md)
for the rendering): full-screen modals that eat every key while open:

| Overlay | Raised by | Effect |
| --- | --- | --- |
| `Prompt` | `c` / `n` in the panel | Cancellable generated commit message / new-branch name |
| `Schedule` | `S` in the panel | Pick a delay and submit as commit+push, commit-only, or worktree commit+merge; cancel an existing timer |
| `Confirm` | `d` in the panel · `t` / `u` on a commit · `D` on a process · `q` | Yes/no guard: destructive discard · revert / uncommit a commit · delete a process · quit |
| `Picker` | `Ctrl+P` anywhere | [Fuzzy file picker](03-usage.md#the-file-picker) → opens a file in an editor pane |
| `NewProcess` | `+ New Process` / `e` on a process | [Guided form](03-usage.md#adding-editing-and-deleting-a-process) → appends to (or edits in place) `mmux.yaml` |
| `Agents` | `a` in the sidebar | [Agent manager](04-configuration.md#agent) → toggle the built-in harnesses on/off + cycle each one's launch mode (`m`: normal → auto → danger), rewrite the **global** `agents:` block, and reload |
| `About` | `?` in the sidebar | Version, project links, and the manual self-update check/apply (stateless — reads live `UpdateState`) |

The picker (`picker.rs`) lists files with the `ignore` crate (ripgrep's walking engine, in-process
— so no external `rg` is needed; `.gitignore` is deliberately *not* honoured and heavy
build/artifact dirs are pruned instead) and fuzzy-ranks them. The process form (`procform.rs`) collects fields step-by-step, then
`finish_new_process` writes the entry into `mmux.yaml` via `config::append_process` (new) or
`config::replace_process` (an edit, keyed by the original name) — both raw-text edits that preserve
comments — and reloads; `D` deletes via `config::remove_process` behind a confirmation. The agent
manager (`agentmgr.rs`) seeds its rows from `config::PRESETS` and the current global agents,
then `apply_agent_manager` writes the whole set back with `config::write_agents` — which, unlike the
per-item process splicers, **replaces the entire global `agents:` block** (the manager owns the full
list) while preserving the rest of the file — and reloads so the sidebar updates live.

### The Diff Preview

Clicking a changed file (or `v`) opens `App.diff: Option<DiffView>` — a parsed `git diff` of the
file under the Changes cursor (the `DiffView` model and `parse_diff` live in
[`app/diff.rs`](07-module-map.md)), rendered in the **main pane** as a read-only pager instead of
the selected session. It is **not** a `Session` (no PTY) and **not** an overlay (it doesn't eat keys
globally); it's a third main-pane mode alongside "live pane" and "placeholder", checked first in
`render_main`. It is a *live preview*: `git_preview_follow` rebuilds it as the Changes cursor
moves, and `App::diff_upkeep` (in `tick`) re-reads it on the panel's throttle and drops it when
its file stops being changed, its project is no longer active, or a session is selected. The diff
is `HEAD` vs the working tree (staged + unstaged together); an untracked file is diffed against
`/dev/null` so it shows all-added.

When the changed file is an image (`png`/`jpg`/`gif`/`webp`/`bmp`), `DiffView` carries a decoded
`PreviewImage` instead of text lines, and the pane shows the picture. There are two render paths:

- **Sixel (real pixels), the primary path.** mmux draws its whole UI *through* the invisible tmux
  session; tmux 3.4+ (built with sixel, as Homebrew's is) *renders sixel natively* for terminals
  that support it, so we lean on that instead of fighting a graphics protocol. At startup
  `tmux::client_supports_sixel` asks tmux (`#{client_termfeatures}`) whether the attached terminal
  does sixel — a reliable gate, since tmux only advertises it when it will faithfully render what
  we emit (overridable via `MMUX_SIXEL`). When on, `render_main` doesn't draw the image into the
  ratatui buffer at all: it stashes an `icy_sixel`-encoded string (sized to the pane via the
  terminal's pixel-per-cell, cached per size) in `App.pending_sixel`, and `run_loop`'s `emit_sixel`
  writes it on top of the just-drawn frame — the same after-draw escape channel the notifications
  use. Because tmux diffs its own screen, the sixel is only re-emitted when the picture or its
  placement *changes* (`last_sixel`); leaving the picture forces one full repaint so tmux clears
  the leftover pixels a plain cell diff wouldn't touch.
- **Half-blocks, the fallback.** Where sixel isn't available, `view::pane::render_image` paints the
  image as coloured `▀` cells (top pixel → foreground, bottom → background) straight into the
  buffer — just styled text, so it survives tmux on any terminal (truecolor degrading to 256-colour
  as needed), at the cost of coarse resolution.

Either way the source is decoded once (bounded by a file-size cap and `image::Limits`, since it
runs on the UI thread) and re-encoded/re-rasterized only when the pane's cell size changes;
`diff_upkeep` skips the throttled re-decode for images.

## Self-Update

`update.rs` keeps mmux current without interrupting your work, and `restore.rs` +
`app/persist.rs` make *applying* an update feel like nothing happened. It serves the managed
install paths — Homebrew, the `mmux.org/install.sh` native binary, and npm — from one flow that splits
cleanly along the inner/outer grain:

- **One version check for both.** A check runs at startup and every 6 hours thereafter (timed from
  each session's startup, so independent sessions stagger their checks). It first does a cheap
  *local* test — run the on-disk binary (the `resolve_exe` path) with `--version` and compare to
  ours — so when a **sibling session already upgraded** the binary while we keep running the old
  code, we jump straight to "ready" without touching the network. Otherwise it follows the GitHub
  `releases/latest` redirect and reads the version off the resulting `…/releases/tag/vX.Y.Z` URL —
  a plain web redirect, so no REST API rate limit and no token. (The release tag and the tap
  formula version are bumped from the same CI run, so one source serves both kinds.)
- **Staging depends on the install kind** (`install_kind` classifies it in the worker):
  - **Self-managed** (a stamped release binary — `MMUX_RELEASE` is baked in by CI — in a
    user-writable dir): mmux downloads the tarball for its target, extracts it into a temp dir
    *beside* the live binary, re-signs it on macOS, and `rename`s it over the running file. The
    rename is atomic (same filesystem) and safe while running (the kernel keeps the old inode). It
    goes straight to `UpdateState::Ready`, silently.
  - **Homebrew** (`is_brew_managed`: the exe lives under `$(brew --prefix)`): mmux can't swap a
    Cellar binary without desyncing brew's bookkeeping, so a found update parks in
    `UpdateState::Available` and waits. Applying it opens a confirm that runs `brew upgrade mmux`
    for the user (letting brew's implicit auto-update find the freshly-pushed formula), then lands
    on `Ready`.
  - **npm** (`is_npm_managed`: the canonical exe path has a `node_modules` component — the
    `mmux-<platform>` package the `mmux-cli` Node shim runs). Checked *first*: a brew-installed Node
    keeps its global `node_modules` under brew's prefix, and a user-owned npm prefix is writable, so
    either other test would claim it and overwrite npm's file. A found update parks in
    `UpdateState::Available` like brew, but mmux never applies it — running `npm update -g` for
    the user is unsafe (sudo-owned prefixes, version managers) — so applying flashes the command
    and re-checks; once the user has run it, the local sibling-upgrade test sees the newer binary
    at the same `current_exe()` path and lands on `Ready`.

  Everything runs on throwaway threads reporting over an `mpsc` channel drained in `tick()` — the
  same shape as the git panel's pull/push jobs.
- **Applying is user-gated.** Running the *new* code means replacing the inner process, which
  necessarily ends the live panes. So `UpdateState::Ready` only lights a quiet bottom-right footer
  badge; pressing `U` or clicking it sets `App.restart`, and `run()` — after restoring the terminal
  — `exec`s the freshly-installed binary **in place**. `resolve_exe` picks the target: the stable
  `brew --prefix` symlink for a brew install (since `current_exe()` may point into a pruned Cellar
  dir), else `current_exe()` — the path we just swapped the new binary onto. Same PID, so tmux
  keeps the pane and the new TUI just redraws; `MMUX_INNER`/`MMUX_DIR` are inherited through the
  exec. The ended panes come back on startup like any other reopen — see
  [Session Restore](#session-restore) — so applying an update isn't disruptive.

The updater is inert for unmanaged installs — source builds (no `MMUX_RELEASE` stamp), binaries in
a dir the user can't write, and dev builds — and is gated by `auto-update` config + the
`MMUX_NO_UPDATE` env var. Because classifying the install needs subprocesses/filesystem probes
(`brew --prefix`, a write test), it's done in the worker, not the synchronous `permitted` gate — so
a permitted but unmanaged build optimistically enters `Checking`, and the worker reports back
`NotManaged` to settle it into the terminal `UpdateState::Unsupported` (no badge; the About card
reads "self-update off"). See [Configuration → Auto-Update](04-configuration.md#auto-update).

## Session Restore

mmux remembers the agents and terminals you had open and brings them back when you reopen a
directory — after a quit, a crash, or a [self-update](#self-update) restart. `app/persist.rs`,
`restore.rs`, and `agent.rs` implement it.

- **Save.** `app/persist.rs` snapshots the live agents/terminals to
  `~/.mmux/state/<session-hash>.yaml` (keyed by the same canonical-dir hash tmux uses, via
  `tmux::session_name`). It writes on every structural change (a cheap fingerprint in `tick()`
  gates the write) and once more from `run()` as the loop exits (`save_final_state`), with each
  pane's **freshest** cwd and — only then — each agent's idle clock (see
  [Closing Idle Agents](#closing-idle-agents)).
  Each save also resolves every agent's resume id (`refresh_agent_ids`): Claude/Pi/Grok ids are
  minted by mmux and left untouched, while a fresh Codex agent records its pane launch time and adopts the
  first top-level rollout created for that cwd afterward (`agent::sessions_for`). Discovery retries
  until Codex writes the rollout, so it cannot capture an older or recently-active sibling. Each
  row carries its canonical project directory as well as the legacy
  numeric index, so a manifest reorder restores it to the same member. The workspace editors bind
  older positional snapshots to directories immediately before writing a new order. Only
  agents/terminals are saved — processes come back from config.
- **Restore.** `App::new` always calls `restore_sessions` on startup; it's a no-op when there's no
  file. This is safe to do unconditionally because the **tmux singleton** means a fresh inner
  process only ever starts when there's no live session to attach to (a detach leaves the inner
  process — and its panes — running, so reattaching never reaches this path). So there are never
  live panes to clobber.
  - **Claude / Codex / Pi / Grok agents resume their conversation.** `agent.rs` is a hardcoded,
    no-config adapter detected purely by command basename. Claude and Grok let mmux *own* the id
    (launch with `--session-id <uuid>`, reattach with `--resume <uuid>`); Pi does too, but uses
    `--session-id <uuid>` for both creation and restore. Several instances in one directory
    therefore each resume their **own** thread — the id is authoritative and is never reassigned
    between agents, so idle agents can't be shuffled onto a recently-active sibling's session.
    Codex has no such flag, so mmux launches it plain, **discovers** the session it created
    (`agent::sessions_for` — the first unclaimed top-level rollout created after that pane's
    launch time), and reattaches with `codex resume <uuid>`.
    Before that reattach, mmux checks the conversation is actually on disk
    (`agent::conversation_exists`). An agent opened and quit before its first message has an
    id but no transcript, and Claude, Grok, and Codex error on a resume of it. That launch
    starts a new conversation instead. Pi's `--session-id` already creates a missing session,
    so its id is kept.
  - **Terminals reopen at their live cwd.** `Pane::cwd()` reads the shell's working directory from
    the OS (`/proc/<pid>/cwd` on Linux, `proc_pidinfo` on macOS), so a `cd` survives — though as a
    fresh shell (no history/env/jobs). Editor panes reopen their file the same way.
  - **Processes are left alone** — they're config-defined, so autostart brings them back and the
    rest are a click away. They're never written to the state file.

This is a convenience, never load-bearing: a missing or unparsable state file just means a fresh
start, so every read/write swallows its errors. Closing a session (or all of them) before quitting
removes it from the snapshot, so it's easy to get a clean slate.

## The Control Socket

Scripts and agents drive a running session through `mmux ls`/`status`/`read`/`last`/`send`/`keys`/
`steer`/`interrupt`/`new`/`start`/`stop`/`restart`/`close`/`wait`/`ask`/`worktree new|rm`/`commit [cancel]`/`reload`
([usage](03-usage.md#controlling-mmux-from-scripts--agents)). The
panes are PTYs the inner process owns — tmux sees only the rendered TUI — so neither
`tmux capture-pane` nor `send-keys` can reach an individual agent. The channel goes into the inner
process itself.

- **Transport.** `control.rs` binds a Unix socket at `~/.mmux/run/<tmux session name>.sock` (the same
  canonical-dir hash as the tmux session and the restore file) in a `0700` directory, at the top of
  `App::new` so every pane — autostarted processes included — is spawned knowing it. One JSON request
  line in, one JSON response line out, then the connection closes. A stale file from a crash
  (nothing answers) is replaced; the file is removed when the loop exits, before a self-update's
  `exec`.
- **Threading.** A listener thread (plus one per connection, so a half-sent request can't block the
  next) parses requests and hands each over an `mpsc` channel with a reply sender; `tick()` drains a
  bounded batch (`app/control.rs`) and runs it against the live `App` — the same worker-channel
  shape as git jobs and the updater. The loop polls every 50 ms even while detached, but synchronous
  handlers can take longer: worktree creation waits for `git worktree add`, copies env files and
  adopts projects; removal waits for Git checks, pane teardown, `git worktree remove` and panel
  refreshes. Native-copy mode also blocks the loop on a key. The listener waits 10 seconds, then
  reports an unknown outcome (`outcome_unknown: true`, CLI exit `5`), without assuming a cause.
  A request still queued past that window is dropped; expiry is checked only before dispatch,
  so a handler already running continues and its eventual reply is lost. A client losing its
  answer after submission also reports an unknown outcome. Callers must check state before
  retrying mutations; raising the timeout alone would only move this ambiguity to a later point.
  The CLI preserves uncertainty through transcript lookups in `wait`/`ask` and cleanup in
  `ask --close`; an uncertain close retains the retrieved answer in JSON `data`.
- **Identity.** Positional indices shift, so each `Session` carries a stable runtime `id` (`s<N>`,
  from a process-wide counter, not persisted). Targets resolve by id, name (case/space-insensitive,
  then prefix), `project/name`, or `self`; several matches narrow to the caller's project (its pane's,
  else the deepest project containing its cwd).
- **Panes know where they are.** `Session::spawn` exports `MMUX_SOCKET`, `MMUX_SESSION`,
  `MMUX_PROJECT` and `MMUX_DEPTH` (recipe env still wins, and never carries them — a reload compares
  recipes). The client (`ctl.rs`) finds its session by `-C`, else `$MMUX_SOCKET`, else by hashing the
  cwd and each ancestor (a project or its workspace), else by asking every live socket for its
  project dirs and taking the deepest match (worktrees live under `~/.mmux/worktrees`). When the
  directory is inside none of them and `-C` was not passed, exactly one live session is used;
  several stay an error that names them. An explicit `-C` that misses still errors. The client sends
  `MMUX_SESSION` only to its *own* socket, where the id means something.
- **Agents are told.** A detected agent's launch appends `agent::mmux_note` — the fixed `MMUX_NOTE`,
  plus, in a worktree, its branch, base and how to merge it back — to its system prompt
  via `Tool::context_args` (`--append-system-prompt` for Claude/Pi, `--rules` for Grok, a
  TOML-encoded `-c developer_instructions=…` for Codex) — on *every* launch, resumes included. None
  of them stacks a second copy on resume (Claude replays its recorded prompt, Pi diffs a named
  `addendum` section, Grok rewrites its single system message, Codex keeps the first launch's
  developer message in history), but each re-renders from the current flags at some point — Pi on
  every reopen (dropping the section if the flag is gone), the others when they rebuild context
  after a compaction — so omitting it on resume would lose it. The text is constant for a pane's
  life (a session never changes project) so it never breaks prompt caching; the per-pane identity is
  in the environment it points at, and only the worktree facts, fixed per project, are written in. `spawn` puts it after the recipe's args and before
  the resume flags and first prompt (Codex's `-c` must precede `resume <id>`, Claude's flags the
  `--` of a prompt). `Session.mmux_note` holds it: set from `App::mmux_note(pi)` (`None` unless the socket is served and
  `control.from-panes`) when an agent row is created or restored and refreshed on every reload, so a
  restart honours a changed `from-panes` without per-kind lifecycle.
- **The user keeps the cursor.** Control actions reuse the same building blocks as the keys —
  `new_agent_session`/`new_terminal_session` + `launch_session`, `start_session` (so a process start
  still evicts a sibling checkout), the `stop:` teardown, `cut_worktree`/`take_worktree` (the halves
  of `w` and `X` that don't touch the view) — but run inside `keep_selection`, which re-finds the
  selected row by identity afterwards (a launcher row by its project's directory, since removing a
  worktree shifts project indices) and never takes focus. Each flashes a `ctl:` note.
- **Input is paced, not slept.** `send` pastes (bracketed when the program enabled it) and queues
  the Enter ~150 ms later; `keys` spaces named keys 30 ms apart so `Escape` + `i` isn't read as
  `Alt+i`. The `deferred` queue keeps per-session order and is flushed each tick.
- **Linked agents answer from their link.** For an agent with a
  [direct connection](#direct-connections-to-agents), `send`/`steer`/`interrupt`/`answer` go
  through it, `working`/`needs_input`/`background` report its state, `SessionInfo.link` carries
  its phase, turn and last delivery, and the client's `wait` (`ctl::link_idle`) ends on the turn's
  end instead of the heuristics below — which remain for every other agent.
- **Status is what the sidebar shows.** `working` is `Session::busy()` — the spinner's predicate —
  and `status` adds the program's title plus the last few non-empty screen lines, where agents draw
  their own status line. `read` pages through vt100's scrollback (`Pane::text_tail`).
- **Done is the spinner stopping.** Each tick `track_activity` stamps `Session::last_working_at`
  for every agent that is `busy()`; with `last_input_at` (set by `send`, by `keys` only when they
  include a submitting `Enter`/`C-m`/`C-j`, or at launch for a first prompt) and `launched_at`, `SessionInfo` reports `idle_for_ms`, `input_age_ms`,
  `worked_since_input` and `input_pending`. `wait` and `ask` are **client-side** loops polling
  `status` every 250 ms (`ctl.rs`): done = not working, nothing queued, quiet for the settle time,
  and it worked since the input (or never got any, or ignored it for 20 s — a reply too fast to be
  seen working). Before any of that, an agent that **needs input** (`Session::asking`, reported as
  `needs_input`) ends the wait with exit 3 in either mode, once it has held for 0.5 s: blocked on a
  question, it would otherwise never finish. `asking` is a prompt read off the live screen
  (`prompt.rs`, sampled each tick by `Session::observe`) — numbered, unnumbered, radio, `[y/n]`, or
  an optionless notice that blocks on Enter (`Enter to continue · Esc to cancel`, recognized by
  that hint pair while it is the screen's last word-bearing line, so an agent's own footer below
  anything echoed keeps echoes from wearing it) — or the pane's notification latch, which
  only input clears (`Pane::input`, the path every keystroke, paste, click and control write takes —
  not wheel or motion forwarding, nor terminal replies). `observe` classifies a latch once, when it
  first appears: from an agent quiet for 30 s it is a reminder, not a question. `busy()` is false
  while asking, so the spinner, `working` and the close-confirmation all agree. For a Claude agent that was sent input, the transcript is a second gate
  (`agent::claude_turn`, read only once the screen says done): a record dated after the input must
  exist and the turn must be at rest — a final answer, an interruption, a local command's output, or
  a tool call (running or at a permission prompt, which `busy()` tells apart), not a bare prompt, a
  tool result or a lone thinking block. The working signal alone is fooled by a boot-time title
  flash before a launch-argument prompt is underway. A missing transcript (a new agent writes it
  when its prompt lands) counts as "not yet", within the 20 s grace; an unreadable one, or an agent
  quiet for 30 s, falls back to the screen. A Claude or Grok agent's **background work** is a third gate:
  `observe` reads it off the screen each tick (`background.rs`: Claude's task pill and sub-agent tree
  under its input box, Grok's `▾ Tasks N` / `▾ Watchers N` sections on top of it) into `Session::background`, `track_activity` stamps `last_background_at`, and
  `SessionInfo` reports `background` and `background_idle_ms`. Unless `--no-background`, done also
  needs no background work for the settle time — the gap between the last task finishing and the
  turn its notification starts. It stays out of `busy()`, so the spinner, close confirmation and
  idle closer are unchanged. Keeping the loop in the client means no server-side waiters to expire and nothing
  blocking the UI thread. The status line walks only the buffer's tail (`text_tail(n)` starts `2n`
  rows back), so polling it stays cheap.
- **Processes wait for exit.** The same client loop branches on the session's `kind`: for a process,
  idle/settle heuristics are irrelevant. It waits for reader EOF and a reaped `exit_code`, and for
  `start_pending` to clear when another checkout's teardown is holding the new start. That prevents
  the previous run's status from finishing a new wait. A missing/stopped target or lost socket is
  an error rather than success; timeout remains exit 2. The report carries the child's actual PTY
  status, while the CLI maps success to 0 and child failure to 4 (preserving exits 1/2/3 for mmux).
  `--tail` reads the drained buffer through `read`; `start/restart --wait` chain their existing
  action to the loop, pinned to the returned session id. No per-kind lifecycle or server waiter
  is added.
- **Replies come from transcripts, read by the client.** `last` answers with the agent's tool,
  conversation id (what [restore](#session-restore) already tracks), launch cwd and transcript root,
  plus a screen tail; `ctl.rs` then reads the transcript itself via `agent::last_reply` — Claude's
  `~/.claude/projects/<dir>/<id>.jsonl` (the latest assistant message's text blocks, regathered
  by message id), Codex's `rollout-…-<id>.jsonl` (the latest agent message), Grok's
  `~/.grok/sessions/<dir>/<id>/chat_history.jsonl` (the latest assistant message) and Pi's
  `~/.pi/agent/sessions/<dir>/<time>_<id>.jsonl` (the latest assistant message's text blocks) —
  reading only the file's tail, widening if needed. Grok's and Pi's are found by id across their
  project directories rather than by re-deriving each tool's directory encoding. The root is
  `agent::session_root`, the same lookup Codex id discovery uses: `CLAUDE_CONFIG_DIR`/`CODEX_HOME`/
  `GROK_HOME`/`PI_CODING_AGENT_SESSION_DIR` (or `PI_CODING_AGENT_DIR`) from the agent's recipe env,
  then the inner process's env, then `$HOME` — resolved by the server, since the client's env may
  differ. File IO stays off the UI thread, and the reply is the agent's own words rather than a
  scrape of its TUI; other agents fall back to the screen tail.
- **First prompts ride the command line.** `new agent --prompt` sets `Session::first_prompt`,
  which `spawn` *takes* and appends via `Tool::prompt_args` (all four detected tools accept a
  trailing positional prompt; Grok and Pi always behind `--`, so Grok's argument parser can't read
  a one-word prompt as a subcommand) — so it is used by the first launch only and a restart, which
  resumes the conversation, can't repeat it; it is never persisted. Typing it in is a race against
  the agent's boot — Grok draws a still frame well before its input box listens, and lost prompts
  that way — so only undetected agents, which can't take one, get it typed in instead: a `PendingPrompt` waits until the pane has drawn something and held still for
  800 ms (at most 10 s), then goes through the same paste + delayed Enter as `send`.
- **Spawned sessions nest under their spawner.** `new`/`worktree new` record the caller's runtime
  id (its `MMUX_SESSION`, when it names a live session) as `Session::parent`. Order stays
  creation order, except that `nav::nest_order` — behind `App::section_sessions`, shared by
  `build_nav`, the sidebar's indent and `ls` — puts a session right after its spawner, one level
  deeper, when both are in the same project section. A spawner that has gone, or lives in another
  project, leaves the child a top-level row. Restore persists the link by snapshot position
  (`Snapshot::parent`), since runtime ids are reassigned on reopen.
- **Guards.** `control.enabled`/`from-panes` ([config](04-configuration.md#control)); `new` and
  `worktree new` refuse callers at `MMUX_DEPTH` ≥ 3; closing a working agent or running terminal
  needs `force`, as does removing a worktree with uncommitted changes, an agent at work, or in view
  (minus the caller, which is busy running the command). The caller's own worktree — whose removal
  closes the pane asking — also needs a confirmation that is in no help text: the first try only
  replies with what removal would cost (its pane, the other sessions there, uncommitted changes)
  and names the flag that goes through with it, so an agent can't end itself without reading that.
  `close self` skips the busy guard, since the caller is always busy running it. The socket
  is owner-only, which is the real boundary.

## Direct Connections to Agents

The control socket above is how callers reach mmux; this is how mmux reaches the agent. For Codex,
Claude Code and Grok the screen is no longer where "working", "asking", "done" and the reply come
from: each such agent has a `Session.link: Option<Link>` (`src/link/`), a structured connection
opened with the pane and dropped with it. The pane is unchanged — the tool's real TUI, typed into
freely — and every tool without an adapter has `link: None` and is read off the screen as before.

- **One interface, an adapter per tool.** `link::Adapter` is the whole surface: `send`, `steer`,
  `interrupt`, `answer`, `poll` (events since the last tick), and `hook` (a call from the tool's
  own hook). Adapters turn what their tool says into a handful of `Event`s — `Ready`, `Broken`,
  `Started`, `Ended { reply, failure }`, `Background`, `Asked(Question)`, `Settled`, `Delivered` —
  and `Link::pump` folds those into state each tick. A request comes back as an `Act`: `Done` (the
  protocol did it), or `Type(text)` / `Key(name)` when the tool only takes it through its TUI,
  which the control code then does with the same paced input `send`/`keys` always used. So the
  session model stays unified: nothing about a `Session` is per tool but the adapter inside its link.
- **Codex: a second client on a private app-server** (`link/codex.rs`). `link::open` spawns
  `codex app-server --listen unix://~/.mmux/run/<session>.<handle>.cx` (the run dir is 0700; Codex
  makes the socket 0600) with the pane's cwd and environment, and the pane runs a small `sh`
  wrapper that waits for the socket and `exec`s `codex --remote unix://…`. A reader thread speaks
  the JSON-RPC over a hand-rolled WebSocket client (`link/ws.rs`, std only — no async runtime for
  one socket per agent) and forwards frames over a channel; `poll` drains it. mmux initializes
  1.2 s *after* the TUI, because the first client names the "originator" stamped on the thread.
  It finds the TUI's thread (`thread/started` with `threadSource: "user"`, or `thread/loaded/list`
  for a resume), subscribes with `thread/resume`, and from then on `turn/started`/`turn/completed`
  are the turn, `turn/start`/`turn/steer`/`turn/interrupt` the verbs, and the approval requests
  (`item/commandExecution/requestApproval`, `item/fileChange/requestApproval`) the questions, with
  `availableDecisions` as their options. The server is a child of mmux, not of the pane: dropping
  the link SIGTERMs it and removes its socket, pidfile and log, which is why every pane exit, stop,
  restart and quit — and the `exec` of a self-update — drops links first, and why a fresh mmux
  holding the control socket reaps pidfiles a crash left behind (`codex::reap_stale`). With the
  control socket off there is no socket stem to name the files by, so `codex::adopt_session`
  names them after the directory's session all the same (a pid in the name would hide a crash's
  leftovers from the mmux reopened after it) and reaps likewise. Writes to the server happen on
  the UI thread under a 300 ms timeout, and a dropped link hangs up without a goodbye frame: a
  stalled server costs a frame that much, then reads as broken. One thread
  lives in one server: a relaunch must close the old link before opening the new.
- **Claude Code and Grok: hooks that call home** (`link/hooks.rs`). Neither takes a real user
  prompt from outside, so prompts are still typed; their hooks report the rest by running
  `mmux hook <tool>`, which posts the event to the control socket (`Cmd::Hook`, exempt from
  `from-panes`: it is the agent's hooks reporting, not the agent driving) and is routed to the
  caller's link. Claude gets them per launch via `--settings ~/.mmux/run/claude-hooks.json` (merged
  with the user's own hooks, which still run). Grok has no per-launch way that leaves its agent
  slot alone, so mmux keeps `$GROK_HOME/hooks/mmux.json`; its command is
  `[ -x "$MMUX_HOOK" ] || exit 0; …`, and only a linked Grok pane has `MMUX_HOOK`. `mmux hook`
  always exits 0 and prints nothing but a decision: a failing hook would print into the TUI.
  Events are pinned to the first process id seen (`CLAUDE_PID`, Grok's hook `$PPID`), since a copy
  of the tool started inside the pane inherits its environment.
- **Permission hooks wait; mmux decides nothing.** Claude's `PermissionRequest` hook may block
  while the dialog stays on screen. `Hooks::hook` answers it `{"wait": id}` and the `mmux hook`
  process polls every 250 ms; it prints a decision only once `mmux answer` chose one, and is sent
  away silently as soon as the question is settled another way (`PostToolUse` for the same tool
  input, `Interrupt`, the turn's end). A hook that stops polling is gone, and its question falls
  back to the dialog on screen. The tick never blocks on any of this. Every waiting hook is kept
  (`Hooks.waiting`, oldest first) and only the oldest unanswered one is put forward as the link's
  question, so an answer can't reach another request than the one shown; a waiter takes one
  answer, and `Link::answer` closes the question at once, so a second answer in the same tick
  finds nothing open. The Grok hook file is only ever refreshed when every command in it is
  mmux's own (`is_mmux_hook_file`) — anything else of that name, or a symlink, is left alone and
  the launch goes without a link.
- **A typed prompt never lands on a dialog.** `send`/`steer` through a hook link are refused while
  `Session::menu_open` (a link question with options, or any prompt parsed off the screen as it
  is now), and a typed prompt's Enter is queued as `Deferred.submits`: `flush_deferred_input`
  re-checks right before writing it and, if a dialog opened in the 150 ms since the paste, drops
  the Enter and fails the delivery (`Link::reject`). A first prompt (`PendingPrompt`) takes the
  same guarded Enter. What remains is the few milliseconds between that check and the tool
  drawing a dialog mmux has not seen yet.
- **Where hooks are silent, the tool is asked.** Claude fires nothing for a queued prompt that
  starts after a text-only turn, a background task stopped from `/tasks`, or a prompt another hook
  blocked. So a `Stop` with a prompt queued behind it is held (`Held`), and doubtful states are
  settled by `claude agents --json` — the tool's own busy/idle — run on a thread (`Check`). Grok
  announces a queued prompt's start, so its hold is a short timer, with `idle_prompt` as backstop.
  The held start is `Event::Held`: it keeps the agent running but confirms no delivery — a
  queued prompt the user cleared must not read as accepted; it ends `unconfirmed`. Grok's ends
  name their `promptId`, and one for a prompt a newer `UserPromptSubmit` replaced is dropped, so a
  late `Stop` can't end the turn that followed. The `claude agents` check is killed after 5 s.
  An end learnt that way carries no reply: it is reported as a failed end ("never reported"),
  and `Link` drops its reply at every turn start, so `last` falls back to the transcript rather
  than serving the turn before.
- **Delivery is an outcome, not an assumption.** `Link::send` records the prompt as `Pending` (or
  `Queued`, typed behind a running turn) and a `Started` carrying the same words — or the
  protocol's own answer — makes it `Accepted`/`Failed`; 20 s without either is `Unconfirmed`, which
  `wait` treats as unknown (exit 5), not as done. A question marked `lasting` (Codex asking in
  its final message) outlives its turn; every other one dies with it, and a request settling
  settles the question carved from it (`req:7` → `req:7:color`). The
  client polls `status` for it, so the server never waits. A slash or `!` command is not a prompt
  and is typed untracked.
- **State comes from events, and a broken link says so.** While a link is `Ready`,
  `Session::working`/`asking`/`background` answer from it (`asking` still counts a screen menu
  where the adapter doesn't carry every question — all of Grok's, Claude's plan approvals).
  `Connecting` is start-up: the screen heuristics apply, since a trust or update dialog comes
  before any protocol. `Broken` is terminal for that launch: the reason becomes `Session.error`
  (shown first in the sidebar subtitle), `working` is false, `send`/`wait` fail with it — mmux does
  not slide back to reading the screen. A hook-fed link can go deaf without anything closing, so a
  turn it still takes for running on a screen that has shown no work for 45 s breaks it too.
- **Versions.** Codex's app-server is experimental; an `initialize` or method the server rejects
  breaks the link with the server's own message and the version it reported. Verified against
  Codex 0.178.0, Claude Code 2.1.358 and Grok 1.0.122.

## Navigation, Focus, and Regions

- **Navigation is positional.** `App.sel` is an index into the `Vec<Nav>` returned by
  `build_nav()`, rebuilt on demand. `Nav` is one row in display order: the launchers
  (`NewAgent`/`NewTerminal`/`NewProcess`, each carrying its project), `Session(i)` (an index into
  the flat sessions vec), and `Panel` (the git panel — listed in nav *only* in compact mode). Any
  code that mutates `sessions` must re-clamp `sel` against the freshly built nav. This is the
  one place that is deliberately not yet ideal — see [Planned](08-contributing.md#planned-and-known-limits).
- **Focus** (`Sidebar` / `Terminal` / `Right`) decides which region gets keys. `focused_pane()`
  resolves it — and returns `None` for `Right`, because the git panel is native UI with no PTY to
  forward keys to.
- **Regions** (`view/mod.rs`) is per-frame mouse geometry: rendering writes the rects, input reads
  them, and it's reset at the top of every `draw()`. If you add a clickable area, set its rect
  during render and test it in `on_mouse`.
- **The sidebar is a scrolled column.** When the project boxes fit, the active one absorbs the
  slack exactly as before. When they don't, `render_sidebar_projects` lays the whole column out at
  its natural height in an off-screen `Buffer` and blits the visible window — the one place that
  can express "this box starts above the top edge" without clipping every widget by hand. Hit rects
  are gathered in column coordinates and translated once, so clicks stay correct while scrolled.
  `settle_sidebar_scroll` follows the cursor only when the *selection* changes, which is what lets
  the wheel browse away without the next frame yanking the view back.

## Data Flow Summary

- **Output:** program → PTY → reader thread → vt100 parser → `Pane` (screen + 5000 history lines,
  including rows displaced by top-aligned scroll regions used by inline TUIs such as Codex; title
  + when it last changed, OSC 9;4 progress state, bell, notifications via `Callbacks`). The app
  reads it through
  `Session::subtitle/attention/working/take_notifications`. `observe` samples persistent live
  footer controls (`[stop]`, `esc to interrupt`, `Working (`) alongside prompts. `working` counts
  these controls even after a stale idle progress report or `Action Required` title; otherwise it
  prefers explicit progress, falling back to title-change time, with `Action Required` idle.
  An agent asking for input never works. `Session::busy` (with a fixed ~2s title-fallback window) is the single
  "is this agent actively working" predicate — it's what both spins the sidebar glyph and gates the
  close-confirmation, so the prompt fires for exactly the agents that show a spinner.
- **Input:** key → `on_key` (overlay first, then global `Ctrl+P`, then the global `Ctrl-b` leader
  via `leader_command`, then by focus). In a pane, the vt100 callback answers Kitty keyboard
  negotiation and records the requested flags; `keymap::encode_key` uses those flags to preserve
  modified Enter as CSI-u (so an agent sees `Shift+Enter` rather than a submitting Enter), then
  `Pane::send` queues the bytes. Programs that do not opt in retain legacy key encoding. Before
  dispatch, `InputDecoder` repairs the one unsafe
  crossterm read boundary: if tmux's SGR mouse report is split immediately after `ESC`, it briefly
  holds that apparent Escape and reconstructs the mouse event instead of cancelling the inner
  program and forwarding the printable `[<…M` tail.
- **Notifications:** captured pane events → `collect_notifications` → `notify.rs` builds the OSC
  escape (wrapped in tmux passthrough when inside tmux) → written to stdout → the outer terminal
  renders the popup. See [Notifications](05-notifications.md).
- **Mouse forwarding:** over the main pane, `App::forward_mouse` asks `Pane::mouse_input` to encode
  the click/drag/release/motion as an xterm report **iff** the program negotiated a matching mouse
  mode (and the event is reportable under it) — then sends it to the PTY instead of running mmux's
  own routing. Shift held bypasses this (so drag-to-copy still works), as do the git panel and a
  diff pager. This is what lets micro/vim/… place the cursor on a click.
- **Copy:** a non-forwarded mouse drag → a `Selection` in buffer coordinates → on release
  `Pane::contents_block` stitches the text across scrollback → `clipboard::copy` (OSC 52 + a local
  helper). OSC 52 is the only generic remote-to-client clipboard channel, and Terminal.app does not
  implement it. `Ctrl-b c` is the fallback: mmux sets this session's tmux `mouse` option off and
  freezes redraws until the next key, letting the outer terminal own a stable native selection and
  copy it locally; mouse reporting is restored before normal input or teardown resumes.
- **Wheel:** over the normal screen it drives our own scrollback; over a program on the alternate
  screen (which has none) `Pane::wheel_input` hands the notch to the program — a forwarded
  mouse-wheel event if it tracks the mouse, else synthesized arrow keys ("alternate scroll").
- **Paste:** mmux enables bracketed paste on the outer terminal, so a paste arrives as one
  `Event::Paste` with the brackets stripped. `Pane::paste_input` re-encodes it for the program the
  way a real terminal would: line endings become `\r`, and the text is re-wrapped in
  `ESC[200~ … ESC[201~` only if the program itself enabled DECSET 2004 (read off the vt100 screen).
  Forwarding it raw made nano/vim auto-indent every line and shells/agents submit line by line.
- **Links:** a plain (non-drag) click on a URL opens it in the browser (`open.rs`). In a pane
  `url_under` reads the clicked row off the vt100 screen and `url_at` extracts the link token; on
  mmux's own [About card](03-usage.md#opening-links) the rendered link spans are registered as
  `Regions::links` hitboxes (the only clicks a modal doesn't swallow). A drag is still a copy, so
  you can select a link instead of following it.

## Why It's Built This Way

| Decision | Rationale |
| --- | --- |
| Inner/outer split via tmux | One binary; tmux gives free persistence across detach/disconnect/SSH and a true per-directory singleton. |
| Session name = hash of canonical path | Deterministic, tmux-safe, and collapses `dir`/`dir/`/symlinks to one session. |
| One unified `Session` model | Agents, terminals, and processes differ only in presentation; unifying them removed three-way triplication of spawn/stop/collections. |
| A worktree is a `Project` | A worktree *is* a directory with its own branch, config and git state — the shape `Project` already has. Reusing it means panes land in the right checkout with no code aimed at the problem, and adds one adjective instead of a concept. |
| Worktrees discovered from `git worktree list` | Git already tracks them, so a state file could only ever disagree with reality. Nothing to repair, and one made or deleted from a shell is picked up. |
| One checkout at a time, not a port per worktree | Same ports everywhere means nothing to configure and one bookmark that's always what you're working in. |
| Eviction on *start*, not on selection | An earlier build moved the stack after the cursor rested in a checkout. A process restarting because of where you navigated is surprising and unaskable-for; making the start gesture carry the eviction keeps the same ports-invariant with no timer, no thrash, and nothing happening behind your back. The drain phase is what keeps it correct. |
| Reap only merged-or-pushed checkouts | Deleting a directory automatically is only defensible when its contents provably live somewhere else. `-d` (never `-D`) keeps the branch when git disagrees. |
| Notifications as terminal escapes | The same code path works locally and over SSH — the popup renders wherever the terminal runs, not where mmux lives. |
| Needing input outranks working | An agent at a permission prompt can keep its progress or title animated; reported as working, a `wait` on it never returned. A question on screen or an unanswered notification means nothing moves until someone answers, so that state wins — and it's cleared by input, not by looking, because a question is still open until it's answered. |
| Background work read off Claude's footer, not its transcript | The transcript can't say what is still running: a sub-agent's notification says "completed" while it still waits on work of its own (and notifies again later), a shell killed from `/tasks` or lost with its process records no end, and the `turn_duration` record's `pendingBackgroundAgentCount` is a turn-end snapshot without shells. The footer is redrawn from Claude's live task registry. Only exact pill wordings and glyph-led tree rows below the input box count, so the transcript above it and a custom statusline can't fake it. |
| `wait`/`ask`/`last` do their work in the client | Polling `status` and reading transcript files client-side keeps the server stateless and the UI thread free of blocking waits and file IO; the working signal is the sidebar's own, so "done" means what the user sees. |
| Native git panel (not embedded lazygit) | A panel mmux draws itself integrates with the layout, follows the active project, and needs no external dependency. |
| Positional `sel` confined to `nav.rs` | Keeps the planned move to selection-by-identity a single-file change. |
| Self-update: auto install, user-gated restart | The on-disk swap is safe mid-run, but applying it ends the panes — so the disruptive step waits for you, behind a quiet badge, while a long task runs undisturbed. |
| A control socket into the inner process, not tmux | The panes are mmux's own PTYs, invisible to tmux, so only the inner process can read or type into one. One JSON line each way over a same-user Unix socket needs no new runtime, and draining it in `tick()` means every request sees exactly the state the user sees, without locks. |
| Restore agents/terminals on every reopen | Snapshot the live sessions and rebuild on start — resuming Claude/Codex/Pi/Grok by session id and shells at their live cwd — so quitting, a crash, or a "restart to update" all bring your work back. Unconditional because the tmux singleton guarantees a fresh inner process means no live panes to clobber. A throwaway state file, never load-bearing. |

## Planned

The v1 architecture has known limits. Persistence now covers detach/disconnect *and* a
quit/crash/update reopen via [Session Restore](#session-restore) — but restore is a cold respawn
(the conversation/cwd come back, not the live process or its in-flight work; a daemon would fix
that). Selection is positional; workspace manifests are flat, and live reload can only
add and remove members live, while reordering still needs a reopen. These, and the planned daemon/client split, are tracked in
[Contributing → Planned and Known Limits](08-contributing.md#planned-and-known-limits).
