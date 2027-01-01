//! The command side of the [control socket](crate::control): `mmux ls`, `status`,
//! `read`, `last`, `send`, `keys`, `answer`, `new`, `start`, `stop`, `restart`, `close`, `wait`,
//! `ask`, `worktree new|rm`, `commit [cancel]`, `reload`. Each parses its arguments, finds the right running session
//! ([`crate::control::locate`]), sends its request(s) and prints the answer — as
//! text for people, or JSON with `--json` for scripts and agents.
//!
//! Three verbs do more than one round trip, all on this side of the socket so the UI
//! thread never blocks or does file IO for them: `last` reads the agent's transcript
//! itself (the server only says where it is), `wait` polls `status`, and `ask` chains
//! `new`/`send` → `wait` → `last`. `wait --last` appends that same reply after a
//! successful wait.

use crate::agent::Turn;
use crate::control::{
    self, CallError, Cmd, CommitDone, CommitThen, Done, LastInfo, Listing, NewKind, ProjectInfo,
    ReadOut, ReloadDone, Reply, Request, Response, SessionInfo, StatusInfo, WorktreeDone,
};
use anyhow::{bail, Result};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How often `wait` asks for a session's state.
const POLL_EVERY: Duration = Duration::from_millis(250);
/// `wait`'s default: an agent quiet this long after working counts as done.
const DEFAULT_SETTLE: Duration = Duration::from_millis(1500);
/// `wait`/`ask` give up after this long by default.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
/// Input the agent never visibly started on (it answered too fast to be seen working,
/// or it ignored it) stops holding `wait` up after this long.
const INPUT_GRACE: Duration = Duration::from_secs(20);
/// How long a Claude agent's transcript may hold `wait` up after the screen went
/// quiet — past this, a turn that still looks open (an unrecognized record) yields to
/// the working signal rather than to the timeout.
const TRANSCRIPT_GRACE: Duration = Duration::from_secs(30);
/// Exit status for a `wait`/`ask` that ran out of time (errors are 1).
const EXIT_TIMEOUT: i32 = 2;
/// Exit status for a `wait`/`ask` that stopped because the agent is asking for input —
/// it is blocked, not finished.
const EXIT_NEEDS_INPUT: i32 = 3;
/// Process failure has its own code so child exits 2/3 cannot look like timeout/input.
const EXIT_PROCESS_FAILED: i32 = 4;
/// A control request has no definitive reply and may still be applied.
const EXIT_OUTCOME_UNKNOWN: i32 = 5;
/// How long an agent must have been asking before `wait` stops for it, so a menu that
/// only flashes past mid-turn doesn't end the wait.
const ASK_SETTLE: Duration = Duration::from_millis(500);
/// How long a linked agent's turn must have been over before `wait` calls it done:
/// the end is an event, not a guess, so only long enough for a queued prompt or a
/// follow-up question to show.
const LINK_SETTLE: Duration = Duration::from_millis(400);
/// How long `send` waits to learn what became of a prompt. The server gives up on
/// one (`unconfirmed`) sooner than this.
const DELIVERY_WAIT: Duration = Duration::from_secs(30);

/// The verbs this module owns — checked by [`crate::cli`] before anything else.
pub const VERBS: &[&str] = &[
    "ls",
    "status",
    "read",
    "last",
    "send",
    "keys",
    "answer",
    "new",
    "start",
    "stop",
    "restart",
    "close",
    "wait",
    "ask",
    "worktree",
    "commit",
    "reload",
    "steer",
    "interrupt",
];

/// Whether `arg` is a control verb.
fn is_verb(arg: &str) -> bool {
    VERBS.contains(&arg)
}

/// Whether this command line is a control call: its first positional is a verb, so
/// `mmux --json ls` and `mmux -C dir status` route here just like `mmux ls --json`.
pub fn is_call(args: &[String]) -> bool {
    match parse(args) {
        Ok(a) => is_verb(&a.verb),
        // Malformed (`mmux send s3 -C`), but aimed at a verb: let `run` report it.
        Err(_) => args.iter().any(|a| is_verb(a)),
    }
}

/// Parsed command line: positionals plus the flags any verb may take.
#[derive(Default, Debug, PartialEq)]
struct Args {
    verb: String,
    pos: Vec<String>,
    json: bool,
    dir: Option<PathBuf>,
    lines: Option<usize>,
    no_enter: bool,
    force: bool,
    project: Option<String>,
    command: Option<String>,
    prompt: Option<String>,
    help: bool,
    /// `wait --exit`: until the session ends, not until it goes idle.
    exit: bool,
    /// `wait`/`ask --no-background`: done at an idle prompt, even with background
    /// work still running (see [`crate::background`]).
    no_background: bool,
    /// `start`/`restart --wait`: wait on the id returned by the action.
    wait: bool,
    tail: Option<usize>,
    timeout: Option<Duration>,
    settle: Option<Duration>,
    /// `ask --to <t>`: an existing agent instead of a new one.
    to: Option<String>,
    /// `ask`/`worktree new --agent <template>`.
    agent: Option<String>,
    /// `ask --close`: close the agent once it has answered.
    close: bool,
    /// `commit -m`.
    message: Option<String>,
    /// `commit --push` / `--merge`.
    push: bool,
    merge: bool,
    /// `commit --in`: schedule rather than commit now.
    delay: Option<Duration>,
    /// `answer --dismiss`: clear the agent's notification without answering.
    dismiss: bool,
    /// `answer --text`: type the answer as a reply, whatever is on screen.
    text: bool,
    /// `wait --last` (and `start`/`restart --wait --last`): after a successful wait,
    /// print the same reply `mmux last` would.
    last: bool,
    /// `worktree rm --confirm`: go through with removing the caller's own worktree.
    /// Deliberately left out of every help text, so an agent only learns it from the
    /// warning a first, unconfirmed attempt prints.
    confirm: bool,
}

fn parse(args: &[String]) -> Result<Args> {
    let mut out = Args::default();
    let mut it = args.iter();
    let mut flags = true;
    while let Some(a) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))
        };
        match a.as_str() {
            "--" if flags => flags = false,
            "--json" if flags => out.json = true,
            "-C" | "--dir" if flags => out.dir = Some(PathBuf::from(value(a)?)),
            "-n" | "--lines" if flags => {
                let v = value(a)?;
                out.lines = Some(
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("bad line count `{v}`"))?,
                );
            }
            "--no-enter" if flags => out.no_enter = true,
            "-f" | "--force" if flags => out.force = true,
            "--confirm" if flags => out.confirm = true,
            "--dismiss" if flags => out.dismiss = true,
            "--text" if flags => out.text = true,
            "--last" if flags => out.last = true,
            "-p" | "--project" if flags => out.project = Some(value(a)?),
            "--cmd" if flags => out.command = Some(value(a)?),
            "--prompt" if flags => out.prompt = Some(value(a)?),
            "--idle" if flags => out.exit = false,
            "--exit" if flags => out.exit = true,
            "--no-background" if flags => out.no_background = true,
            "--wait" if flags => out.wait = true,
            "--tail" if flags => {
                let v = value(a)?;
                out.tail = Some(
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("bad line count `{v}`"))?,
                );
            }
            "-t" | "--timeout" if flags => out.timeout = Some(duration(&value(a)?)?),
            "--settle" if flags => out.settle = Some(duration(&value(a)?)?),
            "--to" if flags => out.to = Some(value(a)?),
            "--agent" if flags => out.agent = Some(value(a)?),
            "--close" if flags => out.close = true,
            "-m" | "--message" if flags => out.message = Some(value(a)?),
            "--push" if flags => out.push = true,
            "--merge" if flags => out.merge = true,
            "--in" if flags => out.delay = Some(duration(&value(a)?)?),
            "-h" | "--help" if flags => out.help = true,
            // The first positional is the verb, wherever the flags put it.
            _ if out.verb.is_empty() => {
                if flags && a.starts_with('-') {
                    anyhow::bail!("unknown flag `{a}`");
                }
                out.verb = a.clone();
            }
            _ => out.pos.push(a.clone()),
        }
    }
    Ok(out)
}

/// Run a control verb (the first positional) and exit non-zero on failure.
pub fn run(args: &[String]) -> Result<()> {
    let a = parse(args).unwrap_or_else(|e| {
        // A flag short of its value: still answer in JSON when it was asked for.
        let json = args.iter().any(|x| x == "--json");
        fail(
            &Args {
                json,
                ..Args::default()
            },
            e.to_string(),
        )
    });
    if a.help {
        print_help();
        return Ok(());
    }
    if let Some(msg) = rejected_flag(&a) {
        fail(&a, msg);
    }
    // The multi-step verbs check their own arguments; everything else is one request.
    let cmd = match a.verb.as_str() {
        "last" | "wait" | "ask" => None,
        // Through `fail`, so a usage error is still JSON under `--json`.
        _ => Some(build(&a).unwrap_or_else(|e| fail(&a, e.to_string()))),
    };
    if a.verb == "ask" && a.pos.is_empty() {
        fail(
            &a,
            "`mmux ask` needs a prompt (or `-` to read it from stdin)",
        );
    }
    if matches!(a.verb.as_str(), "last" | "wait") && a.pos.is_empty() {
        fail(
            &a,
            format!(
                "`mmux {}` needs a target — an id (s3), a name (\"Claude #1\"), project/name, or self",
                a.verb
            ),
        );
    }
    let sock = match control::locate(a.dir.as_deref()) {
        Ok(s) => s,
        Err(e) => fail(&a, e),
    };
    let ctx = Ctx::new(sock, a.dir.as_deref());
    let Some(cmd) = cmd else {
        return match a.verb.as_str() {
            "last" => run_last(&a, &ctx),
            "wait" => run_wait(&a, &ctx),
            _ => run_ask(&a, &ctx),
        };
    };
    let resp = match control::call(&ctx.sock, &ctx.request(cmd)) {
        Ok(r) => r,
        Err(e) => fail(&a, e),
    };
    if !resp.ok {
        fail_response(&a, resp, 1);
    }
    if a.wait {
        let done: Done = serde_json::from_value(resp.data)?;
        return run_wait_target(&a, &ctx, &done.session.id);
    }
    if matches!(a.verb.as_str(), "send" | "steer") {
        return report_delivery(&a, &ctx, resp);
    }
    if a.json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        return Ok(());
    }
    print_human(&a, resp)
}

