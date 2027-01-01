# mmux

![mmux](assets/mmux.png)

<img src="assets/logo.png" alt="mmux logo" width="72" align="right">

**Persistent terminals for your AI coding agents**

**[mmux.org](https://mmux.org)**

A terminal multiplexer in a single Rust binary. Type `mmux` in a project and you
get a TUI: a left sidebar of **Agents** (Claude, Codex, … you spawn on demand), **Terminals**,
and **Processes** (dev servers, scripts you start/stop and watch), a main pane showing the
focused program, and a built-in **git panel** on the right.

The whole thing runs inside an invisible, per-directory **tmux session**, so:

- there is exactly **one** mmux per directory, and
- it keeps running after you close the terminal or drop SSH — run `mmux` again, or `mmux attach`
  from anywhere, to rejoin.

Even after you **quit** (or a crash, or a restart-to-update), reopening a directory **restores your
session** — Claude/Codex/Pi/Grok agents resume their conversation (or start a new one if they
were closed before the first message) and terminals reopen where you left them.

When an agent goes idle — finished, or waiting on you — its sidebar row lights up **green**. And
when a program rings the bell or emits a notification escape (e.g. Claude Code announcing it's
done), mmux raises a native desktop notification — even over SSH.

## Install

macOS (Apple Silicon) & Linux (arm64 & x86_64):

```sh
curl -fsSL https://mmux.org/install.sh | sh
```

On macOS you can use Homebrew instead (`brew install marvinvr/mmux/mmux`), or build from source
with [Rust](https://rustup.rs) (`cargo install --path .`). It's also on npm (`npm install -g mmux-cli`,
same prebuilt binaries; update with `npm update -g mmux-cli`).

mmux needs **tmux** on your `PATH` (Homebrew installs it for you). The git panel uses `git`; the
`Ctrl+P` file picker opens files in your `$EDITOR`. See [Installation](docs/02-installation.md)
for prebuilt binaries and the macOS code-signing note.

A script-installed binary **keeps itself up to date**: it checks in the background on startup and
every 6 hours, downloads new releases automatically, and shows a quiet `↻ restart to update`
badge — press `U` (or click it) to restart in place (your session is restored, as above). A
Homebrew install notifies you and applies the upgrade with one confirmation. See
[Auto-Update](docs/04-configuration.md#auto-update).

## Quick Start

```sh
cd ~/some/project
mmux init      # choose project or workspace setup
mmux           # open / reattach

mmux a         # `mmux attach`: pick a workspace, active project, or past project
```

In the TUI: `↑`/`↓` move · `Enter` opens a `+ New …` row or jumps into a session · `s`/`x`/`r`
start/close/restart · `Tab` focuses the git panel (`c` commits with an AI-suggested message; `S`
schedules a commit) · `Ctrl+P` opens the file picker · `d` detaches
· `q` quits. In a focused pane, `Ctrl-b h` returns to the sidebar. The full key reference is in
[Usage](docs/03-usage.md).

## Configure

Two layers, merged at launch — a global `~/.mmux/config.yaml` with each project's `mmux.yaml` on
top:

```yaml
# ~/.mmux/config.yaml — your agents, everywhere
agents:
  - name: Claude
    cmd: claude
    args: ["--dangerously-skip-permissions"]
    description: everyday coding   # optional; shown by the CLI (`mmux ls`) so agents pick the right one
```

```yaml
# ./mmux.yaml — this project's bits
name: my-project
processes:
  - name: Dev server
    cmd: npm
    args: ["run", "dev"]
    autostart: false
    # stop: docker compose down   # optional: run in cwd when stopped or on quit
```

A private, git-ignored `./mmux.local.yml` can **deep-override** the project file — overriding just
the keys it names (down to a single nested field) and leaving the rest intact.

To bundle several projects, run `mmux init workspace` in their parent directory. It offers the
subdirectories as an ordered checkbox list and writes a manifest like this:

```yaml
name: Private
workspace:
  folders: [mmux, otherproject]
```

The projects share one sidebar; switch between them with `[` and `]` or by clicking their boxes.
Inside that workspace, press `W` in the sidebar to reopen the same manager.

## Worktrees

Press `w` (in the sidebar or the git panel) and a git worktree opens as **another project box** in
the same session — its own agents, terminals, processes and git panel — so whatever you start from
that box runs in that checkout, and "which one am I in?" stops being a question. The name prompt
comes pre-filled with a throwaway two-word branch name, so ⏎ is the whole interaction.

Only one checkout of a repository runs a given process at a time: start your dev server in a
worktree and mmux stops it in the checkout that had it first, so every branch reuses the same
ports. Nothing moves until you start it. `M` merges back into the
branch it came from and clears the checkout away. Finished worktrees — merged or pushed, clean, and
idle — tidy themselves up. See [Worktrees](docs/03-usage.md#worktrees).

`mmux check` prints the effective merged config; `mmux docs` prints a self-contained setup guide.
See [Configuration](docs/04-configuration.md) for the full schema, the merge rules,
[local overrides](docs/04-configuration.md#local-overrides--mmuxlocalyml), and
[workspace manifests](docs/04-configuration.md#workspace-manifests) (several projects in one
sidebar).

## Let Agents Drive mmux

Every running mmux can be driven from the command line, so an agent (inside mmux or anywhere else)
can check on its siblings, read a dev server's logs, restart a process, hand a prompt to another
agent and read the reply, or cut a worktree with its own agent — all visible in your sidebar:

```sh
mmux ls                          # projects + sessions: id, kind, name, state
mmux read "Dev server" -n 80     # the last 80 lines of its output
mmux ask "why is CI red?"        # new agent → wait → print its reply
mmux wait s14 --last             # wait, then print the reply (exit 3 if it asks)
mmux steer s14 "keep the old API"  # add to the turn it is running · mmux interrupt s14 stops it
mmux start "TestFlight" --wait --tail 40 -t 1h -C ~/project  # run a script and await its exit
```

Codex, Claude Code and Grok agents are driven through a **direct connection** behind their TUI
(Codex's app-server, Claude's and Grok's hooks), so `send` reports whether the prompt was accepted,
`wait` ends when the turn really ends, and permission questions arrive with their real options —
see [Direct Connections](docs/03-usage.md#direct-connections). Every other agent is read off its
screen, as before.

Commands find the mmux for the current directory. Outside every running session they use the only
running mmux; with more than one, pass `-C <dir>`.

To teach your agent the whole CLI, paste this to it:

```text
Install the mmux skill: fetch https://raw.githubusercontent.com/marvinvr/mmux/main/skills/mmux/SKILL.md and save it to ~/.claude/skills/mmux/SKILL.md
```

Or from a shell:

```sh
mkdir -p ~/.claude/skills/mmux && curl -fsSL -o ~/.claude/skills/mmux/SKILL.md https://raw.githubusercontent.com/marvinvr/mmux/main/skills/mmux/SKILL.md
```

See [Controlling mmux from Scripts & Agents](docs/03-usage.md#controlling-mmux-from-scripts--agents).

## Documentation

The canonical docs live in **[`docs/`](docs/)**:

- [Overview](docs/00-overview.md) · [Quick Start](docs/01-quick-start.md) ·
  [Installation](docs/02-installation.md)
- [Usage](docs/03-usage.md) — the interface, every keybinding, the git panel, the mouse
- [Configuration](docs/04-configuration.md) · [Notifications](docs/05-notifications.md)
- [Architecture](docs/06-architecture.md) · [Module Map](docs/07-module-map.md) ·
  [Contributing](docs/08-contributing.md)

Working on the codebase? Start with [`AGENTS.md`](AGENTS.md).

## License

GPLv3-or-later — see [LICENSE](LICENSE). Copyright © 2026 Marvin von Rappard.

By [@marvinvr](https://marvinvr.ch)
