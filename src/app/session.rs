//! The unified pane-backed session model.
//!
//! Agents, plain terminals and defined processes are all the same thing under
//! the hood: a [`Recipe`] (what to run) plus an optional live
//! [`Pane`]. [`Session`] owns the spawn/stop lifecycle so the rest of the app
//! never has to special-case "is this an agent or a process".

use crate::agent::Tool;
use crate::background::Background;
use crate::config::{AgentDef, ProcessDef};
use crate::link::{Link, Phase};
use crate::pane::{Notify, Pane};
use crate::prompt::Prompt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Source of [`Session::id`]. There is one `App` per process, so a process-wide
/// counter is the app's counter — ids are never reused within a run.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// How long after an agent's terminal title last changed we still count it as
/// "working" when it does not emit explicit OSC 9;4 progress state. This is the
/// fallback window behind [`Session::busy`], shared by the sidebar spinner and
/// the close confirmation so the two never disagree about "is it working".
const TITLE_IDLE: Duration = Duration::from_secs(2);

/// How long after a launch an agent's activity is taken for start-up noise rather
/// than work, as far as [`Session::idle_for`] is concerned.
const STARTUP_GRACE: Duration = Duration::from_secs(30);

/// How long a prompt still on screen after input is taken for the program not having
/// redrawn yet, rather than for it asking again.
const PROMPT_INPUT_GRACE: Duration = Duration::from_millis(750);

/// How long the dialog of a question answered through the agent's link may stay on
/// screen before it counts as a question again: the answer travels by the hook's
/// next poll, and the tool then has to redraw.
pub(crate) const ANSWER_LANDS: Duration = Duration::from_secs(3);

/// How long a hook-fed link's turn may go on "running" while the agent's screen
/// shows none of the signs of work, before the hooks are taken for lost.
const LINK_DEAF: Duration = Duration::from_secs(45);

/// A notification from an agent that had already been quiet this long is a reminder
/// ("Claude is waiting for your input", a minute after it finished), not a question:
/// it leaves the agent in the plain idle state.
const REMINDER_AFTER: Duration = Duration::from_secs(30);

/// Which sidebar bucket a session belongs to. Drives ordering, the badge, and
/// the placeholder wording — never the lifecycle, which is identical for all.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Agent,
    Terminal,
    Process,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Running,
    Exited,
    /// Exited abnormally on its own (non-zero status, not a deliberate stop).
    /// Surfaced as a red badge for processes; agents/terminals treat it like
    /// `Exited`. See [`crate::pane::Pane::crashed`].
    Failed,
}

/// Everything needed to (re)spawn a pane identically. `PartialEq` lets a live
/// [reload](super::App::reload) tell whether a process's command actually changed
/// (and so needs restarting) rather than just matching it by name.
#[derive(Clone, PartialEq, Eq)]
pub struct Recipe {
    pub cmd: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl Recipe {
    pub fn agent(def: &AgentDef, dir: &Path) -> Recipe {
        Recipe {
            cmd: def.cmd.clone(),
            args: def.args.clone(),
            cwd: resolve(dir, &def.cwd),
            env: def.env.clone(),
        }
    }

    pub fn process(def: &ProcessDef, dir: &Path) -> Recipe {
        Recipe {
            cmd: def.cmd.clone(),
            args: def.args.clone(),
            cwd: resolve(dir, &def.cwd),
            env: def.env.clone(),
        }
    }

    /// A one-off shell line run in `dir` — a new worktree's
    /// [`setup:`](crate::config::WorktreeConfig::setup) command. It's an ordinary
    /// terminal session, so you watch it work in the main pane and the row prunes
    /// itself the moment it exits cleanly.
    pub fn shell_line(dir: &Path, line: &str) -> Recipe {
        Recipe {
            cmd: "sh".into(),
            args: vec!["-c".into(), line.to_string()],
            cwd: dir.to_path_buf(),
            env: BTreeMap::new(),
        }
    }

    /// A plain login shell rooted at `dir`.
    pub fn shell(dir: &Path) -> Recipe {
        Recipe {
            cmd: default_shell(),
            args: Vec::new(),
            cwd: dir.to_path_buf(),
            env: BTreeMap::new(),
        }
    }

    /// An editor opening `rel` (relative to `dir`): `$VISUAL`/`$EDITOR` if set, else the
    /// first of `micro`/`nano`/`vim`/`vi` on `PATH`. Mirrors the user's Ctrl+P-opens-micro habit.
    pub fn editor(dir: &Path, rel: &str) -> Recipe {
        let (cmd, mut args) = editor_command();
        args.push(rel.to_string());
        Recipe {
            cmd,
            args,
            cwd: dir.to_path_buf(),
            env: BTreeMap::new(),
        }
    }
}

/// What [`Session::refresh`] did with a reloaded recipe — tallied into the reload's
/// footer summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refresh {
    Unchanged,
    /// Adopted for the next start (the session wasn't running).
    Updated,
    /// A running process restarted onto it.
    Restarted,
    /// Staged on a running agent until its next restart.
    Pending,
}

