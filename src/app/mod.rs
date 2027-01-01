//! The interactive TUI. This module owns the [`App`] state and the event loop;
//! the behaviour is split across focused submodules:
//!
//! - [`session`] — the unified pane-backed [`Session`] model + its lifecycle.
//! - [`nav`] — the sidebar navigation list and the selection cursor.
//! - [`lifecycle`] — spawn/start/stop/restart actions and the live config reload.
//! - [`input`] — keyboard, mouse and paste handling.
//! - [`keymap`] — pure key-event → PTY-byte translation.
//! - [`commit`] — cancellable generated messages and scheduled commit actions.
//! - [`control`] — serving the control socket (`mmux ls`/`send`/`new`/…).
//! - [`worktrees`] — worktrees-as-projects: adoption, create/merge/remove, the
//!   one-dev-stack-per-repository swap, and the idle reaper.
//! - [`view`] — all rendering (layout, sidebar, panes, footer).

mod commit;
mod control;
mod diff;
mod git;
mod highlight;
mod input;
mod keymap;
mod lifecycle;
mod nav;
mod overlay;
mod persist;
pub(crate) mod picker;
mod procform;
mod session;
mod view;
mod worktrees;

use commit::{MessageDone, MessageJob, ScheduledCommit};
use diff::DiffView;
use git::{first_line, GitPanel, JobDone};
use input::{InputDecoder, Selection};
use nav::Nav;
use overlay::Overlay;
pub(crate) use session::{Kind, Recipe, Session, Status};
use view::Regions;

use crate::config::{Config, NotifyConfig, NotifyMechanism, Workspace};
use crate::notify::{self, Note};
use crate::pane::Notify;
use crate::update::{self, InstallKind, UpdateMsg};
use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::layout::Rect;
use ratatui::Terminal;
use std::collections::HashMap;
use std::io::{stdout, Stdout, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// Which region currently receives keyboard input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focus {
    Sidebar,
    Terminal,
    Right,
}

/// Background self-update progress, surfaced as the quiet bottom-right footer badge.
/// Driven by [`crate::update`]: a check runs at startup (and every few hours after). A
/// self-managed (native binary) install downloads a found update in the background and goes
/// straight to `Ready`; a Homebrew install parks in `Available` until the user confirms the
/// `brew upgrade`; an npm install parks there too, and applying just tells the user to run
/// `npm update -g mmux-cli`. Either way the badge then invites an in-place restart to apply it.
pub(crate) enum UpdateState {
    /// Nothing known/in flight. The periodic timer may start a check from here.
    Idle,
    /// A version check is running.
    Checking,
    /// A newer `version` exists but needs the user to act — only Homebrew and npm installs
    /// rest here (self-managed installs auto-download instead). Applying it opens the
    /// confirm that runs `brew upgrade mmux` (brew), or flashes the `npm update` hint (npm).
    Available(String, InstallKind),
    /// A newer `version` is being downloaded/installed in the background.
    Installing(String),
    /// `version` is installed and staged; the badge offers the restart.
    Ready(String),
    /// Not a managed install, so self-update can't act here. Terminal: the periodic
    /// re-check and the About card's `c` only fire from `Idle`, so we never spin on it.
    Unsupported,
}

/// A dev stack handing over from one checkout of a repository to another.
///
/// Only one checkout of a repo runs a given process at a time, so a worktree's dev
/// server reuses its parent's ports and you never think about which one is up. The
/// handover is *always* something you asked for — starting a process evicts the
/// sibling checkout holding it — but it can't overlap: teardown commands
/// ([`stop:`](crate::config::ProcessDef::stop)) run in the background, and starting
/// the new checkout's copy before they finish would hand the new dev server a port the
/// old one is still holding. So the evicted side is stopped immediately and this
/// records what to start once the teardown has drained.
pub(crate) struct Swap {
    /// `(project, process name)` to start once the drain is done. A list rather than
    /// one entry so a second claim landing mid-drain joins the same wait instead of
    /// replacing it.
    pub(super) starts: Vec<(usize, String)>,
    /// Teardown commands still running for the checkouts that were evicted.
    pub(super) children: Vec<std::process::Child>,
    /// When to start anyway. A wedged `stop:` must not strand the stack.
    pub(super) deadline: Instant,
}

