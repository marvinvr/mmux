//! Command-line surface: argument dispatch and the non-TUI subcommands
//! (`init`, `agents`, `check`, `--help`, `--version`, and the control verbs in
//! [`crate::ctl`]). The actual work lives elsewhere — this module just decides which
//! entry point to run.

use crate::config::Config;
use anyhow::Result;
use std::path::PathBuf;

/// Parse `std::env::args()` and run the matching entry point. This is the whole
/// body of `main`.
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Control verbs come first: their free-form text (`mmux send s3 -- --version`) must
    // never be mistaken for mmux's own flags. `ctl` parses its own, `--` included, and
    // finds the verb behind leading flags (`mmux --json ls`).
    if crate::ctl::is_call(&args) {
        return crate::ctl::run(&args);
    }
    // What an agent's hooks run to report to the mmux they live in. Silent, and never
    // a failure: the agent's TUI would print it.
    if args.first().map(String::as_str) == Some("hook") {
        crate::link::hooks::run(&args[1..]);
        return Ok(());
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("mmux {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("init") {
        let kind = match args.get(1).map(String::as_str) {
            None => None,
            Some("project") => Some(crate::wizard::InitKind::Project),
            Some("workspace") => Some(crate::wizard::InitKind::Workspace),
            Some(other) => anyhow::bail!(
                "unknown init type `{other}`; use `mmux init`, `mmux init project`, or `mmux init workspace`"
            ),
        };
        return crate::wizard::run(&std::env::current_dir()?, kind);
    }
    // Manage just the built-in agent harnesses (global config) from the terminal — the
    // CLI twin of the in-TUI `a` popup. Distinct from `mmux a` (the attach alias).
    if matches!(
        args.first().map(String::as_str),
        Some("agents") | Some("agent")
    ) {
        return crate::wizard::run_agents();
    }
    if matches!(
        args.first().map(String::as_str),
        Some("workspace") | Some("workspaces")
    ) {
        eprintln!("`mmux workspace` is now `mmux init workspace`; opening workspace setup.");
        return crate::wizard::run(
            &std::env::current_dir()?,
            Some(crate::wizard::InitKind::Workspace),
        );
    }
    if args.first().map(String::as_str) == Some("check") {
        return check();
    }
    if matches!(args.first().map(String::as_str), Some("docs") | Some("doc")) {
        print_docs();
        return Ok(());
    }
    if matches!(args.first().map(String::as_str), Some("attach") | Some("a")) {
        return crate::tmux::attach_picker();
    }

    // The inner process runs the actual TUI. The outer process is the tmux
    // attach-or-create wrapper. We distinguish via the --inner flag / env var
    // that the wrapper sets when it spawns the tmux session.
    let inner = std::env::var("MMUX_INNER").is_ok() || args.iter().any(|a| a == "--inner");
    if inner {
        crate::tmux::adopt_outer_colour_env();
        let dir = std::env::var_os("MMUX_DIR")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(std::env::current_dir)?;
        let ws = Config::load_workspace(&dir)?;
        return crate::app::run(ws);
    }

    // A typo or unknown subcommand must not fall through to a launch: from an agent's
    // shell that quietly creates a session there (see `tmux::launch_in`).
    if let Some(arg) = args.first() {
        anyhow::bail!("unknown command `{arg}` — see `mmux --help`");
    }

    // Typed in one of this session's own panes (which no longer inherit `MMUX_INNER`),
    // a bare `mmux` would attach tmux to the very session it is drawn in — an endless
    // mirror. The pane's `MMUX_SOCKET` is named after that session, so compare.
    if let Some(own) = std::env::var_os("MMUX_SOCKET") {
        let here = crate::control::socket_path(&std::env::current_dir()?);
        if here.is_some_and(|h| h.as_os_str() == own) {
            anyhow::bail!("you are already inside this directory's mmux session");
        }
    }

    crate::tmux::launch()
}