pub struct Session {
    pub name: String,
    pub kind: Kind,
    pub pane: Option<Pane>,
    pub error: Option<String>,
    pub recipe: Recipe,
    /// An edited config's recipe waiting for this session's next (re)spawn: what a
    /// [reload](super::App::reload) leaves on a *running* agent, which it can't restart
    /// under the user's feet. Adopted by [`spawn`](Self::spawn); shown as a dim `↻`.
    pub pending: Option<Recipe>,
    /// Index of the workspace project (see [`crate::app`]) this session belongs to.
    /// Drives which sidebar group it lands in; the lifecycle is identical regardless.
    pub project: usize,
    /// Resume bookkeeping for a Claude/Codex/Pi/Grok agent: lets a (re)start reattach to
    /// the same conversation rather than start cold. `None` for terminals,
    /// processes, and any agent that isn't one of the four we support. See
    /// [`crate::agent`] and [`crate::restore`].
    pub agent: Option<crate::agent::Resume>,
    /// Optional teardown command (a shell line) run in `recipe.cwd` after this session's
    /// process stops — on an explicit stop and on quit, but not on a restart. Carried
    /// from a config-defined process's [`stop:`](crate::config::ProcessDef::stop); `None`
    /// for agents, terminals, and processes without one. See [`Session::stop_command`].
    pub stop: Option<String>,
    /// Stable runtime identity, shown as `s<N>`. Unlike the session's index into
    /// `App.sessions` — which shifts whenever a row comes or goes — it names the same
    /// row for the life of the process, which is what the
    /// [control socket](crate::control) addresses. Not persisted: a reopen assigns
    /// fresh ids.
    pub id: u64,
    /// The owning project's canonical directory, exported to the pane as
    /// `MMUX_PROJECT` so a program inside knows which project it runs in.
    pub project_dir: PathBuf,
    /// How many control hops deep this session was created: 1 for anything the user or
    /// the config started, the caller's depth + 1 for a `mmux new` issued from inside a
    /// pane. Exported as `MMUX_DEPTH` — the brake on agents spawning agents unboundedly.
    pub depth: u32,
    /// The [`id`](Self::id) of the session whose pane started this one through the
    /// control socket (`mmux new`/`ask`/`worktree new --agent`) — what nests a spawned
    /// agent under its spawner in the sidebar. `None` for anything the user or the
    /// config started. Persisted by position, so the nesting survives a reopen.
    pub parent: Option<u64>,
    /// When input last arrived through the control socket (`mmux send`, `mmux keys`
    /// with a submitting key, or a first prompt). Lets a caller tell "working on what I sent" from "was already
    /// working before".
    pub last_input_at: Option<Instant>,
    /// When this agent was last seen [`busy`](Self::busy), sampled every tick. Against
    /// `last_input_at` it answers "has it worked on my input yet?" — what `mmux wait`
    /// and `mmux ask` need to tell "done" from "not started".
    pub last_working_at: Option<Instant>,
    /// When the pane was last spawned — the start of its idle clock before it ever works.
    pub launched_at: Option<Instant>,
    /// Idle time carried over a reopen: how long a restored agent had already been
    /// quiet when it came back (see [`crate::restore::Snapshot::quiet_since`]), so a
    /// restart — or a self-update — doesn't reset the clock
    /// [`idle_for`](Self::idle_for) keeps. Cleared by every spawn; zero otherwise.
    pub idle_carry: Duration,
    /// A first prompt to hand over as a launch argument on the next spawn, then drop:
    /// consumed there, so a restart (which resumes the conversation) never repeats it.
    /// Never persisted. See [`crate::agent::Tool::prompt_args`].
    pub first_prompt: Option<String>,
    /// The note launching this agent appends to its system prompt
    /// ([`crate::agent::mmux_note`]) — `None` unless its pane could actually use the
    /// `mmux` CLI: the control socket is served and `control.from-panes` allows it. Set
    /// by the app when the row is created and refreshed on reload; ignored without
    /// [`agent`](Self::agent).
    pub mmux_note: Option<String>,
    /// The question on this agent's screen ([`crate::prompt`]) and since when it has
    /// been there. Re-read every tick by [`observe`](Self::observe).
    pub prompt: Option<(Prompt, Instant)>,
    /// The pane's open notification latch, as [`observe`](Self::observe) classified it
    /// when it first appeared: its time, and whether it counts as a question (see
    /// [`REMINDER_AFTER`]).
    notice: Option<(Instant, bool)>,
    /// Persistent activity indicators on the live screen, sampled by `observe`.
    screen_working: bool,
    /// The background work (sub-agents, shells, monitors) a Claude or Grok agent's
    /// screen shows running, sampled by [`observe`](Self::observe). See
    /// [`crate::background`].
    pub background: Option<Background>,
    /// Whether the last [`observe`](Self::observe) found a live busy control on this
    /// agent's screen — the edge a Grok agent's "finished" notification fires on.
    was_busy: bool,
    /// Notifications mmux raises on an agent's behalf (see [`observe`](Self::observe)),
    /// drained with the pane's own by [`take_notifications`](Self::take_notifications).
    notes: Vec<Notify>,
    /// When background work was last seen running, stamped every tick — so `mmux wait`
    /// can tell "it just finished, the turn it wakes is about to start" from quiet.
    pub last_background_at: Option<Instant>,
    /// Whether launching this agent opens a [`Link`] to it, when its tool has an
    /// adapter: [`control: direct:`](crate::config::ControlConfig::direct). Set by the
    /// app when the row is created and refreshed on reload, like `mmux_note`.
    pub direct: bool,
    /// The structured connection behind this agent's screen, for the launch that is
    /// running: while it is ready, "working", "asking" and "done" come from it rather
    /// than from the screen. Dropped with the pane. See [`crate::link`].
    pub link: Option<Link>,
    /// When a question was last answered through the link. Its dialog stays on the
    /// screen for a moment after; see [`asking`](Self::asking).
    pub link_answered_at: Option<Instant>,
    /// The row's error is the link's "nothing heard yet" — cleared when it speaks.
    link_quiet: bool,
    /// Since when a linked turn has been "running" on a screen that shows no work.
    link_deaf_since: Option<Instant>,
}

/// What an agent is waiting on someone for — see [`Session::asking`].
pub struct Asking {
    /// When it started waiting.
    pub since: Instant,
    /// The question on its screen, when one could be read.
    pub prompt: Option<Prompt>,
    /// The text of the notification it raised, if it raised one with text.
    pub notification: Option<String>,
    /// What a [`Link`]'s question is about: the command, the files.
    pub detail: Option<String>,
}

impl Session {
    pub fn new(
        name: String,
        kind: Kind,
        recipe: Recipe,
        project: usize,
        project_dir: &Path,
    ) -> Session {
        Session {
            name,
            kind,
            pane: None,
            error: None,
            recipe,
            pending: None,
            project,
            agent: None,
            stop: None,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            project_dir: project_dir.to_path_buf(),
            depth: 1,
            parent: None,
            last_input_at: None,
            last_working_at: None,
            launched_at: None,
            idle_carry: Duration::ZERO,
            first_prompt: None,
            mmux_note: None,
            prompt: None,
            notice: None,
            screen_working: false,
            background: None,
            last_background_at: None,
            was_busy: false,
            notes: Vec::new(),
            direct: false,
            link: None,
            link_answered_at: None,
            link_quiet: false,
            link_deaf_since: None,
        }
    }