/// A flag that doesn't belong on this verb, with the message `run` exits on.
fn rejected_flag(a: &Args) -> Option<&'static str> {
    if a.wait && !matches!(a.verb.as_str(), "start" | "restart") {
        Some("`--wait` is for `start` or `restart`")
    } else if a.no_background && !matches!(a.verb.as_str(), "wait" | "ask") {
        Some("`--no-background` is for `wait` or `ask`")
    } else if a.tail.is_some() && a.verb != "wait" && !a.wait {
        Some("`--tail` requires `wait` or `start`/`restart --wait`")
    } else if a.last && a.verb != "wait" && !a.wait {
        Some("`--last` requires `wait` or `start`/`restart --wait`")
    } else {
        None
    }
}

/// Turn the parsed command line into the request's verb.
fn build(a: &Args) -> Result<Cmd> {
    let target = || -> Result<String> {
        match a.pos.first() {
            Some(t) => Ok(t.clone()),
            None => bail!("`mmux {}` needs a target — an id (s3), a name (\"Claude #1\"), project/name, or self", a.verb),
        }
    };
    Ok(match a.verb.as_str() {
        "ls" => Cmd::Ls,
        "status" => Cmd::Status { target: target()? },
        "read" => Cmd::Read {
            target: target()?,
            lines: a.lines,
        },
        "send" => {
            let mut text = a.pos[1.min(a.pos.len())..].join(" ");
            // `-` reads the text from stdin — the way to send a multi-line prompt.
            if text == "-" {
                text = stdin_text()?;
            }
            Cmd::Send {
                target: target()?,
                text,
                enter: !a.no_enter,
            }
        }
        "steer" => {
            let mut text = a.pos[1.min(a.pos.len())..].join(" ");
            if text == "-" {
                text = stdin_text()?;
            }
            if text.trim().is_empty() {
                bail!("`mmux steer` needs a target and the text to add to its turn");
            }
            Cmd::Steer {
                target: target()?,
                text,
            }
        }
        "interrupt" => Cmd::Interrupt { target: target()? },
        "keys" => {
            if a.pos.len() < 2 {
                bail!(
                    "`mmux keys` needs a target and at least one key (Enter, C-c, Escape, Up, …)"
                );
            }
            Cmd::Keys {
                target: target()?,
                keys: a.pos[1..].to_vec(),
            }
        }
        "new" => {
            let kind = match a.pos.first().map(String::as_str) {
                Some("agent") => NewKind::Agent,
                Some("terminal" | "term") => NewKind::Terminal,
                _ => bail!("use `mmux new agent [template]` or `mmux new terminal [--cmd …]`"),
            };
            let prompt = match a.prompt.as_deref() {
                Some("-") => Some(stdin_text()?),
                other => other.map(str::to_string),
            };
            Cmd::New {
                kind,
                template: a.pos.get(1).cloned(),
                project: a.project.clone(),
                command: a.command.clone(),
                prompt,
            }
        }
        "answer" => {
            let answer = a.pos[1.min(a.pos.len())..].join(" ");
            if answer.trim().is_empty() && !a.dismiss {
                bail!(
                    "`mmux answer` needs a target and an answer: a choice number (2), yes/no, an option's text, a notice's `continue`, or a reply — or --dismiss"
                );
            }
            Cmd::Answer {
                target: target()?,
                answer: Some(answer).filter(|t| !t.trim().is_empty()),
                dismiss: a.dismiss,
                // `--force` reads as the same thing here: do it anyway.
                text: a.text || a.force,
            }
        }
        "start" => Cmd::Start { target: target()? },
        "stop" => Cmd::Stop {
            target: target()?,
            force: a.force,
        },
        "restart" => Cmd::Restart { target: target()? },
        "close" => Cmd::Close {
            target: target()?,
            force: a.force,
        },
        "worktree" => match a.pos.first().map(String::as_str) {
            Some("new" | "add") => {
                if a.command.is_some() {
                    bail!("--cmd is for terminals — start an agent in the worktree with --agent/--prompt");
                }
                let prompt = match a.prompt.as_deref() {
                    Some("-") => Some(stdin_text()?),
                    other => other.map(str::to_string),
                };
                Cmd::WorktreeNew {
                    branch: a.pos.get(1).cloned(),
                    project: a.project.clone(),
                    agent: a.agent.clone(),
                    prompt,
                }
            }
            Some("rm" | "remove") => match a.pos.get(1) {
                Some(t) => Cmd::WorktreeRm {
                    target: t.clone(),
                    force: a.force,
                    confirm: a.confirm,
                },
                None => bail!("`mmux worktree rm` needs the worktree's branch (see `mmux ls`)"),
            },
            _ => bail!("use `mmux worktree new [branch]` or `mmux worktree rm <branch>`"),
        },
        "commit" => match a.pos.first().map(String::as_str) {
            Some("cancel") => Cmd::CommitCancel {
                project: a.project.clone(),
            },
            Some(other) => bail!(
                "unexpected `{other}` — the message goes in -m: `mmux commit -m \"…\"`, or `mmux commit cancel`"
            ),
            None => {
                let then = match (a.push, a.merge) {
                    (true, true) => bail!("--push or --merge, not both"),
                    (true, false) => CommitThen::Push,
                    (false, true) => CommitThen::Merge,
                    (false, false) => CommitThen::Nothing,
                };
                let message = match a.message.as_deref() {
                    Some("-") => Some(stdin_text()?),
                    other => other.map(str::to_string),
                };
                if message.as_deref().is_some_and(|m| m.trim().is_empty()) {
                    bail!("the message is empty — leave out -m to have one generated");
                }
                Cmd::Commit {
                    project: a.project.clone(),
                    message,
                    then,
                    delay_ms: a.delay.map(|d| d.as_millis() as u64),
                }
            }
        },
        "reload" => Cmd::Reload,
        other => bail!("unknown command `{other}`"),
    })
}

/// All of stdin, minus trailing newlines — a `-` prompt.
fn stdin_text() -> Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let trimmed = text.trim_end_matches('\n').len();
    text.truncate(trimmed);
    Ok(text)
}

/// Report a refusal or an uncertain outcome, preserving its machine-readable marker.
fn fail(a: &Args, error: impl Into<CallError>) -> ! {
    fail_response(a, error.into().response(), 1)
}

/// [`fail`], with a chosen exit status (a timeout is 2).
fn fail_with(a: &Args, msg: String, code: i32) -> ! {
    fail_response(a, Response::err(msg), code)
}

fn fail_response(a: &Args, resp: Response, code: i32) -> ! {
    let code = if resp.outcome_unknown {
        EXIT_OUTCOME_UNKNOWN
    } else {
        code
    };
    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).unwrap_or_default()
        );
    } else {
        eprintln!("mmux: {}", resp.error.unwrap_or_else(|| "failed".into()));
    }
    std::process::exit(code);
}

/// Everything a request carries besides its verb, fixed for the whole command.
struct Ctx {
    sock: PathBuf,
    caller: Option<String>,
    cwd: Option<String>,
    depth: u32,
}

impl Ctx {
    fn new(sock: PathBuf, dir: Option<&Path>) -> Ctx {
        // Only a caller talking to *its own* mmux names itself: an `s3` means nothing
        // in another session, and would resolve `self` to a stranger there.
        let own = std::env::var_os("MMUX_SOCKET").is_some_and(|s| PathBuf::from(s) == sock);
        // `-C <dir>` stands in for the caller's directory, so a bare name or `new`
        // resolves in the project it points at. Made absolute here: the server would
        // resolve a relative path against its own cwd.
        let cwd = std::env::current_dir().ok().map(|here| match dir {
            Some(d) => here.join(d),
            None => here,
        });
        Ctx {
            caller: own
                .then(|| std::env::var("MMUX_SESSION").ok())
                .flatten()
                .filter(|s| !s.is_empty()),
            cwd: cwd.map(|d| d.to_string_lossy().into_owned()),
            depth: std::env::var("MMUX_DEPTH")
                .ok()
                .and_then(|d| d.parse().ok())
                .unwrap_or(0),
            sock,
        }
    }

    fn request(&self, cmd: Cmd) -> Request {
        Request {
            caller: self.caller.clone(),
            cwd: self.cwd.clone(),
            depth: self.depth,
            cmd,
        }
    }

    /// One round trip; a refusal comes back as `Err` with mmux's own message.
    fn call(&self, cmd: Cmd) -> Result<Value, CallError> {
        control::call(&self.sock, &self.request(cmd))?.into_result()
    }

    fn status(&self, target: &str) -> Result<StatusInfo, CallError> {
        let data = self.call(Cmd::Status {
            target: target.to_string(),
        })?;
        serde_json::from_value(data).map_err(|e| e.to_string().into())
    }