pub(crate) struct App {
    /// The launch directory, canonical — the manifest's dir for a manifest workspace,
    /// else the (single) project's. Keys the restore-state file (see [`persist`]);
    /// deliberately NOT `projects[0].dir`, which for a manifest is the first
    /// *member* folder.
    root: PathBuf,
    /// Effective config of the launch directory. A manifest directory is a
    /// container rather than necessarily a project, so its name/notifications/
    /// update settings cannot be recovered from `projects[0]`.
    cfg: Config,
    /// Whether this session came from a `workspace:` manifest (see
    /// [`crate::config::Workspace::manifest`]).
    manifest: bool,
    /// The workspace's projects in load order: the launch directory alone, or — for a
    /// `workspace:` manifest — each of the manifest's folders. Each owns its config,
    /// per-agent instance counters, and its own right panel.
    projects: Vec<Project>,
    /// The project whose panel is shown and whose launchers act by default. Tracks
    /// the selected row's project, so the panel "follows" wherever you navigate.
    active: usize,
    /// Cached membership of the priority group (agent/process running or Git changes).
    /// Keeping the previous frame's value lets [`nav`](crate::app::nav) preserve the
    /// selected row while a project moves between ordering groups.
    priority_projects: Vec<bool>,
    /// A selected project whose last priority signal just disappeared stays in the
    /// upper group until selection moves elsewhere. This is separate from `active`:
    /// merely clicking a quiet project must not promote its box.
    sticky_priority_project: Option<usize>,
    /// Agents, plain terminals and processes for every project, each tagged with its
    /// project index. Filtered by project + [`Kind`] to build each sidebar group.
    sessions: Vec<Session>,
    /// The in-flight "this checkout takes the process over" handover, if any. See
    /// [`Swap`] and [`App::start_session`](worktrees).
    swap: Option<Swap>,
    /// When the idle-worktree reaper may next fork `git` to check its candidates.
    /// Its per-worktree idle clocks update every tick regardless; this only paces the
    /// checks. See [`App::step_worktree_reaper`](worktrees).
    next_reap_scan: Instant,
    /// When the idle-agent closer may next look for agents to close. See
    /// [`App::step_agent_reaper`](lifecycle).
    next_agent_reap_scan: Instant,

    sel: usize, // index into build_nav()
    /// How far the sidebar column is scrolled, in rows. The sidebar lays itself out at
    /// full height and shows a window of it, so a workspace with more projects (or a
    /// project with more sessions) than fit stays reachable. Follows the selection
    /// when it moves, and is left alone while the wheel is browsing — see
    /// [`App::settle_sidebar_scroll`](view).
    sidebar_scroll: u16,
    /// The selection the scroll offset last followed. Comparing against `sel` is what
    /// distinguishes "the cursor moved, bring it into view" from "the user scrolled
    /// away on purpose, leave it".
    sidebar_scroll_sel: usize,
    /// Per-project memory of the last selected nav row, so returning to a project
    /// (via `[`/`]` or clicking its box) restores where you were. `None` ⇒ no row
    /// selected there yet, so we land on the project's first row.
    last_proj_sel: Vec<Option<Nav>>,
    focus: Focus,
    pending_leader: bool,
    native_copy: bool,
    should_quit: bool,
    flash: Option<(String, Instant)>, // transient footer note (e.g. the reload result)
    last_inner: (u16, u16),           // last main-pane inner size (rows, cols)
    last_click: Option<(usize, Instant)>, // (nav idx, time) for double-click detection
    /// Monotonic start, used only to drive the working-spinner frame so every agent's
    /// spinner rotates in step regardless of per-frame redraw jitter.
    start: Instant,

    // View scratch, recomputed every frame.
    compact: bool,           // single-column (phone) mode
    regions: Regions,        // per-frame hit rects + sidebar row map
    drag: Option<Selection>, // in-progress mouse drag-to-copy selection
    /// A URL under the current left-press, opened on release if the press doesn't
    /// become a drag (a drag is a copy instead). Set in `on_left_down`, consumed in
    /// `on_left_up`. See [`input`](crate::app::input).
    pending_url: Option<String>,
    /// Edge auto-scroll direction for a held drag: `1` reveals older history, `-1`
    /// moves toward the present, `0` not at an edge. Applied each `tick` so the
    /// selection keeps extending while the cursor sits still at a pane edge.
    drag_scroll: i32,

    /// An active modal overlay (commit prompt / branch switcher / Ctrl+P file
    /// picker), drawn over the whole UI and eating all keys while open.
    overlay: Option<Overlay>,

    /// Cancellable AI message workers and timers; these keep running while detached.
    scheduled_commits: Vec<ScheduledCommit>,
    message_jobs: Vec<MessageJob>,
    next_message_job: u64,
    message_tx: Sender<MessageDone>,
    message_rx: Receiver<MessageDone>,

    /// The git panel's diff preview: when set, it takes over the main pane (a
    /// read-only pager of the changed file under the Changes cursor) instead of the
    /// selected session. Set by clicking a file / `v`; follows the cursor; cleared
    /// when a session is selected (see [`git`] and [`App::diff_upkeep`]).
    diff: Option<DiffView>,

    /// Whether to draw an image diff as a real sixel picture (terminal supports it,
    /// detected once at startup) rather than the half-block fallback. See `run_loop`.
    sixel: bool,
    /// Terminal cell size in pixels `(w, h)`, needed to scale a sixel to a cell area.
    /// Best-effort from the terminal; a sane default when it doesn't report pixels.
    cell_px: (u16, u16),
    /// Set during a frame when an image preview should be painted as a sixel: the pane
    /// rect + the encoded bytes. Consumed just after the draw (like the notification
    /// escapes) and written on top of the frame. `last_sixel` remembers what's currently
    /// on screen so we only re-emit on a change — tmux keeps rendering the untouched
    /// cells, so a static picture costs nothing per frame.
    pending_sixel: Option<(Rect, String)>,
    last_sixel: Option<(Rect, String)>,

    // Notifications.
    in_tmux: bool, // wrap notification OSCs in tmux passthrough?
    last_notified: HashMap<String, Instant>, // per-session throttle, keyed by name

