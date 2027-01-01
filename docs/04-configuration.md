# Configuration

mmux is configured with YAML. There are two files, merged at launch — plus an optional private
[`mmux.local.yml`](#local-overrides--mmuxlocalyml) override for the project.

## The Two Files

| File | Purpose |
| --- | --- |
| `~/.mmux/config.yaml` | **Global defaults** — the things you want in every project, typically your agents. |
| `./mmux.yaml` | **Per-directory** — this project's settings, or an optional workspace manifest. `./mmux.yml` is also accepted (`.yaml` wins if both exist). |

Either file alone is a valid config. When **neither** a local project/workspace file nor the global
file exists, bare `mmux` launches the [`mmux init`](01-quick-start.md#2-set-up-a-project-or-workspace)
wizard. It first asks whether the current directory should be one project or a workspace containing
several project folders. If either config layer already exists, mmux opens directly.

Run `mmux check` to print the effective merged config without launching the TUI, or `mmux docs`
for a self-contained guide printed straight to the terminal (handy for humans and AI agents
setting up a config).

## How the Merge Works

The project file is layered on top of the global one, and **project values win**:

- `name`, `git-panel`, `notifications`, `auto-update`, and `close-idle-agents` — the project's value replaces the
  global one **wholesale** if set. (There is no field-level merge: a project `notifications:` block
  that sets only `enabled: true` does **not** inherit the global `mechanism`/`throttle_secs` — unset
  sub-fields fall back to their built-in defaults, not to the global value.)
- `agents` and `processes` — merged **by name**: a project entry with the same `name` replaces
  the global one (all of it — restate a `description` you want to keep); otherwise it is
  appended. Order is config order: global entries first, then the project's new ones.
- `workspace` — project-layer only. A `workspace:` in the global file is ignored, because a
  manifest belongs to one launch directory and must not turn every project into the same bundle.
- A relative `cwd` always resolves against the **project** directory — even for an agent or
  process defined in the global config. So a global `claude` agent runs in whatever project you
  opened, not in `$HOME`.
- A `cmd` containing `/` resolves against that effective **cwd**, bypassing `PATH`:
  `scripts/testflight.sh` and `./scripts/testflight.sh` both run from the process's
  directory. Absolute commands stay absolute; bare names such as `npm` use `PATH`.
  This applies equally to workspace members and worktrees, including an explicit `cwd`.

## Local Overrides — `mmux.local.yml`

Alongside the project file you can drop a **`mmux.local.yml`** (or `mmux.local.yaml`; `.yaml`
wins if both exist) — a private, per-developer override, layered on top of `mmux.yaml`. It's the
file you keep out of git (add it to `.gitignore`) for machine-specific tweaks: disabling
notifications on your laptop, pointing an agent at a beta binary, adding a process only you run.

It exists **only** for the project file — there is **no** global counterpart, by design.

Unlike the wholesale global→project merge above, the local file is merged **deeply**, so it
overrides exactly what it names and leaves everything else intact:

- **Nested maps merge key by key.** A local `notifications:` block that sets only
  `enabled: false` keeps the project's `mechanism`, `throttle_secs`, etc. — the opposite of the
  global→project rule, where an unset sub-field falls back to its built-in default.
- **`agents` and `processes` merge by `name`**, just like the global merge — and a same-named
  entry is itself merged field-by-field, so a partial override (e.g. just new `args` for `Claude`)
  needn't restate `cmd`. A name not already present is appended.
- **Plain lists** (`args`, `workspace.folders`) and scalars are **replaced** wholesale. An empty
  list (`processes: []`) therefore *clears* the project's — a handy way to say "none here".

The layering order is: global → project → local, so a local value wins over both. Run
`mmux check` to print the fully merged result, and `R` ([live reload](#live-reload)) picks up
local edits without dropping panes.

```yaml
# ./mmux.local.yml — git-ignored; just your overrides
notifications:
  enabled: false        # quiet on this machine; mechanism/throttle inherited

agents:
  - name: Claude        # tweak one field; cmd is inherited from mmux.yaml
    args: ["--model", "claude-opus-4-8"]
```

## Example

`~/.mmux/config.yaml` (global defaults — your agents everywhere):

```yaml
agents:
  - name: Claude
    cmd: claude
    args: ["--dangerously-skip-permissions"]
    description: everyday coding — the default
  - name: Codex
    cmd: codex
    args: ["--dangerously-bypass-approvals-and-sandbox"]
    description: second opinions and code review
```

`./mmux.yaml` (per-project — just this directory's bits):

```yaml
# name is optional; it defaults to the directory's name.
name: my-project

processes:
  - name: Dev server
    cmd: npm
    args: ["run", "dev"]
    cwd: .            # relative to this file
    autostart: false  # start automatically when mmux opens?
    # stop: docker compose down   # optional: run in cwd when stopped or on quit
```

The optional **`stop`** is a teardown for a process that leaves something running behind
it — a Docker stack, a tunnel, a background daemon. mmux runs it (via `sh -c`, in the
process's `cwd`) **after the process stops**: when you press `x` on a running one, and for
every still-running process when you quit mmux (so a `docker compose up` gets its
`docker compose down`). It does **not** run on a [restart](03-usage.md#the-sidebar) (`r`)
— the process is coming right back — nor for a process that was already stopped. On a
manual stop it runs in the background; on quit mmux waits for it to finish before the tmux
session goes away.

## Field Reference

### Top level

| Field | Type | Notes |
| --- | --- | --- |
| `name` | string | Directory/session label; used for the terminal tab and, in a plain single-project session, the sidebar title. Defaults to the directory basename. |
| `agents` | list | [Agent](#agent) templates you spawn on demand. |
| `processes` | list | [Process](#process) definitions you start/stop and watch. |
| `git-panel` | map | [Git panel](#git-panel) settings. |
| `worktrees` | map | [Worktree](#worktrees) settings — what a fresh checkout needs, and when finished ones are cleared away. |
| `notifications` | map | [Notification](05-notifications.md) settings. |
| `auto-update` | map | [Self-update](#auto-update) settings (Homebrew + script-installed binaries). |
| `workspace` | map | Turn this file into a [workspace manifest](#workspace-manifests). Project-layer only; ignored in the global config. |
| `control` | map | [Control socket](#control) settings — scripts and agents driving the session. |
| `close-idle-agents` | duration | How long an agent may sit idle before mmux [closes it](#closing-idle-agents) — only in a project whose working tree is clean. `36h` (default), `2d`, `90m`, a bare number of minutes, or `off`. |

### Workspace

| Field | Type | Notes |
| --- | --- | --- |
| `folders` | list of paths | Member project directories, relative to the manifest directory, in load order. No limit. |

### Agent

| Field | Type | Notes |
| --- | --- | --- |
| `name` | string, **required** | Label shown in the sidebar. |
| `cmd` | string, **required** | Executable: bare names use `PATH`; paths containing `/` resolve against the effective `cwd` (absolute paths stay absolute). |
| `args` | list of strings | Defaults to `[]`. |
| `cwd` | string | Relative to the project directory, including global definitions, workspace members and worktrees; absolute paths stay absolute. Defaults to the project directory. |
| `env` | map | Environment overrides. |
| `description` | string | Optional. What this template is for, in a line — for **AI agents driving mmux through the CLI**, so they pick the right one. Shown only by the CLI, never in the TUI: `mmux ls` (under `new agent:`, one `Name — description` per line, and after each running agent's row), `mmux status`, `mmux check`, the error for an unknown `new agent` template, and `--json` (`agent_descriptions` on a project, `description` on an agent session). Merges like any other field: a project entry or `mmux.local.yml` can override it. The agent manager (`a`, `mmux agents`) keeps it when it rewrites the list. |

**Built-in presets.** mmux ships presets for the common harnesses — **Claude** (`claude`),
**Codex** (`codex`), **Pi** (`pi`), **Gemini** (`gemini`), **Amp** (`amp`), **opencode**
(`opencode`), and **Grok** (`grok`, xAI's Grok Build) — each with its available **launch
modes**:

| Mode | What it does | Example flags |
| --- | --- | --- |
| *(normal)* | The harness's own interactive default; approval behavior depends on the harness. | *(none)* |
| `auto` | Auto-accept file edits; still prompt for riskier actions (shell, network). Claude/Codex/Gemini/Grok. | `--permission-mode auto`, `--sandbox workspace-write`, `--approval-mode auto_edit` |
| `danger` | Skip **all** approvals ("danger" / yolo). | `--dangerously-skip-permissions`, `--yolo`, `--always-approve` |

Pi intentionally has no built-in action-approval prompts, so its preset has only the normal mode
and already runs its tools with host access. Pi's `--approve` flag is not a permission mode: it
trusts project-local Pi settings and extensions, so mmux leaves that decision to Pi. Pi does emit
the same terminal progress protocol mmux uses for accurate working/idle state.

The [`mmux init`](01-quick-start.md#2-set-up-a-project-or-workspace) wizard offers them as an **inline checkbox
picker** — arrow keys to move, `space` to toggle, **`m` to cycle the mode** (normal → auto →
danger, wrapping; `auto` is skipped for harnesses that don't have it), `a` for all/none, `⏎` to
confirm (installed harnesses start pre-checked). When no global config exists yet, the selection
seeds it so those agents are available everywhere; otherwise project setup writes its selection to
the project layer.

**Managing agents.** Two ways, both editing the **global** `~/.mmux/config.yaml` (the natural home
for agents you reuse across projects) and preserving any non-preset agents you added by hand:

- **In the TUI:** press **`a`** in the sidebar for the agent manager — a popup of every preset with
  a checkbox, its current mode tag (`auto`/`danger`), and a green `✓` on the ones found on your
  `PATH` (purely a hint — you can enable any of them). `space` toggles an agent on/off, **`m` cycles
  its mode**, `⏎` saves and [reloads](#live-reload) so the sidebar updates immediately.
- **From the terminal:** run **`mmux agents`** — the same inline checkbox picker as the setup
  wizard (arrow keys · `space` · `m` · `a` · `⏎`), agents only. It takes effect the next time you
  open mmux (or press `R` inside it).

### Process

Same as [Agent](#agent), plus:

| Field | Type | Notes |
| --- | --- | --- |
| `autostart` | bool | Start automatically when mmux first opens. Defaults to `false`; honored for every member of a workspace manifest too. |
| `stop` | string | Optional teardown command run in the process's `cwd` **after it stops** — when you stop it (`x`) and when you quit mmux, but **not** on a restart. A shell line (run via `sh -c`), so `docker compose down` and friends work. Unset ⇒ nothing runs. |

### Git panel

| Field | Type | Notes |
| --- | --- | --- |
| `enabled` | bool | Defaults to `true`. Set to `false` to hide the panel. |

The [git panel](03-usage.md#the-git-panel) is built in and shown automatically whenever the
directory is a git repository. There is no command, width, or title to configure — its width
follows the left sidebar. While enabled, Git repositories with a remote are quietly fetched every
five minutes in the background; repositories without a remote are never fetched. The only knob is
turning the panel (and its background fetch) off:

```yaml
git-panel:
  enabled: false
```

### Worktrees

| Field | Type | Notes |
| --- | --- | --- |
| `copy` | list of paths | Gitignored things a new checkout needs. Files are copied, directories symlinked, missing entries skipped. A bare name is taken at every depth; a path is taken literally. Defaults to `.env`, `.env.local`, `mmux.local.yml`, `mmux.local.yaml`. An empty list copies nothing. |
| `setup` | string | Shell line run once in a new worktree. Appears as an ordinary terminal row, so you can watch it. |
| `reap` | duration | How long a **finished** worktree idles before it's cleared away: `30m` (default), `2h`, `90s`, a bare number of minutes, or `off`. |

[Worktrees](03-usage.md#worktrees) work with no configuration at all — this block only covers what
git can't carry across on its own:

```yaml
worktrees:
  copy: [.env, .env.local, node_modules]   # files copied, directories symlinked
  setup: pnpm install
  reap: 30m                                # or `off` to keep them until you say
```

Paths in `copy` are relative to the project and may not escape it (a `..` entry is ignored). A
directory is symlinked rather than copied, so `node_modules` costs nothing — but note that the two
checkouts then genuinely share it, which is wrong for a branch that changes dependencies. Copy
those, or leave them to `setup`.

**Bare names are taken at every depth.** `.env` means *every* `.env` in the project, each landing
in the same place in the new checkout — so a monorepo's `apps/web/.env` and `packages/db/.env` come
across along with the root one, which is the difference between a worktree that runs and one that
only builds at the top level. The search honours `.gitignore` and skips hidden directories, so
`node_modules`, `target` and `dist` are never crawled, and it stops six levels down. An entry with
a path in it (`apps/web/.env`) means exactly that path and nothing else — use one when the sweep
brings more than you want. Note the same rule applies to a bare `node_modules`: it links every
nested one, so spell out the path if you only meant the root.

`reap` only removes a checkout whose contents already live somewhere else. **All** of these must
hold: nothing running in the worktree (no live agent, terminal, or process — a crashed agent's red
row or a finished process doesn't count), a clean working tree, and
every commit either merged into its base branch or pushed to its upstream. A branch with work that
exists nowhere else is never touched, and an unmerged branch survives even when its checkout is
removed. The one thing a reaped checkout doesn't preserve is edits to *gitignored* files made
inside it (a tweaked `.env`) — git reports nothing about them, so mmux can't either. Set `reap:
off` if that matters to you.

An unparseable value (`reap: soon`) is treated as `off`: a typo must never turn into surprise
deletions.

### Closing Idle Agents

An agent that has done nothing for `close-idle-agents` (default **36 hours**) is closed
automatically — but only when its project is a git repository with a **clean working tree**
(nothing modified, staged, or untracked). With nothing uncommitted, whatever the agent did is
already in history, so closing it costs only the row; the conversation itself stays in the tool's
own history (`claude --resume`, `codex resume`, …). The footer says what went.

"Idle" means not working *and* not sent anything: the clock restarts whenever the agent works or
receives input. It survives a quit-and-reopen or a restart-to-update (the time mmux was closed
counts as idle too), but not a crash. An agent is never closed while it's working, while it's the
row you have selected, or while its project has changes — and a directory that isn't a git repo
never qualifies. Terminals and processes are never touched.

In a [worktree](#worktrees) the setting is read from the project it was cut from, like `reap`.
As with `reap`, an unparseable value (`close-idle-agents: soon`) is treated as `off`.

```yaml
close-idle-agents: 3d      # or `off` to keep agents until you close them
```

### Notifications

See [Notifications](05-notifications.md) for the full reference. Defaults are sensible (on,
`osc9`, unfocused-only, 5-second throttle), so most configs omit this block entirely.

### Auto-update

| Field | Type | Notes |
| --- | --- | --- |
| `enabled` | bool | Defaults to `true`. Set to `false` to turn background self-update off. |

See [Auto-Update](#auto-update) for how it behaves. The block only exists to turn it off:

```yaml
auto-update:
  enabled: false
```

### Control

| Field | Type | Notes |
| --- | --- | --- |
| `enabled` | bool | Defaults to `true`. `false` stops the session serving its control socket, so [`mmux ls`/`send`/`new`/…](03-usage.md#controlling-mmux-from-scripts--agents) can't reach it. |
| `from-panes` | bool | Defaults to `true`. `false` refuses requests from programs running inside this session's own panes (they identify themselves via `MMUX_SESSION`); callers outside still work. It also drops the [note detected agents get](03-usage.md#controlling-mmux-from-scripts--agents) telling them they run in mmux. |
| `direct` | bool | Defaults to `true`: Codex, Claude Code and Grok agents are launched with a [direct connection](03-usage.md#direct-connections) behind their TUI. `false` launches them plain, driven the way every other agent is — typed into and read off the screen. |

Read from the launch directory's config (the manifest's, for a workspace). `enabled` is read when
the session opens, so turning the socket on or off applies on the next open, not on `R`;
`from-panes` is checked per request and follows `R` (for the agent note: from the next agent launch
or restart). `direct` follows `R` too, from each agent's next launch or restart; Claude's and Grok's
connections report over the control socket, so `enabled: false` leaves only Codex's. With `enabled: false` agents get no note either. `from-panes: false` keeps agents from driving mmux by
habit; it is not a security boundary, since a program that clears its environment gets past it. The
socket itself (`~/.mmux/run/`, owner-only) is reachable by anything running as you — an agent
sandbox that must not start unsandboxed agents through mmux should deny that directory.

```yaml
control:
  enabled: true
  from-panes: false
  direct: true
```

## Auto-Update

When mmux was installed a way it can update — via the [install script](02-installation.md#install-script-recommended),
[Homebrew](02-installation.md#homebrew-macos), or [npm](02-installation.md#npm) — it keeps an eye
out for new releases in the background. Three behaviors, depending on how it was installed:

**On startup, and every 6 hours** thereafter (sessions can run for days), it checks for a newer
release. The timer runs from each session's startup, so independent sessions stagger their checks.
The version check follows the GitHub [`releases/latest`](https://github.com/marvinvr/mmux/releases/latest)
redirect — a single lightweight request, no API token. It first cheaply notices if a **sibling mmux
session already upgraded** the on-disk binary and skips straight to offering the restart.

- **Script-installed binaries update themselves silently.** When a newer version exists, mmux
  downloads the release tarball and swaps the binary in place (its own file is user-writable), then
  shows a quiet `↻ restart to update` badge in the bottom-right. Nothing you're running is
  disturbed.
- **Homebrew installs ask first.** mmux can't swap a brew-managed binary out from under brew, so it
  shows an `↻ update available` badge instead. Press **`U`** (or click it) and confirm, and mmux runs
  `brew upgrade mmux` for you in the background; once it's done, the badge becomes `↻ restart to
  update`. (If you run `brew upgrade mmux` yourself in another terminal, mmux notices and offers the
  restart too.)
- **npm installs only notify.** The binary belongs to npm, so mmux never replaces it. It shows
  `↻ update available`; pressing **`U`** (or clicking it) tells you to run `npm update -g mmux-cli` and
  re-checks — once you've run it, the badge becomes `↻ restart to update`.

Either way:

- **Applying is never automatic.** Press **`U`** (in the sidebar) or click the badge to restart **in
  place** onto the new version — no need to quit and relaunch. A long task is yours to interrupt when
  convenient.
- **To check or apply on demand,** open the [About card](03-usage.md#the-about-card) with **`?`**: it
  shows the running version and the live update status, with `c` to check now and `u` to apply.
- **The restart brings your work back.** Replacing the running process ends the live panes, but the
  new one restores them the same way reopening a directory does — Claude/Codex/Pi/Grok agents resume
  their conversation (or start a new one if it was never written), terminals reopen where you left
  them — so applying an update doesn't cost you your
  place. See [Session restore](03-usage.md#detaching-reattaching-and-the-attach-picker).

It is **inert** for unmanaged installs — source builds (`cargo install`), binaries in a location you
can't write, and dev builds — with no badge and no network calls. Turn it off per-project or globally
with `auto-update: { enabled: false }`, or for a single run with the `MMUX_NO_UPDATE` environment
variable.

## Workspace Manifests

A workspace manifest is an `mmux.yaml` that bundles project directories into one persistent
session. The easiest setup is to enter a container directory — commonly the parent of the
projects — and run:

```sh
mmux init workspace
```

The inline picker discovers immediate subdirectories. Use `space` to include/exclude one, `J`/`K`
to arrange manifest order, `a` for all/none, and `Enter` to save. It writes the
workspace name and manifest while preserving unrelated settings and comments. You can also write
the equivalent YAML by hand:

```yaml
# ~/Development/Private/mmux.yaml
name: Private
workspace:
  folders:
    - mmux
    - otherproject
    - ../Work/api
```

The manifest directory is the workspace identity and tmux/restore-state key. It is **not itself a
project** unless `.` appears in `folders`. Its `name`, `notifications`, and `auto-update` settings
apply to the workspace session; agents, processes, and git settings come from the listed member
projects (plus the global config) as usual.

- Folders resolve relative to the manifest and load in listed order. In the live sidebar, projects
  with a running agent, a running process, or Git changes form a group above quiet projects; the
  selected project stays in that group until you select another project after its last such signal
  disappears. Selecting a quiet project does not promote it. Each group is sorted alphabetically by
  displayed project name, with manifest order breaking equal-name ties. Canonical path
  de-duplication removes repeats. Missing or unreadable members are skipped with a warning.
- Expansion is one level deep: a member that is itself a workspace manifest is loaded as a plain
  project with a warning. Workspaces never nest.
- There is **no limit** on how many load. If none are loadable, mmux warns and opens the manifest directory
  as an ordinary single-project session.
- Switch member projects with `[` and `]`, or click a project box. The git panel follows the active
  project, while every member's panel and panes stay alive in the background.
- Each member keeps normal process semantics, including `autostart`. Opening the same project both
  solo and inside a workspace can therefore start its autostart process twice (and cause port
  conflicts); avoid doing both at once.
- Pressing `R` reloads the manifest. Newly listed folders join the live sidebar with their agents,
  processes, git panel, and normal `autostart` behavior. Removed folders immediately leave mmux:
  their panes are killed, configured process teardowns run, and their restore entries are forgotten.
  This never touches the project's files or Git working tree, even when it is dirty. Reordering
  retained members still takes effect on the next fresh open; restore snapshots identify members by
  directory, so reordering cannot move a saved agent or terminal into the wrong project.
- The removed `linked-projects` key is ignored and produces a warning. There is no live
  `+ Link another project` browser; use the workspace manager instead.

### Managing a Workspace

- **From the terminal:** run `mmux init workspace` again in the manifest directory. Existing members
  start checked and keep their order; configured outside paths remain visible even when they are
  not immediate children, so saving never silently drops them. `mmux` and `git` tags are hints,
  not requirements.
- **Inside the TUI:** press `W` from the sidebar. This hotkey and its footer button appear only in
  a manifest workspace. Press `Ctrl+N` to edit the name; folder selection and ordering use the same
  keys as the terminal picker. Saving reloads safely: name changes appear immediately and new
  members append live with their normal autostarts and removals apply immediately. Ordering applies
  on reopen.

Both editors put a search bar above the folder list, the same one the
[`mmux attach` picker](03-usage.md#attaching-from-anywhere) uses: a parent directory full of
folders stays usable because plain typing fuzzy-filters the list by path. `↑`/`↓` move through the
matches, `Space` toggles the highlighted folder, `Backspace` trims the query, and `Esc` clears it
(cancelling on a second press). Because plain letters type, the shortcuts sit on chords:
`Ctrl+A` selects or clears every shown folder, and `Shift`/`Alt`/`Ctrl` + `↑`/`↓` moves a folder in
manifest order. Ordering needs an empty search, since a filtered list hides the neighbours a row
would move past. Searching only hides rows — it never changes what is selected or what gets
saved.

Both editors replace only the owned `name` line and `workspace:` block. If a private
`mmux.local.yml` already owns `workspace:`, that layer is edited so the saved choice is not hidden
by its override.

Plain `mmux init` marks and preselects the directory's current type. Choosing **Workspace** for a
project adds a manifest while preserving unrelated settings. Choosing **Project** for a workspace
asks for confirmation, removes only the manifest member list, and keeps unrelated settings and
comments.

Run `mmux` in the manifest directory to open or reattach its persistent session, just like any
ordinary project directory.

## Live Reload

Press `R` (or `Ctrl-b R`) — or run `mmux reload` from any shell, which is how an agent applies a
config it just edited — to re-read every loaded project's `mmux.yaml` and the global config
**without losing running panes**:

- newly added processes and agents appear;
- entries are matched **by name**, and an edited definition (`cmd`, `args`, `cwd`, `env`) of a
  same-named entry is always taken over:
  - a **process** that's **running** is restarted onto the new command right away (a stopped one
    just picks it up on its next start);
  - an **agent** launcher's instances (`Claude #1`, …) take it too — a stopped one immediately, a
    **running** one on its next restart (`r`, or a reopen), since restarting it under you would cut
    its turn short. Until then its row shows a dim `↻` before its title;
- a process whose definition you removed keeps running as an "orphan" rather than being killed;
- the git panel is gained or lost if the directory's repo status changed;
- in a manifest workspace, newly listed folders are appended live with their normal project and
  `autostart` behavior, while removed folders and their live panes are dropped;
- a one-line footer flash summarizes what changed (added / removed / updated / restarted /
  agents waiting for their next restart / orphaned / unreadable) — `no changes` means the files
  really matched what was already live. `mmux reload` prints that line too, and fails with each unreadable config's parse
  error.

Reload refreshes every retained project in place and reconciles workspace additions/removals.
Removing a member kills its mmux panes and forgets its restore state without inspecting or changing
its Git worktree. Manifest reordering still needs a reopen.

## Adding a Process From the TUI

You don't have to hand-edit YAML to manage processes. The `+ New Process` launcher opens a
[guided form](03-usage.md#adding-editing-and-deleting-a-process) that appends the entry to your
`mmux.yaml`, preserving the file's existing comments and layout, then reloads. If there's no
`mmux.yaml` yet (or it's empty), the first add writes a fully documented file — the same header,
`mmux docs` pointer, and commented example sections `mmux init` produces — rather than a bare
`processes:` block. The same form
**edits** an existing process (`e`), splicing the change back into its entry, and `D` **deletes**
one (with a confirmation) — both comment-preserving, both followed by a reload. (The form can't set
`env`, though — that still needs a hand edit.)