    /// The agent's last reply: from its transcript when mmux knows which one, else
    /// its screen.
    fn last(&self, target: &str) -> Result<Reply, CallError> {
        let data = self.call(Cmd::Last {
            target: target.to_string(),
        })?;
        let info: LastInfo = serde_json::from_value(data).map_err(|e| e.to_string())?;
        let transcript = match (info.tool, info.session_id.as_deref(), &info.transcripts) {
            (Some(tool), Some(id), Some(root)) => {
                crate::agent::last_reply(tool, id, Path::new(&info.cwd), Path::new(root))
            }
            _ => None,
        };
        // What its link delivered is the turn's final message itself. A launch that
        // hasn't finished a turn yet (just resumed) has none: its transcript does.
        let (reply, source) = match (info.reply, transcript) {
            (Some(text), _) => (text, "link"),
            (None, Some(text)) => (text, "transcript"),
            (None, None) => (info.screen, "screen"),
        };
        Ok(Reply {
            id: info.id,
            name: info.name,
            reply,
            source: source.to_string(),
        })
    }
}

/// How a `wait` ended.
#[derive(Debug)]
enum WaitEnd {
    /// The condition held; the session's last state (`None`: it's gone).
    Done(Option<StatusInfo>),
    TimedOut(Option<StatusInfo>),
    /// The agent is asking for input (see [`is_asking`]) — blocked, not done.
    NeedsInput(StatusInfo),
}

/// Whether a running agent has been asking for input for at least [`ASK_SETTLE`].
fn is_asking(s: &SessionInfo) -> bool {
    s.status == "running"
        && s.needs_input
            .as_ref()
            .is_some_and(|n| n.since_ms >= ASK_SETTLE.as_millis() as u64)
}

/// Whether an agent has finished with what it was given: quiet (not working, nothing
/// queued for it) for at least `settle`, and it either worked since the last input,
/// was never sent any, or ignored it for longer than [`INPUT_GRACE`]. With
/// `background`, quiet also means no background work for `settle` — it would wake
/// the agent, and the gap before the turn that starts shouldn't read as done. A
/// session that is no longer running is finished too — it won't do anything more.
fn is_idle(s: &SessionInfo, settle: Duration, background: bool) -> bool {
    if s.status != "running" {
        return true;
    }
    let settle = settle.as_millis() as u64;
    let unwoken = !background
        || (s.background.is_none() && s.background_idle_ms.is_none_or(|ms| ms >= settle));
    let quiet = !s.working && !s.input_pending && unwoken && s.idle_for_ms.unwrap_or(0) >= settle;
    let answered = match s.input_age_ms {
        None => true,
        Some(age) => s.worked_since_input || age >= INPUT_GRACE.as_millis() as u64,
    };
    quiet && answered
}

/// "Done", for an agent with a direct connection: `None` while the connection isn't
/// up (the screen heuristics still answer then — it is booting). Once it is, the
/// turn is over when the agent said so: no turn running, no prompt of ours still on
/// its way in, and (with `background`) no background work left that would wake it.
fn link_idle(s: &SessionInfo, background: bool) -> Option<bool> {
    let link = s.link.as_ref().filter(|l| l.state == "ready")?;
    if s.status != "running" {
        return Some(true);
    }
    // `unconfirmed` too: a prompt went in and nothing was heard of it, which is not
    // the agent being done (`wait_for` ends on it with the unknown-outcome exit).
    let undelivered = link
        .delivery
        .as_ref()
        .is_some_and(|d| matches!(d.state.as_str(), "pending" | "queued" | "unconfirmed"));
    // A question it just asked is not held yet (`is_asking` wants it to last), but
    // an agent with one open is not done either.
    Some(
        !link.turn
            && s.needs_input.is_none()
            && !undelivered
            && !s.input_pending
            && !(background && s.background.is_some())
            && s.idle_for_ms.unwrap_or(0) >= LINK_SETTLE.as_millis() as u64,
    )
}

/// Whether a linked, running agent's last prompt went [unconfirmed](link_idle) and
/// no turn has been reported since.
fn unheard(s: &SessionInfo) -> bool {
    s.status == "running"
        && s.link.as_ref().is_some_and(|l| {
            !l.turn
                && l.state != "broken"
                && l.delivery
                    .as_ref()
                    .is_some_and(|d| d.state == "unconfirmed")
        })
}