    // Background self-update (Homebrew + native-binary installs). Workers report
    // check/install results over `update_rx`, drained in `tick`; the badge reflects
    // `update`. `restart` is set when the user applies a staged update, unwinding the
    // loop into an in-place re-exec.
    update: UpdateState,
    update_tx: Sender<UpdateMsg>,
    update_rx: Receiver<UpdateMsg>,
    last_update_check: Instant,
    restart: bool,
    /// Last saved structural fingerprint of the restorable rows, so the restore
    /// state file is only rewritten when the set of agents/terminals changes.
    /// See [`persist`].
    restore_sig: Option<u64>,

    /// The control socket this session serves (`None` when `control.enabled` is off or
    /// it couldn't bind), drained each tick. See [`crate::control`] and [`control`].
    control: Option<crate::control::Server>,
    /// Control-socket input waiting for its moment — the Enter that follows a pasted
    /// prompt, spaced-out named keys. See [`control`].
    deferred: Vec<control::Deferred>,
    /// First prompts waiting for a just-started agent's screen to settle before they
    /// are typed in (agents that can't take one as a launch argument). See [`control`].
    prompts: Vec<control::PendingPrompt>,
}

/// One project in the workspace: its config plus the runtime state scoped to it
/// (per-agent instance counters and its native git panel).
struct Project {
    cfg: Config,
    /// `cfg.dir` canonicalized, resolved once. Projects are *keyed* by this
    /// everywhere they're matched up — reload, restore, worktree parentage — and it
    /// never changes for the life of a project, so resolving it per lookup would be
    /// a syscall for nothing.
    dir: PathBuf,
    counts: Vec<usize>, // per-agent-template instance counter
    term_count: usize,  // running total, for "Terminal #N" naming
    /// This project's git panel — present when the project dir is a git repo,
    /// `None` otherwise. Each project tracks its own repo.
    git: Option<GitPanel>,
    /// Set when this project is a linked git **worktree** of another loaded project
    /// rather than a directory the user opened. It changes nothing about the session
    /// model — a worktree spawns agents, terminals and processes exactly like any
    /// other project — only how the box is drawn and which projects share a dev
    /// stack. See [`crate::worktree`].
    worktree: Option<Worktree>,
}

/// A project that is a linked checkout of another project's repository.
pub(crate) struct Worktree {
    /// The main worktree's canonical directory — the project this one branched from.
    /// Matched against [`Project::dir`] to find the parent; a worktree whose parent
    /// isn't loaded simply behaves like an ordinary project.
    pub parent: PathBuf,
    /// The branch checked out here. It's also the box title, since a worktree
    /// directory name is an implementation detail.
    pub branch: String,
    /// Last time anything was happening here — it was the project in view, or one of
    /// its sessions had a live pane. The idle clock the
    /// [reaper](worktrees) measures against; see
    /// [`worktrees.reap`](crate::config::WorktreeConfig::reap).
    pub last_busy: Instant,
}

impl Project {
    fn new(cfg: Config) -> Project {
        let dir = crate::config::canonical(&cfg.dir);
        let counts = vec![0; cfg.agents.len()];
        let git = (cfg.git_panel_enabled() && crate::git::is_repo(&dir))
            .then(|| GitPanel::new(dir.clone()));
        Project {
            cfg,
            dir,
            counts,
            term_count: 0,
            git,
            worktree: None,
        }
    }

    /// The name shown on this project's sidebar box. A worktree shows its **branch**
    /// (prefixed by the caller's glyph): the directory it lives in is a hash under
    /// `~/.mmux`, and the branch is the only part anyone thinks in.
    fn label(&self) -> String {
        match &self.worktree {
            Some(wt) => wt.branch.clone(),
            None => self.cfg.display_name(),
        }
    }
}

