# Usage

This is the complete guide to the mmux interface: the layout, every keybinding, mouse support,
and the git panel. For how to configure what appears, see [Configuration](04-configuration.md).

## The Interface

```text
┌─ project ──────┬───────────────────────────┬─ git ──────────┐
│ AGENTS         │  claude — running         │ Changes        │
│ ▌ claude #1    │                           │  [✓] src/      │
│   + New Claude  │  (the focused program's  │  [ ] README.md │
│ TERMINAL       │   live terminal screen)   │ Branches       │
│   + New Terminal│                          │ * main         │
│ PROCESSES      │                           │ Commits        │
│ ● Dev server   │                           │  a1b2c3 fix …  │
│   + New Process │                          │                │
└────────────────┴───────────────────────────┴────────────────┘
 ↑↓ move   ⏎ open   s start   x close   r restart   d detach   q quit
```

- **Sidebar (left).** One group of sections per project: `AGENTS`, `TERMINAL`, and `PROCESSES`
  (the headings are uppercase; `TERMINAL` is singular). Each section lists its running sessions
  plus a green `+ New …` launcher row. The selected row is marked with a `▌` bar and a
  highlight. In a wide multi-project workspace, inactive project boxes collapse so the active
  project gets the usable sidebar height. A summary row appears only when there is agent activity: a spinner
  and working count, a green ready count, or a red failure count. Projects
  with one or more agent rows appear first; creating the first agent promotes a project. Closing the
  last agent keeps the selected project in place until you select another project, at which point it
  returns to the quiet group. Merely selecting a quiet project does not promote it. Within each
  group, projects are sorted alphabetically by their displayed name.
  Git repositories with the git panel enabled also show a collapsed git row: the current branch is
  on the left, while a right-aligned `git ✓` means clean and `git ±N` counts changed paths.
  Non-git folders omit it.