/// After `send`/`steer`: for an agent with a direct connection, wait for what became
/// of the prompt and say so — `accepted` (its turn started, or took it), `queued`
/// (it waits behind the running turn), `failed` (exit 1) or `unconfirmed` (typed,
/// but no turn was seen to start: exit 5, like any unknown outcome). Anything else
/// was typed into a terminal, and is reported as that.
fn report_delivery(a: &Args, ctx: &Ctx, resp: Response) -> Result<()> {
    let mut done: Done = serde_json::from_value(resp.data.clone())?;
    let sent = |s: &SessionInfo| s.link.as_ref().and_then(|l| l.delivery.clone());
    let Some(first) = sent(&done.session).filter(|_| !a.no_enter) else {
        if a.json {
            println!("{}", serde_json::to_string_pretty(&resp)?);
            return Ok(());
        }
        return print_human(a, resp);
    };
    let deadline = Instant::now() + DELIVERY_WAIT;
    let mut delivery = first.clone();
    // `queued` is an answer already when the agent is mid-turn; `pending` isn't.
    while delivery.state == "pending" && Instant::now() < deadline {
        std::thread::sleep(POLL_EVERY);
        let now = match ctx.status(&done.session.id) {
            Ok(s) => s.session,
            Err(e) => fail(a, e),
        };
        delivery = match sent(&now) {
            Some(d) if d.seq == first.seq => d,
            // Another send took its place: what became of ours is no longer known.
            _ => crate::link::DeliveryInfo {
                seq: first.seq,
                state: "unconfirmed".into(),
                error: None,
            },
        };
        done.session = now;
    }
    let who = format!("{} {}", done.session.id, done.session.name);
    let (line, code) = match delivery.state.as_str() {
        "accepted" => (format!("{who} — accepted"), 0),
        "queued" => (
            format!("{who} — queued behind its running turn"),
            0,
        ),
        "failed" => (
            format!(
                "{who} — failed: {}",
                delivery.error.as_deref().unwrap_or("the agent refused it")
            ),
            1,
        ),
        _ => (
            format!(
                "{who} — unconfirmed: the prompt was typed, but no turn was seen to start (check `mmux status {}`)",
                done.session.id
            ),
            EXIT_OUTCOME_UNKNOWN,
        ),
    };
    if a.json {
        let mut data = serde_json::to_value(&done)?;
        data["delivery"] = delivery.state.clone().into();
        let mut response = Response::ok(data);
        if code != 0 {
            response.ok = false;
            response.error = Some(line);
            response.outcome_unknown = code == EXIT_OUTCOME_UNKNOWN;
        }
        print_json(&response);
    } else if code == 0 {
        println!("{line}");
    } else {
        eprintln!("mmux: {line}");
    }
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Processes finish only after their child is reaped and all output is drained.
/// A queued worktree handover may still show the previous run's exit status.
fn process_finished(s: &SessionInfo) -> bool {
    !s.start_pending && s.status != "running" && s.exit_code.is_some()
}

fn process_result(s: &SessionInfo) -> i32 {
    if s.exit_code == Some(0) {
        0
    } else {
        EXIT_PROCESS_FAILED
    }
}

/// The transcript half of "done", for a Claude agent that was sent input: its record
/// of the turn must have come to rest too (see [`crate::agent::Turn`]). The working
/// signal alone can be fooled — a boot-time title flash reads as "worked since the
/// input" before a launch-argument prompt is even underway. Anything that can't be
/// judged (another tool, no transcript tree, no input) passes, as does an agent quiet
/// for [`TRANSCRIPT_GRACE`]. Only called once [`is_idle`] holds, so the file is read
/// only then.
fn turn_settled(info: Option<&LastInfo>, s: &SessionInfo) -> bool {
    let Some(info) = info else { return true };
    let (Some(crate::agent::Tool::Claude), Some(id), Some(root), Some(age)) = (
        info.tool,
        info.session_id.as_deref(),
        info.transcripts.as_deref(),
        s.input_age_ms,
    ) else {
        return true;
    };
    if s.status != "running" || s.idle_for_ms.unwrap_or(0) >= TRANSCRIPT_GRACE.as_millis() as u64 {
        return true;
    }
    let Some(since) = SystemTime::now().checked_sub(Duration::from_millis(age)) else {
        return true;
    };
    match crate::agent::claude_turn(id, Path::new(&info.cwd), Path::new(root), since) {
        Turn::Unknown | Turn::Settled => true,
        // Nothing recorded since: not started yet — or the input was no prompt at all.
        Turn::Pending => age >= INPUT_GRACE.as_millis() as u64,
        Turn::Open => false,
    }
}

/// Poll `target` until it is idle (or, with `exit`, until it stops running or goes
/// away), or `timeout` passes. Idle includes no background work unless `background`
/// is off (`--no-background`). The target is pinned to its id first, so a name can't
/// drift to another session midway.
fn wait_for(
    ctx: &Ctx,
    target: &str,
    exit: bool,
    timeout: Duration,
    settle: Duration,
    background: bool,
    sent: Option<u64>,
) -> Result<WaitEnd, CallError> {
    // An absurd `-t` overflows the clock: that is simply no deadline.
    let deadline = Instant::now().checked_add(timeout);
    let first = ctx.status(target)?;
    let id = first.session.id.clone();
    let process = first.session.kind == "process";
    // Where an agent's transcript is: fixed for the session, so asked once. Only a
    // Claude agent's is read (see `turn_settled`); anything else ignores it.
    let transcript = match (exit, first.session.kind.as_str()) {
        (false, "agent") => match ctx.call(Cmd::Last { target: id.clone() }) {
            Ok(data) => serde_json::from_value::<LastInfo>(data).ok(),
            Err(e) if e.outcome_unknown => return Err(e),
            Err(_) => None,
        },
        _ => None,
    };
    let mut last = Some(first);
    loop {
        if let Some(s) = &last {
            if process && !s.session.start_pending && s.session.status == "stopped" {
                return Err(format!(
                    "{id}: process is not started — `mmux start` it first{}",
                    s.session
                        .error
                        .as_ref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                )
                .into());
            }
            // Blocked on a question, it will neither finish nor exit: say so, whichever
            // way the caller is waiting.
            if is_asking(&s.session) {
                return Ok(WaitEnd::NeedsInput(s.clone()));
            }
            // A lost connection can't say when the turn ends, and the screen is not
            // asked instead: better an error than a guess passed off as "done".
            if let Some(why) = s
                .session
                .link
                .as_ref()
                .filter(|l| l.state == "broken" && !exit && s.session.status == "running")
            {
                return Err(format!(
                    "{id}: its {} connection is lost ({}) — `mmux read {id}` shows its screen, `mmux restart {id}` reconnects",
                    why.via,
                    why.error.as_deref().unwrap_or("no reason given")
                )
                .into());
            }
            // The prompt this wait is for was refused: there is no turn to wait for,
            // and the reply on record is an older one.
            if let Some(d) = s
                .session
                .link
                .as_ref()
                .and_then(|l| l.delivery.as_ref())
                .filter(|d| Some(d.seq) == sent && d.state == "failed")
            {
                return Err(format!(
                    "{id}: the prompt failed: {}",
                    d.error.as_deref().unwrap_or("the agent refused it")
                )
                .into());
            }
            // A prompt that was typed in and never seen to start a turn: whether the
            // agent is working on it is not known, so neither is "done".
            if !exit && unheard(&s.session) {
                return Err(CallError {
                    message: format!(
                        "{id}: its last prompt was typed in, but its {} never reported a turn starting — it may be working unseen. `mmux read {id}` shows its screen",
                        s.session.link.as_ref().map_or("connection", |l| l.via.as_str())
                    ),
                    outcome_unknown: true,
                });
            }
            let done = if process {
                process_finished(&s.session)
            } else {
                match exit {
                    true => s.session.status != "running",
                    false => link_idle(&s.session, background).unwrap_or_else(|| {
                        is_idle(&s.session, settle, background)
                            && turn_settled(transcript.as_ref(), &s.session)
                    }),
                }
            };
            if done {
                return Ok(WaitEnd::Done(last));
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(WaitEnd::TimedOut(last));
        }
        std::thread::sleep(POLL_EVERY);
        last = match ctx.status(&id) {
            Ok(s) => Some(s),
            // Closed, or mmux itself went away: for `--exit` that is the answer.
            Err(e) if exit && !process && !e.outcome_unknown => return Ok(WaitEnd::Done(None)),
            Err(mut e) => {
                e.message = format!("{id}: {e}");
                return Err(e);
            }
        };
    }
}

fn run_last(a: &Args, ctx: &Ctx) -> Result<()> {
    let r = match ctx.last(&a.pos[0]) {
        Ok(r) => r,
        Err(e) => fail(a, e),
    };
    print_reply(a, &r)
}

/// What `mmux last` prints: the reply alone, or with `--json` the reply object.
fn print_reply(a: &Args, reply: &Reply) -> Result<()> {
    match a.json {
        true => print_json(&Response::ok(serde_json::to_value(reply)?)),
        false => println!("{}", reply.reply),
    }
    Ok(())
}

fn run_wait(a: &Args, ctx: &Ctx) -> Result<()> {
    run_wait_target(a, ctx, &a.pos[0])
}

fn run_wait_target(a: &Args, ctx: &Ctx, target: &str) -> Result<()> {
    let timeout = a.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let settle = a.settle.unwrap_or(DEFAULT_SETTLE);
    let background = !a.no_background;
    let (state, timed_out) = match wait_for(ctx, target, a.exit, timeout, settle, background, None)
    {
        Ok(WaitEnd::Done(s)) => (s, false),
        Ok(WaitEnd::TimedOut(s)) => (s, true),
        Ok(WaitEnd::NeedsInput(s)) => needs_input_exit(a, &s, None),
        Err(e) => fail(a, e),
    };
    if timed_out {
        let who = state
            .as_ref()
            .map(|s| format!("{} {}", s.session.id, s.session.name))
            .unwrap_or_else(|| target.to_string());
        let held = state
            .as_ref()
            .filter(|_| background && !a.exit)
            .map(|s| background_hint(&s.session))
            .unwrap_or_default();
        fail_with(
            a,
            format!("timed out after {} waiting on {who}{held}", human(timeout)),
            EXIT_TIMEOUT,
        );
    }
    let code = state
        .as_ref()
        .filter(|s| s.session.kind == "process")
        .map(|s| process_result(&s.session))
        .unwrap_or(0);
    // The id we waited on, kept past the print below. `--last` reads that session;
    // a name can be reused before the follow-up call.
    let finished = state.as_ref().map(|s| s.session.id.clone());
    let output = match (a.tail, state.as_ref()) {
        (Some(lines), Some(s)) => {
            let data = ctx
                .call(Cmd::Read {
                    target: s.session.id.clone(),
                    lines: Some(lines),
                })
                .unwrap_or_else(|e| fail(a, e));
            Some(serde_json::from_value::<ReadOut>(data)?.text)
        }
        _ => None,
    };
    match (a.json, state) {
        (true, Some(s)) => {
            let mut data = serde_json::to_value(&s)?;
            if let Some(output) = output {
                data["output"] = output.into();
            }
            let mut response = Response::ok(data);
            if code != 0 {
                response.ok = false;
                response.error = Some(format!(
                    "process exited with status {}",
                    s.session.exit_code.unwrap()
                ));
            }
            print_json(&response);
        }
        (true, None) => print_json(&Response::ok(serde_json::json!({ "status": "gone" }))),
        (false, Some(s)) => {
            if let Some(output) = output.filter(|s| !s.is_empty()) {
                println!("{output}");
            }
            let status = match s.session.exit_code.filter(|_| s.session.kind == "process") {
                Some(exit) => format!("{} (exit status {exit})", state_word(&s)),
                None => state_word(&s),
            };
            println!("{} {} — {status}", s.session.id, s.session.name);
        }
        (false, None) => println!("{target} — gone"),
    }
    if code != 0 {
        std::process::exit(code);
    }
    // Success only. Timeout, needs-input and a failed process have already left,
    // with the same output and exit code as a wait without this flag. A session
    // that ended and is gone has no reply to add; the line above already said so.
    if let Some(id) = finished.filter(|_| a.last) {
        let reply = match ctx.last(&id) {
            Ok(r) => r,
            Err(e) => fail(a, e),
        };
        print_reply(a, &reply)?;
    }
    Ok(())
}

/// `claude -p`, but visible: start (or reuse) an agent, hand it the prompt, wait for it
/// to finish, print its reply. The agent stays in the sidebar — watch it, take over,
/// or `ask --to` it again — unless `--close`.
fn run_ask(a: &Args, ctx: &Ctx) -> Result<()> {
    let mut prompt = a.pos.join(" ");
    if prompt == "-" {
        prompt = stdin_text()?;
    }
    if prompt.trim().is_empty() {
        fail(a, "the prompt is empty");
    }
    // Typing a prompt into a shell would run it: check before sending anything, and
    // send to the id that check saw, so a name can't resolve differently in between.
    let to = a.to.as_ref().map(|target| match ctx.status(target) {
        Ok(s) if s.session.kind == "agent" => s.session.id,
        Ok(s) => fail(
            a,
            format!("{} {} is not an agent", s.session.id, s.session.name),
        ),
        Err(e) => fail(a, e),
    });
    let started = match &to {
        Some(target) => ctx.call(Cmd::Send {
            target: target.clone(),
            text: prompt,
            enter: true,
        }),
        None => ctx.call(Cmd::New {
            kind: NewKind::Agent,
            template: a.agent.clone(),
            project: a.project.clone(),
            command: None,
            prompt: Some(prompt),
        }),
    };
    let done: Done =
        match started.and_then(|d| serde_json::from_value(d).map_err(|e| e.to_string().into())) {
            Ok(d) => d,
            Err(e) => fail(a, e),
        };
    let id = done.session.id.clone();
    if done.session.kind != "agent" {
        fail(a, format!("{id} {} is not an agent", done.session.name));
    }
    eprintln!(
        "mmux: asked {id} {} — waiting for its reply",
        done.session.name
    );
    let timeout = a.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let settle = a.settle.unwrap_or(DEFAULT_SETTLE);
    let background = !a.no_background;
    // Only a prompt sent to an agent that was already there can be refused.
    let sent = to.as_ref().and_then(|_| {
        let link = done.session.link.as_ref()?;
        link.delivery.as_ref().map(|d| d.seq)
    });
    match wait_for(ctx, &id, false, timeout, settle, background, sent) {
        Ok(WaitEnd::Done(_)) => {}
        Ok(WaitEnd::NeedsInput(s)) => needs_input_exit(
            a,
            &s,
            Some(&format!(
                "then `mmux wait {id}` and `mmux last {id}` for its reply"
            )),
        ),
        Ok(WaitEnd::TimedOut(s)) => fail_with(
            a,
            format!(
                "{id} is still working after {}{} — `mmux wait {id}` then `mmux last {id}`",
                human(timeout),
                s.filter(|_| background)
                    .map(|s| background_hint(&s.session))
                    .unwrap_or_default()
            ),
            EXIT_TIMEOUT,
        ),
        Err(e) => fail(a, e),
    }
    let reply = match ctx.last(&id) {
        Ok(r) => r,
        Err(e) => fail(a, e),
    };
    if a.close {
        if let Err(e) = ctx.call(Cmd::Close {
            target: id.clone(),
            force: true,
        }) {
            if e.outcome_unknown {
                let mut response = e.response();
                response.data = serde_json::to_value(&reply)?;
                fail_response(a, response, 1);
            }
            eprintln!("mmux: couldn't close {id}: {e}");
        }
    }
    print_reply(a, &reply)
}

/// End a `wait`/`ask` on an agent that is asking for input: report what it asks, how
/// to answer, and exit [`EXIT_NEEDS_INPUT`]. With `--json` the report is the error and
/// the session's state rides along as `data`.
fn needs_input_exit(a: &Args, s: &StatusInfo, then: Option<&str>) -> ! {
    let mut report = needs_input_report(&s.session);
    if let Some(then) = then {
        report.push_str(&format!("\n{then}"));
    }
    if a.json {
        let resp = Response {
            ok: false,
            error: Some(report),
            outcome_unknown: false,
            data: serde_json::to_value(s).unwrap_or_default(),
        };
        print_json(&resp);
    } else {
        println!("{report}");
    }
    std::process::exit(EXIT_NEEDS_INPUT);
}

/// What a session asking for input wants, for people and agents alike: the question,
/// its choices, the notification, the screen it sits on, and how to answer.
fn needs_input_report(s: &SessionInfo) -> String {
    let mut out = format!(
        "{} {} needs input — it is waiting on an answer, not finished",
        s.id, s.name
    );
    let Some(n) = &s.needs_input else {
        return out;
    };
    let prompt = n.prompt.as_ref();
    if let Some(q) = prompt.and_then(|p| p.question.as_deref()) {
        out.push_str(&format!("\nasks: {q}"));
    }
    if let Some(detail) = &n.detail {
        out.push_str(&format!("\nabout: {detail}"));
    }
    if let Some(text) = &n.notification {
        out.push_str(&format!("\nnotification: {text}"));
    }
    let choices = prompt.map(|p| p.choices.as_slice()).unwrap_or_default();
    if !choices.is_empty() {
        out.push_str("\nchoices:");
        for c in choices {
            let cursor = if c.selected { "❯" } else { " " };
            out.push_str(&format!("\n  {cursor} {}. {}", c.n, c.label));
        }
    }
    if !n.screen.is_empty() {
        out.push_str("\n--- screen");
        for l in &n.screen {
            out.push_str(&format!("\n{l}"));
        }
        out.push_str("\n---");
    }
    let how = match prompt {
        Some(p) if !p.choices.is_empty() => format!(
            "1-{}, yes/no, or an option's text",
            choices.last().map_or(1, |c| c.n)
        ),
        Some(p) if p.yes_no => "yes|no".to_string(),
        Some(p) if p.notice => format!(
            "continue (presses Enter), or `mmux keys {} Escape` to cancel",
            s.id
        ),
        _ => "\"<reply>\" (no choices could be read — check the screen above), or --dismiss if nothing is being asked".to_string(),
    };
    out.push_str(&format!("\nanswer: mmux answer {} {how}", s.id));
    out
}

fn print_json(resp: &Response) {
    println!("{}", serde_json::to_string_pretty(resp).unwrap_or_default());
}

/// Parse a CLI duration: `500ms`, `1.5s`, `90s`, `10m`, `2h`, or a bare number of
/// seconds.
fn duration(raw: &str) -> Result<Duration> {
    let raw = raw.trim().to_lowercase();
    let split = raw
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(raw.len());
    let (num, unit) = raw.split_at(split);
    let n: f64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("bad duration `{raw}` — try 90s, 10m, 1.5s"))?;
    let secs = match unit.trim() {
        "ms" => n / 1000.0,
        "" | "s" | "sec" | "secs" => n,
        "m" | "min" | "mins" => n * 60.0,
        "h" | "hr" | "hrs" => n * 3600.0,
        _ => bail!("bad duration `{raw}` — try 90s, 10m, 1.5s"),
    };
    if !secs.is_finite() || secs < 0.0 {
        bail!("bad duration `{raw}`");
    }
    Duration::try_from_secs_f64(secs).map_err(|_| anyhow::anyhow!("bad duration `{raw}`"))
}

/// A duration the way a person would say it: `90s`, `10m`, `1h30m`.
pub(crate) fn human(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        s if s < 90 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => match (s / 3600, s % 3600 / 60) {
            (h, 0) => format!("{h}h"),
            (h, m) => format!("{h}h{m}m"),
        },
    }
}