impl App {
    fn new(ws: Workspace) -> App {
        let Workspace {
            dir,
            config,
            manifest,
            projects,
            mut warnings,
        } = ws;
        let root = crate::config::canonical(&dir);
        // Bind the control socket before anything spawns, so every pane — autostarted
        // processes included — is born knowing its `MMUX_SOCKET`.
        let control = match config.control_enabled() {
            true => match crate::control::Server::start(&root) {
                Ok(server) => {
                    // Holding the socket, this is the directory's one mmux: any Codex
                    // app-server still filed under it was orphaned by a crash.
                    crate::link::codex::reap_stale();
                    Some(server)
                }
                Err(e) => {
                    warnings.push(format!("control socket off — {e}"));
                    None
                }
            },
            // One mmux per directory is tmux's doing, socket or not: Codex agents
            // still get their app-servers, and a crash's leftovers must go too.
            false => {
                crate::link::codex::adopt_session(&root);
                None
            }
        };
        let projects: Vec<Project> = projects.into_iter().map(Project::new).collect();

        // One flat session list across every project; each process becomes a row
        // tagged with its project. Note which autostart so we can spawn them below.
        // A manifest keeps every member's standalone process semantics.
        let mut sessions = Vec::new();
        let mut auto = Vec::new();
        for (pi, proj) in projects.iter().enumerate() {
            for p in &proj.cfg.processes {
                if p.autostart {
                    auto.push(sessions.len());
                }
                let mut s = Session::new(
                    p.name.clone(),
                    Kind::Process,
                    Recipe::process(p, &proj.cfg.dir),
                    pi,
                    &proj.dir,
                );
                s.stop = p.stop.clone();
                sessions.push(s);
            }
        }

        let nproj = projects.len();
        let (update_tx, update_rx) = mpsc::channel();
        let (message_tx, message_rx) = mpsc::channel();
        let mut app = App {
            root,
            cfg: config,
            manifest,
            projects,
            active: 0,
            priority_projects: vec![false; nproj],
            sticky_priority_project: None,
            sessions,
            swap: None,
            // Nothing is reaped in the first minute of a session — a worktree you just
            // reopened mmux to look at should still be there when the UI settles.
            next_reap_scan: Instant::now() + Duration::from_secs(60),
            // Same grace for agents: a reopen restores their idle clocks, and nothing
            // should vanish before the UI has even settled.
            next_agent_reap_scan: Instant::now() + Duration::from_secs(60),
            sel: 0,
            sidebar_scroll: 0,
            sidebar_scroll_sel: 0,
            last_proj_sel: vec![None; nproj],
            focus: Focus::Sidebar,
            pending_leader: false,
            native_copy: false,
            should_quit: false,
            flash: None,
            last_inner: (24, 80),
            last_click: None,
            start: Instant::now(),
            compact: false,
            regions: Regions::default(),
            drag: None,
            pending_url: None,
            drag_scroll: 0,
            overlay: None,
            scheduled_commits: Vec::new(),
            message_jobs: Vec::new(),
            next_message_job: 1,
            message_tx,
            message_rx,
            diff: None,
            sixel: detect_sixel(),
            cell_px: detect_cell_px(),
            pending_sixel: None,
            last_sixel: None,
            // Our stdout flows through the tmux jail, so notification OSCs need the
            // passthrough wrapper to reach the real terminal.
            in_tmux: std::env::var_os("TMUX").is_some(),
            last_notified: HashMap::new(),
            update: UpdateState::Idle,
            update_tx,
            update_rx,
            last_update_check: Instant::now(),
            restart: false,
            restore_sig: None,
            control,
            deferred: Vec::new(),
            prompts: Vec::new(),
        };

        // Surface any non-fatal workspace-load problems (missing folders, etc.).
        if !warnings.is_empty() {
            app.flash = Some((warnings.join(" · "), Instant::now()));
        }

        // Kick off a background update check when allowed (brew install, not a dev build,
        // not opted out). The worker re-verifies it's brew-managed before doing anything.
        if update::permitted(app.root_cfg().auto_update_enabled()) {
            app.update = UpdateState::Checking;
            update::spawn_check(app.update_tx.clone());
        }

        let (rows, cols) = app.last_inner;
        for i in auto {
            app.sessions[i].spawn(rows, cols);
        }

        // Adopt any worktrees these projects already have on disk, as projects of their
        // own. This must happen **before** the restore below: restored rows are bound to
        // a canonical project directory, so an agent that was working in a worktree only
        // finds its way home if that worktree is already a loaded project. Deliberately
        // after the autostart loop — a worktree's processes arrive stopped, so autostart
        // can't bring the same process up in two checkouts at once.
        app.sync_worktree_projects();

        // Bring the previous agents/terminals back (Claude/Codex/Pi/Grok resumed). This runs
        // on every fresh start — after a quit, a crash, or a self-update restart — and
        // is a no-op when there's no saved state. It's safe to do unconditionally: the
        // tmux singleton means a *new* inner process only starts when there's no live
        // session to attach to, so there are never live panes to clobber.
        app.restore_sessions();
        app.reset_project_priority();
        app
    }

    /// How project `pi` is named on screen: a plain project's display name, or a
    /// worktree's `⑂ branch`. One place, so the sidebar box, the compact switcher and
    /// any flash that names a project can never disagree about what to call it.
    pub(crate) fn project_label(&self, pi: usize) -> String {
        let project = &self.projects[pi];
        match project.worktree.is_some() {
            true => format!("{} {}", view::theme::WORKTREE_GLYPH, project.label()),
            false => project.label(),
        }
    }

    /// Whether the project in view is a worktree — gates the footer chips (and keys)
    /// that only mean something there.
    pub(crate) fn active_is_worktree(&self) -> bool {
        self.projects[self.active].worktree.is_some()
    }

    /// The launch directory's effective config — drives workspace identity,
    /// notification settings, and self-update. In a manifest this is deliberately
    /// separate from the first member project's config.
    fn root_cfg(&self) -> &Config {
        &self.cfg
    }

