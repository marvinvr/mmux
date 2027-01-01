# Contributing

How to build, test, and extend mmux — and how to keep this documentation honest.

## Build & Check

```sh
cargo fmt              # required before every commit
cargo build            # primary check while iterating
cargo build --release  # optimized binary at target/release/mmux
cargo test             # unit tests
mmux check             # validate the effective (global + project) config, no TUI
```

> **Don't run the TUI in a headless / non-TTY shell.** It needs a real terminal ("Device not
> configured" otherwise). Verify changes with `cargo build` + `cargo test` + `mmux check`, and
> let the maintainer drive the interactive TUI and report back.

### macOS install gotcha

A freshly `cp`'d ad-hoc-signed binary gets `SIGKILL` ("Killed: 9", exit 137) on first exec. Fix
it with `codesign --force --sign - <path>` after copying, or use `cargo install --path .` (which
handles it). See [Installation](02-installation.md#from-source).

## Conventions

- **One inherent `impl App`, split across files.** `app/mod.rs` defines the struct; `nav.rs`,
  `lifecycle.rs`, `input.rs`, `overlay.rs`, `app/git.rs`, `view/*` each add `impl App { … }`. Methods called
  from a sibling module must be `pub(crate)`; struct fields stay private (descendant modules see
  them). Put a new method in the file that matches its concern, not in `mod.rs`.
- **Keep the unified Session model unified.** Agents, terminals, and processes share one
  `Vec<Session>` and one `spawn`/`stop`/`kill` lifecycle, tagged by `Kind`. Do **not** add
  per-kind collections or per-kind lifecycle methods — that triplication was deliberately removed.
  The git panel is **not** a `Session`; it's `Project.git: Option<GitPanel>`.
- **Refactors are behaviour-preserving.** This codebase has been restructured deliberately; match
  existing behaviour unless a change is the explicit point.
- **Clickable areas go through `Regions`.** Write the rect during render, read it in `on_mouse`.
  `Regions` is reset every frame — there is no cross-frame persistence.
- **vt100 is 0.16, via `tui_term`.** Title/bell/OSCs arrive through the `Callbacks` trait
  (`pane.rs`), not `Screen` methods. Import from `tui_term::vt100` so versions can't skew — never
  add a direct `vt100` dependency. `Cargo.toml` temporarily patches it to the exact upstream-PR
  commit that retains rows displaced by top-aligned scroll regions; remove the override once that
  fix ships in the selected 0.16 release.
- **ratatui 0.30 / crossterm 0.29** via the `crossterm_0_29` feature. Always use
  `ratatui::crossterm::*`, never a standalone crossterm dep.
- **No logging crate.** There is no `log`/`tracing`. Errors surface as `Session.error` strings
  shown in the pane/sidebar, or the footer `flash`.
- **Comments explain *why*.** Match the existing density and tone — they capture load-bearing
  rationale (e.g. the cursor double-invert note in `view/pane.rs`, the OSC-9 ConEmu-progress
  guard in `pane.rs`).
- **Run `cargo fmt` before every commit.** The repository uses the standard Cargo formatter for
  all Rust sources.
- **No co-author trailer** on commits in this repo.

## Tests

`cargo test` covers the pure, easily-isolated pieces: `keymap::encode_key`, the `input.rs`
event-boundary repair plus cell/selection geometry (`cell_at`, `Selection::ordered`), the
`pane.rs` mouse-sequence encoding, notification latch and top-aligned-scroll-region history
regression, the `prompt.rs` menu/`[y/n]` detection and answer planning,
the `session.rs` relative executable spawning across effective project/cwd variants and live busy-control detection,
`control.rs` queued-request expiry, late replies after a timeout, and which live session `locate` picks,
`ctl.rs` process completion/mapping plus polling over a mock control socket,
`tests/control_outcome.rs` CLI exit codes/JSON against a fixture socket (no TUI), including `wait --last`,
`tests/locate.rs` instance discovery against fixture sockets,
the `link/` adapters — `ws.rs` framing against a fixture server, `codex.rs` thread discovery, turns,
approvals and failures against a scripted app-server socket, `hooks.rs` event mapping, the waiting
permission hook and the inert Grok file, `mod.rs` delivery and question state — and
`tests/link_cli.rs` for `send`/`wait`/`hook` against fixture sockets,
the `picker.rs` fuzzy score, `notify.rs` escape formatting, the `config/` module (the
project-over-global `merge` precedence in `config/mod.rs` and the comment-preserving YAML splicer in
`config/yaml.rs`), `git::parse_change` porcelain parsing
plus the changed-files tree, `tmux::session_name` hashing, `agent.rs` session-id parsing,
`update.rs` version comparison + release-redirect parsing, and the `wizard.rs` YAML builders. The
interactive TUI is verified by hand by the maintainer — with the CI boot exception below;
the relative-command regression spawns only short fixture scripts in isolated PTYs.

## Continuous Integration

`.github/workflows/ci.yml` runs on every push to `main` and every PR, all jobs in parallel:

- **`lint`** — `shellcheck` + a shebang-aware syntax check over `ci/*.sh`, `web/install.sh`, and
  `.github/scripts/*.sh`. (`cargo fmt` is required before commits but is not currently enforced by
  this CI job; there is also no `clippy` gate.)
- **`test`** — `cargo test`.
- **`build+smoke`** — the reusable `.github/workflows/_build.yml`: builds the release binary for
  all three shipped targets, **each on its own native-arch runner** (macOS arm `macos-14`, Linux
  x86 `ubuntu-latest` / arm64 `ubuntu-24.04-arm`), then runs `ci/smoke.sh` on the
  binary it just built — relocated and (macOS) re-signed exactly as an install would, so the
  "does it actually execute on this platform" question is answered on every commit, not just at a
  tag. Linux targets are static musl builds (run on any distro regardless of glibc). Builds are
  stamped `MMUX_RELEASE=1` — the marker the self-updater checks (see `src/update.rs`).
- **`boot-test`** (non-blocking) — `ci/boot-test.sh` boots the real TUI under a pseudo-terminal
  (`mmux --inner` inside a throwaway tmux session). It fails on an observed panic, and **skips**
  (with diagnostics) if it can't drive a frame — some headless CI PTYs never report pane content
  back, so "no frame" isn't treated as a failure. Kept `continue-on-error` regardless; it's a
  signal, not a gate. It renders fully when run locally.

`ci/smoke.sh <binary> <version>` is the shared smoke test reused everywhere: it exercises only the
non-TTY subcommands (`--version` must match, `--help`, `docs`, and `check` on a valid vs. invalid
config), which is enough to catch essentially every distribution break.

## Release

Releases are tag-driven, and **staged**: a tag is verified on real per-platform runners before it's
distributed, so a broken build never reaches users. Pushing a `v*` tag (e.g.
`git tag v0.1.4 && git push origin v0.1.4`) runs `.github/workflows/release.yml`:

1. **`build`** — the same reusable `_build.yml` (three native-arch builds + smoke), uploading the
   tarballs as artifacts.
2. **`publish-prerelease`** — attaches the tarballs + a `checksums.txt` and creates the GitHub
   Release as a **prerelease**. GitHub's `releases/latest` excludes prereleases, so install.sh, the
   in-app self-updater, and Homebrew all keep serving the previous version at this point.
3. **`verify`** (parallel, per platform) — installs the staged release the way a user would and
   smoke-tests it: `web/install.sh` pinned to the tag on each runner; on macOS, the Homebrew formula
   is rendered against the real asset URLs/shas and `brew install --formula`'d + `brew test`'d
   locally (proving it before it touches the tap); on Linux, `ci/verify-distros.sh` runs the
   installer inside Alpine (musl, no glibc), Ubuntu 20.04 (old glibc), Debian, and Fedora containers.
4. **`promote`** — only if every verify leg passed: flips the release to `latest` and pushes the
   `marvinvr/homebrew-mmux` tap formula bump (macOS binaries; Linux installs via the script, so the
   tap builds Linux from source). This is the single point where the new version becomes live.
5. **`npm`** — after `promote`, and only when the repo variable `NPM_PUBLISH` is `'true'`
   (otherwise the job shows as *skipped*, never failed): `scripts/npm-package.sh` repackages the
   same verified tarballs into `mmux-cli-darwin-arm64`, `mmux-cli-linux-x64`, `mmux-cli-linux-arm64` (binary
   + `os`/`cpu`) and the `mmux-cli` shim package (exact-version `optionalDependencies`), then publishes
   them platform-first via npm Trusted Publishing (`npm publish --provenance --access public`, GitHub
   OIDC — no token secret). Versions already on the registry are skipped, so re-running the job
   finishes a half-done publish. A failure here doesn't open an issue (the release is already live
   on every other channel) — re-run the job.