    /// The control-socket handle for this row: `s<N>`.
    pub fn handle(&self) -> String {
        format!("s{}", self.id)
    }

    /// The recipe's environment plus mmux's identity variables, so a program in the
    /// pane can find this mmux (`MMUX_SOCKET`) and address itself and its project
    /// (`MMUX_SESSION`, `MMUX_PROJECT`). Recipe values win — they are explicit config.
    fn pane_env(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert("MMUX_SESSION".to_string(), self.handle());
        env.insert(
            "MMUX_PROJECT".to_string(),
            self.project_dir.to_string_lossy().into_owned(),
        );
        env.insert("MMUX_DEPTH".to_string(), self.depth.to_string());
        if let Some(socket) = crate::control::advertised_socket() {
            env.insert(
                "MMUX_SOCKET".to_string(),
                socket.to_string_lossy().into_owned(),
            );
        }
        env.extend(self.recipe.env.clone());
        env
    }

    /// The teardown command for this session, if it declares a [`stop`](Self::stop) — a
    /// `sh -c` invocation of it in the recipe's `cwd`, carrying the recipe's env, with
    /// stdio silenced. Returns a ready-to-run [`Command`] (never spawned here) so the
    /// caller decides how to run it: fire-and-forget on a stop, or waited-on at quit.
    /// `None` for agents/terminals and any process without a (non-blank) `stop:`.
    pub fn stop_command(&self) -> Option<Command> {
        let stop = self
            .stop
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(stop)
            .current_dir(&self.recipe.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in &self.recipe.env {
            cmd.env(k, v);
        }
        Some(cmd)
    }

    pub fn status(&self) -> Status {
        match &self.pane {
            None => Status::Stopped,
            Some(p) => {
                if p.is_running() {
                    Status::Running
                } else if p.crashed() {
                    Status::Failed
                } else {
                    Status::Exited
                }
            }
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self.status(), Status::Running)
    }

    /// (Re)spawn the recipe at the given inner size, replacing any existing pane.
    /// This is both "start" and "restart": callers decide *when* to call it.
    pub fn spawn(&mut self, rows: u16, cols: u16) {
        if let Some(next) = self.pending.take() {
            self.adopt(next);
        }
        self.screen_working = false;
        self.background = None;
        self.last_background_at = None;
        self.prompt = None;
        self.notice = None;
        if let Some(p) = self.pane.as_mut() {
            p.kill();
        }
        // The old launch's connection goes before the new one opens: Codex keeps a
        // conversation in the server that loaded it and won't resume it in a second.
        self.link = None;
        // Append any Claude/Codex/Pi/Grok resume flags. The first launch *creates* the
        // session (`--session-id`); after that, and for a restored agent, launches
        // *resume* it (`--resume`, `--session-id`, or `codex resume`). A resume whose
        // conversation was never written (opened, no message, quit) starts a new one
        // instead — those tools error on a missing id. Checked before mark_launch so
        // a Codex that drops its id records this launch's discovery window.
        if let Some(r) = self.agent.as_mut() {
            r.forget_if_missing(&self.recipe.cwd, &self.recipe.env);
            r.mark_launch();
        }
        let mut env = self.pane_env();
        let (opened, unlinked) = match self.open_link(&env) {
            Ok(opened) => (opened, None),
            Err(why) => (None, Some(why)),
        };
        let (mut wrap, link_args) = match opened {
            Some(o) => {
                env.extend(o.env);
                self.link = Some(o.link);
                (o.wrap, o.args)
            }
            None => (Vec::new(), Vec::new()),
        };
        let mut args = self.launch_argv(&link_args);
        // A wrapper runs in front of the tool's own command, which a bare `sh` would
        // look up on PATH: resolve a path-like one against the cwd first, as the pane
        // does.
        let cmd = match wrap.is_empty() {
            true => self.recipe.cmd.clone(),
            false => {
                let tool = match self.recipe.cmd.contains('/') {
                    true => self.recipe.cwd.join(&self.recipe.cmd),
                    false => PathBuf::from(&self.recipe.cmd),
                };
                let cmd = wrap.remove(0);
                wrap.push(tool.to_string_lossy().into_owned());
                wrap.append(&mut args);
                args = wrap;
                cmd
            }
        };
        match Pane::spawn(&cmd, &args, &self.recipe.cwd, &env, rows, cols) {
            Ok(p) => {
                self.pane = Some(p);
                // Launched without its connection: say so, rather than let the screen
                // reading that follows pass for the real thing.
                self.error = unlinked.map(|why| format!("no direct connection ({why})"));
                self.launched_at = Some(Instant::now());
                self.idle_carry = Duration::ZERO;
                // Subsequent (re)starts of this agent should resume the session
                // this launch just created.
                if let Some(r) = self.agent.as_mut() {
                    r.resume = true;
                }
            }
            Err(e) => {
                self.pane = None;
                self.link = None;
                self.error = Some(e.to_string());
            }
        }
    }

    /// Open this launch's [`Link`], if the agent's tool has an adapter and
    /// [`direct`](Self::direct) is on. `Err`: it should have one and couldn't.
    fn open_link(
        &self,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<crate::link::Opened>, String> {
        let Some(r) = self.agent.as_ref().filter(|_| self.direct) else {
            return Ok(None);
        };
        crate::link::open(
            r.tool,
            &crate::link::Launch {
                cmd: &self.recipe.cmd,
                cwd: &self.recipe.cwd,
                env,
                handle: &self.handle(),
                note: self.mmux_note.as_deref(),
                resume: r.id.as_deref().filter(|_| r.resume),
            },
        )
    }

    /// Take `next` — the recipe a [reload](super::App::reload) derived from this
    /// session's (possibly edited) config entry — and say what that meant. A stopped
    /// session simply adopts it; a running process restarts onto it, so an edited
    /// command takes effect right away; a running agent keeps working and stages it
    /// as [`pending`](Self::pending) for its next restart instead of losing its turn.
    pub fn refresh(&mut self, next: Recipe, rows: u16, cols: u16) -> Refresh {
        if next == self.recipe {
            // Edited back to what's already running: nothing is waiting any more.
            let was_pending = self.pending.take().is_some();
            return match was_pending {
                true => Refresh::Updated,
                false => Refresh::Unchanged,
            };
        }
        if !self.is_running() {
            self.pending = None;
            self.adopt(next);
            return Refresh::Updated;
        }
        match self.kind {
            Kind::Process => {
                self.adopt(next);
                self.spawn(rows, cols);
                Refresh::Restarted
            }
            _ if self.pending.as_ref() == Some(&next) => Refresh::Unchanged,
            _ => {
                self.pending = Some(next);
                Refresh::Pending
            }
        }
    }

    /// Switch to `next` for the coming launches. An agent whose command now names a
    /// different harness (or none) drops the old one's resume bookkeeping — its session
    /// id means nothing to the new CLI.
    fn adopt(&mut self, next: Recipe) {
        if self.kind == Kind::Agent {
            let tool = crate::agent::Tool::detect(&next.cmd);
            if tool != self.agent.as_ref().map(|r| r.tool) {
                self.agent = tool.map(crate::agent::Resume::new);
            }
        }
        self.recipe = next;
    }

    /// The full argument list for the next launch: the recipe's args, then mmux's note
    /// and the resume flags, then any first prompt. The note goes ahead of the resume
    /// flags because Codex's `-c` must precede its `resume <id>` subcommand, and ahead
    /// of the prompt because Claude's must precede the `--` that a prompt may bring.
    /// `link` — what the launch's [`Link`] needs the tool started with — goes first:
    /// Codex's `--remote` is a global option, ahead of its `resume` subcommand too.
    fn launch_argv(&mut self, link: &[String]) -> Vec<String> {
        let mut args = self.recipe.args.clone();
        args.extend_from_slice(link);
        if let Some(r) = self.agent.as_ref() {
            if let Some(note) = &self.mmux_note {
                args.extend(r.tool.context_args(note));
            }
            args.extend(r.launch_args());
        }
        // A control-supplied first prompt rides this launch only. `take` rather than
        // clone: whether or not the spawn succeeds, it is never sent twice.
        if let Some(prompt) = self.first_prompt.take() {
            if let Some(r) = self.agent.as_ref() {
                args.extend(r.tool.prompt_args(&prompt));
                self.last_input_at = Some(Instant::now());
                // A waiter holds until the turn on it has started.
                if let Some(link) = self.link.as_mut() {
                    link.expect(&prompt);
                }
            }
        }
        args
    }

    /// Kill the process but keep the (now-exited) pane so it reads as "exited".
    pub fn stop(&mut self) {
        if let Some(p) = self.pane.as_mut() {
            p.kill();
        }
        self.link = None;
    }

    /// Kill and drop the pane entirely (used when discarding a dropped process).
    pub fn kill(&mut self) {
        if let Some(p) = self.pane.as_mut() {
            p.kill();
        }
        self.pane = None;
        self.link = None;
    }

    /// Sidebar subtitle: the program's terminal title, falling back to the last error.
    pub fn subtitle(&self) -> Option<String> {
        // An error on a row comes first: on a running agent it is its lost
        // connection, which its title would otherwise hide.
        self.error.clone().or_else(|| self.title())
    }

    /// The program's terminal title as shown (sidebar, `mmux ls`/`status`), if it set one.
    /// Grok's is trimmed of what the row already says — see [`grok_title`].
    pub fn title(&self) -> Option<String> {
        let title = self.pane.as_ref().map(Pane::title)?;
        let title = match self.agent.as_ref().map(|r| r.tool) {
            Some(Tool::Grok) => grok_title(&title).to_string(),
            _ => title,
        };
        (!title.is_empty()).then_some(title)
    }

    pub fn attention(&self) -> bool {
        self.pane.as_ref().map(Pane::attention).unwrap_or(false)
    }

    /// Sample what a running agent may be waiting on: re-read its screen for a
    /// [prompt](crate::prompt), and classify a newly latched notification while
    /// `last_working_at` still says when it last worked. Called every tick, before the
    /// activity stamp (`track_activity`).
    pub fn observe(&mut self) {
        let pane = self
            .pane
            .as_ref()
            .filter(|p| self.kind == Kind::Agent && p.is_running());
        let Some(pane) = pane else {
            self.prompt = None;
            self.notice = None;
            self.screen_working = false;
            self.background = None;
            self.was_busy = false;
            // Its connection ends with the program (a Codex TUI that quits leaves its
            // app-server running otherwise).
            self.link = None;
            return;
        };
        let lines = pane.screen_lines();
        self.screen_working = screen_working(&lines);
        // Claude and Grok wake themselves when background work finishes; each lists
        // that work in its own place and wording.
        // A ready link reports it instead (`observe_link`), and the footer isn't read.
        let reported = self
            .link
            .as_ref()
            .is_some_and(|l| l.ready() && l.carries_background());
        self.background = match self.agent.as_ref().map(|r| r.tool) {
            _ if reported => self.background,
            Some(Tool::Claude) => crate::background::parse(&lines),
            Some(Tool::Grok) => crate::background::parse_grok(&lines),
            _ => None,
        };
        let found = crate::prompt::parse(&lines);
        let new_prompt = found.is_some() && self.prompt.is_none();
        self.prompt = match (found, self.prompt.take()) {
            (Some(p), Some((_, since))) => Some((p, since)),
            (Some(p), None) => Some((p, Instant::now())),
            (None, _) => None,
        };
        let asked = pane.asked().map(|(at, _)| at);
        self.notice = match (asked, self.notice) {
            (None, _) => None,
            (Some(at), Some(seen)) if seen.0 == at => Some(seen),
            (Some(at), _) => Some((at, !reminder(at, self.last_working_at.or(self.launched_at)))),
        };
        if self.observe_link(new_prompt) {
            return;
        }
        // Grok notifies only when its terminal reports losing focus, which an mmux pane
        // never does, so mmux raises its notifications for it: when it asks, and when a
        // turn ends with nothing left to wake it. A turn is its `[stop]` footer — its
        // title also changes when an idle session is renamed.
        if self.agent.as_ref().is_some_and(|r| r.tool == Tool::Grok) {
            if new_prompt && self.notice.is_none() {
                let question = self.prompt.as_ref().and_then(|(p, _)| p.question.clone());
                self.notes.push(Notify {
                    title: Some("needs input".into()),
                    body: question,
                });
            }
            let ended = self.was_busy && !self.screen_working;
            if ended && self.prompt.is_none() && self.background.is_none() {
                self.notes.push(Notify {
                    title: None,
                    body: Some("finished".into()),
                });
            }
            self.was_busy = self.screen_working;
        }
    }

    /// Fold in what this agent's [`Link`] has heard, and raise what follows from it: a
    /// broken connection becomes the row's error, a Codex conversation id its resume
    /// id, and a Grok agent's question or finished turn the notification Grok itself
    /// never sends from an mmux pane. Returns whether a ready link has taken over from
    /// the screen heuristics.
    fn observe_link(&mut self, new_prompt: bool) -> bool {
        let screen_idle = !self.screen_busy(TITLE_IDLE);
        let Some(link) = self.link.as_mut() else {
            return false;
        };
        let pumped = link.pump(self.prompt.is_some());
        if let Some(why) = pumped.broke {
            self.error = Some(format!("{} connection lost: {why}", link.via()));
            self.notes.push(Notify {
                title: Some("connection lost".into()),
                body: Some(why),
            });
        }
        if let Some(why) = pumped.quiet {
            self.error = Some(why);
            self.link_quiet = true;
        }
        if !link.ready() {
            return matches!(link.phase(), Phase::Broken(_));
        }
        if std::mem::take(&mut self.link_quiet) {
            self.error = None;
        }
        // A hook-fed link only hears what the hooks manage to report. A turn it
        // still takes for running, on a screen that has long shown an idle agent,
        // means they stopped reaching us: that is a lost connection, and said so.
        let deaf = link.hears_through_hooks()
            && link.running()
            && link.question().is_none()
            && self.prompt.is_none();
        match deaf && screen_idle {
            false => self.link_deaf_since = None,
            true => {
                let since = *self.link_deaf_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= LINK_DEAF {
                    let why = "its screen has long been idle, but no end of its turn was reported";
                    link.fail(why);
                    self.error = Some(format!("{} connection lost: {why}", link.via()));
                    self.link_deaf_since = None;
                    return true;
                }
            }
        }
        // The protocol names the conversation outright — no rollout to go looking for.
        if let (Some(id), Some(r)) = (link.conversation(), self.agent.as_mut()) {
            if r.tool == Tool::Codex && r.id.as_deref() != Some(id) {
                r.id = Some(id.to_string());
            }
        }
        if link.carries_background() {
            self.background = link.background();
        }
        let grok = self.agent.as_ref().is_some_and(|r| r.tool == Tool::Grok);
        let finished = link.take_finished();
        if grok {
            let asked = pumped.asked || (new_prompt && link.question().is_none());
            if asked {
                let question = match link.question() {
                    Some(q) => Some(q.text.clone()),
                    None => self.prompt.as_ref().and_then(|(p, _)| p.question.clone()),
                };
                self.notes.push(Notify {
                    title: Some("needs input".into()),
                    body: question,
                });
            }
            let asking = link.question().is_some() || self.prompt.is_some();
            if finished && !asking && self.background.is_none() {
                self.notes.push(Notify {
                    title: None,
                    body: Some("finished".into()),
                });
            }
        }
        true
    }

    /// The open question of a ready [`Link`], as what [`asking`](Self::asking) reports.
    pub fn link_asking(&self) -> Option<Asking> {
        let q = self.link.as_ref().filter(|l| l.ready())?.question()?;
        // One with nothing to pick and nothing to type (several questions at once)
        // is answered on the screen, so the screen is what gets reported.
        if q.options.is_empty() && !q.free_text {
            return None;
        }
        Some(Asking {
            since: q.since,
            prompt: Some(Prompt {
                question: Some(q.text.clone()),
                choices: q
                    .options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| crate::prompt::Choice {
                        n: i as u32 + 1,
                        label: label.clone(),
                        selected: false,
                    })
                    .collect(),
                yes_no: false,
                keyed: true,
                // No key to press — but it tells `plan` that words are an answer.
                write_in: q.free_text.then(String::new),
                notice: false,
            }),
            notification: None,
            detail: q.detail.clone(),
        })
    }

    /// What this agent is waiting on someone for, if anything: a question on its screen
    /// (one input just answered gets [`PROMPT_INPUT_GRACE`] to go away), or a bell or
    /// notification it raised that no input has answered yet — unless that was only a
    /// reminder (see [`REMINDER_AFTER`]). Only agents ask; it overrides
    /// [`working`](Self::working).
    pub fn asking(&self) -> Option<Asking> {
        let pane = self
            .pane
            .as_ref()
            .filter(|p| self.kind == Kind::Agent && p.is_running())?;
        // A ready link's question is the real one, options and all. Where the link
        // carries every question, the screen isn't read for them at all; where it
        // doesn't (Grok's menus), a prompt on screen still counts — but never the
        // notification latch, which a turn's own end raises too.
        let linked = self.link.as_ref().filter(|l| l.ready());
        if let Some(asking) = self.link_asking() {
            return Some(asking);
        }
        // A question the link has but can't put as options or take words for
        // (several at once) is answered on the screen, so the screen is read for it
        // — and it counts as asking even if nothing there can be parsed.
        let opaque = linked
            .and_then(|l| l.question())
            .filter(|q| q.options.is_empty() && !q.free_text);
        if opaque.is_none() && linked.is_some_and(|l| l.carries_questions()) {
            return None;
        }
        // The dialog of a question just answered through the link is still on screen
        // until the tool takes the answer: it is not a second question.
        let stale = |since: Instant| {
            linked.is_some()
                && self
                    .link_answered_at
                    .is_some_and(|at| since <= at && at.elapsed() < ANSWER_LANDS)
        };
        let answered = pane
            .input_at()
            .is_some_and(|t| t.elapsed() < PROMPT_INPUT_GRACE);
        let prompt = self
            .prompt
            .as_ref()
            .filter(|(_, since)| !answered && !stale(*since));
        let notice = self
            .notice
            .filter(|&(_, question)| question && linked.is_none())
            .and_then(|_| pane.asked());
        let since = match (prompt, &notice) {
            (None, None) => {
                return opaque.map(|q| Asking {
                    since: q.since,
                    prompt: None,
                    notification: Some(match &q.detail {
                        Some(detail) => format!("{} ({detail})", q.text),
                        None => q.text.clone(),
                    }),
                    detail: None,
                })
            }
            (Some((_, a)), Some((b, _))) => (*a).min(*b),
            (Some((_, a)), None) => *a,
            (None, Some((b, _))) => *b,
        };
        Some(Asking {
            since,
            prompt: prompt.map(|(p, _)| p.clone()),
            notification: notice.and_then(|(_, text)| text),
            detail: None,
        })
    }

    /// Whether a menu or dialog is up that a typed line's Enter could answer: a
    /// question the link reports with options, or any prompt on the screen as it is
    /// right now (re-read, not the tick's copy). Typing a prompt into that would be
    /// mmux approving something nobody approved.
    pub fn menu_open(&self) -> bool {
        let Some(pane) = self
            .pane
            .as_ref()
            .filter(|p| self.kind == Kind::Agent && p.is_running())
        else {
            return false;
        };
        let asked = self
            .link
            .as_ref()
            .and_then(|l| l.question())
            .is_some_and(|q| !q.options.is_empty() || !q.free_text);
        asked || crate::prompt::parse(&pane.screen_lines()).is_some()
    }

    /// Whether this agent is [asking](Self::asking) for someone — the sidebar's `?`.
    pub fn needs_input(&self) -> bool {
        self.asking().is_some()
    }

    /// Whether this session looks like it's actively working. OSC 9;4 progress is
    /// used with persistent screen indicators; animated terminal titles remain the
    /// fallback for older agents. A live busy indicator overrides stale idle progress
    /// or an `Action Required` title, and an agent
    /// [asking](Self::asking) for someone isn't working whatever its progress or
    /// title say — it's blocked on an answer. See the sidebar's `nav_row`.
    pub fn working(&self, within: Duration) -> bool {
        // A link knows: a turn is running, or it isn't. A broken one knows nothing,
        // and says so on the row instead of guessing.
        match self.link.as_ref().map(|l| (l.phase(), l.running())) {
            Some((Phase::Ready, running)) => {
                return self.is_running() && running && !self.needs_input()
            }
            Some((Phase::Broken(_), _)) => return false,
            _ => {}
        }
        self.is_running() && !self.needs_input() && self.screen_busy(within)
    }

    /// What the screen says about work: progress reports, a busy footer, a title
    /// still changing. All an agent without a ready link has to go on.
    fn screen_busy(&self, within: Duration) -> bool {
        self.pane.as_ref().is_some_and(|p| {
            agent_working(
                &p.title(),
                p.progress_active(),
                p.title_active(within),
                self.screen_working,
            )
        })
    }

    /// Whether this agent is *visibly* working right now — running with an active
    /// progress report, live busy control or still-changing title, exactly when its sidebar row
    /// shows the rotating spinner (see [`working`](Self::working) and the sidebar's
    /// `nav_row`). The close confirmation keys on this so it fires for the same agents that spin:
    /// an idle agent (running but quiet, showing the green `●`) reads as done and
    /// closes without a nag.
    pub fn busy(&self) -> bool {
        self.working(TITLE_IDLE)
    }

    /// How long this agent has shown no life — not worked, not been sent input —
    /// counting any [`idle_carry`](Self::idle_carry) from before a reopen. `None`
    /// until its pane has launched. What the idle-agent closer measures; unlike
    /// `mmux status`'s `idle_for_ms`, input it never acted on still counts as life.
    ///
    /// Activity in the first [`STARTUP_GRACE`] after a launch is the program drawing
    /// itself (a resumed conversation retitles its pane), not work, so it doesn't
    /// reset the clock.
    pub fn idle_for(&self) -> Option<Duration> {
        let launched = self.launched_at?;
        match self
            .last_working_at
            .max(self.last_input_at)
            .filter(|&t| t > launched + STARTUP_GRACE)
        {
            Some(active) => Some(active.elapsed()),
            None => Some(launched.elapsed() + self.idle_carry),
        }
    }

    /// Drain notifications captured from this session's pane, and those raised on its
    /// behalf, since the last call.
    pub fn take_notifications(&mut self) -> Vec<Notify> {
        let mut notes = self
            .pane
            .as_ref()
            .map(Pane::take_notifications)
            .unwrap_or_default();
        notes.append(&mut self.notes);
        notes
    }
}

/// Grok's title (`⚠ Action Required - ⠧ - Run tests… - Fix the parser - grok`) less
/// the alert, spinner and app name the sidebar row shows its own way: `Run tests… - Fix
/// the parser`. Detection reads the raw title.
fn grok_title(title: &str) -> &str {
    let title = title.strip_prefix("⚠ Action Required - ").unwrap_or(title);
    let title = match title.split_once(" - ") {
        Some((spinner, rest))
            if !spinner.is_empty()
                && spinner
                    .chars()
                    .all(|c| ('\u{2800}'..='\u{28ff}').contains(&c)) =>
        {
            rest
        }
        _ => title,
    };
    match title {
        "grok" => "",
        _ => title.strip_suffix(" - grok").unwrap_or(title).trim(),
    }
}

/// Whether a notification raised at `at` by an agent last active at `active` (worked,
/// or else launched) is a reminder rather than a question: it had been quiet for
/// [`REMINDER_AFTER`] already.
fn reminder(at: Instant, active: Option<Instant>) -> bool {
    active.is_some_and(|t| at.saturating_duration_since(t) >= REMINDER_AFTER)
}

fn agent_working(title: &str, progress: Option<bool>, title_active: bool, screen: bool) -> bool {
    screen || (!title.contains("Action Required") && progress.unwrap_or(title_active))
}

/// Look at the live footer, not scrollback or old transcript lines. These controls
/// persist throughout long tool calls even when titles and progress OSCs go quiet.
fn screen_working(lines: &[String]) -> bool {
    lines
        .iter()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(8)
        .any(|line| {
            let line = line.trim().to_lowercase();
            if line.starts_with(['>', '`', '"', '\'']) {
                return false;
            }
            line.contains("[stop]")
                || line.contains("esc to interrupt")
                || line
                    .trim_start_matches(|c: char| !c.is_alphanumeric())
                    .starts_with("working (")
        })
}

/// Resolve a config-relative `cwd` against the workspace `dir`.
pub fn resolve(dir: &Path, cwd: &Option<String>) -> PathBuf {
    match cwd {
        Some(c) => dir.join(c),
        None => dir.to_path_buf(),
    }
}

/// The user's login shell (`$SHELL`), falling back to `/bin/sh`. In a PTY this
/// starts interactively, so a plain terminal needs no extra args.
pub fn default_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
}