    /// Set the transient footer note (shown for a few seconds). One place so the
    /// `Instant::now()` stamping isn't open-coded at every call site.
    fn flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }

    /// Flash the first line of an active-panel op's result (Ok or Err alike). No-op when
    /// there's no active panel. Use for ops whose Ok payload is itself the message to show.
    /// Here (not in [`git`]) so the overlay handlers in [`overlay`] can reach it too — a
    /// sibling module can't see another's private items, but a descendant of `app` can.
    fn flash_result(&mut self, r: Option<Result<String, String>>) {
        if let Some(res) = r {
            let (Ok(s) | Err(s)) = res;
            self.flash(first_line(&s));
        }
    }

    /// Flash only on error (silent on success). For ops returning `Result<(), String>`.
    fn flash_err(&mut self, r: Option<Result<(), String>>) {
        if let Some(Err(e)) = r {
            self.flash(first_line(&e));
        }
    }

    /// Per-loop housekeeping. First follow the selection — the project of the
    /// selected row becomes active, so its git panel is the one shown. Then drain
    /// any finished background fetch/pull/push jobs (flashing explicit pull/push
    /// results) and give the visible panel a throttled full refresh and inactive panels a slower status
    /// refresh so external changes show up in collapsed project summaries.
    pub(crate) fn tick(&mut self) {
        // Keep a held-at-edge drag selection auto-scrolling even when the mouse
        // isn't moving (crossterm only emits drag events on movement).
        self.step_drag_scroll();
        // Reap agents/terminals whose program has exited before anything reads the
        // selection, so a just-quit agent or editor row is gone this frame.
        self.prune_exited();
        self.sync_project_priority();
        if let Some(n) = self.current_nav() {
            if let Some(p) = self.project_of(n) {
                if self.active != p {
                    self.sticky_priority_project = None;
                    self.active = p;
                    // Leaving the project that lost its last priority signal can
                    // reorder the priority and quiet groups.
                    // Keep selection attached to the same row rather than its old
                    // positional index in the rebuilt nav.
                    if let Some(pos) = self.build_nav().iter().position(|item| *item == n) {
                        self.sel = pos;
                    }
                }
                // Remember this row so returning to the project restores it.
                if let Some(slot) = self.last_proj_sel.get_mut(p) {
                    *slot = Some(n);
                }
            }
        }
        self.step_commit_automation();
        // Drain finished network jobs from every project's panel (even ones not
        // shown) so their channels can't back up; flash each outcome.
        let mut done: Vec<JobDone> = Vec::new();
        for proj in self.projects.iter_mut() {
            if let Some(g) = proj.git.as_mut() {
                done.extend(g.poll_jobs());
            }
        }
        for j in done {
            let msg = match j.result {
                Ok(s) => s,
                Err(e) => format!("{} failed — {}", j.verb, first_line(&e)),
            };
            self.flash(msg);
        }
        // Keep remote-tracking refs current for every repository. Initial fetches are
        // staggered per path, and each panel prevents overlapping network jobs.
        for project in self.projects.iter_mut() {
            if let Some(g) = project.git.as_mut() {
                g.maybe_fetch();
            }
        }
        // Keep the visible panel fully fresh; inactive projects only refresh status
        // on a slower throttle for their collapsed branch/change summaries.
        let active = self.active;
        for (pi, project) in self.projects.iter_mut().enumerate() {
            if let Some(g) = project.git.as_mut() {
                if pi == active {
                    g.maybe_refresh();
                } else {
                    g.maybe_refresh_status();
                }
            }
        }
        self.sync_project_priority();
        // Land a process handover whose teardown commands have drained (see `Swap`).
        self.poll_swap_drain();
        // Clear away worktrees that are finished and have gone quiet.
        self.step_worktree_reaper();
        // Answer scripted callers on the control socket and release paced input.
        self.serve_control();
        // Close agents long idle in a clean project (after `serve_control`, which
        // stamps this tick's activity).
        self.step_agent_reaper();
        // Drop a stale diff preview, or refresh it so an agent's live edits show.
        self.diff_upkeep();
        // Advance the background self-update (drain workers, run the periodic re-check).
        self.poll_update();
        // Persist the live agents/terminals when they change, so a self-update
        // restart can bring them back (cheap no-op when nothing changed).
        self.maybe_save_state();
    }

    /// Drive the self-update state machine: drain finished check/install steps, auto-start
    /// the install for a found update, and re-check every few hours on a long-running session.
    fn poll_update(&mut self) {
        while let Ok(msg) = self.update_rx.try_recv() {
            match msg {
                // A newer version exists. A self-managed install stages it immediately in
                // the background (the badge appears once it's Ready). A brew install can't
                // be swapped underneath brew, so it parks in `Available` and waits for the
                // user to confirm the `brew upgrade` (see `apply_update`).
                UpdateMsg::Available { version, kind } => match kind {
                    InstallKind::SelfManaged => {
                        update::spawn_install(self.update_tx.clone(), version.clone(), kind);
                        self.update = UpdateState::Installing(version);
                    }
                    InstallKind::Brew | InstallKind::Npm => {
                        self.update = UpdateState::Available(version, kind);
                    }
                },
                // Installed and ready: light the badge and announce it once via the flash.
                UpdateMsg::Installed(v) => {
                    self.flash(format!("update {v} ready — press U or click ↻ to restart"));
                    self.update = UpdateState::Ready(v);
                }
                // A check came back current, or a step failed (network/brew): fall back
                // to idle so the periodic timer retries. A failed *install* (we found an
                // update but couldn't apply it) gets one quiet flash; a failed *check*
                // (commonly just offline) stays silent. A staged update is left untouched.
                UpdateMsg::UpToDate => {
                    if matches!(self.update, UpdateState::Checking) {
                        self.update = UpdateState::Idle;
                    }
                }
                UpdateMsg::Failed(reason) => {
                    if matches!(self.update, UpdateState::Installing(_)) {
                        self.flash(format!("update failed — {reason}; will retry later"));
                    }
                    if !matches!(self.update, UpdateState::Ready(_)) {
                        self.update = UpdateState::Idle;
                    }
                }
                // Not a managed install: settle into the terminal `Unsupported` state so the
                // About card reads "self-update off" instead of an eternal "checking…".
                // Silent — no flash, no badge — since there's nothing the user can do.
                UpdateMsg::NotManaged => {
                    if matches!(self.update, UpdateState::Checking) {
                        self.update = UpdateState::Unsupported;
                    }
                }
            }
        }
        // Periodic re-check, only while idle (don't disturb an in-flight or staged update).
        if matches!(self.update, UpdateState::Idle)
            && self.last_update_check.elapsed() >= update::CHECK_EVERY
            && update::permitted(self.root_cfg().auto_update_enabled())
        {
            self.last_update_check = Instant::now();
            self.update = UpdateState::Checking;
            update::spawn_check(self.update_tx.clone());
        }
    }

    /// Act on the current update, if any. A staged update ([`UpdateState::Ready`]) restarts
    /// in place onto the new binary (sets the flag the event loop unwinds on to re-exec —
    /// which necessarily ends the live panes). A brew update pending confirmation
    /// ([`UpdateState::Available`]) opens the confirm that runs `brew upgrade mmux`. An npm
    /// one only flashes the command to run (mmux never touches npm's files) and re-checks,
    /// so once the user has run it the check sees the newer on-disk binary and offers the
    /// restart. Harmless in any other state. Shared by the About card `u`, the sidebar `U`, and the
    /// footer badge click.
    pub(crate) fn apply_update(&mut self) {
        match &self.update {
            UpdateState::Ready(_) => self.restart = true,
            UpdateState::Available(v, InstallKind::Npm) => {
                let v = v.clone();
                self.flash(format!(
                    "v{v} available — run `{}` in a terminal, then press U to restart",
                    update::NPM_UPDATE_CMD
                ));
                if update::permitted(self.root_cfg().auto_update_enabled()) {
                    self.last_update_check = Instant::now();
                    self.update = UpdateState::Checking;
                    update::spawn_check(self.update_tx.clone());
                }
            }
            UpdateState::Available(v, _) => {
                let v = v.clone();
                self.overlay = Some(overlay::Overlay::confirm(
                    "Update mmux",
                    format!("Update to v{v}? This runs `brew upgrade mmux` for you."),
                    "y update · n cancel",
                    overlay::Confirmed::BrewUpgrade { version: v },
                ));
            }
            _ => {}
        }
    }

    /// Run the confirmed `brew upgrade mmux` in the background (from the `Available` confirm
    /// in [`apply_update`](Self::apply_update)). Guarded on the state so a stale confirm is a
    /// no-op; the result flows back through [`poll_update`](Self::poll_update) to `Ready`.
    pub(crate) fn start_brew_upgrade(&mut self, version: String) {
        if matches!(self.update, UpdateState::Available(_, InstallKind::Brew)) {
            update::spawn_install(self.update_tx.clone(), version.clone(), InstallKind::Brew);
            self.update = UpdateState::Installing(version);
        }
    }

    /// Kick a fresh update check on demand (the About popup's `c` key). Mirrors the
    /// periodic re-check's gate exactly — only starts one while idle and permitted, so a
    /// check/install already in flight or a staged update is left alone. The result flows
    /// back through [`poll_update`](Self::poll_update) and the popup reflects it live.
    pub(crate) fn check_now(&mut self) {
        if matches!(self.update, UpdateState::Idle)
            && update::permitted(self.root_cfg().auto_update_enabled())
        {
            self.last_update_check = Instant::now();
            self.update = UpdateState::Checking;
            update::spawn_check(self.update_tx.clone());
        }
    }

    /// Whether self-update is even on the table for this build — the cheap, synchronous
    /// gate the About popup uses to decide whether to offer the check. This is the config
    /// / dev-build / opt-out test only; the install-kind check is the worker's job, so a
    /// permitted but unmanaged build still reads as updatable here until a check says otherwise.
    pub(crate) fn can_self_update(&self) -> bool {
        update::permitted(self.root_cfg().auto_update_enabled())
    }

    /// Open the "About mmux" card (the `?` key / footer chip). Stateless overlay; its
    /// content is read live from `self.update` when drawn.
    pub(crate) fn open_about(&mut self) {
        self.overlay = Some(overlay::Overlay::About);
    }

    /// Drain every pane's captured notifications and return the escape bytes to
    /// write to the controlling terminal this frame (empty when there's nothing to
    /// send or notifications are off). Runs each loop, right after the draw.
    /// Side effect: external-command notifications are fired here directly.
    pub(crate) fn collect_notifications(&mut self) -> Vec<u8> {
        // Always drain, even when disabled or focused, so the per-pane queues can't
        // grow without bound.
        let mut drained: Vec<(usize, Vec<Notify>)> = Vec::new();
        for (i, s) in self.sessions.iter_mut().enumerate() {
            let n = s.take_notifications();
            if !n.is_empty() {
                drained.push((i, n));
            }
        }
        let cfg = self.root_cfg().notifications.clone().unwrap_or_default();
        if !cfg.enabled {
            return Vec::new();
        }

        let focused = self.focused_session_index();
        let mut out = Vec::new();
        for (i, notes) in drained {
            if cfg.only_when_unfocused && Some(i) == focused {
                continue;
            }
            let name = self.sessions[i].name.clone();
            self.emit_notification(&name, &notes, &cfg, &mut out);
        }
        out
    }

    /// Emit one throttled notification for `name` from a batch of captured events,
    /// appending escape bytes to `out` (or firing an external command in-place).
    fn emit_notification(
        &mut self,
        name: &str,
        notes: &[Notify],
        cfg: &NotifyConfig,
        out: &mut Vec<u8>,
    ) {
        let throttled = self
            .last_notified
            .get(name)
            .map(|t| t.elapsed() < Duration::from_secs(cfg.throttle_secs))
            .unwrap_or(false);
        if throttled {
            return;
        }
        let note = build_note(name, notes);
        match cfg.mechanism {
            NotifyMechanism::Command => notify::run_command(cfg.command.as_deref(), &note),
            mech => {
                if let Some(bytes) = note.escape_bytes(mech, self.in_tmux) {
                    out.extend_from_slice(&bytes);
                }
            }
        }
        self.last_notified.insert(name.to_string(), Instant::now());
    }

    /// The `sessions` index that currently holds keyboard focus, if any — used to
    /// suppress notifications for the pane you're already looking at.
    fn focused_session_index(&self) -> Option<usize> {
        if self.focus != Focus::Terminal {
            return None;
        }
        match self.current_nav()? {
            Nav::Session(i) => Some(i),
            _ => None,
        }
    }

    fn send_focused(&self, bytes: Vec<u8>) {
        if let Some(p) = self.focused_pane() {
            p.input(bytes);
        }
    }

    fn clear_focused_attention(&self) {
        if let Some(p) = self.focused_pane() {
            p.clear_attention();
        }
    }

    fn resize_current(&mut self, rows: u16, cols: u16) {
        self.last_inner = (rows, cols);
        if let Some(nav) = self.current_nav() {
            if let Some(p) = self.pane_at_mut(nav) {
                p.resize(rows, cols);
            }
        }
    }
}