- **Main pane (center).** The live terminal of whatever is selected. Its title bar reads
  ` <name> — <status> ` and turns its border magenta when focused. It also doubles as a
  read-only [diff preview](#the-diff-preview) when you click a file in the git panel.
- **Git panel (right).** Appears automatically when the directory is a git repository. See
  [The Git Panel](#the-git-panel).
- **Footer (bottom).** Context-dependent key hints rendered as **clickable** shortcut chips.

### Status and Attention

- **Process rows** show a leading status glyph + a matching name color: green `●` running, a dim
  `·` when it's not running (whether it finished on its own, was stopped, or was never started —
  they all read alike), and a red `○` only when it **crashed** (exited non-zero on its own). For a
  long-lived process what you want to know is "is it up, and did it die badly".
- **Agent and terminal rows** hold color back for the one thing that matters there — "does it
  need *me*". A leading glyph + name color carry the whole state: a busy agent shows a small gray
  **spinner** (rotating braille dots) before its name (a running terminal keeps a static `·`), a
  session that **crashed** (exited non-zero on its own) or **failed to launch** shows a red hollow
  `○`, and a session waiting on you lights up **green** (`●`). An agent **blocked on a question**
  shows a bold yellow **`?`** instead (see below). A dim **`↻`** after an agent's name means a
  [reload](04-configuration.md#live-reload) changed its launcher's definition and the running
  agent switches to it on its next restart (`r`). So when you scan the sidebar, the only colored
  agent is the one to go look at — and the spinning ones are still grinding. Unlike
  processes, agents and terminals **don't linger once they exit cleanly** — quitting an agent
  (`/quit`, Ctrl-D) or `exit`ing a terminal removes its row outright rather than leaving a dim
  "exited" husk. A crash is the exception: it stays put, painted red, so you don't miss it.
- An agent left **idle for 36 hours** in a project with a **clean working tree** is closed for you
  (never while it's working, selected, or its project has uncommitted changes) — the footer says
  so, and its conversation can still be resumed from the tool itself. See
  [`close-idle-agents`](04-configuration.md#closing-idle-agents).
- An agent (or terminal) that **another agent started** through the [control CLI](#controlling-mmux-from-scripts--agents)
  (`mmux new`, `mmux ask`, `mmux worktree new --agent`) sits indented a step under the agent that
  started it, so a delegating agent and its helpers read as one group. Once the spawner is closed
  its helpers move back out to the top level; the nesting survives a reopen.
- Every session row shows a dim **subtitle** — the terminal title the program sets (e.g. what
  an agent is currently doing), falling back to its last error. Grok's is shown without the alert,
  spinner and `- grok` it wraps around it (`⚠ Action Required - ⠧ - Run tests… - grok` reads
  `Run tests…`); `mmux ls`/`status` show the same.
- For an **agent**, an explicit `OSC 9;4` terminal-progress report drives the working/ready state
  when available (Claude Code and Pi emit indeterminate while working and clear it when done). For older
  agents, mmux falls back to the terminal title: once an animated title has been static for ~2s it
  reads the agent as idle/awaiting you. Persistent controls in the live footer — `[stop]`,
  `esc to interrupt`, or `Working (` — also count as working, including during long Grok tool
  calls or between Codex commentary messages. They override a stale cleared progress report or
  `Action Required` title; without those controls, that title is an explicit ready signal even
  if it just changed. This reflects the agent's real state, so it holds even while
  you're viewing the pane: selecting an idle agent does not make it look busy. For a **terminal**
  (which has no such animation) the trigger is the bell instead, and — being a momentary ping — it
  *is* suppressed on the pane you're actively viewing. The bell / notification escape *separately*
  raises a [desktop notification](05-notifications.md), and process rows show that bell as a
  trailing green `●`, since their name already signals up/down.
- An agent **needs input** (yellow `?`) when it is blocked on someone: a **question or permission
  prompt on its screen** — a menu with a cursor and a selection hint (Claude Code's and Codex's
  approval prompts, Claude's multiple-choice questions, or the unnumbered folder-trust dialog Claude
  shows before its first prompt in a folder it hasn't seen), a `[y/n]` line, or an **optionless
  notice** that blocks on Enter (`Enter to continue · Esc to cancel`, read while it is the screen's
  last word-bearing line) — or a **bell / notification escape** it raised. This outranks every other signal: an agent
  that is asking is never shown (or reported) as working, whatever its progress state or title
  say, and the `?` stays — even while you view it — until **input reaches it** (your keys, a paste,
  a click, or `mmux send`/`keys`/`answer`). A notification from an agent that had already been
  idle for 30 s (Claude's "waiting for your input" a minute after it finished) is a reminder, not a
  question, and leaves it green. Collapsed projects and the project switcher count these as
  `? N asking`.

## Focus

At any moment one region has keyboard focus: the **sidebar**, the **main pane** (a focused
program receives your keystrokes), or the **git panel**. The keys below are grouped by which
region they apply to.

Inside a focused agent prompt, modified keys are forwarded in the enhanced-keyboard mode the
agent requests. In particular, `Shift+Enter` reaches Claude Code, Codex, and other compatible
harnesses as a distinct key so they can insert a line break instead of submitting the prompt.
Plain `Enter` remains unchanged, and programs that do not request enhanced keys keep normal
terminal input.

## Sidebar Keys

| Key | Action |
| --- | --- |
| `↑` / `k` · `↓` / `j` | Move the selection up / down |
| `g` · `G` | Jump to the first / last row |
| `Enter` · `l` · `→` | Open the selected row (see below) |
| `s` | Start: spawn a launcher, or start a stopped session |
| `x` | Close: **removes** an agent/terminal row entirely (asks to confirm first only if there's live work to lose — a **spinning** agent, or a running terminal; an idle agent showing the green `●` closes with no prompt); **stops** a running process (row stays; runs its `stop:` teardown if it has one). Closing lands the cursor on the **previous** row |
| `r` | Restart the selected session (or spawn a launcher) |
| `e` | **Edit** the selected process — reopens the [guided form](#adding-editing-and-deleting-a-process) pre-filled (processes only) |
| `D` | **Delete** the selected process — asks to confirm, then removes it from `mmux.yaml` (processes only) |
| `a` | Open the [agent manager](04-configuration.md#agent) — add/remove the built-in harnesses (Claude, Codex, Pi, Gemini, Amp, opencode, Grok) and cycle each one's available launch modes (`m`: normal → auto → danger); saves to the global config and reloads |
| `w` | New [worktree](#worktrees) of the active project — the same pre-filled prompt as `w` in the git panel (git repositories only) |
| `X` | Remove the selected [worktree](#worktrees) — the same confirmation as `X` in the git panel, spelling out what would be lost (worktree rows only) |
| `W` | Open the [workspace manager](04-configuration.md#managing-a-workspace) — search, edit its name, folders, and manifest order (manifest workspaces only) |
| `p` | Open the project switcher in [phone mode](#narrow-terminals-and-phones) (multi-project workspaces only) |
| `R` | [Reload config](04-configuration.md#live-reload) live |
| `U` | Restart to apply a staged [self-update](04-configuration.md#auto-update) (only when the `↻` badge is showing; you can also click it) |
| `?` | Open the [About card](#the-about-card) (version, links, manual update check/apply) |
| `[` · `]` | Switch to the previous / next project ([workspace manifests](04-configuration.md#workspace-manifests); no-op with one project) |
| `Tab` | Jump to the git panel (or into the selected pane if there is no panel) |
| `d` | Detach (the session keeps running in the background) |
| `q` | Quit mmux (asks to confirm first if any agent/terminal/process is still running) |
| `Ctrl+P` | Open the [fuzzy file picker](#the-file-picker) (works from any focus) |

**Opening a row** with `Enter`/`l`/`→` does the right thing for its kind: a `+ New Agent`/
`+ New Terminal` launcher spawns and jumps into a fresh pane; `+ New Process` opens the
[guided form](#adding-editing-and-deleting-a-process); a stopped session is (re)started and
focused; the git-panel row (in narrow mode) focuses the panel.

> **Agents/terminals vs. processes.** Agents and terminals are throwaway instances, so `x` kills
> the pane and removes the row outright. Processes are **config entries**, so they're managed
> differently: `x` only *stops* a running one (the row stays, to start again), and to change or
> remove a process you **edit** it (`e`, reopens the guided form) or **delete** it (`D`, with a
> confirmation that rewrites `mmux.yaml`). The footer swaps its chips to match: on a process you see
> `edit`/`delete` instead of `close`, and `stop` shows only while it's actually running. A process
> can also carry an optional [`stop:` teardown command](04-configuration.md#process) that mmux runs
> in its directory when it stops (on `x` or on quit) — e.g. `docker compose down`.

## Pane Keys (a focused program)

When the main pane is focused, every keystroke is translated to terminal bytes and sent to the
program. **`Ctrl-b` is the leader**: press it, then one more key for an mmux command. The leader is
**global** — the same chords work no matter what has focus (the sidebar, a pane, or the git panel) —
so "leave" (detach/quit) and "back to the sidebar" are one motor pattern everywhere. You never have
to return to the sidebar first just to reach them.

| Chord | Action |
| --- | --- |
| `Ctrl-b` `h` · `Ctrl-b` `←` · `Ctrl-b` `Esc` | Back to the sidebar |
| `Ctrl-b` `d` | Detach |
| `Ctrl-b` `x` | Close the focused session (removes an agent/terminal — confirmed first only if a **spinning** agent or a running terminal — stops a process), then return to the sidebar |
| `Ctrl-b` `R` | Reload config, then return to the sidebar |
| `Ctrl-b` `q` | Quit mmux (same confirmation as `q` when anything is running) |
| `Ctrl-b` `c` | Temporarily enter native terminal copy mode (drag, copy with the terminal's normal shortcut, then press any key to restore mmux) |
| `Ctrl-b` `b` | Send a literal `Ctrl-b` to the program (e.g. for an inner tmux) |

The leader is single-shot: one sub-command (or any unrecognized key) disarms it. Typing while
scrolled into [scrollback](#scrollback-and-copy) snaps back to the live view.

## The Git Panel

The git panel is built into mmux — there is nothing to install or configure beyond having a git
repository (disable it with [`git-panel: { enabled: false }`](04-configuration.md#git-panel)). It
is mmux's own UI, not an embedded tool, and is driven entirely by the keyboard and mouse below.

It has three boxes:

- **Changes** — a compressed tree of changed files with staging checkboxes:
  `[✓]` (green) fully staged · `[~]` (yellow) partially staged · `[ ]` (gray) unstaged. The tree
  starts at the repo's top-level files and folders — there is no whole-repo row taking up the first
  line (stage everything with `a`). The filename color encodes the change: green
  (added/untracked), red (deleted/unmerged), cyan (renamed/copied), yellow (modified). The box
  title shows a `fetching…`/`pulling…`/`pushing…` note during network operations.
- **Branches** — local branches, current one marked, with upstream tracking notes (ahead/behind).
- **Commits** — recent history (up to 200 commits), scrollable and selectable. Select a commit to
  show its full diff in the main pane, copy its hash or message, or revert / uncommit it.

Focus the panel with `Tab` (or click it), then:

| Key | Action |
| --- | --- |
| `↑` / `k` · `↓` / `j` | Move the cursor (with a diff preview open, it follows the cursor) |
| `Tab` | Cycle the cursor: Changes → Branches → Commits |
| `Enter` · `Space` | Stage/unstage the file or directory — or switch to the branch, or show the commit's diff |
| `v` | Preview the selected file's / commit's diff in the main pane (press again to close) |
| `a` | Stage all changes (press again to unstage all) |
| `c` | Commit (opens a message prompt and [suggests a message](#generated-commit-messages); `Ctrl+P` there commits **and** pushes — as does `Ctrl+⏎` where the terminal reports it) |
| `S` | [Schedule](#scheduled-commits) a commit, commit & push, or (in a worktree) commit & merge |
| `n` | New branch (opens a name prompt; creates and switches) |
| `w` | New [worktree](#worktrees) (opens a pre-filled name prompt; `Ctrl+R` there suggests another) |
| `M` | Merge this worktree into the branch it came from (worktrees only; asks to confirm) |
| `X` | Remove this worktree — also on `X` in the sidebar (worktrees only; asks to confirm) |
| `d` | Discard the selected path (destructive — asks for confirmation) |
| `s` | Stash (`git stash push -u`, includes untracked; recover with `git stash pop`) |
| `p` · `P` | Pull · Push (run in the background; the result is flashed in the footer) |
| `b` | Jump to the Branches box |
| `r` | Refresh |
| `h` · `←` · `Esc` | Close the diff preview if open, else back to the sidebar |

In the **Commits** box these keys act on the selected commit:

| Key | Action |
| --- | --- |
| `y` · `Y` | Copy the short hash · the full 40-char hash |
| `m` | Copy the full commit message (subject + body) |
| `t` | Revert the commit (`git revert`; asks to confirm — creates a new undoing commit) |
| `u` | Uncommit to here (`git reset --soft`; asks to confirm — later commits become staged changes) |

Staging is whole-file or whole-directory (or `a` for the whole repo) — there is no hunk staging.
Committing with nothing staged stages everything first. Commit & push (`Ctrl+P` from the commit
prompt — `Ctrl+⏎` also works where the terminal reports the modifier through tmux) commits and then
kicks off the same background push as `P` — the push result is flashed when it returns. Pushing a
branch that has no upstream publishes it (`--set-upstream` to `origin`, or to the only/first remote
when there's no `origin`) rather than failing. Pull and push never block the UI; a second press while one is in flight is
ignored. Revert and uncommit go through a confirmation and refresh the panel; neither loses work
(revert adds a commit, uncommit keeps the changes staged). The panel re-reads git state on a short
throttle, so commits an agent makes in the main pane show up on their own. For repositories with a
remote, mmux also runs a quiet background `git fetch` every five minutes so branch tracking and
remote commits stay current. The first fetch is spread across the first 30 seconds per repository,
fetches never overlap pull/push, and local-only directories make no network calls.

### Generated Commit Messages

When `claude` or `codex` is on `PATH`, opening the commit prompt with `c` starts a message
suggestion in the background. mmux prefers Claude with its rolling `haiku` alias and falls back to
Codex with the cost-sensitive `gpt-5.6-luna` model if Claude cannot run. With neither CLI installed,
the prompt behaves as an ordinary empty commit field.

The generator receives the recent commit subjects plus the changes that would actually be
committed: the index when anything is staged, otherwise the entire working tree. Context is capped
at 40 files, 12 KiB per file, and 64 KiB total; untracked binary files are named but not sent. The
CLI runs read-only and returns a single subject line. This still sends that bounded code context to
the provider configured in the installed CLI.

Typing, backspacing, or pasting into the field immediately kills the generator and leaves the field
entirely manual. If the suggestion arrives first it remains editable. Pressing Enter on the still
empty field closes the prompt and commits as soon as the background suggestion arrives; `Ctrl+P`
does the same and then pushes.

### Scheduled Commits

Press `S` in the git panel, choose `15m`, `30m`, `1h`, `2h`, `3h`, `6h`, `8h`, or `10h` with the arrow
keys, then submit with:

- `Enter` — stage everything, generate a message, commit, and push (the default)
- `c` — stage everything, generate a message, and commit only
- `m` — stage everything, generate a message, commit, and merge into the branch the worktree came
  from (worktrees only; the checkout is kept)

The footer shows the countdown. Press `S` again and `x` to cancel either the timer or message
generation already in progress. Timers continue while mmux is detached because its tmux-hosted
process is still alive; quitting or restarting mmux clears them. At execution time a scheduled
merge re-checks that the main checkout is clean and still on the recorded base branch, and refuses
rather than merging somewhere surprising. Commit-and-push waits behind an in-flight fetch/pull/push
instead of dropping the push.

Scripts and agents can do the same with [`mmux commit --in`](#controlling-mmux-from-scripts--agents)
— any delay up to a week, optionally with a fixed message instead of a generated one.

## Worktrees

A git worktree is a second checkout of the same repository on its own branch. In mmux **a worktree
is just another project box** in the same session — indented under the project it branched from,
violet-bordered, titled `⑂ branch`. That is the whole idea: everything you already know keeps
working, and the question "which checkout is this agent/terminal/command running in?" stops
existing, because it's the box you started it from.

Press `w` — in the sidebar, or in the git panel. The prompt opens **pre-filled** — with a
generated two-word name (`smug-toaster`, `noble-parsnip`), or with the branch under the Branches
cursor if you're on an existing one — so ⏎ is usually the entire interaction. `Ctrl+R` suggests another name. Worktree
branches are throwaway, so naming them is pure friction; the box shows its latest commit subject
underneath the name, which is what tells you what it's actually for.

```
┌ mmux ─────────────────┐     the project you opened
│ AGENTS                │
│ ▌ Claude #1           │
└───────────────────────┘
 ┌ ⑂ smug-toaster ─────┐      a worktree of it: indented, violet, branch-titled
 │ fix: retry on 429    │      ← its HEAD commit, so the name isn't anonymous
 │ git ±3               │
 └──────────────────────┘
```

**They stay with their parent.** A repository and its worktrees are one block in the sidebar: the
main checkout on top, its worktrees directly under it, always in that order. The block also sorts
as a unit — activity anywhere in it lifts the whole family, exactly as it would lift a project
with no worktrees. Selecting a project never moves it, so moving between checkouts never
rearranges them under you.

New checkouts are created under `~/.mmux/worktrees/`, never inside the repository — nothing to add
to `.gitignore`, and no second copy of the tree for editors and watchers to crawl. mmux copies
across the gitignored files a checkout needs to actually run (`.env` and friends, found at every
depth — a monorepo gets each package's, not just the one at the root) and can run a one-time
[`setup:`](04-configuration.md#worktrees) command, which appears as an ordinary terminal row you
can watch.

**One dev stack, shared.** Only one checkout of a repository runs a given process at a time.
Starting one is what moves it: press `s` on **Dev** in a worktree while the main clone is running
it, and mmux stops it there first (teardown command included, and it waits for that to finish)
before starting yours. The footer says both halves. So every checkout reuses the same ports,
`localhost:3000` is always the branch you last started it in, and you never think about it.

Nothing moves on its own — navigating the sidebar, selecting a worktree or sitting in one changes
no running process. The handover happens only when you ask for it, and only for the process you
asked about: starting **Dev** in a worktree leaves that worktree's **API** alone if you didn't
start it. Agents and terminals are never affected; you can run those in every checkout at once.

**Finishing up.** `M` merges the worktree into the branch it came from (mmux remembered which one
when it cut the branch) and offers to clear the checkout away in the same keystroke: `y` merges and
removes, `m` merges only. It checks first, and says exactly what's in the way — an uncommitted
change here, the main checkout sitting on a different branch — instead of failing later with git's
version of it. `P` pushes exactly as it does anywhere else.

**They tidy themselves up.** A worktree that is *finished* — nothing running in it, a clean tree,
and every commit already merged into its base **or** pushed to its upstream — is cleared away after
30 minutes idle (configurable, or `off`). Only the checkout goes, and only when its contents
already live somewhere else; a branch with unpushed, unmerged commits is never touched, and an
unmerged branch is kept even when its checkout is removed by hand. The footer says what went and
why. See [`worktrees.reap`](04-configuration.md#worktrees).

`X` removes one on demand — in the sidebar, or in the git panel. The confirmation is specific
about what it would cost — merged into `main` (nothing lost), pushed (commits stay on the remote),
*n* commits that are neither (the branch is kept), or uncommitted changes (gone for good).

### The Diff Preview

Single-click a changed file (or press `v`) to show its diff in the **main pane** — where an agent
usually lives — as a read-only, syntax-highlighted pager: a dim line-number gutter, the `+`/`-`
sign, then the code coloured by language, with added and removed lines carrying a subtle full-row
green/red **tint** (rather than flat coloured text) and `@@` hunk headers reading as quiet blue
dividers. Highlighting is per-line (the pager never sees the whole file), and is skipped for very
large diffs. It is a *live preview*: as you move the Changes cursor it follows along, and it re-reads
the file on the same throttle as the panel, so an agent's edits to the shown file appear as they
happen. The header reads `Δ <path>  +added −removed`; the diff is `HEAD` vs the working tree, so
staged and unstaged edits show together (a brand-new file shows as all-added).

The same pager shows a **commit** when you select one in the Commits box (⏎ / `v` / click): its full
`git show` diff across every file it touched, each file introduced by a bold `▸ path` divider so you
can tell the hunks apart. The header reads `● <hash> <subject>  +added −removed`. Unlike the file
preview a commit diff is static — it doesn't self-refresh — and it stays up until you close it or
select a session. (Binary changes read as git's "Binary files differ"; only the working-tree preview
inlines images.)

Click the preview (or it's already in front in compact mode) to scroll it with `↑↓` / `j` `k`,
`PgUp`/`PgDn` / `Space`, `Ctrl-d`/`Ctrl-u`, and `g`/`G`. Close it with `Esc` (or `q` / `h`); it
also clears the moment you select a session or switch projects.

**Drag to select and copy.** Press and drag across the diff to select text — releasing copies it to
the clipboard (OSC 52 + the local helper). The selection covers only the **code**: the line-number
gutter and the `+`/`-` sign column are never included, so a copied hunk pastes as plain source, not
a diff. Dragging past the top or bottom edge auto-scrolls to extend the selection beyond one screen.

**Image files** (`png`, `jpg`/`jpeg`, `gif`, `webp`, `bmp`) preview as the picture itself rather
than git's "Binary files differ", decoded from the working tree. On a **sixel-capable terminal**
you get a real, legible picture (mmux draws through tmux, and tmux renders the sixel natively for
terminals that support it — e.g. WezTerm, foot, Ghostty, recent Konsole/xterm); everywhere else it
falls back to a coarse **half-block** approximation that always works but can't resolve fine detail.
The header shows the file's pixel dimensions (` ▦ <path>  1200×800 `). It's a still preview —
re-click the file to refresh it after a change — and very large or undecodable files fall back to
the plain textual diff. Force the sixel path on or off with `MMUX_SIXEL=1` / `MMUX_SIXEL=0` if the
auto-detection guesses wrong for your terminal.

## The File Picker

Press **`Ctrl+P`** from anywhere — including inside a focused pane — to open a fuzzy file picker
for the active project. (This deliberately shadows a pane's own `Ctrl+P`.)

| Key | Action |
| --- | --- |
| *type* | Filter the file list |
| `↑` / `Ctrl-p` / `Ctrl-k` · `↓` / `Ctrl-n` / `Ctrl-j` | Move the highlight |
| `Enter` | Open the highlighted file in your editor |
| `Esc` | Cancel |

The list includes hidden files and does **not** honour `.gitignore`, so gitignored-but-edited
files (`.env`, local notes, generated config) show up too; heavy build/artifact directories
(`node_modules`, `target`, `dist`, `.venv`, …) are excluded so they don't flood the list. A
project can still hide paths from the picker with an `.ignore`/`.rgignore` file. The chosen
file opens in `$VISUAL`/`$EDITOR` (else the first of `micro`, `nano`, `vim`, `vi` on `PATH`) as a temporary terminal row marked
`✎ <file>`. That row disappears on its own when you quit the editor.

## The About Card

Press **`?`** in the sidebar (or click the `[? about]` footer chip) to open a small card with the
running version, a link home (`marvinvr.ch`) and to the source, and the current
[self-update](04-configuration.md#auto-update) status. The two links are **clickable** — a click
opens them in your browser (see [Opening links](#opening-links)). From it:

| Key | Action |
| --- | --- |
| `c` | Check for updates now (when self-update is available and idle) |
| `u` | Restart to apply a staged update (when one is ready) |
| `Esc` / `q` / `?` | Close |

The status line reflects the background updater live: `up to date`, `checking…`, `downloading
v…`, or `v… ready`. Where mmux can't update itself the check is hidden: a dev build or one with
auto-update disabled reads `self-update off for this build`, and a non-Homebrew install (e.g.
`cargo install`) reads `self-update off (not a Homebrew install)` once the check confirms it.

## Adding, Editing, and Deleting a Process

The `+ New Process` launcher opens a five-step guided form that writes a new process into the
project's `mmux.yaml`:

1. **Name** — must be non-empty and not duplicate an existing process.
2. **Command** — the shell command line (quote-aware).
3. **Working dir** — optional; blank means the project root.
4. **Stop command** — optional; a shell line run in the working dir **after the process stops**
   (on `x` and on quit), blank for none. Handy for a teardown like `docker compose down`.
5. **Review** — toggle autostart, then create.

`Enter` advances (and validates); `Esc` cancels; on the Review step `y`/`n` set autostart on/off
(and `Space`/`Tab`/`←`/`→` toggle it). The entry is appended to `mmux.yaml` **preserving your existing
comments and layout**, the config is reloaded, the new row is selected, and — if you chose
autostart — it is started immediately.

**Editing** — press `e` on a process to reopen the same form **pre-filled** with its current
name, command, working dir, stop command, and autostart. Finishing (`⏎ save` on Review) splices the
change back into the same `mmux.yaml` entry, again **preserving your surrounding comments and
layout**, and reloads. If you edited the command of a process that's **currently running**, the
reload restarts it so the new command takes effect right away — no manual stop/start. (Editing just
the stop command never restarts it — the teardown only ever runs when the process actually stops.)

**Deleting** — press `D` on a process for a confirmation, then `y` removes it from `mmux.yaml`
(stopping any running instance) and reloads so the row disappears. `n`/`Esc` cancels.

> The form cannot set environment variables. For a process that needs `env`, edit `mmux.yaml`
> directly and press `R` to reload.

## Mouse

mmux drives its own focus, scrollback, and copy from the mouse. Over the main pane, though, a
program that **tracks the mouse** (micro, vim, lazygit, …) gets clicks, drags, and motion forwarded
to it — so you can click to place the cursor or drag to select inside the program, exactly as in a
plain terminal. Hold **Shift** to bypass that and use mmux's own [drag-to-copy](#scrollback-and-copy)
instead. Programs that don't track the mouse are unaffected: their pane drag-selects as always.

- **Sidebar.** Single-click selects a row. For an **agent or terminal** it also jumps into the
  running session (clearing its attention dot); double-click a `+ New Agent`/`+ New Terminal`
  launcher to spawn it (`+ New Process` opens the guided form), or a stopped session to start and
  enter it. **Processes behave differently** — they are monitored, not driven: clicking one
  selects it (its output shows in the main pane) but keeps focus on the sidebar, and
  double-click **restarts** it in place — start if stopped, respawn if running — without jumping
  in (the `r` key does the same). In a wide
  [multi-project](04-configuration.md#workspace-manifests) workspace, clicking another project's
  box switches to it; on a phone, tap `[projects]` and then the project row instead. The scroll
  wheel scrolls the column when there's more than fits — browsing this way leaves the cursor where
  it is, and moving the cursor (`↑`/`↓`, `[`/`]`, …) always brings it back into view.
- **Git panel.** Single-click focuses a box and selects a row; on a changed file or a commit it also
  [previews the diff](#the-diff-preview) in the main pane. Double-click a file to stage/unstage it or
  a branch to switch to it. The scroll wheel moves the cursor (and the open preview follows it in the
  Changes and Commits boxes).
- **Main pane.** Single-click focuses it. If the program tracks the mouse, the click/drag/release
  goes to it (place the cursor, select in-app); otherwise — or with **Shift** held — **click and
  drag to select text and copy it** to the clipboard on release (a footer flash confirms
  `copied N chars`), and dragging to the top or bottom edge auto-scrolls through scrollback while
  held. The scroll wheel scrolls scrollback (wheel up reveals older lines) — but over a
  **full-screen program** (nano, micro, `less`, vim, …), which runs on the alternate screen and has
  no scrollback, the wheel is handed to the program instead: forwarded as a mouse-wheel event if it
  tracks the mouse, otherwise as arrow keys. When a [diff preview](#the-diff-preview) occupies the
  pane it's a read-only pager instead — the wheel and the keys scroll the diff. A plain click on a
  **URL** in the pane opens it — see [Opening links](#opening-links).
- **Footer.** The shortcut chips are clickable — each is an alias for its keybinding.

## Opening links

Click a link to open it in your default browser. This works in two places:

- **mmux's own UI** — the two links on the [About card](#the-about-card) (`marvinvr.ch` and the
  source repo). A plain click opens them.
- **Pane content** — a URL an agent or program prints (`http(s)://…`, or a bare `www.…`). A plain
  **click** on it opens it; a footer flash confirms `opened <url>`. Only a *click* opens — a
  **drag** across a URL still [selects and copies](#scrollback-and-copy) it as usual, so you can copy
  a link instead of following it. If the program [tracks the mouse](#mouse) (vim, micro, …) a plain
  click goes to it, so **hold Shift** and click to open the link instead. Opening is best-effort via
  the platform opener (`open` on macOS, `xdg-open` on Linux).

## Scrollback and Copy

Each pane keeps 5000 lines of scrollback, including history committed by inline TUIs such as Codex.
Scroll it with the wheel; typing snaps back to the live view. To copy, **drag-select** across the
main pane — the text goes to the clipboard via OSC 52
(which works over SSH and through the tmux jail) plus a local helper
(`pbcopy`/`wl-copy`/`xclip`/`xsel`). Selection can span scrollback with edge auto-scroll. If the
program tracks the mouse it would otherwise eat the drag, so **hold Shift** to drag-select over it.
Some SSH client terminals do not support OSC 52 — notably Apple's Terminal.app — and a helper on
the remote host cannot reach the client clipboard. Use **`Ctrl-b c`** there: mmux freezes the
screen and releases the mouse to the outer terminal, so you can drag a native selection and press
`⌘C` (or that terminal's normal copy shortcut); press any key afterward to restore mmux's mouse.
Terminal.app's own `Fn`-drag bypass also works without entering the mode. Only the main pane is
selectable by mmux; there is no keyboard copy-mode yet.

## Narrow Terminals and Phones

When the terminal is narrow (under 60 columns — e.g. SSH from a phone), mmux switches to a
**single-column** layout: one region fills the screen and all navigation lives in the footer's two
bottom corners, so the same corner that opens a panel also closes it.

- On a **pane**: **`[☰ menu]`** (bottom-left) opens the sidebar drawer; **`[git]`** (bottom-right)
  opens the git panel. Typed keys go straight to the program.
- On the **drawer** or the **git panel**: **`[✕ close]`** returns to the pane — bottom-left for the
  drawer (mirroring `[☰ menu]`), bottom-right for the git panel (mirroring `[git]`). The git panel
  keeps its action buttons (stage, commit, push, …) on the left.
- In a multi-project workspace, the drawer shows **only the active project**. Tap
  **`[projects]`** in its bottom-right corner (or press `p`) for a scrollable switcher. Every project
  gets a name row plus live aggregate agent state (working / ready / failed) and its branch with a
  clean `✓` or changed-path `±N` count. Tap a project, or select it with `↑`/`↓` and `Enter`, to
  activate it and restore the row you last used there; `Esc` cancels.

Pick something in the drawer to view it full-screen. Everything stays reachable by keyboard
(`Ctrl-b h` returns to the drawer), and in this mode the git panel also appears as a `GIT` entry in
the sidebar. In a multi-project phone layout, inactive projects live in the `[projects]` switcher
rather than consuming drawer height.

## Detaching, Reattaching, and the Attach Picker

- `d` (or `Ctrl-b d`) **detaches**: the tmux session and your agents keep running in the
  background. Closing the terminal or dropping SSH detaches the same way.
- `q` (or `Ctrl-b q`) **quits**, ending the inner tmux session and killing every agent,
  terminal, and process. Because that's destructive, mmux asks you to confirm whenever
  anything is still running — and the confirmation offers `d` to detach instead. With
  nothing running, `q` quits immediately. Any still-running process that defines a
  [`stop:` command](04-configuration.md#process) has it run (and waited for) as mmux exits,
  so a `docker compose up` gets its `docker compose down` on the way out.
- Run `mmux` again in the same directory to reattach.
- **Your session comes back.** Even after a `q` (or a crash, or a restart-to-update), reopening a
  directory **restores the agents and terminals** you had open: **Claude, Codex, Pi, and Grok agents
  resume their conversation** (an agent closed before its first message starts a new one, instead of
  erroring on a resume of a conversation the tool never wrote), and **terminals reopen in the
  directory you left them in** (as a fresh
  shell — history, env, and background jobs don't carry over). Anything that can't resume starts
  fresh; processes come back via autostart or a click. To start clean instead, **close the sessions
  (`x`) before quitting** — only what's still open is remembered.
- Run **`mmux attach`** (alias `mmux a`) to open a picker of every running mmux session on the
  machine, plus recently opened directories that aren't currently running. The default view has
  three sections: **workspaces** first (whether running or not), then **active projects**, then
  **past projects**; rows are most-recently-used within each section. Each row leads with the
  directory's configured `name:` (else its folder name) and shows its path in dim text. The picker
  has an always-on search bar at the top: just start typing to fuzzy-filter the complete list by
  name or directory — searching `workspace` also finds every workspace manifest. No need to focus
  it first, and the best match stays selected. `↑`/`↓`
  move, `Enter`/`→` or left-click opens, `Backspace` trims the query, `Esc` clears it (then cancels
  on a second press), and `Ctrl+C` cancels. `Delete` forgets a non-running project or workspace so
  it stays out of the picker until you open that directory again. `Ctrl+X` asks to gracefully quit
  the selected running target; mmux saves its restorable sessions and runs process teardown
  commands, then leaves it in history so it can be reopened or forgotten with `Delete`. Choosing
  any non-running target opens (or creates) its session.

## Controlling mmux from Scripts & Agents

Every running mmux serves a private control socket, so a script — or an AI agent, inside mmux or
anywhere else on the machine — can see what's running and drive it from the command line. Nothing
needs turning on.

```sh
mmux ls                            # projects + sessions: id, kind, name, state, title
mmux status s12                    # state, title, and the last lines of its screen
mmux read "Dev server" -n 80       # the last 80 lines of a process's output
mmux new agent claude              # start an agent; prints its id (s14 Claude #3 — started …)
mmux send s14 "fix the failing test"   # hand it a prompt: accepted, queued or failed
mmux steer s14 "keep the old API"  # add to the turn it is running
mmux interrupt s14                 # stop the turn it is running
mmux keys s14 Escape               # press keys: Enter, C-c, Up, Tab, F5, M-x, S-Tab …
mmux answer s14 2                  # pick option 2 of the question/permission prompt it shows
mmux restart "Dev server"          # start / stop / restart work on any session
mmux close s14 --force             # close an agent even while it's working
mmux wait s14                      # block until the agent has finished working (exit 3: it asks)
mmux wait s14 --last               # that wait, then the reply on success (exit 3 stays the question)
mmux last s14                      # its last reply, from its own transcript
mmux ask "why is the build red?"   # `claude -p`, but visible: new agent → wait → reply
mmux worktree new fix-auth --prompt "fix the login bug"   # a worktree + an agent working in it
mmux worktree rm fix-auth          # its sessions close, the checkout goes
mmux commit -m "fix login" --push  # commit (staged, else everything), then push
mmux commit --in 1h --push         # what `S` does: stage all, generate, commit, push in 1h
mmux commit cancel                 # drop the project's scheduled commit
mmux reload                        # what `R` does: apply an edited mmux.yaml live
```

| Command | What it does |
| --- | --- |
| `mmux ls` | Every project (sidebar order, with the agent templates `new agent` accepts) and every session: id, kind, name, state, title. A session another one started is indented under it, as in the sidebar (`--json`: `parent`, `nest`). Templates with a [`description`](04-configuration.md#agent) are listed one per line as `Name — description` (config order), and an agent's row ends with its template's (`--json`: `agent_descriptions` on the project, `description` on the session). |
| `mmux status <t>` | One session's state and title plus its **status line** — the last few non-empty lines of its screen, where an agent keeps its own status and input box. |
| `mmux read <t> [-n N]` | The last `N` lines (default 200, `0` = all) of its scrollback + screen as plain text. The way to read a dev server's errors. |
| `mmux send <t> <text…>` | Types the text (as one bracketed paste when the program supports it), then presses Enter as a separate keystroke ~150 ms later so agent TUIs submit it. `--no-enter` skips the Enter; `-` as the text reads it from stdin (multi-line prompts). To a Codex, Claude or Grok agent with a [direct connection](#direct-connections) it then reports what became of the prompt: `accepted`, `queued`, `failed` (exit `1`) or `unconfirmed` (exit `5`). |
| `mmux steer <t> <text…>` | Adds the text to the turn the agent is running ([direct connections](#direct-connections)); refused when no turn runs. `-` reads it from stdin. |
| `mmux interrupt <t>` | Stops the turn the agent is running; refused when none does. |
| `mmux answer <t> <choice>` | [Answers an agent that needs input](#answering-an-agent): `2` picks option 2 of the prompt on its screen, `yes`/`no` the first option starting with that word, any other text the one option whose label contains it — mmux moves the menu's cursor there and presses Enter. A `[y/n]` line gets `y`/`n`; an optionless notice continues on Enter (`continue`, `enter`, `ok`, `yes`); with no prompt on screen the answer is typed as a reply (+ Enter) — unless it reads like a pick (`2`, `yes`, an option label), which is refused with the screen shown; `--text` types it regardless. `--dismiss` clears a notification without typing anything. |
| `mmux keys <t> <key>…` | Presses keys, tmux-style: `Enter` `Escape` `Tab` `BTab` `BSpace` `Space` `Up`/`Down`/`Left`/`Right` `Home`/`End` `PageUp`/`PageDown` `Delete` `Insert` `F1`–`F12`, a single character, with `C-` (Ctrl), `M-` (Alt) and `S-` (Shift) prefixes (aliases like `Esc`, `Return`, `PgUp`, `Del` work too). Any other word is typed as text. |
| `mmux new agent [template] [-p project] [--prompt "…"]` | Starts an agent from a template (by name or command, e.g. `claude`; default: the first), optionally with a first prompt (`-` reads it from stdin). An unknown template is refused with the project's templates and their descriptions. |
| `mmux new terminal [-p project] [--cmd "…"]` | Starts a terminal, optionally typing a command into it (the terminal stays open afterwards). `--cmd` is for terminals only, `--prompt` for agents only. |
| `mmux start <t> [--wait]` / `restart <t> [--wait]` | Starts a session that isn't running (stopped, exited, or failed); restarts one regardless. Processes keep the [one-dev-stack](#worktrees) rule. `--wait` waits on the returned session id, with the same flags and exit codes as `wait`. |
| `mmux stop <t> [--force]` | Stops a process in place (running its `stop:` teardown, like `x`); on an agent or terminal it is `close` — refused while busy unless `--force`. |
| `mmux close <t> [--force]` | Closes an agent or terminal. Refused while an agent is working or a terminal is running, unless `--force` — except `mmux close self`, which closes the caller's own pane without it. |
| `mmux last <t>` | The agent's last reply. Claude, Codex, Pi and Grok answers come from the agent's own transcript (just the words, no TUI chrome); anything else falls back to the last ~40 lines of its screen. `--json` says which (`"source": "transcript"` or `"screen"`) — or `"link"`, when the agent's [direct connection](#direct-connections) delivered the turn's final message itself. |
| `mmux wait <t> [--idle\|--exit] [-t 10m] [--settle 1.5s] [--tail N] [--no-background] [--last]` | Blocks until the agent is done (`--idle`, the default): not working, nothing queued for it, quiet for the settle time — and it either worked since the last input it was sent, or ignored that input for 20 s (only `send`, a first prompt, or `keys` with `Enter`/`C-m`/`C-j` count as input). For a Claude agent its transcript must also show the turn on that input has come to rest, and for a Claude or Grok agent no background work (see *Background work* below) may be running (nor have finished within the settle time — it wakes the agent); `--no-background` stops at the idle prompt instead. `--exit` waits for the session to end instead. Processes always wait for exit and final output, and print the child's exit status. mmux returns `0` for success or `4` for failure. Exits `2` on timeout, and `3` when an agent [needs input](#answering-an-agent) for at least 0.5 s, printing what it asks. `--tail N` adds the final N output lines (`0` = all). `--last` prints, after a successful wait, the same reply [`mmux last`](#controlling-mmux-from-scripts--agents) prints (with `--json`, a second JSON object). Exit 3, 2 and 4 print the same report as without the flag. |
| `mmux ask [--agent <template>] [-p project] [--to <t>] [-t 10m] [--close] <prompt…>` | [Ask an agent](#asking-an-agent) and print its answer. |
| `mmux worktree new [branch] [-p project] [--agent <template>] [--prompt "…"]` | Cuts a [worktree](#worktrees) off the project's repository, like `w` (an existing branch is checked out; a new one branches from what the main checkout has out; no name = a generated one), without moving your view. Env files are copied and `worktrees.setup` runs as usual. With `--agent` or `--prompt` it also starts an agent in it (prints its id). Address the worktree afterwards by its branch: `-p <branch>`, `<branch>/<name>`. |
| `mmux worktree rm <branch> [--force]` | Removes a worktree, like `X`: its sessions close, the checkout goes, and the branch is deleted only if it's merged (unmerged commits stay on the kept branch). Refused while it has uncommitted changes, an agent at work, or is the project in view — unless `--force`, which discards uncommitted changes. Run from inside the worktree being removed, the first try removes nothing: it explains that this closes the caller's own pane (and every other session there) and how to go through with it. |
| `mmux commit [-p project] [-m "…"] [--push\|--merge] [--in 1h]` | Commits like the git panel's `c`: the staged changes, or everything when nothing is staged. With `-m` (`-` reads it from stdin) it commits right away and prints git's summary; without, an installed Claude/Codex CLI [writes the message](#generated-commit-messages) and the outcome lands in mmux's footer, since that can take a while. `--push` pushes afterwards; `--merge` (worktrees only) merges into the branch it came from, and is refused up front when that merge couldn't run. `--in` [schedules](#scheduled-commits) it instead, like `S` — up to a week ahead, staging everything when it fires, and replacing the project's previous schedule. `mmux ls` shows a pending one next to its project. |
| `mmux commit cancel [-p project]` | Cancels the project's scheduled commit (or its message generation, if the timer already fired), like `S` then `x`. |
| `mmux reload` | [Reloads the config live](04-configuration.md#live-reload), exactly like `R`: the global config, every project's `mmux.yaml`, and the workspace manifest. Prints the same summary the footer flashes. If a config fails to load, whatever did load is still applied, but the command fails (exit `1`) with each broken file's parse error — so an agent that just edited `mmux.yaml` learns right away whether it took. |

### Waiting for a Process

Use a configured process for a script you want to run to completion:

```sh
mmux start TestFlight --wait --tail 40 -t 1h -C ~/chesscam
mmux restart TestFlight --wait --tail 40 -t 1h -C ~/chesscam
mmux wait TestFlight --tail 40 -t 1h -C ~/chesscam  # already started
```

A process always waits for its child to exit and its final output to drain, even with `--idle`.
The report includes the actual PTY exit status. mmux returns `0` for child success, `4` for any
child failure, `2` for timeout, and `1` for an error (never started, spawn failed, removed, or unable
to connect). A missing control reply after submission returns `5` (unknown outcome).
The failure mapping keeps a child's status `2` or `3` distinct from mmux's timeout or
agent-input codes. Signal termination uses the PTY library's nonzero status, usually `1`.
The default timeout is 10 minutes; timing out leaves the process running. A completed process
keeps its status and output until it is restarted. A worktree start queued behind another
checkout's teardown waits for the new run, rather than reporting the previous run's status.

`--tail N` prints the last N output lines before the status (`0` = all retained output).
With `--json`, the status has `data.exit_code`, `data.start_pending`, and, when requested,
`data.output`. Child failure sets `ok: false` with an error and retains that status/output in
`data`. `start/restart --wait` print only the wait result and pin it to the action's returned id.

### Asking an Agent

`mmux ask` is `claude -p` that you can watch. It starts a new agent (or, with `--to`, sends to an
existing one), hands it the prompt, waits for it to finish, and prints its reply — while the agent
works as an ordinary sidebar row you can open, follow, and take over:

```sh
mmux ask "summarize what changed on this branch"            # new agent in this project
mmux ask --agent codex -p api "why does /health 500?"       # a specific template + project
mmux ask --to s14 "now write the fix"                       # a follow-up in the same conversation
git diff | mmux ask -                                       # the prompt from stdin
mmux ask --json "…"                                         # {"id","name","reply","source"}
```

The new agent's id is printed to stderr (`mmux: asked s14 Claude #3 …`), so a script can follow up
with `--to`. The agent stays open afterwards unless `--close`. On timeout (`-t`, default 10 minutes)
it exits `2` and leaves the agent working — `mmux wait` and `mmux last` pick it up from there. If
the agent stops to ask something, `ask` exits `3` with the same report as `wait`. Like `wait`, it
waits out the agent's background work (see *Background work* below) unless `--no-background`.

Claude, Codex, Pi and Grok receive a first prompt on their command line, exactly as if you had
typed `claude "…"`; it is used for that first launch only, so restarting the agent resumes the
conversation without repeating it. Other agents have it typed in once their screen has settled (at
most ~10 s after starting).

"Done" means the agent's sidebar spinner has stopped: the same working signal the sidebar uses. An
agent that stops to ask something is **not** done — see below.

### Answering an Agent

An agent that [needs input](#status-and-attention) — a permission prompt, a multiple-choice
question, a `[y/n]` line, an optionless notice (`Enter to continue · Esc to cancel`), or a
notification it raised — would otherwise hold a `wait` forever. So
`wait` (and `ask`) stop for it and exit `3`, printing what it asks:

```text
s14 Claude #3 needs input — it is waiting on an answer, not finished
asks: Do you want to proceed?
notification: Claude needs your permission to use Bash
choices:
  ❯ 1. Yes
    2. Yes, and don't ask again for rm commands in /repo
    3. No, and tell Claude what to do differently (esc)
--- screen
…the last 15 non-empty lines of its screen…
---
answer: mmux answer s14 1-3, yes/no, or an option's text
```

With `--json` that report is the `error`, and `data` carries the session's status, whose
`needs_input` holds `since_ms`, `prompt` (`question`, `choices[]` of `n`/`label`/`selected`,
`yes_no`, `keyed`, `write_in`, `notice`), `notification` and `screen[]`. `mmux status` and `mmux ls` show the state too
(`needs-input 12s`).

Answer it, then wait again:

```sh
mmux answer s14 1            # option 1
mmux answer s14 no           # the first option starting with "No"
mmux answer s14 "don't ask"  # the one option whose label contains that text
mmux answer s14 "use the v2 API"   # nothing to pick from: typed as a reply
mmux wait s14 --last               # finished: the reply. Exit 3 still prints asks:/choices: if it asks again
```

A choice is picked the way a person would: the menu's cursor moves to it with arrow keys and Enter
confirms, so it works for any menu that draws a cursor. An unnumbered menu (Claude's trust dialog:
`❯ No, exit` / `Yes, I trust this folder`) is numbered 1… top to bottom, so `2`, `yes` or `trust`
all pick the second line. Grok's radio menus (`1 (○) Yes, and don't ask again` / `2 (●) Yes, proceed`
— its permission dialogs and its question tool) are `keyed`: Grok picks an option the moment its
number is typed, so mmux types the number instead of steering a cursor it can't see (Grok's question
cursor is only a highlight). Their free-text row (`z (○) Type your answer here`) isn't offered as a
choice; an answer that matches no option goes in through it instead (`mmux answer s14 "Zurich"`
presses `z`, types the text and Enter — `mmux send` would only submit the highlighted option).
Text that matches no option (or several) is refused with the list of
choices — to type free text into a menu, use `mmux send`. With **no prompt detected**, an answer that
reads like a pick — a bare number, or one opening with a menu word such as `yes`/`no`/`allow`/`exit`
(`"Yes, I trust this folder"`) — is refused too, printing the screen tail: typed into a menu mmux
couldn't read, its Enter would choose whatever the cursor is on. Pick with `mmux keys` after
checking the screen, or pass `--text` (or `--force`) to type it anyway. An answer counts as input,
so the next `wait` waits for the work it starts.

Claude Code also blocks mid-turn on optionless **notices** — account and gateway announcements
ending in `Enter to continue · Esc to cancel`, with no options to pick. mmux reads one as needing
input (it is drawn over the input box, and only while it is the screen's last word-bearing line, so
echoed text can't wear the signature), and `mmux answer <t> continue` (`enter`, `ok`, `yes` work
too) presses its Enter so the turn goes on. mmux never guesses a cancel: to dismiss it instead,
send Escape yourself with `mmux keys <t> Escape`.

A first prompt given to `mmux new agent --prompt` survives such a dialog: a detected agent (Claude,
Codex, Pi, Grok) takes it on the command line — Claude starts on it once its trust dialog is
answered — and for any other agent mmux holds the typed prompt back while a menu is on screen, typing it once the screen
has settled after the answer. When no choices could be read (only a
notification), the report says so; read the screen it shows, and if nothing is actually being asked,
`mmux answer <t> --dismiss` clears the flag.

### Direct Connections

Codex, Claude Code and Grok are not only typed into and read off the screen: every agent of those
tools that mmux launches also gets a second, structured connection behind its TUI. The pane is the
same real TUI and you can type into it at any time — but "working", "asking", "done" and the reply
come from the tool itself, not from what its screen looks like.

| Tool | How | What goes over it |
| --- | --- | --- |
| **Codex** | A private `codex app-server` per agent (its socket under `~/.mmux/run/`, owner-only); the pane runs `codex --remote` against it and mmux is a second client. | Prompts, steering, interrupt, turn start/end, the final reply, approvals with their real decisions, the conversation id. |
| **Claude Code** | Hooks added for that one launch with `--settings` (your own settings and hooks stay as they are and keep running); each runs `mmux hook claude`. | Turn start/end, interrupts and API failures, the final reply, background tasks, permission requests and `AskUserQuestion` with their options. Prompts are still typed in, and confirmed by the hook. |
| **Grok** | One file, `~/.grok/hooks/mmux.json` (`$GROK_HOME/hooks/`), whose command does nothing unless it runs in a pane mmux launched with a connection; each runs `mmux hook grok`. | Turn start/end, cancels, the final reply, background tasks. Prompts are typed in; its permission and question dialogs are still read off, and answered on, the screen. |

What that changes:

- **`mmux send`** says what became of the prompt: `accepted` (its turn started), `queued` (typed
  behind a running turn — the tool runs it next), `failed` (exit `1`, with the tool's reason) or
  `unconfirmed` (typed, but no turn was seen to start within 20 s: exit `5`). `--json` adds
  `"delivery"`. A slash or `!` command is the TUI's own and is typed as before, with no verdict;
  so is anything sent with `--no-enter`, and a bare `mmux send <t>` (just Enter). **A prompt is
  never typed into a dialog:** while a Claude or Grok agent is asking something, `send` and
  `steer` are refused (exit `1`) — pasted text a menu ignores would leave the Enter to pick
  whatever is selected, "Yes, proceed" included. If the dialog opens between the paste and its
  Enter, the Enter is not pressed and the prompt reads `failed`; its text may still sit in the
  agent's input box. Answer the question, then send again. `mmux ask --to` fails the same way
  when the agent refuses the prompt, rather than printing an older reply.
- **`mmux steer <t> <text>`** adds to the turn that is running: Codex takes it into the turn; for
  Claude and Grok it is typed in, and lands when their TUI takes it (`queued`). Without a running
  turn it is refused — use `send`. **`mmux interrupt <t>`** stops the running turn (Codex:
  `turn/interrupt`; Claude: Escape; Grok: Ctrl+C) and is refused when none runs. Both work on any
  agent: without a connection, `steer` types and `interrupt` presses Escape.
- **`mmux wait`** ends when the turn ends — the tool's own event — and, for Claude and Grok, when
  the background work it reported is gone too (`--no-background` as before). No settle guess: a
  prompt still on its way in, a queued one, a running turn, or a question it has just asked keeps
  it waiting (a question ends the wait as `needs-input`, exit `3`, never as done). After an
  `unconfirmed` prompt nothing is known about the turn, so `wait` says that and exits `5` instead
  of calling the agent done. A turn whose end no hook reported, but which the tool itself calls
  over (`claude agents`), ends the wait too — `mmux status` then notes
  `last turn ended early: its end was never reported`, and `last` reads the transcript.
- **Questions carry their real options.** A Codex approval or a Claude permission request arrives
  as data: `asks:` names it, `about:` is the command or file, and `choices:` are the decisions the
  tool offers. `mmux answer` sends the chosen decision over the connection; words instead of a
  choice decline it with those words as the reason (`mmux answer s3 "use the staging db"`).
  Claude's `AskUserQuestion` is answered with an option or free text. Several permission
  requests at once are put one at a time, oldest first — the order Claude shows them — and each
  answer goes to the request it was given for; a second answer to a question just answered is
  refused. The dialog stays on the
  agent's screen the whole time, and answering it there works exactly as before. These choices
  are the tool's decisions, which its on-screen dialog may word or number differently — so the
  report shows no screen beside them. **mmux never answers by itself**: nothing is approved
  unless you, or a caller of `mmux answer`, say so.
- **`mmux last`** returns the final message the tool delivered (`"source": "link"`); while a turn
  runs, after one that ended without a reply (interrupted, unreported), and for a freshly resumed
  agent, it falls back to the transcript.
- **The sidebar** spinner and `?` follow the same state, and `mmux status` adds a `connection:` line.

A connection is `connecting` until the tool speaks (during a start-up dialog such as Claude's trust
prompt or Codex's "Update available", which mmux still reads off the screen — both show as
`needs-input` and take `mmux answer`; Grok's folder-trust screen is not recognised, press `y` with
`mmux keys`), then `ready`. A `~/.grok/hooks/mmux.json` that mmux did not write — your own file of
that name, or a link to one — is never overwritten: Grok then starts without a connection and the
row says so. If it
**breaks** — the Codex app-server died, the hooks stopped reporting — the row turns red with the
reason, `mmux ls` says `disconnected`, and `send`/`wait` fail with it (exit `1`) rather than
quietly falling back to reading the screen. The agent itself is still there: `mmux read` shows its
screen, you can type into it, and `mmux restart <t>` reconnects and resumes the conversation.

Still read off the screen: every tool without an adapter (Pi, any custom agent), agents launched
with [`control: direct: false`](04-configuration.md#control), start-up dialogs, Grok's permission
and question dialogs, Claude's plan-approval and other menus that no hook announces, and a
question whose hook is gone (its dialog is then answered through the screen, as before).

**Which mmux.** A command talks to the session for the current directory — the project itself, a
workspace it belongs to, or the project a worktree was cut from. Inside an mmux pane it talks to
that mmux. When the directory is outside every running session and exactly one mmux is running,
the command uses that one. When several are running, the error names them and asks for `-C <dir>`.
`-C <dir>` selects that directory's session, and also stands in for the current directory when a bare
name or `new` picks a project. A `-C` directory with no session of its own still errors. With none
running it says so.

**Which session (`<t>`).** An id (`s12`, stable for the life of the session), a name (`"Claude #2"`
— case and spaces don't matter, so `claude#2` works, as does a unique prefix), `project/name` when
the same name exists in several projects, or `self` for the pane you run in. An ambiguous name lists
the candidates.

**Working, needs input, or idle.** An agent's state is `working` when its sidebar row spins or
a Claude or Grok agent has background work running (below), `needs-input` while it shows the yellow `?` (with how long: `needs-input 12s`), and `idle`
otherwise (`idle 42s`); `!` marks a bell nobody has looked at. Other sessions read `running`,
`stopped`, `exited` or `failed`. The JSON adds `needs_input`, `idle_for_ms`, `input_age_ms`,
`worked_since_input`, `input_pending`, `background` and `background_idle_ms` — the pieces
`mmux wait` decides with — plus `exit_code` once a child has been reaped and `start_pending` during
a process handover.

With a [direct connection](#direct-connections), `working` is the tool's own "a turn is running",
the JSON adds `link` (`via`, `state`: `connecting`/`ready`/`broken`, `turn`, `turn_failure`,
`delivery`), and an agent whose connection broke reads `disconnected`.

**Background work.** A Claude or Grok agent can start work that outlives its turn — sub-agents,
shells and monitors run in the background — and is woken by it when it finishes, so an empty prompt
doesn't mean it's done. mmux reads that work off the screen: the footer under Claude's input box (the
`· 2 shells` task pill and the sub-agent tree under `main`), and the `▾ Subagents 1` / `▾ Tasks 2` /
`▾ Watchers 1` sections Grok stacks on top of its input box (agents, tasks, and monitors — a
`Monitor …` row counts when its Watchers header is off screen, and `◎ 1 monitor still running`
counts when Grok summarises instead of listing), so the agent reads `working`, and
`mmux status` says what it's waiting on: `working (background: 2 agents, 1 shell)`; the JSON has
`background` (`{"agents":2,"shells":1}`, also `monitors`, `tasks`; from the tool's own `Stop` hook rather than the screen when the agent has a direct connection) while it runs and
`background_idle_ms` for how long ago it was last seen. `wait` and `ask` hold on until it's gone,
which a long-running background job — a dev server started with `run_in_background` — never is: such
a wait runs into its timeout, and the timeout message says background work held it. Pass
`--no-background` to stop at the idle prompt instead. The sidebar spinner, the close confirmation
and the idle-agent closer don't count background work. Other agents don't wake themselves for
background work (Codex's background terminals, for one, wait for it to poll them), so only Claude's
and Grok's is read.

**For scripts and agents.** Every command takes `--json` and then prints the raw response
(`{"ok": true, "data": …}` or `{"ok": false, "error": "…"}`); failures exit non-zero either way.
`wait` and `ask` exit `2` when they time out and `3` when the agent needs input; process waits
return `4` for child failure, with the actual exit status in the report.
A control request without a definitive reply exits `5` (`outcome_unknown: true` in JSON).
This includes the transcript lookup during `wait`/`ask` and cleanup during `ask --close`.
If only cleanup is uncertain, JSON keeps the retrieved answer in `data`.
The UI may be busy with slow Git/worktree operations or paused in native copy mode; a reply
timeout does not identify the cause. A request still queued after the 10-second reply window
is dropped, but one that already started may still finish. Check `mmux ls` (using the same
`-C <dir>`, if supplied) and the relevant Git/worktree state before retrying a mutation.
Flags may come before the verb (`mmux --json ls`,
`mmux -C ~/proj status s3`). An unknown command is an error, never a launch: bare `mmux` (which opens
the TUI) refuses to run without an interactive terminal, so an agent can't accidentally start a
session from its own shell. Programs in mmux panes get `MMUX_SOCKET`,
`MMUX_SESSION` (their own id), `MMUX_PROJECT` (their project's directory) and `MMUX_DEPTH` in their
environment. `mmux new` refuses callers three levels deep, so agents can start helpers, but helpers
can't start helpers without end.

**Agents know they're in mmux.** A detected agent (Claude, Codex, Pi or Grok) gets a short note
appended to its system prompt on every launch: that mmux is what hosts it, that `$MMUX_SESSION` and
`$MMUX_PROJECT` say where, what the `mmux` CLI lets it do — read and drive other agents, start its
own (`new agent`, `ask`), cut worktrees (optionally with an agent in them), merge a worktree back
(`commit --merge`, its own included) and remove finished ones — that `mmux ls --help` and
`mmux docs` explain it, and to suggest these when a task would split well but act only when you ask
or agree. An agent in a worktree is also told its branch and base, that `mmux commit --merge` from
there merges it, and that `mmux worktree rm` can remove it — closing the agent's own pane, after a
warning. It also knows it can close itself with `mmux close self`. Claude and Pi take it as
`--append-system-prompt`, Grok as `--rules`, Codex as `-c developer_instructions=…` — which stands in
for any `developer_instructions` in your `~/.codex/config.toml` for that launch. Nothing is replaced:
each tool's own prompt and your instructions files stay, and a resumed conversation still carries
the note once. The note is left out when panes can't use the CLI: `control: enabled: false`, a
socket that couldn't bind, or `from-panes: false` (which follows `R` — the next agent launch or
restart honours it; Claude and Codex conversations that already have the note keep it until they
compact, since they reuse the prompt they started with).

**You stay in charge.** Scripted actions never move your cursor or take focus; each shows a brief
`ctl:` note in the footer instead, and everything started this way is an ordinary sidebar row you can
open and take over. To turn the socket off, or keep it from programs inside the session, see
[`control:`](04-configuration.md#control).