fn print_human(a: &Args, resp: Response) -> Result<()> {
    match a.verb.as_str() {
        "ls" => {
            let l: Listing = serde_json::from_value(resp.data)?;
            println!("{} · {}", l.name, l.root);
            for p in &l.projects {
                let mut head = format!("\n{}  {}", p.name, p.dir);
                if p.active {
                    head.push_str("  (in view)");
                }
                if let Some(c) = &p.scheduled_commit {
                    let then = match c.then {
                        CommitThen::Nothing => "commit",
                        CommitThen::Push => "commit & push",
                        CommitThen::Merge => "commit & merge",
                    };
                    head.push_str(&match c.generating {
                        true => format!("  ({then}: generating its message)"),
                        false => format!(
                            "  ({then} in {})",
                            human(Duration::from_millis(c.due_in_ms))
                        ),
                    });
                }
                println!("{head}");
                if !p.agents.is_empty() {
                    println!("  new agent:{}", new_agent_list(p));
                }
                for s in l.sessions.iter().filter(|s| s.project_dir == p.dir) {
                    println!("  {}{}", "  ".repeat(s.nest), row(s));
                }
            }
        }
        "status" => {
            let s: StatusInfo = serde_json::from_value(resp.data)?;
            let i = &s.session;
            println!("{} {} ({} · {})", i.id, i.name, i.kind, i.project);
            println!("state: {}", state_word(&s));
            if let Some(t) = &i.title {
                println!("title: {t}");
            }
            if let Some(d) = &i.description {
                println!("description: {}", crate::control::one_line(d));
            }
            if let Some(n) = &i.needs_input {
                let p = n.prompt.as_ref();
                if let Some(q) = p.and_then(|p| p.question.as_deref()) {
                    println!("asks: {q}");
                }
                // What it is about tells two "Allow Bash?" in a row apart.
                if let Some(detail) = &n.detail {
                    println!("about: {}", crate::control::one_line(detail));
                }
                if let Some(c) = p.filter(|p| !p.choices.is_empty()) {
                    println!("choices: {}", crate::prompt::list(&c.choices));
                }
                if let Some(text) = &n.notification {
                    println!("notification: {text}");
                }
                let how = match p {
                    Some(p) if p.notice => "continue (presses Enter)".to_string(),
                    Some(p) if p.yes_no => "yes|no".to_string(),
                    _ => "<choice|yes|no|text>".to_string(),
                };
                println!("answer: mmux answer {} {how}", i.id);
            }
            if let Some(l) = &i.link {
                let turn = match (l.turn, &l.turn_failure) {
                    (true, _) => " · turn running".to_string(),
                    (false, Some(why)) => format!(" · last turn ended early: {why}"),
                    (false, None) => String::new(),
                };
                println!("connection: {} — {}{turn}", l.via, l.state);
            }
            if let Some(e) = &i.error {
                println!("error: {e}");
            }
            if !s.status_line.is_empty() {
                println!("---");
                for l in &s.status_line {
                    println!("{l}");
                }
            }
        }
        "read" => {
            let r: ReadOut = serde_json::from_value(resp.data)?;
            println!("{}", r.text);
        }
        "worktree" => {
            let d: WorktreeDone = serde_json::from_value(resp.data)?;
            println!("{}", d.message);
            if matches!(a.pos.first().map(String::as_str), Some("new" | "add")) {
                println!("project: {}  {}", d.project.name, d.project.dir);
            }
            if let Some(s) = &d.agent {
                println!("agent: {} {}", s.id, s.name);
            }
        }
        "commit" => {
            let d: CommitDone = serde_json::from_value(resp.data)?;
            println!("{}", d.message);
        }
        "reload" => {
            let d: ReloadDone = serde_json::from_value(resp.data)?;
            println!("{}", d.message);
        }
        _ => {
            let d: Done = serde_json::from_value(resp.data)?;
            println!("{} {} — {}", d.session.id, d.session.name, d.message);
        }
    }
    Ok(())
}

/// A project's agent templates for `ls`'s `new agent:` line — see
/// [`crate::control::template_list`].
fn new_agent_list(p: &ProjectInfo) -> String {
    crate::control::template_list(
        p.agents
            .iter()
            .map(|n| (n.as_str(), p.agent_descriptions.get(n).map(String::as_str))),
        "    ",
    )
}

/// One `ls` row: id, kind, name, state, title — and, for an agent whose template has
/// one, ` — description`.
fn row(s: &SessionInfo) -> String {
    let mut title: String = s.title.clone().unwrap_or_default();
    if title.chars().count() > 60 {
        title = title.chars().take(59).collect::<String>() + "…";
    }
    let row = format!(
        "{:<5} {:<8} {:<20} {:<11} {}",
        s.id,
        s.kind,
        s.name,
        state(s),
        title
    );
    let row = row.trim_end();
    match &s.description {
        Some(d) => format!("{row} — {}", crate::control::one_line(d)),
        None => row.to_string(),
    }
}