/// Resolve the editor command + any leading args: `$VISUAL` then `$EDITOR` (split
/// on whitespace so `"code -w"` works), else the first of `micro`, `nano`, `vim`, `vi`
/// found on `PATH` — falling back to `vi` (the near-universal last resort) if none are.
fn editor_command() -> (String, Vec<String>) {
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(v) = std::env::var(var) {
            let mut it = v.split_whitespace().map(str::to_string);
            if let Some(cmd) = it.next() {
                return (cmd, it.collect());
            }
        }
    }
    let cmd = ["micro", "nano", "vim", "vi"]
        .into_iter()
        .find(|c| on_path(c))
        .unwrap_or("vi");
    (cmd.to_string(), Vec::new())
}

/// Whether `bin` is found in any `PATH` entry.
fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| p.join(bin).is_file()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Resume, Tool, MMUX_NOTE};

    #[test]
    fn relative_process_commands_spawn_in_each_effective_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("mmux-process-{}", crate::agent::mint_uuid()));
        for (project, cwd) in [
            ("project", None),
            ("workspace/member", None),
            ("worktrees/feature", None),
            ("project", Some("tools")),
            ("project", Some(root.join("absolute-cwd").to_str().unwrap())),
        ] {
            let dir = root.join(project);
            let effective = resolve(&dir, &cwd.map(str::to_string));
            let scripts = effective.join("scripts");
            std::fs::create_dir_all(&scripts).unwrap();
            let script = scripts.join("testflight.sh");
            std::fs::write(&script, "#!/bin/sh\nprintf 'cwd=%s arg=%s env=%s\\n' \"$PWD\" \"$1\" \"$MMUX_TEST_VALUE\"\nexit 7\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let def = ProcessDef {
                name: "TestFlight".into(),
                cmd: "scripts/testflight.sh".into(),
                args: vec!["argument with spaces".into()],
                cwd: cwd.map(str::to_string),
                env: BTreeMap::from([("MMUX_TEST_VALUE".into(), "recipe env".into())]),
                autostart: false,
                stop: None,
            };
            let recipe = Recipe::process(&def, &dir);
            assert_eq!(recipe.cwd, effective);
            for cmd in [
                "scripts/testflight.sh".to_string(),
                "./scripts/testflight.sh".into(),
                script.to_string_lossy().into_owned(),
            ] {
                let mut recipe = recipe.clone();
                recipe.cmd = cmd;
                let mut s = Session::new("TestFlight".into(), Kind::Process, recipe, 0, &dir);
                s.spawn(24, 160);
                assert!(s.error.is_none(), "{:?}", s.error);
                let pane = s.pane.as_ref().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while pane.is_running() || pane.exit_code().is_none() {
                    assert!(Instant::now() < deadline, "script did not finish");
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(pane.exit_code(), Some(7));
                let output = pane.text_tail(10).unwrap();
                let canonical = std::fs::canonicalize(&effective).unwrap();
                assert!(
                    output.contains(&format!(
                        "cwd={} arg=argument with spaces env=recipe env",
                        canonical.display()
                    )),
                    "{output}"
                );
                assert!(matches!(s.status(), Status::Failed));
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_busy_controls_override_stale_idle_signals_and_clear_on_redraw() {
        for indicator in [
            "• Working (15m 36s • esc to interrupt)",
            "⠋ Thinking… [stop]",
            "Run xcodebuild tests [stop]",
            "• Working (15m 36s)",
        ] {
            let mut parser = tui_term::vt100::Parser::new(24, 100, 100);
            parser.process(format!("intermediate commentary\r\n{indicator}").as_bytes());
            let lines = parser.screen().rows(0, 100).collect::<Vec<_>>();
            assert!(screen_working(&lines), "{indicator}");
            assert!(agent_working(
                "Action Required",
                Some(false),
                false,
                screen_working(&lines)
            ));
            // The same marker in scrollback must not hold an idle agent busy.
            parser.process(b"\x1b[2J\x1b[HFinished.\r\n> ");
            let lines = parser.screen().rows(0, 100).collect::<Vec<_>>();
            assert!(!screen_working(&lines), "{indicator}");
            assert!(!agent_working(
                "Codex",
                Some(false),
                false,
                screen_working(&lines)
            ));
        }
        assert!(!agent_working("Action Required", Some(true), true, false));
        assert!(agent_working("Claude", Some(true), false, false));
        assert!(agent_working("Agent", None, true, false));
        assert!(!agent_working("Agent", Some(false), true, false));
        let history = ["• Working (10s)".into()]
            .into_iter()
            .chain((0..9).map(|n| format!("finished output {n}")))
            .collect::<Vec<_>>();
        assert!(!screen_working(&history));
        assert!(!screen_working(&[
            "The phrase Working ( means activity.".into(),
            "> quoted esc to interrupt".into()
        ]));
    }

    #[test]
    fn observe_keeps_static_codex_and_grok_busy_but_questions_win() {
        for indicator in [
            "• Working (15m 36s • esc to interrupt)",
            "⠋ Thinking… [stop]",
        ] {
            let recipe = Recipe {
                cmd: "sh".into(),
                args: vec!["-c".into(), r#"printf '\033]0;Action Required\007\033]9;4;0\007%s\n' "$MMUX_TEST_INDICATOR"; read answer"#.into()],
                cwd: std::env::temp_dir(),
                env: BTreeMap::from([("MMUX_TEST_INDICATOR".into(), indicator.into())]),
            };
            let mut s = Session::new(
                "fixture agent".into(),
                Kind::Agent,
                recipe,
                0,
                &std::env::temp_dir(),
            );
            s.spawn(24, 100);
            assert!(s.error.is_none(), "{:?}", s.error);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                s.observe();
                if s.screen_working {
                    break;
                }
                assert!(Instant::now() < deadline, "agent fixture did not draw");
                std::thread::sleep(Duration::from_millis(10));
            }
            // The screen's persistent marker matters even if the activity clocks
            // say it last worked minutes ago, as during an unchanging tool call.
            s.last_working_at = Some(Instant::now() - Duration::from_secs(360));
            assert!(s.busy());
            assert!(s.asking().is_none());
            s.prompt = Some((
                crate::prompt::parse(&["Proceed? [y/n]".into()]).unwrap(),
                Instant::now(),
            ));
            assert!(s.needs_input());
            assert!(
                !s.busy(),
                "a real permission question outranks the busy control"
            );
            s.kill();
        }
    }

    /// A Grok agent raises no notification of its own in mmux, so its session raises
    /// one when a question appears and one when its turn's `[stop]` footer goes.
    #[test]
    fn a_grok_agent_is_notified_for_when_it_asks_and_when_it_finishes() {
        let script = r#"printf '\033]0;grok\007   ◆ Waiting… [stop]\n  ┃  Proceed?\n  ┃  1 (●) Yes\n  ┃  2 (○) No\n\n  1/2:select\n'
read answer
printf '\033[2J\033[H   ◆ Running… [stop]\n'
read again
printf '\033[2J\033[H     Done.\n  ╭──╮\n  │ ❯│\n  ╰──╯\n'
read last"#;
        let recipe = Recipe {
            cmd: "sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };
        let mut s = Session::new("Grok".into(), Kind::Agent, recipe, 0, &std::env::temp_dir());
        s.agent = Some(Resume::restored(Tool::Grok, None));
        s.spawn(24, 100);
        assert!(s.error.is_none(), "{:?}", s.error);
        let observe_until = |s: &mut Session, done: &dyn Fn(&Session) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while {
                s.observe();
                !done(s)
            } {
                assert!(Instant::now() < deadline, "fixture did not draw");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        observe_until(&mut s, &|s| s.prompt.is_some());
        let notes = s.take_notifications();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title.as_deref(), Some("needs input"));
        assert_eq!(notes[0].body.as_deref(), Some("Proceed?"));

        // Answered, it works on — nothing to say until the footer goes.
        s.pane.as_ref().unwrap().input(b"1\n".to_vec());
        observe_until(&mut s, &|s| s.prompt.is_none() && s.screen_working);
        assert!(s.take_notifications().is_empty());
        s.pane.as_ref().unwrap().input(b"\n".to_vec());
        observe_until(&mut s, &|s| !s.screen_working);
        let notes = s.take_notifications();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].body.as_deref(), Some("finished"));
        s.observe();
        assert!(s.take_notifications().is_empty(), "once per turn");
        s.kill();
    }

    fn agent(cmd: &str, resume: Resume) -> Session {
        let recipe = Recipe {
            cmd: cmd.into(),
            args: vec!["--x".into()],
            cwd: PathBuf::from("/p"),
            env: BTreeMap::new(),
        };
        let mut s = Session::new("A".into(), Kind::Agent, recipe, 0, Path::new("/p"));
        s.agent = Some(resume);
        s.mmux_note = Some(MMUX_NOTE.into());
        s
    }

    /// The clock the idle-agent closer reads: life after launch resets it, start-up
    /// noise and input-less quiet don't, and a reopen's carry adds on.
    #[test]
    fn grok_titles_drop_what_the_row_already_shows() {
        for (raw, shown) in [
            (
                "⚠ Action Required - ⠧ - Remove ex.html and fetch… - Shell touch - grok",
                "Remove ex.html and fetch… - Shell touch",
            ),
            (
                "⠋ - Wait 45 seconds… - Sleep then add subtract to calc.py - grok",
                "Wait 45 seconds… - Sleep then add subtract to calc.py",
            ),
            (
                "Sleep then add subtract to calc.py - grok",
                "Sleep then add subtract to calc.py",
            ),
            ("grok", ""),
            ("Fix - the - parser", "Fix - the - parser"),
            ("Port to pygrok", "Port to pygrok"),
        ] {
            assert_eq!(grok_title(raw), shown, "{raw}");
        }
    }

    #[test]
    fn idle_for_ignores_startup_noise_and_counts_the_carry() {
        // Minutes, not hours, of `Instant` arithmetic: a freshly booted CI machine
        // can't reach further back than its uptime.
        let (min, hour) = (Duration::from_secs(60), Duration::from_secs(3600));
        let mut s = agent("claude", Resume::restored(Tool::Claude, None));
        assert_eq!(s.idle_for(), None, "never launched");

        let launched = Instant::now() - 3 * min;
        s.launched_at = Some(launched);
        s.idle_carry = 30 * hour;
        // A retitle right after the (resumed) launch is not work: the carry still counts.
        s.last_working_at = Some(launched + Duration::from_secs(5));
        assert!(s.idle_for().unwrap() >= 30 * hour + 3 * min);

        // Real work later on resets the clock to that moment, carry and all.
        s.last_working_at = Some(Instant::now() - min);
        let idle = s.idle_for().unwrap();
        assert!(idle >= min && idle < 2 * min);

        // So does input it was sent, even before it acts on it.
        s.last_input_at = Some(Instant::now());
        assert!(s.idle_for().unwrap() < Duration::from_secs(5));
    }

    /// A permission prompt notifies as the agent stops working; "still waiting" pings
    /// come long after it went quiet.
    #[test]
    fn a_notification_long_after_the_last_work_is_a_reminder() {
        let now = Instant::now();
        let worked = now - Duration::from_secs(2);
        assert!(!reminder(now, Some(worked)));
        assert!(reminder(now, Some(now - Duration::from_secs(61))));
        // Unknown activity: count it as a question.
        assert!(!reminder(now, None));
    }

    #[test]
    fn mmux_note_goes_before_codex_resume_and_claude_prompt() {
        let mut s = agent("codex", Resume::restored(Tool::Codex, Some("abc".into())));
        let args = s.launch_argv(&[]);
        assert_eq!(args[..2], ["--x", "-c"]);
        assert_eq!(args[3..], ["resume", "abc"]);

        let mut s = agent("claude", Resume::restored(Tool::Claude, Some("id".into())));
        s.first_prompt = Some("-p".into());
        let args = s.launch_argv(&[]);
        assert_eq!(
            args,
            [
                "--x",
                "--append-system-prompt",
                MMUX_NOTE,
                "--resume",
                "id",
                "--",
                "-p"
            ]
        );

        s.mmux_note = None;
        assert_eq!(s.launch_argv(&[]), ["--x", "--resume", "id"]);
    }
}