6. **`notify-failure`** — if build/publish/verify failed (so nothing was promoted), opens an issue
   assigned to the maintainer. Users are unaffected; fix forward with a new patch tag.

The formula render is shared by `.github/scripts/render-formula.sh` (used by both the verify job's
local test and `bump-formula.sh`'s tap push).

**Post-release safety net.** `.github/workflows/healthcheck.yml` runs weekly (and on demand),
re-installing the *current* `latest` via the LIVE `mmux.org/install.sh` and Homebrew tap across all
platforms + distro containers. If a live channel has rotted, it auto-invokes
`.github/workflows/yank.yml`, which demotes the release to a prerelease — so `releases/latest` (and
therefore install.sh + the self-updater) fall back to the last good version with no rebuild — and
reverts the tap. `yank.yml` can also be run manually (`workflow_dispatch`) against any tag.

`yank.yml` does **not** touch npm (npm versions can't be un-published after 72 h); to steer npm
users off a bad version, `npm deprecate mmux-cli@<version> "<reason>"` and publish a fixed patch.

### npm Publishing (one-time setup)

Nothing is published to npm until this is done:

1. **Reserve the four names** (all unscoped — no npm org needed): `mmux-cli`, `mmux-cli-darwin-arm64`,
   `mmux-cli-linux-x64`, `mmux-cli-linux-arm64`. Trusted Publishing can only be configured on a package
   that already exists, so publish a `0.0.0` placeholder of each once: `npm login`, then
   `scripts/npm-placeholders.sh` (skips any name that's already published).
2. **Configure a Trusted Publisher for each of the four packages** (package → Settings → Trusted
   Publisher → GitHub Actions): owner `marvinvr`, repository `mmux`, workflow `release.yml`, no
   environment. Optionally then set "require two-factor authentication and disallow tokens".
3. **Set the repo variable** `NPM_PUBLISH=true` (Settings → Secrets and variables → Actions →
   Variables). The next tag publishes.

Dry-run the packaging locally against any release's assets:

```sh
d="$(mktemp -d)"
gh release download v0.13.19 -D "$d/dist" -p '*.tar.gz'
scripts/npm-package.sh "$d/dist" 0.13.19 "$d/out"      # assemble + npm pack, no publish
npm install -g --prefix "$d/prefix" "$d/out/mmux-cli-0.13.19.tgz" "$d/out/mmux-cli-darwin-arm64-0.13.19.tgz"
"$d/prefix/bin/mmux" --version                          # pick the tarball for your platform
```

`mmux.yaml` also defines a "Build (all platforms)" process for producing `dist/` binaries
locally (macOS arm64 native + a static Linux musl build via `cargo-zigbuild`).

## Planned and Known Limits

- **A dialog mmux has not seen yet can still take a typed Enter.** `send`/`steer` to Claude and
  Grok check for an open dialog before the paste and again before the Enter, but the check reads
  mmux's copy of the screen; a dialog the tool draws in the milliseconds after it is not covered.
  Likewise a Codex message-question answered on its screen and through `mmux answer` within the
  same tick can start two turns. And Codex writes still run on the UI thread (bounded to 300 ms),
  with up to 300 ms more when a link is dropped while its server is alive.
- **Direct connections follow three moving targets.** The adapters in `src/link/` were verified
  live against Codex 0.178.0 (its app-server is labelled experimental), Claude Code 2.1.358 and
  Grok 1.0.122. Not covered by a live run: Codex's `request_user_input` questions and
  file-change approvals (fixture-tested only), Claude's `/clear` mid-turn and usage-limit pauses,
  Grok's `StopFailure`. Grok's permission and question dialogs, every start-up dialog, and menus
  no hook announces (Claude's plan approval) are still read off the screen. Re-run the live
  matrix in the PR that raises a supported version: send, steer, a background turn, a permission
  answered through `mmux answer` and one on screen, interrupt, `last`, resume after a restart,
  several agents of one tool, and the connection killed mid-turn — on a private tmux server
  (`TMUX_TMPDIR`), its own `HOME`, and for Grok a scratch `GROK_HOME` with `GROK_AUTH_PATH`.
- **Persistence covers detach/disconnect only.** tmux keeps the TUI alive across closing the
  terminal or dropping SSH, but a crash of the TUI process or a reboot still loses live panes. The
  planned v2 is a **daemon + thin client** split.
- **Stable selection (the natural next refactor).** Replace the positional `sel`/`build_nav()`
  with a selection-by-identity model in `nav.rs`. Sessions already carry a stable `Session::id`
  (the control socket addresses them by it, and its `keep_selection` re-finds the cursor by it);
  keying `Nav` on it would remove the rebuild-and-clamp dance. `nav.rs` is intentionally the
  single file that would change.
- **Copy is drag-select only.** A keyboard copy-mode is still future. (Note: over a program that
  tracks the mouse, the drag goes to *it* — hold Shift to drag-select for the clipboard instead.)
- **Agent activity combines protocol and live controls.** `OSC 9;4` progress state takes precedence
  over animated titles, while footer controls (`[stop]`, `esc to interrupt`, `Working (`) keep
  Grok/Codex busy even if progress has cleared or the title is static. Needing input outranks all: a
  menu or `[y/n]` prompt read off the screen, or a bell/notification OSC (9/777/99) no input has
  answered. Prompt detection is a heuristic over the screen text (`prompt.rs`), so a menu drawn
  without a cursor glyph or a selection hint isn't recognized — its notification still is. An
  unnumbered menu's options are found by column, so one whose label wraps onto a second line reads
  that line as another option.
- **Workspace manifests are flat and structural.** They do not nest, and there is no limit on how
  many member folders they load. `R` adds and removes folders live; removal kills that member's panes and compacts runtime
  project indices without touching its Git worktree. Reordering members needs a reopen. Restore
  snapshots carry both the legacy member index and the canonical member directory, so manifest
  reordering resolves safely.

- **Worktrees are discovered, not watched.** `git worktree list` is read on startup and on `R`, so
  one created in a shell appears on the next reload rather than immediately. There is no cap on projects: past
  what fits, the sidebar column is laid out at full height and scrolled (wheel, or by moving the
  cursor), so every project stays reachable.
- **Eviction is by process name within a family, with no opt-out.** Starting a process stops the
  same-named one in a sibling checkout; there is no way to declare a process port-free and let two
  checkouts run it. A process whose `stop:` teardown outlives its pane (a compose stack) is the
  case the drain exists for; a process that leaks children *without* declaring a `stop:` will keep
  its port and the new checkout's copy will fail to bind, exactly as a manual stop/start would.
  Every start must keep going through `start_session` — spawning a `Kind::Process` row directly
  is what would quietly break the invariant.
- **Reaping can't see gitignored edits.** A finished worktree is removed on the strength of `git
  status` plus merged/pushed state, so changes to gitignored files inside it (a tweaked `.env`)
  are invisible to the check and go with the checkout. `worktrees.reap: off` for repositories where
  that matters.

## Maintaining This Documentation

**This documentation is part of the codebase. Every contributor — human or AI agent — is expected
to keep it accurate and to fix errors the moment they spot one.** A wrong doc is worse than no
doc, and this tree drifted badly once already (it described a `lazygit` right panel long after it
became a native git panel). Don't let that happen again.

The rules:

- **`docs/*.md` is the canonical source of truth.** When you change behavior — keys, config
  fields, commands, the config schema, notifications, the git panel, layout, or any
  user-observable detail — update the relevant `docs/` page **in the same change**.
- **Keep these aligned:**
  - `docs/*.md` — the canonical, human- and agent-facing documentation.
  - `README.md` — a short overview, quick start, and links **only**; it points here.
  - `AGENTS.md` — orientation, this covenant, build/check, and project constraints. `CLAUDE.md`
    is a symlink to it.
  - the embedded `mmux docs` / `mmux --help` text in `src/cli.rs`, and the YAML the
    `mmux init` wizard writes in `src/wizard.rs` — these are documentation surfaces too. Keep them
    in step with the config schema.
- **When you touch the architecture**, update [Architecture](06-architecture.md) and the
  [Module Map](07-module-map.md): add new files to the map, correct any role that has changed, and
  record the *why* behind a non-obvious decision.
- **If you read something here that's wrong, fix it** — even if it's outside the change you came
  to make. Leave the tree more correct than you found it.

The goal is a codebase that stays easy to navigate, with every important decision written down,
clear, and current.