/// Why a `wait` that ran out of time was still holding on, when it was background
/// work at an otherwise idle prompt — and how not to wait for it.
fn background_hint(s: &SessionInfo) -> String {
    match &s.background {
        Some(bg) if !s.working => format!(
            " — its prompt is idle, but background work is still running ({}); \
             `--no-background` returns at the idle prompt",
            bg.describe()
        ),
        _ => String::new(),
    }
}

/// A session's state, with how long an agent has been quiet (`idle 42s`), waiting on
/// an answer (`needs-input 42s`), or what background work holds it
/// (`working (background: 2 agents, 1 shell)`).
fn state_word(s: &StatusInfo) -> String {
    let i = &s.session;
    let word = state(i);
    if let Some(n) = &i.needs_input {
        return format!("{word} {}", human(Duration::from_millis(n.since_ms)));
    }
    if let Some(bg) = i.background.filter(|_| i.status == "running") {
        return format!("{word} (background: {})", bg.describe());
    }
    match (i.kind.as_str(), i.working, i.idle_for_ms) {
        ("agent", false, Some(ms)) if i.status == "running" => {
            format!("{word} {}", human(Duration::from_millis(ms)))
        }
        _ => word,
    }
}

/// A session's state in one word: an agent is `working` (in its turn, or with
/// background work that will wake it), `needs-input` (blocked on a question or a
/// notification) or `idle`; `!` marks one asking for attention.
fn state(s: &SessionInfo) -> String {
    let word = match (s.status.as_str(), s.kind.as_str()) {
        ("running", "agent") if s.needs_input.is_some() => "needs-input",
        // Its connection is gone and the screen isn't read instead: not known.
        ("running", "agent") if s.link.as_ref().is_some_and(|l| l.state == "broken") => {
            "disconnected"
        }
        ("running", "agent") if s.working || s.background.is_some() => "working",
        ("running", "agent") => "idle",
        (status, _) => status,
    };
    match s.attention {
        true => format!("{word}!"),
        false => word.to_string(),
    }
}