/// Whether to render image diffs as real sixel pictures. `MMUX_SIXEL=0/1` forces it
/// off/on; otherwise we ask tmux whether the outer terminal supports sixel.
fn detect_sixel() -> bool {
    match std::env::var("MMUX_SIXEL").ok().as_deref() {
        Some("0") | Some("off") | Some("false") | Some("no") => false,
        Some("1") | Some("on") | Some("true") | Some("yes") => true,
        _ => crate::tmux::client_supports_sixel(),
    }
}

/// The terminal's pixel-per-cell size, for scaling a sixel to a cell area. Derived from
/// the reported window pixel size ÷ its cell grid; a common 10×20 fallback when the
/// terminal (or tmux) doesn't report pixel dimensions.
fn detect_cell_px() -> (u16, u16) {
    match ratatui::crossterm::terminal::window_size() {
        Ok(ws) if ws.width > 0 && ws.height > 0 && ws.columns > 0 && ws.rows > 0 => {
            ((ws.width / ws.columns).max(1), (ws.height / ws.rows).max(1))
        }
        _ => (10, 20),
    }
}

pub fn run(ws: Workspace) -> Result<()> {
    let mut app = App::new(ws);

    enable_raw_mode()?;
    let mut out = stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // Best-effort: ask the terminal to disambiguate escape codes (the kitty keyboard
    // protocol) so distinct chords — notably `Ctrl+⏎` in the commit prompt — arrive with
    // their modifier instead of collapsing to a bare ⏎. Only the mildest flag: no
    // release/repeat events, so inner-pane key forwarding (`encode_key`) is unchanged.
    // A terminal that doesn't support it ignores the CSI (and, over the tmux jail, so
    // does a client without extended-keys passthrough — which we can't enable per-session,
    // it's a server option) — there `Ctrl+⏎` just falls back to a plain ⏎, so the commit
    // prompt also takes `Ctrl+P` (a plain control byte) as an always-reliable commit-&-push.
    // Popped on teardown.
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let mut terminal = Terminal::new(CrosstermBackend::new(out))?;

    let res = run_loop(&mut terminal, &mut app);
    // Stop answering the control socket (and remove its file) before teardown — and
    // before a self-update's exec, which would otherwise never run the drop.
    app.control = None;

    // An input/read error can escape while native-copy mode has tmux's mouse option
    // disabled. Restore it before any other teardown so a surviving session never
    // strands its client without mmux mouse handling.
    if app.native_copy {
        app.leave_native_copy();
    }

    // Final snapshot while the panes are still alive, so the next open — after this
    // quit, or the update restart below — restores them with each one's freshest cwd.
    if res.is_ok() {
        app.save_final_state();
    }
    // Close every agent's direct connection — a Codex app-server is a child of its
    // own, which neither the PTY hang-up nor a self-update's exec would take down.
    for s in &mut app.sessions {
        s.link = None;
    }

    disable_raw_mode()?;
    // Undo the keyboard-protocol request (best-effort — a no-op where it was ignored).
    let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;
    terminal.show_cursor()?;

    // On a real quit (never a self-update restart, where the processes come straight
    // back), run any process `stop:` teardown commands and wait for them — so something
    // like `docker compose down` finishes before mmux, and its tmux session, go away.
    // The panes are already ending; this is the last thing before the process exits.
    if app.should_quit {
        app.run_stop_commands_on_quit();
    }
    res?;

    // The user applied a staged self-update: with the terminal restored, re-exec the
    // freshly-installed binary in place (same tmux pane). On success this never returns.
    if app.restart {
        let e = update::exec_restart();
        eprintln!("mmux: could not restart into the update ({e}); reopen with `mmux`.");
    }
    Ok(())
}