/// Validate the effective workspace config in the current directory (a single
/// project, or a `workspace:` manifest's folders) without launching anything.
fn check() -> Result<()> {
    let dir = std::env::current_dir()?;
    let ws = Config::load_workspace(&dir)?;
    for w in &ws.warnings {
        println!("warning: {w}");
    }
    if ws.manifest {
        println!(
            "workspace {} ({}) — {} project(s)",
            ws.config.display_name(),
            ws.dir.display(),
            ws.projects.len()
        );
    }
    let multi = ws.manifest || ws.projects.len() > 1;
    for cfg in &ws.projects {
        if multi {
            println!("\nproject {} ({})", cfg.display_name(), cfg.dir.display());
        }
        println!(
            "ok: {} — {} agent(s), {} process(es)",
            cfg.display_name(),
            cfg.agents.len(),
            cfg.processes.len()
        );
        for a in &cfg.agents {
            let about = a
                .description
                .as_deref()
                .map(|d| format!("  — {}", crate::control::one_line(d)))
                .unwrap_or_default();
            println!("  agent   {:<16} {} {:?}{about}", a.name, a.cmd, a.args);
        }
        for p in &cfg.processes {
            let stop = p
                .stop
                .as_deref()
                .map(|s| format!(", stop: {s}"))
                .unwrap_or_default();
            println!(
                "  process {:<16} {} {:?}  (cwd: {}, autostart: {}{})",
                p.name,
                p.cmd,
                p.args,
                p.cwd.as_deref().unwrap_or("."),
                p.autostart,
                stop
            );
        }
        if cfg.git_panel_enabled() {
            println!("  git     panel");
        } else {
            println!("  git     panel disabled");
        }
        if !ws.manifest {
            print_notifications(cfg);
        }
    }
    if ws.manifest {
        println!("\nworkspace settings");
        print_notifications(&ws.config);
    }
    Ok(())
}

fn print_notifications(cfg: &Config) {
    let n = cfg.notifications.clone().unwrap_or_default();
    if n.enabled {
        println!(
            "  notify  {:?}  (unfocused-only: {}, throttle: {}s)",
            n.mechanism, n.only_when_unfocused, n.throttle_secs
        );
    } else {
        println!("  notify  disabled");
    }
}

fn print_help() {
    println!(
        r#"mmux — persistent multiplexer for AI agents & dev processes
https://mmux.org

USAGE:
    mmux            Open (or reattach to) the mmux session for the current directory
    mmux attach     Pick a workspace, active project, or past project (alias: mmux a)
    mmux init       Choose and set up a project or multi-project workspace
                    (`mmux init project|workspace` skips the first choice)
    mmux agents     Add/remove the built-in agent harnesses in your global config
    mmux check      Validate the effective config (global + project) and exit
    mmux docs       Explain what mmux is + how to write the config. If you (or an
                    AI agent) need setup instructions, run this — it prints them.
    mmux --help     Show this help

CONTROL (drive a running session from scripts/agents; add --json for JSON):
    mmux ls                     Projects and sessions with ids (s3), state, title
    mmux status|read <t>        A session's state + status line / its output
    mmux send <t> <text>        Type a prompt and press Enter  ·  mmux keys <t> C-c …
                                (Codex/Claude/Grok: reports accepted, queued or failed)
    mmux steer <t> <text>       Add to the turn an agent is running
    mmux interrupt <t>          Stop the turn an agent is running
    mmux answer <t> <2|yes|no|text>  Answer an agent's question/permission prompt or a
                                     blocking notice — `continue` presses its Enter (--text: type it)
    mmux new agent|terminal     Start one (-p project, template, --prompt, --cmd)
    mmux start|restart <t> [--wait]   Start/restart, optionally wait (-t, --tail N)
    mmux stop|close <t>         Stop a process / close an agent or terminal
    mmux wait <t> [--tail N] [--last]
                                Wait until done; --last prints the reply on success
                                (0 success, 4 failure; 2 timeout, 3 needs input)
    mmux last <t>               An agent's reply, from its transcript or screen
    mmux ask "<prompt>"         New agent (or --to <t>), wait, print its reply
    mmux worktree new|rm        Cut a worktree (+ --agent/--prompt) · remove one
    mmux reload                 Reload the config live, like R (after editing mmux.yaml)
    mmux commit [--in 1h]       Commit now or later (-m, --push/--merge) · cancel
                    <t> = s12 · "Claude #2" · project/name · self.
                    `mmux ls --help` explains every control command.

Each directory gets exactly one mmux session, kept alive inside tmux. Run `mmux`
again in the same directory to reattach to whatever was already running.

Config: mmux.yaml in the directory, layered on top of an optional global
~/.mmux/config.yaml (project values override the global ones). A private
mmux.local.yml deep-overrides the project file. See `mmux init`/`mmux docs`.
A `workspace:` block bundles project folders into one session (`[`/`]` switches
members).

KEYS (sidebar):  ↑/↓ move · [ ] switch project · p projects (phone) · Enter open · s start · x close · r restart · a agents · w workspace (manifests only) · R reload config · ? about · d detach · q quit
KEYS (terminal): keys go to the focused pane · Ctrl-b then h=back d=detach x=close c=native copy R=reload b=send Ctrl-b"#
    );
}