pub fn print_help() {
    println!(
        r#"mmux control — drive a running mmux from scripts and agents

Every command finds the mmux session for the current directory (a project, a
workspace member, or a worktree), or the one it runs inside ($MMUX_SOCKET).
Outside every running session, the only running mmux is used; with several,
the error names them. -C <dir> picks a directory's own session, and stands in
for the current directory when a bare name or `new` picks a project. --json
prints the raw response instead of text.

    mmux ls                         Projects and sessions (id, kind, name, state, title;
                                    one an agent started is indented under it). Under
                                    each project, `new agent:` lists its templates —
                                    one `Name — description` per line once any has a
                                    config `description:`; agent rows end in theirs
    mmux status <t>                 One session: state, title, last lines of its screen
    mmux read <t> [-n N]            Last N lines of output (default 200, 0 = all)
    mmux send <t> <text…>           Type text, then press Enter (--no-enter: don't).
                                    `-` as the text reads it from stdin. A Codex,
                                    Claude or Grok agent with a direct connection
                                    answers for the prompt: accepted, queued (behind
                                    its running turn), failed (exit 1) or unconfirmed
                                    (no turn seen to start: exit 5, and so does a
                                    `wait` on it).
    mmux steer <t> <text…>          Add text to the turn an agent is running (Codex:
                                    into the turn; Claude/Grok: typed, taken when
                                    their TUI does). Refused when no turn runs.
    mmux interrupt <t>              Stop the turn an agent is running.
    mmux keys <t> <key>…            Press keys: Enter Escape Tab BTab BSpace Space
                                    Up Down Left Right Home End PageUp PageDown
                                    Delete Insert F1-F12, C-x (Ctrl), M-x (Alt),
                                    S-x (Shift). Other words are typed.
    mmux answer <t> <2|yes|no|text> Answer an agent that needs input: pick a choice
                                    of the prompt on its screen by number, yes/no
                                    or option text (moves its cursor, presses
                                    Enter); y/n for a [y/n] line; `continue`
                                    (enter, ok, yes) for an optionless notice
                                    that blocks on Enter — never its Esc; with
                                    no prompt on screen, the text is typed as a
                                    reply — refused if it reads like a choice
                                    (2, yes, an option label), with the screen
                                    shown. --text (or --force) types it
                                    regardless; --dismiss clears its
                                    notification instead.
    mmux new agent [template] [-p project] [--prompt "<first prompt>"]
    mmux new terminal [-p project] [--cmd "<command>"]
    mmux start <t> [--wait]         Start a session that isn't running (processes too)
    mmux restart <t> [--wait]       (Re)start a session whether or not it's running;
                                    --wait then waits on the returned session id
                                    (also accepts -t, --settle, --exit, --tail N,
                                    --last).
    mmux stop <t> [--force]         Stop a process in place (runs its stop: command);
                                    on an agent/terminal, the same as close
    mmux close <t> [--force]        Close an agent/terminal (refused while busy
                                    unless --force); stop a process. `close self`
                                    closes your own pane, no --force needed
    mmux last <t>                   An agent's last reply (over its direct connection,
                                    else Claude/Codex/Pi/Grok: from its transcript;
                                    others: the end of its screen)
    mmux wait <t> [--idle|--exit] [-t 10m] [--settle 1.5s] [--tail N] [--no-background] [--last]
                                    Block until the agent has finished working on
                                    what it was sent (--idle, the default), or
                                    with --exit until it ends. Exit 2 on timeout.
                                    A Claude/Grok agent with background work running
                                    (sub-agents, shells, monitors it will be woken
                                    by) isn't done until that's gone too;
                                    --no-background stops at its idle prompt.
                                    Exit 3 when it needs input instead (a question
                                    or permission prompt, an optionless notice
                                    that blocks on Enter, or a notification): it
                                    prints the question, choices and screen —
                                    `mmux answer` it, then wait again.
                                    Processes always wait for exit + final output,
                                    print the child's exit status, and return 0 on
                                    success or 4 on failure (timeout stays 2).
                                    --tail N adds the last N output lines (0 = all;
                                    --json: data.output, data.exit_code).
                                    --last, after a successful wait, prints the
                                    same reply `mmux last` would (with --json,
                                    a second JSON object). Exit 3 (needs input:
                                    the asks:/choices: report), exit 2 (timeout)
                                    and exit 4 (process failure) are unchanged.
    mmux ask [--agent <template>] [-p project] [--to <t>] [-t 10m] [--close] <prompt…>
                                    Start an agent (or use --to), give it the
                                    prompt, wait, print its reply. The agent stays
                                    in the sidebar unless --close. `-` = stdin.
                                    Exits 3 like wait if it stops to ask;
                                    --no-background as for wait.
                                    Long waits (ask/wait): run them as a
                                    background job if your shell tool can.
    mmux worktree new [branch] [-p project] [--agent <template>] [--prompt "…"]
                                    Cut a git worktree (a generated branch name if
                                    none) and open it as a project; with --agent or
                                    --prompt, start an agent in it. Address it later
                                    by its branch: -p <branch>, <branch>/<name>.
    mmux worktree rm <branch> [--force]
                                    Remove a worktree: its sessions close, the
                                    checkout goes, the branch is deleted only if
                                    merged. Refused while it has uncommitted changes,
                                    an agent at work, or is in view, unless --force
                                    (which discards uncommitted changes). From
                                    inside the worktree itself, the first try only
                                    explains what removing it would close.
    mmux commit [-p project] [-m "<message>"] [--push|--merge] [--in 1h]
                                    Commit the staged changes (else everything) —
                                    the git panel's `c`. Without -m a Claude/Codex
                                    CLI writes the message and the result shows in
                                    mmux's footer; with -m it prints the commit.
                                    --push pushes after; --merge (in a worktree)
                                    merges into its base. --in schedules it
                                    instead, like `S`: everything is staged when it
                                    fires, and it replaces the project's previous
                                    schedule. `ls` shows what's pending.
    mmux commit cancel [-p project] Cancel the project's scheduled commit
    mmux reload                     Reload the config live (global, every project,
                                    the workspace manifest) — the TUI's `R`. Run it
                                    after editing mmux.yaml; fails with the parse
                                    error if a config doesn't load.

An agent's state is `working`, `idle`, or `needs-input`: blocked on a question,
a permission prompt, an optionless notice that blocks on Enter, or a
notification it raised, until input reaches it.

No definitive control reply: exit 5 (JSON: outcome_unknown: true). The UI may be
busy or paused; a request that already started may still finish. Check `mmux ls`
(with the same -C, if used) and relevant Git/worktree state before retrying.
This includes wait/ask transcript lookups and ask --close cleanup. If only cleanup
is uncertain, JSON retains the retrieved answer in data.

Targets <t>: an id (s12), a name ("Claude #2", claude#2, or a unique prefix),
project/name, or `self` (the pane you run in). Programs inside mmux get
MMUX_SOCKET, MMUX_SESSION, MMUX_PROJECT and MMUX_DEPTH in their environment;
detected agents are also told at launch that they run inside mmux."#
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_flags_anywhere_and_keeps_positionals_in_order() {
        let a = parse(&args(&[
            "read",
            "--json",
            "Claude #1",
            "-n",
            "50",
            "-C",
            "/tmp",
        ]))
        .unwrap();
        assert!(a.json);
        assert_eq!(a.pos, vec!["Claude #1"]);
        assert_eq!(a.lines, Some(50));
        assert_eq!(a.dir, Some(PathBuf::from("/tmp")));
    }

    #[test]
    fn the_verb_may_follow_leading_flags() {
        let a = parse(&args(&["--json", "-C", "/tmp", "status", "s3"])).unwrap();
        assert_eq!(a.verb, "status");
        assert_eq!(a.pos, vec!["s3"]);
        assert!(is_call(&args(&["--json", "ls"])));
        assert!(is_call(&args(&["send", "s3", "-C"])));
        // Not control calls: these fall to mmux's own dispatch (or its unknown-command error).
        assert!(!is_call(&args(&["--inner"])));
        assert!(!is_call(&args(&["--help"])));
        assert!(!is_call(&args(&["list"])));
        assert!(!is_call(&args(&[])));
    }

    #[test]
    fn double_dash_lets_text_start_with_a_dash() {
        let a = parse(&args(&["send", "s3", "--", "--help", "me"])).unwrap();
        assert!(!a.help);
        assert_eq!(a.pos, vec!["s3", "--help", "me"]);
    }

    #[test]
    fn send_joins_the_rest_as_text() {
        let a = parse(&args(&["send", "s3", "fix", "the", "tests", "--no-enter"])).unwrap();
        match build(&a).unwrap() {
            Cmd::Send {
                target,
                text,
                enter,
            } => {
                assert_eq!(target, "s3");
                assert_eq!(text, "fix the tests");
                assert!(!enter);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn new_takes_kind_template_and_project() {
        let a = parse(&args(&["new", "agent", "codex", "-p", "api"])).unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::New {
                kind: NewKind::Agent,
                template: Some("codex".into()),
                project: Some("api".into()),
                command: None,
                prompt: None,
            }
        );
        assert!(build(&parse(&args(&["new", "robot"])).unwrap()).is_err());
    }

    #[test]
    fn new_agent_carries_a_first_prompt() {
        let a = parse(&args(&["new", "agent", "--prompt", "fix the tests"])).unwrap();
        assert!(matches!(
            build(&a).unwrap(),
            Cmd::New { prompt: Some(p), .. } if p == "fix the tests"
        ));
    }

    #[test]
    fn durations_take_units_fractions_and_bare_seconds() {
        assert_eq!(duration("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(duration("90").unwrap(), Duration::from_secs(90));
        assert!(duration("soon").is_err());
        assert!(duration("5y").is_err());
    }

    #[test]
    fn wait_and_ask_flags_parse() {
        let a = parse(&args(&[
            "ask", "--to", "s4", "-t", "2m", "--settle", "3s", "--close", "hi", "there",
        ]))
        .unwrap();
        assert_eq!(a.to.as_deref(), Some("s4"));
        assert_eq!(a.timeout, Some(Duration::from_secs(120)));
        assert_eq!(a.settle, Some(Duration::from_secs(3)));
        assert!(a.close);
        assert_eq!(a.pos, vec!["hi", "there"]);
        assert!(parse(&args(&["wait", "s1", "--exit"])).unwrap().exit);
        assert!(parse(&args(&["wait", "s1", "--last"])).unwrap().last);
        assert!(!parse(&args(&["wait", "s1"])).unwrap().last);
        for verb in ["start", "restart"] {
            let a = parse(&args(&[
                verb,
                "TestFlight",
                "--wait",
                "--tail",
                "40",
                "-t",
                "1h",
            ]))
            .unwrap();
            assert!(a.wait);
            assert_eq!(a.tail, Some(40));
            assert_eq!(a.timeout, Some(Duration::from_secs(3600)));
        }
        assert!(parse(&args(&["wait", "s1", "--tail", "bad"])).is_err());
    }

    #[test]
    fn last_flag_is_only_for_a_wait() {
        let wait = parse(&args(&["wait", "s1", "--last"])).unwrap();
        assert!(rejected_flag(&wait).is_none());
        let chained = parse(&args(&[
            "start", "Build", "--wait", "--last", "--tail", "20",
        ]))
        .unwrap();
        assert!(chained.wait);
        assert!(chained.last);
        assert_eq!(chained.tail, Some(20));
        assert!(rejected_flag(&chained).is_none());
        assert!(
            rejected_flag(&parse(&args(&["restart", "Build", "--wait", "--last"])).unwrap())
                .is_none()
        );
        assert_eq!(
            rejected_flag(&parse(&args(&["ls", "--last"])).unwrap()),
            Some("`--last` requires `wait` or `start`/`restart --wait`")
        );
        assert!(rejected_flag(&parse(&args(&["restart", "Build", "--last"])).unwrap()).is_some());
        assert!(rejected_flag(&parse(&args(&["ask", "--last", "hi"])).unwrap()).is_some());
    }

    #[test]
    fn processes_wait_for_reaping_output_and_pending_starts() {
        let mut s = agent(false, 60_000, None, false);
        s.kind = "process".into();
        assert!(!process_finished(&s), "a quiet process is still running");
        s.status = "exited".into();
        assert!(!process_finished(&s), "reader EOF can precede the reaper");
        s.exit_code = Some(0);
        assert!(process_finished(&s));
        assert_eq!(process_result(&s), 0);
        s.status = "running".into();
        assert!(
            !process_finished(&s),
            "reaper can finish before the output drains"
        );
        s.status = "failed".into();
        for code in [1, 2, 3, 7, 137, 255] {
            s.exit_code = Some(code);
            assert_eq!(process_result(&s), EXIT_PROCESS_FAILED);
        }
        s.start_pending = true;
        assert!(
            !process_finished(&s),
            "a worktree handover still has an old exit code"
        );
    }

    /// Exercise the real polling loop over the wire without booting a TUI.
    fn process_wait(
        replies: Vec<Response>,
        exit: bool,
        timeout: Duration,
    ) -> Result<WaitEnd, CallError> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let socket = PathBuf::from(format!("/tmp/mmux-wait-{}.sock", crate::agent::mint_uuid()));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            for (n, response) in replies.into_iter().enumerate() {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing status request {n}");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => panic!("{e}"),
                    }
                };
                // macOS inherits the listener's nonblocking mode on accept.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: Request = serde_json::from_str(&line).unwrap();
                assert_eq!(
                    request.cmd,
                    Cmd::Status {
                        target: if n == 0 { "TestFlight" } else { "s1" }.into()
                    }
                );
                writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
            }
        });
        let ctx = Ctx {
            sock: socket.clone(),
            caller: None,
            cwd: Some("/outside/project".into()),
            depth: 0,
        };
        let result = wait_for(
            &ctx,
            "TestFlight",
            exit,
            timeout,
            Duration::ZERO,
            true,
            None,
        );
        server.join().unwrap();
        std::fs::remove_file(socket).unwrap();
        result
    }

    #[test]
    fn process_wait_polls_until_exit_and_does_not_call_idle_done() {
        let mut s = agent(false, 60_000, None, false);
        s.kind = "process".into();
        let response = |s: &SessionInfo| {
            Response::ok(
                serde_json::to_value(StatusInfo {
                    session: s.clone(),
                    status_line: vec![],
                })
                .unwrap(),
            )
        };
        let running = response(&s);
        s.status = "exited".into();
        let draining = response(&s);
        s.exit_code = Some(7);
        let exited = response(&s);
        assert!(
            matches!(process_wait(vec![running.clone(), draining, exited], false, Duration::from_secs(3)).unwrap(),
            WaitEnd::Done(Some(s)) if s.session.exit_code == Some(7))
        );
        assert!(matches!(
            process_wait(vec![running.clone()], false, Duration::ZERO).unwrap(),
            WaitEnd::TimedOut(_)
        ));
        assert!(process_wait(
            vec![running, Response::err("removed")],
            true,
            Duration::from_secs(3)
        )
        .unwrap_err()
        .to_string()
        .contains("removed"));
        s.status = "stopped".into();
        s.exit_code = None;
        assert!(process_wait(vec![response(&s)], false, Duration::ZERO)
            .unwrap_err()
            .to_string()
            .contains("not started"));
    }

    #[test]
    fn exit_wait_does_not_mistake_an_unknown_reply_for_a_closed_agent() {
        let running = Response::ok(
            serde_json::to_value(StatusInfo {
                session: agent(true, 0, None, false),
                status_line: vec![],
            })
            .unwrap(),
        );
        let mut unknown = Response::err("no definitive reply");
        unknown.outcome_unknown = true;
        let error = process_wait(vec![running, unknown], true, Duration::from_secs(3)).unwrap_err();
        assert!(error.outcome_unknown);
    }

    fn agent(working: bool, idle: u64, input_age: Option<u64>, worked: bool) -> SessionInfo {
        SessionInfo {
            id: "s1".into(),
            kind: "agent".into(),
            name: "Claude #1".into(),
            project: "p".into(),
            project_dir: "/p".into(),
            status: "running".into(),
            exit_code: None,
            start_pending: false,
            working,
            attention: false,
            needs_input: None,
            title: None,
            error: None,
            idle_for_ms: Some(idle),
            input_age_ms: input_age,
            background: None,
            background_idle_ms: None,
            worked_since_input: worked,
            input_pending: false,
            description: None,
            parent: None,
            nest: 0,
            link: None,
        }
    }

    fn project(agents: &[(&str, Option<&str>)]) -> ProjectInfo {
        ProjectInfo {
            name: "p".into(),
            dir: "/p".into(),
            active: true,
            agents: agents.iter().map(|(n, _)| n.to_string()).collect(),
            agent_descriptions: agents
                .iter()
                .filter_map(|(n, d)| Some((n.to_string(), (*d)?.to_string())))
                .collect(),
            worktree_of: None,
            scheduled_commit: None,
        }
    }

    #[test]
    fn new_agent_line_stays_inline_without_descriptions() {
        let p = project(&[("Claude", None), ("Codex", None)]);
        assert_eq!(
            format!("  new agent:{}", new_agent_list(&p)),
            "  new agent: Claude, Codex"
        );
    }

    #[test]
    fn new_agent_lists_one_template_per_line_in_config_order() {
        let p = project(&[
            ("Fable Medium", Some("everyday coding\n  and  reviews")),
            ("Codex", None),
            ("Opus High", Some("hard debugging")),
        ]);
        assert_eq!(
            format!("  new agent:{}", new_agent_list(&p)),
            "  new agent:\n    Fable Medium — everyday coding and reviews\n    Codex\n    Opus High — hard debugging"
        );
    }

    #[test]
    fn rows_and_json_carry_the_template_description() {
        let mut s = agent(false, 5000, None, false);
        assert!(!row(&s).contains('—'));
        assert!(serde_json::to_value(&s)
            .unwrap()
            .get("description")
            .is_none());
        s.description = Some("everyday coding".into());
        assert!(row(&s).ends_with("idle — everyday coding"), "{}", row(&s));
        assert_eq!(
            serde_json::to_value(&s).unwrap()["description"],
            "everyday coding"
        );
        // JSON only gains a field: names stay a plain list, descriptions sit beside.
        let p = project(&[("A", Some("x")), ("B", None)]);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["agents"], serde_json::json!(["A", "B"]));
        assert_eq!(v["agent_descriptions"], serde_json::json!({"A": "x"}));
        // …and an older server's answer, without it, still parses.
        let mut old = v.clone();
        old.as_object_mut().unwrap().remove("agent_descriptions");
        let back: ProjectInfo = serde_json::from_value(old).unwrap();
        assert!(back.agent_descriptions.is_empty());
    }

    #[test]
    fn idle_means_quiet_after_working_on_the_input() {
        let settle = Duration::from_millis(1500);
        // Worked on it, now quiet long enough: done.
        assert!(is_idle(&agent(false, 2000, Some(9000), true), settle, true));
        // Still working, or not quiet for long enough yet.
        assert!(!is_idle(&agent(true, 0, Some(9000), true), settle, true));
        assert!(!is_idle(&agent(false, 500, Some(9000), true), settle, true));
        // Sent input it hasn't started on: not done — until the grace runs out.
        assert!(!is_idle(
            &agent(false, 60_000, Some(3000), false),
            settle,
            true
        ));
        assert!(is_idle(
            &agent(false, 60_000, Some(25_000), false),
            settle,
            true
        ));
        // Never given input: quiet is enough.
        assert!(is_idle(&agent(false, 2000, None, false), settle, true));
        // Queued input still counts as busy.
        let mut pending = agent(false, 5000, None, false);
        pending.input_pending = true;
        assert!(!is_idle(&pending, settle, true));
        // An agent that exited won't do more.
        let mut gone = agent(false, 0, Some(10), false);
        gone.status = "exited".into();
        assert!(is_idle(&gone, settle, true));
    }

    /// An idle prompt with background work running isn't done: the work wakes the
    /// agent when it finishes. `--no-background` takes the prompt at its word.
    #[test]
    fn background_work_holds_wait_until_it_and_its_wake_up_have_passed() {
        use crate::background::Background;
        let settle = Duration::from_millis(1500);
        let mut s = agent(false, 60_000, Some(90_000), true);
        s.background = Some(Background {
            agents: 2,
            shells: 1,
            ..Background::default()
        });
        s.background_idle_ms = Some(0);
        assert!(!is_idle(&s, settle, true));
        assert!(is_idle(&s, settle, false));
        assert_eq!(state(&s), "working");
        let status = StatusInfo {
            session: s.clone(),
            status_line: vec![],
        };
        assert_eq!(
            state_word(&status),
            "working (background: 2 agents, 1 shell)"
        );
        assert!(background_hint(&s).contains("(2 agents, 1 shell)"));
        // It just finished: the turn it wakes hasn't started yet.
        s.background = None;
        s.background_idle_ms = Some(400);
        assert!(!is_idle(&s, settle, true));
        assert_eq!(state(&s), "idle");
        // Quiet for the settle since: done.
        s.background_idle_ms = Some(2000);
        assert!(is_idle(&s, settle, true));
        // A real question still wins over background work.
        let mut q = asking(800);
        q.background = Some(Background {
            shells: 1,
            ..Background::default()
        });
        assert!(is_asking(&q));
        assert_eq!(state(&q), "needs-input");
    }

    fn asking(since_ms: u64) -> SessionInfo {
        let mut s = agent(false, since_ms, Some(9000), true);
        s.needs_input = Some(crate::control::NeedsInput {
            since_ms,
            prompt: crate::prompt::parse(&[
                "Do you want to proceed?".to_string(),
                "❯ 1. Yes".to_string(),
                "  2. No, and tell Claude what to do differently (esc)".to_string(),
            ]),
            notification: Some("Claude needs your permission to use Bash".into()),
            screen: vec!["$ rm -rf build".into()],
            detail: None,
        });
        s
    }

    #[test]
    fn a_waiting_question_ends_wait_once_it_has_held() {
        assert!(is_asking(&asking(800)));
        // A menu that only just appeared may be passing through mid-turn.
        assert!(!is_asking(&asking(100)));
        assert!(!is_asking(&agent(false, 5000, None, false)));
        let mut gone = asking(800);
        gone.status = "exited".into();
        assert!(!is_asking(&gone));
        assert_eq!(state(&asking(800)), "needs-input");
    }

    #[test]
    fn the_needs_input_report_says_what_and_how_to_answer() {
        let report = needs_input_report(&asking(800));
        assert!(report.starts_with("s1 Claude #1 needs input"), "{report}");
        assert!(report.contains("asks: Do you want to proceed?"), "{report}");
        assert!(report.contains("❯ 1. Yes"), "{report}");
        assert!(report.contains("notification: Claude needs your permission"));
        assert!(report.contains("$ rm -rf build"));
        assert!(report.contains("mmux answer s1 1-2, yes/no"), "{report}");

        // An optionless notice is answered by continuing: the report names that, and
        // that cancelling stays a manual Escape.
        let mut notice = asking(800);
        notice.needs_input.as_mut().unwrap().prompt = crate::prompt::parse(&[
            "Gateway notice: auto mode keeps working.".to_string(),
            "Enter to continue · Esc to cancel".to_string(),
        ]);
        let report = needs_input_report(&notice);
        assert!(report.contains("needs input"), "{report}");
        assert!(
            report
                .contains("answer: mmux answer s1 continue (presses Enter), or `mmux keys s1 Escape` to cancel"),
            "{report}"
        );
    }

    #[test]
    fn answer_takes_a_choice_text_or_dismiss() {
        let a = parse(&args(&["answer", "s3", "don't", "ask", "again"])).unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::Answer {
                target: "s3".into(),
                answer: Some("don't ask again".into()),
                dismiss: false,
                text: false,
            }
        );
        let a = parse(&args(&["answer", "s3", "--dismiss"])).unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::Answer {
                target: "s3".into(),
                answer: None,
                dismiss: true,
                text: false,
            }
        );
        let a = parse(&args(&["answer", "s3", "--text", "yes", "please"])).unwrap();
        assert!(matches!(build(&a).unwrap(), Cmd::Answer { text: true, .. }));
        assert!(build(&parse(&args(&["answer", "s3"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["answer"])).unwrap()).is_err());
    }

    #[test]
    fn verbs_needing_a_target_refuse_without_one() {
        assert!(build(&parse(&args(&["status"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["keys", "s1"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["ls"])).unwrap()).is_ok());
        assert!(build(&parse(&args(&["worktree", "rm"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["worktree"])).unwrap()).is_err());
    }

    #[test]
    fn commit_takes_message_follow_up_and_delay() {
        let a = parse(&args(&[
            "commit", "-m", "fix it", "--push", "--in", "1h", "-p", "api",
        ]))
        .unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::Commit {
                project: Some("api".into()),
                message: Some("fix it".into()),
                then: CommitThen::Push,
                delay_ms: Some(3_600_000),
            }
        );
        let a = parse(&args(&["commit"])).unwrap();
        assert!(matches!(
            build(&a).unwrap(),
            Cmd::Commit {
                message: None,
                then: CommitThen::Nothing,
                delay_ms: None,
                ..
            }
        ));
        assert_eq!(
            build(&parse(&args(&["commit", "cancel"])).unwrap()).unwrap(),
            Cmd::CommitCancel { project: None }
        );
        // A bare word is a forgotten -m, not a message.
        assert!(build(&parse(&args(&["commit", "fix", "it"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["commit", "--push", "--merge"])).unwrap()).is_err());
        assert!(build(&parse(&args(&["commit", "-m", " "])).unwrap()).is_err());
    }

    #[test]
    fn worktree_new_takes_branch_project_and_agent() {
        let a = parse(&args(&[
            "worktree", "new", "fix-auth", "-p", "api", "--agent", "codex", "--prompt", "go",
        ]))
        .unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::WorktreeNew {
                branch: Some("fix-auth".into()),
                project: Some("api".into()),
                agent: Some("codex".into()),
                prompt: Some("go".into()),
            }
        );
        let a = parse(&args(&["worktree", "new", "--cmd", "ls"])).unwrap();
        assert!(build(&a).is_err());
        let a = parse(&args(&["worktree", "rm", "fix-auth", "--force"])).unwrap();
        assert_eq!(
            build(&a).unwrap(),
            Cmd::WorktreeRm {
                target: "fix-auth".into(),
                force: true,
                confirm: false,
            }
        );
        let a = parse(&args(&["worktree", "rm", "fix-auth", "--confirm"])).unwrap();
        assert!(matches!(
            build(&a).unwrap(),
            Cmd::WorktreeRm { confirm: true, .. }
        ));
    }
}