/// Fold a batch of captured events for one session into a single notification,
/// preferring the most recent one that carries real text over a bare bell.
fn build_note(name: &str, notes: &[Notify]) -> Note {
    let rich = notes
        .iter()
        .rev()
        .find(|n| n.title.is_some() || n.body.is_some());
    match rich {
        Some(n) => Note {
            title: match &n.title {
                Some(t) if !t.is_empty() => format!("{name} — {t}"),
                _ => name.to_string(),
            },
            body: n.body.clone().unwrap_or_else(|| "needs attention".into()),
        },
        None => Note {
            title: name.to_string(),
            body: "needs attention".into(),
        },
    }
}

/// Paint the pending image-diff sixel on top of the frame ratatui just drew (the same
/// after-draw escape channel the notifications use). tmux renders the sixel natively and
/// diffs its own screen, so we only actually emit when the picture or its placement
/// *changed* — a static preview then sits there for free. Suppressed while a modal is
/// open (it would cover it); when the picture goes away we force one full repaint so tmux
/// clears the leftover pixels (a plain cell diff wouldn't touch them).
fn emit_sixel(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    let pending = app.pending_sixel.take().filter(|_| app.overlay.is_none());
    match &pending {
        Some((rect, data)) => {
            // Re-emit only when the picture or its placement changed — an unchanged
            // sixel is still on tmux's screen, so a static preview costs nothing.
            let changed = match &app.last_sixel {
                Some((r, d)) => r != rect || d != data,
                None => true,
            };
            if changed {
                let mut out = stdout();
                write!(out, "\x1b7")?; // save cursor
                                       // Wipe the previous picture's cells first, so switching to a
                                       // smaller/differently-shaped image leaves no leftover pixels around it.
                                       // Both frames are image-mode (the pane buffer there is blank), so erasing
                                       // to spaces stays consistent with what ratatui believes it drew.
                if let Some((old, _)) = &app.last_sixel {
                    erase_rect(&mut out, *old)?;
                }
                // Jump to the pane's top-left (1-based), draw, restore the cursor.
                write!(out, "\x1b[{};{}H{}\x1b8", rect.y + 1, rect.x + 1, data)?;
                out.flush()?;
                app.last_sixel = Some((*rect, data.clone()));
            }
        }
        None => {
            // Leaving the picture for normal cell content (or a modal opened over it):
            // force one full repaint so tmux overwrites the sixel pixels a plain cell
            // diff wouldn't touch, and redraw at once so no blank frame shows.
            if app.last_sixel.take().is_some() {
                terminal.clear()?;
                terminal.draw(|f| app.draw(f))?;
            }
        }
    }
    Ok(())
}