/// Print the self-contained "how mmux works + how to configure it" guide. This is
/// what `mmux docs` shows — written so a human or an AI agent can read it once and
/// know how to set up the project / global YAML without opening any other file.
fn print_docs() {
    println!(
        r##"mmux — persistent multiplexer for AI agents & dev processes
===========================================================================

Home & docs: https://mmux.org

WHAT IT IS
    Type `mmux` in a directory and you get a TUI: a left sidebar split into
    Agents (Claude, Codex, … you spawn on demand), Terminals, and Processes
    (servers, scripts, … you start/stop and watch), plus a built-in git panel
    shown automatically when the directory is a git repo. The whole TUI runs
    inside an invisible tmux session keyed to that directory, so there is exactly
    ONE mmux per directory and it keeps running after you close the terminal or
    drop SSH. Run `mmux` again to reattach.

    Agent rows show a subtitle (the terminal title the program sets, e.g. what
    Claude is doing) and turn green when the agent goes idle (i.e. needs you).

CONFIG: TWO LAYERS, MERGED
    mmux reads a GLOBAL config and a PROJECT config and merges them at launch:

      ~/.mmux/config.yaml   global defaults — your agents everywhere
      ./mmux.yaml           per-project — this directory's processes etc.
                            (./mmux.yml also accepted)

    Project values win. `agents` and `processes` merge BY NAME (a project entry
    with the same name replaces the global one; otherwise it's appended). `name`,
    `git-panel`, `notifications`, and `auto-update` are overridden whole if the
    project sets them.
    Relative `cwd`s always resolve against the PROJECT directory, so a global agent
    runs in whatever project you're in. Either file alone is enough; you don't need both.
    With neither file present, bare `mmux` opens the same project/workspace chooser
    as `mmux init`; an existing config opens directly.

PROJECT FILE — ./mmux.yaml
    Run `mmux init` and choose Project (`mmux init project` skips the choice), or
    write it yourself:

      # `name` is optional; defaults to the directory's name.
      name: my-project

      agents:
        - name: Claude                 # label shown in the sidebar
          cmd: claude                  # executable on your PATH
          args: ["--dangerously-skip-permissions"]
          # description: everyday coding   # optional, CLI-only: tells agents driving
          #                                 #   mmux which template is for what
          # cwd: .                      # optional, relative to the project directory
          # env: {{ KEY: value }}        # optional environment overrides

      processes:
        - name: Dev server
          cmd: npm
          args: ["run", "dev"]
          cwd: .                       # optional, relative to the project directory
          autostart: false             # start automatically when mmux opens?
          # stop: docker compose down  # optional shell line, run in the dir on stop/quit
          # env: {{ NODE_ENV: development }}

      # The git panel appears automatically when this dir is a git repo.
      # It needs no config; disable it with:
      # git-panel:
      #   enabled: false

LOCAL OVERRIDE — ./mmux.local.yml   (optional, project-only, usually git-ignored)
    A private per-developer file layered on top of ./mmux.yaml — for machine-specific
    tweaks (quiet notifications, a beta agent binary, a process only you run). Unlike
    the wholesale global→project merge, it is merged DEEPLY: nested maps merge key by
    key (a local `notifications: {{ enabled: false }}` keeps the project's mechanism),
    agents/processes merge by name (a same-named entry field-by-field, so you can
    override just one agent's args), and plain lists/scalars are replaced. There is no
    global counterpart. Layering order: global → project → local.

GLOBAL FILE — ~/.mmux/config.yaml
    Same schema. Put the things you want in EVERY project here — typically your
    agents — and keep per-project bits (processes, name) in the project file:

      agents:
        - name: Claude
          cmd: claude
          args: ["--dangerously-skip-permissions"]
        - name: Codex
          cmd: codex
          args: ["--dangerously-bypass-approvals-and-sandbox"]

    You don't have to hand-write this: `mmux init` offers the built-in harnesses
    (Claude, Codex, Pi, Gemini, Amp, opencode, Grok) as a multi-select, and pressing `a` in
    the sidebar opens the same picker any time — toggle harnesses on/off, press `m` to
    cycle a launch mode (normal -> auto -> danger), and it writes here and reloads. A
    green check marks the ones found on your PATH.

WORKSPACES — several projects in ONE session
    In a parent folder that holds several projects, run `mmux init workspace`. Its
    checkbox picker discovers immediate subdirectories: space includes/excludes,
    J/K sets manifest order, `a` selects all/none, and Enter saves. You
    can also write the resulting `workspace:` block by hand. Running `mmux` there
    opens ONE sidebar with every listed folder as its own group; switch between
    them with [ and ]; the git panel follows whichever project you're on. In phone
    mode the drawer shows only the active folder; `p` opens the all-project status
    switcher.

      # in ~/Development/Private/mmux.yaml
      name: Private
      workspace:
        folders:
          - mmux             # relative to this file; `.` includes this directory
          - otherproject

    Folders load ONE level deep (a member that is itself a workspace loads as a
    plain project) and de-duplicated by path, with no limit. Each member keeps its normal
    process behavior, including `autostart`; avoid opening the same autostarting
    project both solo and in a workspace. `R` reload adds and removes listed folders
    live (removal kills their mmux panes but never touches Git files); reordering
    takes effect on the next open. `workspace:` is
    project-layer only; putting it in ~/.mmux/config.yaml has no effect. `mmux check`
    validates every listed member.
    Inside a manifest workspace, press `W` in the sidebar to reopen the manager;
    `n` edits its name. Saving adds and removes members live; removed members' panes
    are killed. Ordering applies when the workspace is reopened.

GIT COMMITS — generated now or scheduled
    In the git panel, `c` opens the commit field and asks an installed Claude
    (`haiku`) or Codex (`gpt-5.6-luna`) CLI for a one-line message. Typing or
    pasting cancels generation. Submit the empty field to commit when the message
    arrives; ^P also pushes. The CLI gets capped diff context (40 files, 12 KiB
    each, 64 KiB total), runs read-only, and is optional.

    `S` schedules 15m / 30m / 1h / 2h / 3h / 6h / 8h / 10h ahead. Arrows select;
    Enter stages all, commits and pushes; c commits only; m in a worktree commits
    and merges into its remembered base. Reopen `S` and press x to cancel. Timers
    keep running while detached and clear when mmux quits or restarts.
    Scripts and agents: `mmux commit [-m …] [--push|--merge] [--in 1h]`.

WORKTREES — a branch as its own project box
    Press `w` (in the sidebar or the git panel) to cut a git worktree. It opens
    as another project box in the same session — indented under the project it
    came from, titled `branch`, with its own agents, terminals, processes and git
    panel. So anything you start from that box runs in THAT checkout; there is
    nothing to remember.

    The name prompt opens pre-filled with a generated two-word name
    (smug-toaster, noble-parsnip) — worktree branches are throwaway, so ^R just
    suggests another and Enter accepts. The box shows its latest commit subject
    underneath, which is what tells you what it's for. On an existing branch in the
    Branches box, `w` offers that branch instead (checking it out).

    Checkouts live in ~/.mmux/worktrees/, never inside the repo — nothing to
    gitignore. mmux copies over the gitignored files a checkout needs (.env and
    friends, at every depth — a monorepo gets each package's) and can run a
    one-time setup command as a terminal you can watch:

      worktrees:
        copy: [.env, node_modules]   # files copied, directories symlinked
        setup: pnpm install
        reap: 30m                    # or `off`

    ONE DEV STACK. Only one checkout of a repo runs a given process at a time,
    and starting it is what moves it: press `s` on Dev in a worktree and mmux
    stops Dev in the checkout that had it (teardown command included, and it
    waits for that), then starts yours. Same ports everywhere, so localhost:3000
    is always the branch you last started it in. Nothing moves on its own —
    navigating the sidebar touches no running process, and agents and terminals
    are never affected.

    FINISHING. `M` merges into the branch it came from (mmux remembered which)
    and offers to clear the checkout away too: y merges and removes, m merges
    only. `P` pushes as usual. `X` (in the sidebar or the git panel) removes on
    demand, telling you exactly what it would cost. And a worktree that is
    FINISHED — nothing running, clean tree, every commit merged or pushed — is
    cleared away after 30 minutes idle. Only the checkout goes, and only when its
    contents already live somewhere else; a branch with unpushed, unmerged work
    is never touched.

CONTROL — drive a running session from scripts and agents
    Every running mmux serves a private socket (~/.mmux/run/), so any program —
    an agent inside mmux or a script anywhere — can see and drive it. Commands
    find the session for the current directory (project, workspace member, or
    worktree) or the one they run inside. Outside every running session, the
    only running mmux is used; with several, pass -C <dir>. -C also selects a
    directory's own session, and stands in for the current directory when a
    bare name or `new` picks a project. --json prints JSON. Sessions are
    addressed by id (s12), name ("Claude #2"), project/name, or `self`:

      mmux ls                        # projects + sessions: id, kind, name, state
      mmux status s12                # state, title, last lines of its screen
      mmux read "Dev server" -n 80   # the last 80 lines of its output
      mmux new agent claude          # start an agent (-p project) -> prints its id
      mmux send s12 "fix the failing test"   # type a prompt + Enter (`-` = stdin)
      mmux steer s12 "keep the old API"      # add to the turn it is running
      mmux interrupt s12             # stop the turn it is running
      mmux keys s12 Escape           # press keys: Enter C-c Up Tab …
      mmux answer s12 2              # pick option 2 of its question/permission
                                     #   prompt (yes/no/option text work too;
                                     #   `continue` presses a blocking notice's
                                     #   Enter)
      mmux start|stop|restart "Dev server"   # stop on an agent/terminal = close
      mmux close s12 [--force]       # close an agent/terminal (busy ⇒ --force)
      mmux wait s12                  # block until the agent has finished working
                                     #   (background agents/shells included; exit 3
                                     #   if it needs input instead)
      mmux wait s12 --last           # on success, also print the reply `mmux last`
                                     #   would. Exit 3 still prints only the question
      mmux start "TestFlight" --wait --tail 40 -t 1h -C ~/project
                                     # wait for the script's exit and final output
      mmux wait "TestFlight" --tail 40  # a process always waits until it exits
      mmux last s12                  # its last reply (from its transcript)
      mmux ask "why is CI red?"      # new agent -> wait -> print its reply; the
                                     #   agent stays in the sidebar (--close drops it,
                                     #   --to s12 asks an existing one, -t timeout)
      mmux worktree new fix-auth --prompt "…"   # worktree + an agent in it
      mmux worktree rm fix-auth [--force]       # like X (dirty/busy ⇒ --force)
      mmux commit -m "fix login" --push         # like c (+^P); no -m ⇒ generated
      mmux commit --in 2h --push                # like S; `mmux commit cancel`
      mmux reload                    # like R: apply an edited mmux.yaml live

    An agent's state is `working` when its sidebar row spins or, for Claude,
    while background work it started (sub-agents, shells, monitors) still runs —
    it'll wake up when that finishes: `working (background: 2 agents, 1 shell)`,
    JSON `background`. `needs-input` (a yellow `?`) when it waits on a question,
    a permission prompt, an optionless notice that blocks on Enter, or a
    notification it raised — until input reaches it —
    and `idle` otherwise. `wait`/`ask` treat an agent as done once it stops
    working on what it was sent and has no background work left (--no-background:
    at its idle prompt), and stop with exit 3 and the question, its choices and
    the screen when it needs input; `mmux answer` picks a choice (`continue`
    presses a blocking notice's Enter). `new agent --prompt "…"` starts one with a first prompt.
    Persistent footer indicators ([stop], esc to interrupt, Working (...)) keep
    Grok/Codex working during long tool calls and intermediate commentary.
    Processes always wait for exit and drained output, even with --idle. The
    child's actual exit status is printed (JSON: data.exit_code); mmux exits 0
    for child success, 4 for child failure, 2 for timeout, or 1 for an error
    (not started, removed, can't connect). --tail N adds the final N output lines
    (0 = all, JSON: data.output). start/restart --wait use the same rules and
    flags. A timeout leaves the process running. Waits default to 10 minutes.
    A control request without a definitive reply exits 5 (JSON: outcome_unknown:
    true). The UI may be busy or paused; the request may still be applied. Check
    `mmux ls` (with the same -C, if used) before retrying a mutation.
    Programs in mmux panes get MMUX_SOCKET, MMUX_SESSION (their own id),
    MMUX_PROJECT and MMUX_DEPTH; `mmux new` refuses at depth 3. Detected agents
    (Claude/Codex/Pi/Grok) get a short note appended to their system prompt
    saying they run in mmux, what this CLI can do for them (agents, worktrees,
    merging back) and, in a worktree, its branch and base (left out when enabled or
    from-panes is false). Actions never move your cursor — each shows a `ctl:` note in
    the footer. Opt out:

      control:
        enabled: true      # serve the socket at all
        from-panes: true   # false: only callers OUTSIDE this session's panes
        direct: true       # false: no direct connections (below)

    Codex, Claude Code and Grok agents get a direct connection behind their TUI:
    a private `codex app-server` per Codex agent; hooks for Claude (added per
    launch with --settings) and Grok (one file, ~/.grok/hooks/mmux.json, inert
    outside mmux), which run `mmux hook`. Their working/asking/done state and
    reply then come from the tool, not its screen: `send` reports accepted,
    queued, failed (exit 1) or unconfirmed (exit 5); `wait` ends with the turn
    (and its background work); Codex approvals and Claude permission requests
    arrive with their real choices and `answer` replies over the connection —
    mmux itself never approves anything: a prompt is not typed into an agent
    that is asking a question (answer it first), and a ~/.grok/hooks/mmux.json
    mmux did not write is left alone. A connection that breaks is shown on
    the row and fails `send`/`wait` rather than falling back to the screen;
    `mmux restart <t>` reconnects. Other agents, start-up dialogs and Grok's
    permission dialogs are read off the screen as before.

FIELD REFERENCE
    top level   name (str, optional) · agents[] · processes[] · git-panel (optional)
                · notifications (optional) · auto-update (optional) · worktrees (optional)
                · control (optional — see CONTROL)
                · workspace (optional manifest with folders[] — see WORKSPACES)
    agent       name* · cmd* · args[] · cwd · env{{}} · description (CLI-only: shown by
                `mmux ls`/`status`/`check` and `new agent` errors, never in the TUI)
    process     name* · cmd* · args[] · cwd · env{{}} · autostart (bool)
                · stop (shell line run in the dir when stopped/quit, not on restart)
    git-panel   enabled (bool, default true; the panel is automatic for git repos)
    worktrees   copy[] (paths a new checkout needs; files copied, dirs symlinked, a
                bare name taken at every depth — default .env, .env.local,
                mmux.local.yml/.yaml) · setup (shell line run
                once in a new checkout) · reap (how long a finished worktree idles
                before it's cleared away: 30m default, 2h, 90s, or `off`)
    control     enabled (bool, default true) · from-panes (bool, default true)
                · direct (bool, default true)
    close-idle-agents  how long an agent may idle before it's closed — only when its
                project's working tree is clean: 36h default, 2d, 90m, or `off`
    auto-update enabled (bool, default true; Homebrew, npm + script-installed binaries —
                checks on start and every 6 hours. A script install downloads it in the
                background and shows "restart to update"; a brew install shows "update
                available" and runs `brew upgrade` on confirm; an npm install shows "update
                available" and asks you to run `npm update -g mmux-cli`. Off for source/dev
                builds or with MMUX_NO_UPDATE=1)
    (* required. cwd is relative to the project directory. Omitted lists/maps are empty.)
    Bare cmd names use PATH. A cmd containing / resolves against its effective cwd:
    scripts/testflight.sh works just like ./scripts/testflight.sh, in workspace
    members and worktrees too. Absolute commands stay absolute.

QUICK START
    cd ~/some/project
    mmux init      # choose project or workspace setup
    mmux init project   # project setup directly
    mmux init workspace # workspace setup directly
    mmux agents    # add/remove the built-in harnesses in ~/.mmux/config.yaml
    mmux check     # print the effective merged config without launching the TUI
    mmux           # open / reattach
    mmux a         # `mmux attach`: pick a workspace, active project, or past project"##
    );
}