/// Blank every cell of `r` with cursor-positioned spaces (caller brackets this with
/// save/restore-cursor). Used to wipe a previous sixel before drawing a new one.
fn erase_rect(out: &mut Stdout, r: Rect) -> std::io::Result<()> {
    let blanks = " ".repeat(r.width as usize);
    for y in r.y..r.y.saturating_add(r.height) {
        write!(out, "\x1b[{};{}H{}", y + 1, r.x + 1, blanks)?;
    }
    Ok(())
}

fn dispatch_event(app: &mut App, event: Event) {
    match event {
        Event::Key(k) => app.on_key(k),
        Event::Mouse(m) => app.on_mouse(m),
        Event::Paste(s) => app.on_paste(s),
        _ => {}
    }
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    const FRAME_POLL: Duration = Duration::from_millis(50);
    const MAX_EVENTS_PER_FRAME: usize = 128;
    let mut input = InputDecoder::default();

    loop {
        terminal.draw(|f| app.draw(f))?;
        // Notification escapes are non-painting, so it's safe to write them straight
        // to stdout just after the frame ratatui drew.
        let notes = app.collect_notifications();
        if !notes.is_empty() {
            let mut out = stdout();
            out.write_all(&notes)?;
            out.flush()?;
        }
        emit_sixel(terminal, app)?;
        if app.should_quit || app.restart {
            break;
        }

        // Native-copy mode deliberately freezes the painted alternate screen while
        // tmux mouse reporting is off. The outer terminal can then own a stable drag
        // selection and copy it with its normal shortcut. Its mouse events never reach
        // us; the first real key restores mouse handling and is consumed.
        while app.native_copy {
            match event::read()? {
                Event::Key(k) if k.kind == event::KeyEventKind::Press => {
                    let management_quit = k.code == event::KeyCode::F(20);
                    app.leave_native_copy();
                    if management_quit {
                        app.on_key(k);
                    }
                }
                _ => {}
            }
        }

        // Poll with a timeout so live process output redraws even without input. A
        // bounded drain keeps high-resolution/free-spinning wheels from leaving a
        // stale input backlog, while retaining the regular redraw/tick cadence.
        let now = Instant::now();
        for event in input.flush_expired(now) {
            dispatch_event(app, event);
        }
        let timeout = input.poll_timeout(Instant::now(), FRAME_POLL);
        if event::poll(timeout)? {
            for _ in 0..MAX_EVENTS_PER_FRAME {
                for event in input.push(event::read()?, Instant::now()) {
                    dispatch_event(app, event);
                }
                if app.should_quit || app.restart || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        for event in input.flush_expired(Instant::now()) {
            dispatch_event(app, event);
        }
        app.tick();
    }
    Ok(())
}
