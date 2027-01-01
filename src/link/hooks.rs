//! The hook-fed adapter, for Claude Code and Grok: neither lets an outside program
//! send a real user prompt, so prompts are still typed into the TUI — but their hooks
//! report what happens next, by running `mmux hook <tool>` with the event on stdin.
//!
//! - **Claude Code** gets the hooks for one launch through `--settings`, which merges
//!   with the user's own settings and hooks; nothing of theirs is touched.
//! - **Grok** has no per-launch way that leaves its agent and system prompt alone, so
//!   mmux keeps one file, `$GROK_HOME/hooks/mmux.json`. Its command does nothing unless
//!   `$MMUX_HOOK` names an executable — a variable only a pane launched this way has.
//!
//! `mmux hook` ([`run`]) finds home through the pane's `MMUX_SOCKET`/`MMUX_SESSION`,
//! hands the event to the control socket, and exits 0 without a word whatever
//! happens: a hook that fails prints into the agent's TUI.
//!
//! What the events give, as verified live (Claude Code 2.1.358, Grok 1.0.122):
//!
//! - `UserPromptSubmit` → a prompt was submitted; `Stop` → the turn ended, with its
//!   final message and the background work still running; `Interrupt` (Claude),
//!   `StopCancelled` (Grok) and `StopFailure` end a turn without a `Stop`.
//! - A prompt typed while a turn runs is the tools' to queue, and they report it
//!   unevenly: Grok submits it once the turn ends; Claude either folds it into the
//!   running turn or runs it as a turn of its own *with no event at its start*. So a
//!   `Stop` with a prompt queued behind it is not believed outright (see `Held`).
//! - Claude's `PermissionRequest` hook may block: the dialog stays on screen and
//!   answerable while it does. The `mmux hook` process waits, polling for an answer;
//!   it prints a decision only if `mmux answer` gave one, and leaves silently as soon
//!   as the question is settled some other way. mmux decides nothing by itself.
//!   `AskUserQuestion` comes through the same event. Grok's hooks can't answer its
//!   dialogs, so those are still read off (and answered on) the screen.
//! - Some ends fire no event at all — a background task stopped from Claude's
//!   `/tasks`, a prompt another hook blocked. `claude agents --json` is the tool's own
//!   word on whether a session is busy, and settles those (see `Check`).

use super::{Act, Adapter, Event, Launch, Question};
use crate::agent::Tool;
use crate::background::Background;
use crate::control::{Cmd, Request};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// How often a waiting `mmux hook` asks whether its question has an answer.
const POLL_EVERY: Duration = Duration::from_millis(250);
/// A waiting hook that hasn't asked for this long is gone (killed, timed out).
const POLL_LOST: Duration = Duration::from_secs(3);
/// How long a waiting `PermissionRequest` hook may stay: past it the tool kills the
/// hook and the question is only on screen. Long, since a question can sit overnight.
const ASK_TIMEOUT_SECS: u64 = 24 * 60 * 60;
/// How long a queued prompt gets to start after the turn ahead of it ended, where
/// the tool announces that start (Grok does, ~0.2 s later).
const QUEUE_START: Duration = Duration::from_secs(3);
/// How often the tool is asked whether it is busy, while that is in doubt…
const CHECK_EVERY: Duration = Duration::from_millis(1500);
/// …and while a turn merely runs on without an event (a prompt that never started).
const CHECK_QUIET_EVERY: Duration = Duration::from_secs(10);
/// A turn that has been silent this long is worth checking on.
const QUIET: Duration = Duration::from_secs(20);

/// The events mmux listens to, per tool.
const CLAUDE_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PermissionRequest",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "Interrupt",
];
const GROK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "Stop",
    "StopCancelled",
    "StopFailure",
    "Notification",
];

/// How long one such check may take before it is killed: the thread asking must
/// not outlive by much a session that has since closed.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// Run `cmd` (stdout piped) and return what it printed, killing it if it isn't
/// done within `limit`.
fn output_within(mut cmd: Command, limit: Duration) -> Option<Vec<u8>> {
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    // Read on a thread of its own, so a full pipe can't hold the child back.
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out).ok()
    });
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return reader.join().ok().flatten().filter(|_| status.success());
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// A question a `mmux hook` process is waiting on.
struct Waiting {
    id: String,
    tool: String,
    input: Value,
    /// The question as it is put to whoever answers, once it is this one's turn.
    question: Question,
    /// What each offered option stands for: the decision to print.
    decisions: Vec<Value>,
    /// The decision `mmux answer` chose, until the hook collects it.
    answer: Option<Value>,
    polled_at: Instant,
}

/// A turn end that isn't believed yet: a prompt was queued behind it.
enum Held {
    /// The tool announces a queued prompt's start: wait this long for it.
    Until(Instant),
    /// It doesn't (Claude): ask the tool itself until it says idle.
    Checked,
}

/// Asking the tool whether a session is busy — `claude agents --json`, run on a
/// thread of its own.
struct Check {
    program: PathBuf,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    /// The agent's process id, from its hooks' `CLAUDE_PID`.
    pid: Option<u64>,
    running: Option<Receiver<Option<bool>>>,
    next: Instant,
    /// Consecutive "idle" answers: one alone can be a moment between two turns.
    idle: u32,
}

pub struct Hooks {
    tool: Tool,
    events: Vec<Event>,
    heard: bool,
    running: bool,
    /// A prompt was typed or submitted while the running turn ran.
    queued: bool,
    held: Option<Held>,
    /// The reply of the turn whose end is held.
    held_reply: Option<String>,
    /// Grok: the prompt the running turn belongs to, and the one it replaced
    /// while that was still running — whose end is yet to arrive.
    prompt_id: Option<String>,
    replaced: Option<String>,
    background: Option<Background>,
    /// Every `PermissionRequest` hook still waiting, oldest first. Claude can ask for
    /// several tool calls at once; each answer must reach the call it was given for.
    waiting: Vec<Waiting>,
    /// The id of the one put forward as the link's question: the oldest unanswered.
    shown: Option<String>,
    asked: u64,
    last_event: Instant,
    /// `None` for Grok, which has no such command.
    check: Option<Check>,
    /// The agent's process, from its first hook. Another copy of the tool started
    /// inside the pane inherits the pane's environment and would report here too.
    pid: Option<u64>,
}

/// What [`open`] hands back: the adapter, the launch arguments, the pane's extra
/// environment.
type Opened = (Hooks, Vec<String>, BTreeMap<String, String>);

/// Start a hook-fed link for a launch: the adapter, the launch arguments, and the
/// pane's extra environment. `Ok(None)` when hooks couldn't reach this mmux anyway
/// (no control socket is served).
pub fn open(tool: Tool, launch: &Launch) -> Result<Option<Opened>, String> {
    if crate::control::advertised_socket().is_none() {
        return Ok(None);
    }
    let exe = std::env::current_exe().map_err(|e| format!("can't locate mmux itself: {e}"))?;
    let exe = exe.to_string_lossy().into_owned();
    let (mut args, mut env) = (Vec::new(), BTreeMap::new());
    match tool {
        Tool::Claude => args.extend(["--settings".to_string(), claude_settings_file(&exe)?]),
        Tool::Grok => {
            install_grok_hooks(&grok_home(launch.env).ok_or("can't locate ~/.grok")?)?;
            env.insert("MMUX_HOOK".to_string(), exe);
        }
        _ => return Ok(None),
    }
    let check = (tool == Tool::Claude).then(|| Check {
        program: match launch.cmd.contains('/') {
            true => launch.cwd.join(launch.cmd),
            false => PathBuf::from(launch.cmd),
        },
        cwd: launch.cwd.to_path_buf(),
        env: launch.env.clone(),
        pid: None,
        running: None,
        next: Instant::now(),
        idle: 0,
    });
    Ok(Some((Hooks::new(tool, check), args, env)))
}

/// `s` as one single-quoted shell word.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The `--settings` JSON that adds mmux's hooks to one Claude Code launch. The
/// command checks the binary is still there first: a hook that can't run prints a
/// failure into the TUI on every event.
pub fn claude_settings(exe: &str) -> String {
    let exe = shell_quote(exe);
    let command = format!("[ -x {exe} ] && exec {exe} hook claude || true");
    let hooks: serde_json::Map<String, Value> = CLAUDE_EVENTS
        .iter()
        .map(|event| {
            let timeout = match *event {
                "PermissionRequest" => ASK_TIMEOUT_SECS,
                _ => 10,
            };
            let hook = json!({"type": "command", "command": command, "timeout": timeout});
            (event.to_string(), json!([{"hooks": [hook]}]))
        })
        .collect();
    json!({ "hooks": hooks }).to_string()
}

/// Those settings as a file in mmux's run directory, for `--settings <path>`: the
/// same for every launch of this binary, so one file, rewritten only when it
/// differs. (Inline JSON works too, but puts 2 kB on every agent's command line.)
fn claude_settings_file(exe: &str) -> Result<String, String> {
    let path = crate::control::run_dir()
        .ok_or("no home directory")?
        .join("claude-hooks.json");
    let want = claude_settings(exe);
    if !std::fs::read_to_string(&path).is_ok_and(|have| have == want) {
        std::fs::write(&path, want)
            .map_err(|e| format!("couldn't write {}: {e}", path.display()))?;
    }
    Ok(path.to_string_lossy().into_owned())
}

/// Grok's home: `$GROK_HOME` from the agent's own environment, then ours, else
/// `~/.grok` — the same lookup its transcripts go through.
fn grok_home(env: &BTreeMap<String, String>) -> Option<PathBuf> {
    crate::agent::session_root(Tool::Grok, env)?
        .parent()
        .map(Path::to_path_buf)
}

/// The one file mmux keeps in Grok's home. Outside an mmux pane launched with a link
/// `$MMUX_HOOK` is unset and every hook is a silent no-op; the `-x` test keeps it
/// silent after mmux moved or was removed, too.
pub fn grok_hook_file() -> String {
    let command = r#"[ -x "$MMUX_HOOK" ] || exit 0; exec "$MMUX_HOOK" hook grok "$PPID""#;
    let hooks: serde_json::Map<String, Value> = GROK_EVENTS
        .iter()
        .map(|event| {
            let hook = json!({"type": "command", "command": command, "timeout": 10});
            (event.to_string(), json!([{"hooks": [hook]}]))
        })
        .collect();
    let mut text = serde_json::to_string_pretty(&json!({ "hooks": hooks })).unwrap_or_default();
    text.push('\n');
    text
}

/// Whether a hook file's text is one mmux wrote: every command in it runs
/// `"$MMUX_HOOK" hook grok`, whatever version wrote it.
fn is_mmux_hook_file(text: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let commands: Vec<&str> = v["hooks"]
        .as_object()
        .into_iter()
        .flat_map(|events| events.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|group| group["hooks"].as_array())
        .flatten()
        .map(|hook| hook["command"].as_str().unwrap_or_default())
        .collect();
    !commands.is_empty()
        && commands
            .iter()
            .all(|c| c.contains(r#""$MMUX_HOOK" hook grok"#))
}

/// Write (or refresh) mmux's hook file under `home`. Left alone when it already
/// says the same thing, so a running Grok never sees it change for nothing — and
/// never written over anything mmux didn't write: a file of that name that is the
/// user's own, or a link to one, stays as it is and the launch goes without.
fn install_grok_hooks(home: &Path) -> Result<(), String> {
    let dir = home.join("hooks");
    let path = dir.join("mmux.json");
    let want = grok_hook_file();
    let foreign = || {
        format!(
            "{} exists and was not written by mmux — it is left alone; move it to connect Grok",
            path.display()
        )
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => return Err(foreign()),
        Ok(_) => match std::fs::read_to_string(&path) {
            Ok(have) if have == want => return Ok(()),
            Ok(have) if is_mmux_hook_file(&have) => {}
            _ => return Err(foreign()),
        },
        Err(_) => {}
    }
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&path, want))
        .map_err(|e| format!("couldn't write {}: {e}", path.display()))
}

/// A field under either of its spellings (Grok sends camelCase with snake aliases
/// for some; Claude sends snake_case).
fn field<'a>(v: &'a Value, snake: &str, camel: &str) -> &'a Value {
    match v.get(snake) {
        Some(x) if !x.is_null() => x,
        _ => &v[camel],
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The background work a `Stop` lists as still running.
fn background(stop: &Value) -> Option<Background> {
    let tasks = field(stop, "background_tasks", "backgroundTasks").as_array()?;
    let mut bg = Background::default();
    for task in tasks {
        if task["status"].as_str().is_some_and(|s| s != "running") {
            continue;
        }
        match task["type"].as_str() {
            Some("shell") => bg.shells += 1,
            Some("subagent") => bg.agents += 1,
            Some("monitor") => bg.monitors += 1,
            _ => bg.tasks += 1,
        }
    }
    (bg != Background::default()).then_some(bg)
}

/// How a `permission_suggestions` entry reads as an option.
fn suggestion_label(s: &Value) -> String {
    let what = match s["type"].as_str().unwrap_or_default() {
        "addDirectories" => format!(
            "always allow access to {}",
            s["directories"]
                .as_array()
                .map(|d| d
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        "setMode" => format!("switch to {} mode", s["mode"].as_str().unwrap_or("that")),
        "addRules" => format!(
            "don't ask again for {}",
            s["rules"]
                .as_array()
                .map(|rules| {
                    rules
                        .iter()
                        .map(|r| match r["ruleContent"].as_str() {
                            Some(rule) => {
                                format!("{}({rule})", r["toolName"].as_str().unwrap_or_default())
                            }
                            None => r["toolName"].as_str().unwrap_or_default().to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        ),
        other => other.to_string(),
    };
    match s["destination"].as_str() {
        Some(dest) => format!("Yes, and {what} ({dest})"),
        None => format!("Yes, and {what}"),
    }
}

fn decision(decision: Value) -> Value {
    json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}})
}

impl Hooks {
    fn new(tool: Tool, check: Option<Check>) -> Hooks {
        Hooks {
            tool,
            events: Vec::new(),
            heard: false,
            running: false,
            queued: false,
            held: None,
            held_reply: None,
            prompt_id: None,
            replaced: None,
            background: None,
            waiting: Vec::new(),
            shown: None,
            asked: 0,
            last_event: Instant::now(),
            check,
            pid: None,
        }
    }

    /// The waiting question is settled (answered on screen, or its turn is over):
    /// its hook process learns so at its next poll and leaves without a word.
    fn settle(&mut self) {
        self.waiting.clear();
        self.show();
    }

    /// Put the oldest unanswered waiting question forward as the link's, if it isn't
    /// already: the one before it is settled, and this one asked.
    fn show(&mut self) {
        let head = self.waiting.iter().find(|w| w.answer.is_none());
        let id = head.map(|w| w.id.clone());
        if id == self.shown {
            return;
        }
        if let Some(old) = self.shown.take() {
            self.events.push(Event::Settled(Some(old)));
        }
        if let Some(w) = head {
            let mut question = w.question.clone();
            question.since = Instant::now();
            self.events.push(Event::Asked(question));
        }
        self.shown = id;
    }

    /// A prompt was submitted. `queues`: the tool reports it at Enter, so one
    /// arriving mid-turn is queued behind that turn (Claude). Grok reports a prompt
    /// only when it starts, which makes any new one the running turn.
    fn start(&mut self, prompt: Option<String>, queues: bool) {
        // The start a held turn end was waiting for is that queued prompt itself.
        let awaited = self.held.take().is_some();
        if self.running && !awaited && queues {
            self.queued = true;
        }
        self.running = true;
        self.events.push(Event::Started { prompt });
    }

    /// A turn ended. With a prompt queued behind it, the agent isn't done: report
    /// the end (its reply counts) and the next start in one go, and hold that start
    /// until the tool confirms it — or shows there was nothing left to run.
    fn end(&mut self, reply: Option<String>, failure: Option<String>) {
        self.settle();
        self.events.push(Event::Ended {
            reply: reply.clone(),
            failure,
        });
        if !std::mem::take(&mut self.queued) {
            self.running = false;
            self.held = None;
            return;
        }
        self.held_reply = reply;
        // Presumed, not reported: it keeps the agent "running" but confirms no
        // delivery — the prompt typed behind the turn may never have been taken.
        self.events.push(Event::Held);
        self.held = Some(match self.check.as_ref().is_some_and(|c| c.pid.is_some()) {
            true => Held::Checked,
            false => Held::Until(Instant::now() + QUEUE_START),
        });
    }

    /// The tool turned out idle after all: whatever was still taken for running —
    /// a held turn, a silent one, background work — is over.
    fn idle(&mut self) {
        let held = self.held.take().is_some();
        self.queued = false;
        if std::mem::take(&mut self.running) {
            self.settle();
            // A held end was reported, reply and all: nothing more ran. Any other
            // turn the tool calls over ended without a word to us — its reply is
            // not known, and whoever asks is told so.
            let (reply, failure) = match held {
                true => (self.held_reply.take(), None),
                false => (
                    None,
                    Some("its end was never reported; the tool says it is idle".to_string()),
                ),
            };
            self.events.push(Event::Ended { reply, failure });
        }
        if self.background.take().is_some() {
            self.events.push(Event::Background(None));
        }
    }

    fn set_background(&mut self, bg: Option<Background>) {
        if bg != self.background {
            self.background = bg;
            self.events.push(Event::Background(bg));
        }
    }

    fn claude(&mut self, name: &str, e: &Value) -> Value {
        match name {
            "UserPromptSubmit" => self.start(text(&e["prompt"]), true),
            "Stop" => {
                self.set_background(background(e));
                self.end(text(&e["last_assistant_message"]), None);
            }
            "StopFailure" => {
                let why = text(&e["error"]).unwrap_or_else(|| "the request failed".into());
                self.queued = false;
                self.end(text(&e["last_assistant_message"]), Some(why));
            }
            // Escape mid-turn, or a "No" on a dialog: the turn is over, whatever was
            // queued behind it stays in the input box.
            "Interrupt" => {
                self.queued = false;
                let why = match e["reason"].as_str() {
                    Some("permission_denied") => "a permission was denied",
                    _ => "interrupted",
                };
                self.end(None, Some(why.to_string()));
            }
            "PermissionRequest" => return self.ask(e),
            // The tool a question was about has run: it was answered on screen.
            "PostToolUse" | "PostToolUseFailure" => {
                let same = self.waiting.iter().position(|w| {
                    e["tool_name"].as_str() == Some(&w.tool)
                        && (w.tool == "AskUserQuestion" || e["tool_input"] == w.input)
                });
                if let Some(at) = same {
                    self.waiting.remove(at);
                    self.show();
                }
            }
            _ => {}
        }
        Value::Null
    }

    fn grok(&mut self, name: &str, e: &Value) -> Value {
        // A sub-agent reports under a session of its own; only the pane's agent counts.
        if !field(e, "subagent_type", "subagentType").is_null() {
            return Value::Null;
        }
        let reply = text(field(e, "last_assistant_message", "lastAssistantMessage"));
        let reason = text(&e["reason"]);
        // An end names the prompt it ends. One for a prompt a newer one was seen
        // to replace (cancel-and-send, a `Stop` that arrives late) is not the running
        // turn's. Any other id is let through: not every turn announces its prompt.
        let id = text(field(e, "prompt_id", "promptId"));
        let ends = matches!(name, "Stop" | "StopCancelled" | "StopFailure");
        if ends && id.is_some() && id == self.replaced {
            self.replaced = None;
            return Value::Null;
        }
        match name {
            "UserPromptSubmit" => {
                if self.running && self.held.is_none() && self.prompt_id != id {
                    self.replaced = self.prompt_id.take();
                }
                self.prompt_id = id;
                self.queued = false;
                self.start(text(&e["prompt"]), false)
            }
            "Stop" if reason.as_deref() == Some("shutdown") => {}
            "Stop" => {
                self.set_background(background(e));
                self.end(reply, None);
            }
            "StopCancelled" => self.end(reply, Some(reason.unwrap_or_else(|| "cancelled".into()))),
            "StopFailure" => {
                let why = text(&e["error"]).or(reason);
                self.end(
                    reply,
                    Some(why.unwrap_or_else(|| "the request failed".into())),
                );
            }
            // Grok's own "nothing is happening" — a backstop for an end it never sent.
            "Notification"
                if field(e, "notification_type", "notificationType") == "idle_prompt" =>
            {
                self.idle()
            }
            _ => {}
        }
        Value::Null
    }

    /// A `PermissionRequest`: open the question and tell the hook to wait on it.
    fn ask(&mut self, e: &Value) -> Value {
        self.asked += 1;
        let id = format!("ask:{}", self.asked);
        let tool = e["tool_name"].as_str().unwrap_or_default().to_string();
        let input = e["tool_input"].clone();
        let (question, detail, options, decisions, free_text) = if tool == "AskUserQuestion" {
            let questions = input["questions"].as_array().cloned().unwrap_or_default();
            let q = questions.first().cloned().unwrap_or_default();
            let asked = q["question"].as_str().unwrap_or("Claude asks").to_string();
            // One single-choice question maps onto `mmux answer`; anything richer is
            // shown as waiting and answered on its screen.
            match questions.len() == 1 && q["multiSelect"] != true {
                true => {
                    let labels: Vec<String> = q["options"]
                        .as_array()
                        .map(|o| {
                            o.iter()
                                .filter_map(|o| o["label"].as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let decisions = labels.iter().map(|l| json!(l)).collect();
                    (asked, None, labels, decisions, true)
                }
                false => (
                    asked,
                    Some("several answers wanted — give them on its screen".to_string()),
                    Vec::new(),
                    Vec::new(),
                    false,
                ),
            }
        } else {
            let detail = ["command", "file_path", "url", "path"]
                .iter()
                .find_map(|k| input[*k].as_str().map(str::to_string))
                .or_else(|| (!input.is_null()).then(|| input.to_string()))
                .map(|d| d.chars().take(400).collect());
            let suggestions = e["permission_suggestions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut options = vec!["Yes, allow it".to_string()];
            let mut decisions = vec![json!({"behavior": "allow"})];
            for s in suggestions {
                options.push(suggestion_label(&s));
                decisions.push(json!({"behavior": "allow", "updatedPermissions": [s]}));
            }
            options.push("No, deny it".to_string());
            decisions.push(json!({"behavior": "deny", "message": "The user denied this."}));
            (format!("Allow {tool}?"), detail, options, decisions, true)
        };
        self.waiting.push(Waiting {
            id: id.clone(),
            tool,
            input,
            question: Question {
                id: id.clone(),
                text: question,
                detail,
                options,
                free_text,
                lasting: false,
                since: Instant::now(),
            },
            decisions,
            answer: None,
            polled_at: Instant::now(),
        });
        self.show();
        json!({ "wait": id })
    }

    /// A waiting hook asks again: its decision if `mmux answer` chose one, else
    /// whether to keep waiting. `Null` sends it away silently.
    fn poll_waiting(&mut self, id: &str) -> Value {
        let Some(at) = self.waiting.iter().position(|w| w.id == id) else {
            return Value::Null;
        };
        self.waiting[at].polled_at = Instant::now();
        match self.waiting[at].answer.is_some() {
            true => json!({ "output": self.waiting.remove(at).answer }),
            false => json!({ "wait": id }),
        }
    }

    /// Ask the tool itself whether the session is busy, where its hooks leave that
    /// open: a held turn end, background work (nothing fires when it is stopped by
    /// hand), or a turn silent for a while (a prompt another hook blocked never
    /// starts, and never ends).
    fn verify(&mut self) {
        let doubt = matches!(self.held, Some(Held::Checked)) || self.background.is_some();
        let quiet = self.running && self.waiting.is_empty() && self.last_event.elapsed() >= QUIET;
        let Some(check) = self.check.as_mut() else {
            return;
        };
        if let Some(rx) = &check.running {
            match rx.try_recv() {
                Ok(busy) => {
                    check.running = None;
                    check.idle = match busy {
                        Some(false) => check.idle + 1,
                        _ => 0,
                    };
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => check.running = None,
            }
        }
        if !doubt && !quiet {
            check.idle = 0;
            return;
        }
        if check.idle >= 2 {
            check.idle = 0;
            self.idle();
            return;
        }
        let Some(pid) = check.pid.filter(|_| Instant::now() >= check.next) else {
            return;
        };
        check.next = Instant::now()
            + match doubt {
                true => CHECK_EVERY,
                false => CHECK_QUIET_EVERY,
            };
        let (tx, rx) = mpsc::channel();
        check.running = Some(rx);
        let mut cmd = Command::new(&check.program);
        cmd.args(["agents", "--json", "--cwd"])
            .arg(&check.cwd)
            .current_dir(&check.cwd)
            .envs(&check.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        std::thread::spawn(move || {
            let busy = output_within(cmd, CHECK_TIMEOUT).and_then(|stdout| {
                let sessions: Value = serde_json::from_slice(&stdout).ok()?;
                let me = sessions
                    .as_array()?
                    .iter()
                    .find(|s| s["pid"].as_u64() == Some(pid))?;
                Some(me["status"] != "idle")
            });
            let _ = tx.send(busy);
        });
    }
}

impl Adapter for Hooks {
    fn via(&self) -> &'static str {
        match self.tool {
            Tool::Grok => "grok hooks",
            _ => "claude hooks",
        }
    }

    fn poll(&mut self) -> Vec<Event> {
        // A queued prompt that should have announced its start by now wasn't there.
        if matches!(self.held, Some(Held::Until(by)) if Instant::now() >= by) {
            self.idle();
        }
        // A waiting hook that stopped asking is gone; its question is only on screen.
        self.waiting.retain(|w| w.polled_at.elapsed() < POLL_LOST);
        self.show();
        self.verify();
        std::mem::take(&mut self.events)
    }

    fn send(&mut self, _seq: u64, text: &str) -> Result<Act, String> {
        if self.running {
            self.queued = true;
        }
        Ok(Act::Type(text.to_string()))
    }

    fn steer(&mut self, seq: u64, text: &str) -> Result<Act, String> {
        self.send(seq, text)
    }

    fn interrupt(&mut self) -> Result<Act, String> {
        Ok(Act::Key(match self.tool {
            // Grok's Escape only clears its input; Ctrl+C cancels the turn.
            Tool::Grok => "C-c",
            _ => "Escape",
        }))
    }

    fn answer(&mut self, q: &Question, pick: Option<usize>, text: &str) -> Result<Act, String> {
        let w = self
            .waiting
            .iter_mut()
            .find(|w| w.id == q.id)
            .ok_or("that question is no longer open")?;
        // One answer per question: a second must not replace the first on its way.
        if w.answer.is_some() {
            return Err("that question has just been answered".into());
        }
        let chosen = pick.and_then(|i| w.decisions.get(i)).cloned();
        let decided = if w.tool == "AskUserQuestion" {
            if !q.free_text {
                return Err("this one can only be answered on the agent's screen".into());
            }
            let answer = chosen.unwrap_or_else(|| json!(text));
            let mut input = w.input.clone();
            input["answers"] = json!({ q.text.clone(): answer });
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            // Words instead of a pick: a refusal that tells the agent what to do.
            chosen.unwrap_or_else(|| {
                let message = format!("The user denied this, and says: {text}");
                json!({"behavior": "deny", "message": message})
            })
        };
        w.answer = Some(decision(decided));
        // Answered, as far as anyone asking is concerned (the hook collects the
        // decision at its next poll): the next one waiting, if any, comes forward.
        self.show();
        Ok(Act::Done)
    }

    fn carries_questions(&self) -> bool {
        // Their other dialogs (trust, plan approval menus, Grok's permission
        // prompts) come with no hook at all.
        false
    }

    fn carries_background(&self) -> bool {
        true
    }

    fn hears_through_hooks(&self) -> bool {
        true
    }

    fn hook(&mut self, event: &Value) -> Value {
        if let Some(id) = event["mmux_poll"].as_str() {
            return self.poll_waiting(id);
        }
        if let Some(pid) = event["mmux_pid"].as_u64() {
            if *self.pid.get_or_insert(pid) != pid {
                return Value::Null;
            }
            if let Some(check) = self.check.as_mut() {
                check.pid = Some(pid);
            }
        }
        if !std::mem::replace(&mut self.heard, true) {
            self.events.push(Event::Ready(None));
        }
        self.last_event = Instant::now();
        let name = event["hook_event_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        match self.tool {
            Tool::Grok => self.grok(&name, event),
            _ => self.claude(&name, event),
        }
    }

    fn silent(&self) -> bool {
        !self.heard
    }
}

/// `mmux hook <tool>`: what a Claude Code or Grok hook runs. Reads the event from
/// stdin, passes it to the mmux this pane belongs to, and — for a question — waits
/// for `mmux answer` or for the question to be settled elsewhere. Never fails and
/// never prints anything but a decision: outside mmux, with mmux gone, on any error,
/// it just exits 0 and the tool carries on as if there were no hook.
pub fn run(args: &[String]) {
    let _ = report(args);
}

fn report(args: &[String]) -> Option<()> {
    let sock = PathBuf::from(std::env::var_os("MMUX_SOCKET")?);
    let session = std::env::var("MMUX_SESSION")
        .ok()
        .filter(|s| !s.is_empty())?;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok()?;
    let mut event: Value = serde_json::from_str(&input).ok()?;
    event["mmux_tool"] = json!(args.first()?);
    // Which process is reporting: Claude names itself; Grok's hook passes its parent.
    let pid = std::env::var("CLAUDE_PID")
        .ok()
        .or_else(|| args.get(1).cloned());
    if let Some(pid) = pid.and_then(|p| p.parse::<u64>().ok()) {
        event["mmux_pid"] = json!(pid);
    }
    let call = |event: Value| {
        let req = Request {
            caller: Some(session.clone()),
            cwd: None,
            depth: 0,
            cmd: Cmd::Hook { event },
        };
        crate::control::call(&sock, &req).ok()?.into_result().ok()
    };
    let mut answer = call(event)?;
    // A question: stay (the dialog is on screen meanwhile) until told otherwise.
    while let Some(id) = answer["wait"].as_str().map(str::to_string) {
        std::thread::sleep(POLL_EVERY);
        answer = call(json!({ "mmux_poll": id }))?;
    }
    if !answer["output"].is_null() {
        println!("{}", answer["output"]);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude() -> Hooks {
        Hooks::new(Tool::Claude, None)
    }

    fn fire(h: &mut Hooks, event: Value) -> (Value, Vec<Event>) {
        let out = h.hook(&event);
        (out, h.poll())
    }

    fn ev(name: &str, mut extra: Value) -> Value {
        extra["hook_event_name"] = json!(name);
        extra
    }

    fn started(prompt: &str) -> Event {
        Event::Started {
            prompt: Some(prompt.into()),
        }
    }

    fn ended(reply: Option<&str>, failure: Option<&str>) -> Event {
        Event::Ended {
            reply: reply.map(str::to_string),
            failure: failure.map(str::to_string),
        }
    }

    #[test]
    fn the_settings_add_guarded_command_hooks_for_one_launch() {
        let v: Value = serde_json::from_str(&claude_settings("/opt/it's here/mmux")).unwrap();
        let hook = &v["hooks"]["Stop"][0]["hooks"][0];
        assert_eq!(hook["type"], "command");
        assert_eq!(
            hook["command"],
            r"[ -x '/opt/it'\''s here/mmux' ] && exec '/opt/it'\''s here/mmux' hook claude || true"
        );
        assert_eq!(
            v["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"],
            86400
        );
        assert_eq!(v["hooks"].as_object().unwrap().len(), CLAUDE_EVENTS.len());
    }

    #[test]
    fn the_grok_file_is_inert_outside_mmux_and_written_once() {
        let v: Value = serde_json::from_str(&grok_hook_file()).unwrap();
        let command = v["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(
            command.starts_with(r#"[ -x "$MMUX_HOOK" ] || exit 0;"#),
            "{command}"
        );
        // Run it the way Grok does, without the variable: silent success.
        let out = Command::new("sh")
            .args(["-c", command])
            .env_remove("MMUX_HOOK")
            .output()
            .unwrap();
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());

        let home =
            std::env::temp_dir().join(format!("mmux-grokhome-{}", crate::agent::mint_uuid()));
        install_grok_hooks(&home).unwrap();
        let path = home.join("hooks").join("mmux.json");
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        install_grok_hooks(&home).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), first);
        let env = BTreeMap::from([("GROK_HOME".to_string(), home.to_string_lossy().into_owned())]);
        assert_eq!(grok_home(&env), Some(home.clone()));
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_claude_turn_runs_from_its_prompt_to_its_stop() {
        let mut h = claude();
        assert!(h.silent());
        let (_, got) = fire(&mut h, ev("SessionStart", json!({"source": "startup"})));
        assert_eq!(got, [Event::Ready(None)]);
        assert!(!h.silent());
        let (_, got) = fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "say ok"})));
        assert_eq!(got, [started("say ok")]);
        let stop = ev(
            "Stop",
            json!({"last_assistant_message": "started", "background_tasks": [
                {"id": "b1", "type": "shell", "status": "running"},
                {"id": "a1", "type": "subagent", "status": "running"},
                {"id": "b0", "type": "shell", "status": "completed"}]}),
        );
        let (_, got) = fire(&mut h, stop);
        let bg = Background {
            agents: 1,
            shells: 1,
            ..Background::default()
        };
        assert_eq!(
            got,
            [Event::Background(Some(bg)), ended(Some("started"), None)]
        );
        // The task's end wakes it: a turn of its own, ending with nothing left.
        let wake = ev(
            "UserPromptSubmit",
            json!({"prompt": "<task-notification>…"}),
        );
        assert_eq!(fire(&mut h, wake).1, [started("<task-notification>…")]);
        let stop = ev(
            "Stop",
            json!({"last_assistant_message": "done", "background_tasks": []}),
        );
        assert_eq!(
            fire(&mut h, stop).1,
            [Event::Background(None), ended(Some("done"), None)]
        );
    }

    #[test]
    fn interrupts_and_failures_end_a_turn_without_a_stop() {
        let mut h = claude();
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "a"})));
        let (_, got) = fire(
            &mut h,
            ev("Interrupt", json!({"reason": "stop", "source": "user"})),
        );
        assert_eq!(got, [ended(None, Some("interrupted"))]);
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "b"})));
        let (_, got) = fire(
            &mut h,
            ev("StopFailure", json!({"error": "model_not_found"})),
        );
        assert_eq!(got, [ended(None, Some("model_not_found"))]);
        assert!(!h.running);
    }

    #[test]
    fn a_prompt_queued_behind_a_turn_keeps_the_agent_running_past_its_stop() {
        // Grok announces the queued prompt's start just after the Stop.
        let mut h = Hooks::new(Tool::Grok, None);
        fire(
            &mut h,
            ev(
                "UserPromptSubmit",
                json!({"prompt": "one", "promptId": "p1"}),
            ),
        );
        assert_eq!(h.send(1, "two"), Ok(Act::Type("two".into())));
        let stop = ev(
            "Stop",
            json!({"reason": "end_turn", "lastAssistantMessage": "1", "backgroundTasks": []}),
        );
        let (_, got) = fire(&mut h, stop.clone());
        assert_eq!(
            got,
            [ended(Some("1"), None), Event::Held],
            "the start is presumed: it must not confirm the queued prompt"
        );
        assert!(h.running && h.held.is_some());
        let (_, got) = fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "two"})));
        assert_eq!(got, [started("two")]);
        assert!(h.held.is_none());
        assert_eq!(fire(&mut h, stop).1, [ended(Some("1"), None)]);
        assert!(!h.running);

        // Nothing was queued after all (the user cleared it): the hold runs out.
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "three"})));
        h.queued = true;
        fire(&mut h, ev("Stop", json!({"reason": "end_turn"})));
        h.held = Some(Held::Until(Instant::now()));
        assert_eq!(h.poll(), [ended(None, None)]);

        // A turn the tool calls over without any end reported has no known reply.
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "four"})));
        h.idle();
        assert_eq!(
            h.poll(),
            [ended(
                None,
                Some("its end was never reported; the tool says it is idle")
            )]
        );
    }

    #[test]
    fn a_late_stop_for_a_replaced_grok_prompt_does_not_end_the_new_turn() {
        let mut h = Hooks::new(Tool::Grok, None);
        let prompt =
            |text: &str, id: &str| ev("UserPromptSubmit", json!({"prompt": text, "promptId": id}));
        fire(&mut h, prompt("one", "p1"));
        assert_eq!(h.send(2, "two"), Ok(Act::Type("two".into())));
        // B starts before A's Stop arrives: B is the running turn, not a queued one.
        assert_eq!(fire(&mut h, prompt("two", "p2")).1, [started("two")]);
        let late = ev(
            "Stop",
            json!({"promptId": "p1", "lastAssistantMessage": "1"}),
        );
        assert!(fire(&mut h, late).1.is_empty());
        assert!(h.running && h.held.is_none());
        let own = ev(
            "Stop",
            json!({"promptId": "p2", "lastAssistantMessage": "2"}),
        );
        assert_eq!(fire(&mut h, own).1, [ended(Some("2"), None)]);
        assert!(!h.running);
    }

    #[test]
    fn a_hook_file_mmux_did_not_write_is_never_overwritten() {
        let home =
            std::env::temp_dir().join(format!("mmux-grokhome-{}", crate::agent::mint_uuid()));
        let hooks = home.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let path = hooks.join("mmux.json");
        // The user's own file of that name.
        let own = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]}}"#;
        for theirs in [own, "not json at all", ""] {
            std::fs::write(&path, theirs).unwrap();
            assert!(install_grok_hooks(&home)
                .unwrap_err()
                .contains("not written by mmux"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        }
        // A link, even to a file mmux could have written: its target isn't ours.
        let target = home.join("elsewhere.json");
        std::fs::write(&target, grok_hook_file().replace("Stop", "Stop ")).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let before = std::fs::read_to_string(&target).unwrap();
        assert!(install_grok_hooks(&home).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
        // An older mmux's file is refreshed.
        std::fs::remove_file(&path).unwrap();
        let old = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"exec \"$MMUX_HOOK\" hook grok"}]}]}}"#;
        std::fs::write(&path, old).unwrap();
        install_grok_hooks(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), grok_hook_file());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn two_permission_requests_are_answered_one_at_a_time_each_its_own() {
        let mut h = claude();
        let ask = |cmd: &str| {
            ev(
                "PermissionRequest",
                json!({"tool_name": "Bash", "tool_input": {"command": cmd}}),
            )
        };
        let (_, got) = fire(&mut h, ask("touch a"));
        let Some(Event::Asked(first)) = got.last() else {
            panic!("{got:?}")
        };
        assert_eq!(first.detail.as_deref(), Some("touch a"));
        // A second request doesn't replace the one on screen.
        assert!(fire(&mut h, ask("touch b")).1.is_empty());

        assert_eq!(h.answer(first, Some(0), ""), Ok(Act::Done));
        // A second answer in the same tick must not overwrite the first.
        assert!(h.answer(first, Some(1), "").is_err());
        let got = h.poll();
        let [Event::Settled(Some(id)), Event::Asked(second)] = &got[..] else {
            panic!("{got:?}")
        };
        assert_eq!((id.as_str(), second.id.as_str()), ("ask:1", "ask:2"));
        assert_eq!(second.detail.as_deref(), Some("touch b"));
        // Each hook collects its own decision: the first an allow, the second none yet.
        let out = h.hook(&json!({"mmux_poll": "ask:1"}));
        assert!(out["output"].to_string().contains("allow"), "{out}");
        assert_eq!(
            h.hook(&json!({"mmux_poll": "ask:2"})),
            json!({"wait": "ask:2"})
        );
    }

    #[test]
    fn a_check_that_hangs_is_killed() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdout(Stdio::piped());
        let began = Instant::now();
        assert_eq!(output_within(cmd, Duration::from_millis(100)), None);
        assert!(began.elapsed() < Duration::from_secs(5));
        let mut cmd = Command::new("echo");
        cmd.arg("hi").stdout(Stdio::piped());
        assert_eq!(
            output_within(cmd, Duration::from_secs(5)),
            Some(b"hi\n".to_vec())
        );
    }

    #[test]
    fn grok_ignores_sub_agents_and_its_closing_stop_and_ends_on_cancel() {
        let mut h = Hooks::new(Tool::Grok, None);
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "go"})));
        let sub = ev(
            "Stop",
            json!({"reason": "end_turn", "subagentType": "general"}),
        );
        assert!(fire(&mut h, sub).1.is_empty());
        assert!(fire(&mut h, ev("Stop", json!({"reason": "shutdown"})))
            .1
            .is_empty());
        let cancel = ev(
            "StopCancelled",
            json!({"reason": "user_interrupt", "lastAssistantMessage": "Running sleep."}),
        );
        assert_eq!(
            fire(&mut h, cancel).1,
            [ended(Some("Running sleep."), Some("user_interrupt"))]
        );
        assert_eq!(h.interrupt(), Ok(Act::Key("C-c")));
        // Its idle notification ends a turn whose own end never came.
        fire(&mut h, ev("UserPromptSubmit", json!({"prompt": "again"})));
        let idle = ev("Notification", json!({"notificationType": "idle_prompt"}));
        assert_eq!(
            fire(&mut h, idle).1,
            [ended(
                None,
                Some("its end was never reported; the tool says it is idle")
            )]
        );
    }

    fn permission() -> Value {
        ev(
            "PermissionRequest",
            json!({"tool_name": "Bash", "tool_input": {"command": "touch x.txt", "description": "d"},
                "permission_suggestions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}),
        )
    }

    #[test]
    fn a_permission_waits_for_an_answer_and_decides_nothing_by_itself() {
        let mut h = claude();
        let (out, got) = fire(&mut h, permission());
        assert_eq!(out, json!({"wait": "ask:1"}));
        let Event::Asked(q) = &got[1] else {
            panic!("{got:?}")
        };
        assert_eq!(
            (q.text.as_str(), q.detail.as_deref()),
            ("Allow Bash?", Some("touch x.txt"))
        );
        assert_eq!(
            q.options,
            [
                "Yes, allow it",
                "Yes, and switch to acceptEdits mode (session)",
                "No, deny it"
            ]
        );
        // However often the hook asks, there is no decision until someone gives one.
        for _ in 0..3 {
            assert_eq!(
                h.hook(&json!({"mmux_poll": "ask:1"})),
                json!({"wait": "ask:1"})
            );
        }
        assert_eq!(h.answer(q, Some(1), ""), Ok(Act::Done));
        // Settled for whoever asks next, before the hook has even collected it.
        assert_eq!(h.poll(), [Event::Settled(Some("ask:1".into()))]);
        let out = h.hook(&json!({"mmux_poll": "ask:1"}));
        assert_eq!(
            out["output"]["hookSpecificOutput"]["decision"],
            json!({"behavior": "allow", "updatedPermissions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]})
        );
        assert_eq!(h.hook(&json!({"mmux_poll": "ask:1"})), Value::Null);

        // Words instead of a pick refuse it, with the words as the reason.
        let (_, got) = fire(&mut h, permission());
        let Event::Asked(q) = &got[0] else {
            panic!("{got:?}")
        };
        h.answer(q, None, "use mkdir instead").unwrap();
        let out = h.hook(&json!({"mmux_poll": "ask:2"}));
        assert_eq!(
            out["output"]["hookSpecificOutput"]["decision"],
            json!({"behavior": "deny", "message": "The user denied this, and says: use mkdir instead"})
        );
    }

    #[test]
    fn a_question_answered_on_screen_sends_the_waiting_hook_away_silently() {
        let mut h = claude();
        fire(&mut h, permission());
        // Another tool's result is not this question's answer.
        let other = ev(
            "PostToolUse",
            json!({"tool_name": "Read", "tool_input": {}}),
        );
        assert!(fire(&mut h, other).1.is_empty());
        let ran = ev(
            "PostToolUse",
            json!({"tool_name": "Bash", "tool_input": {"command": "touch x.txt", "description": "d"}}),
        );
        assert_eq!(fire(&mut h, ran).1, [Event::Settled(Some("ask:1".into()))]);
        assert_eq!(h.hook(&json!({"mmux_poll": "ask:1"})), Value::Null);

        // Denied on screen: an Interrupt, which ends the turn too.
        fire(&mut h, permission());
        let no = ev("Interrupt", json!({"reason": "permission_denied"}));
        assert_eq!(
            fire(&mut h, no).1,
            [
                Event::Settled(Some("ask:2".into())),
                ended(None, Some("a permission was denied"))
            ]
        );

        // The hook process died (its timeout, a kill): the question is only on screen.
        fire(&mut h, permission());
        h.waiting[0].polled_at = Instant::now() - POLL_LOST;
        assert_eq!(h.poll(), [Event::Settled(Some("ask:3".into()))]);
        let q = Question {
            id: "ask:3".into(),
            text: String::new(),
            detail: None,
            options: Vec::new(),
            free_text: true,
            lasting: false,
            since: Instant::now(),
        };
        assert!(h.answer(&q, Some(0), "").is_err());
    }

    #[test]
    fn ask_user_question_is_answered_with_its_real_options() {
        let mut h = claude();
        let questions = json!([{"question": "Which color?", "header": "Color", "multiSelect": false,
            "options": [{"label": "Red", "description": "r"}, {"label": "Blue", "description": "b"}]}]);
        let ask = ev(
            "PermissionRequest",
            json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": questions}}),
        );
        let (_, got) = fire(&mut h, ask);
        let Event::Asked(q) = &got[1] else {
            panic!("{got:?}")
        };
        assert_eq!((q.text.as_str(), q.free_text), ("Which color?", true));
        assert_eq!(q.options, ["Red", "Blue"]);
        h.answer(q, Some(1), "").unwrap();
        let out = h.hook(&json!({"mmux_poll": "ask:1"}));
        let decision = &out["output"]["hookSpecificOutput"]["decision"];
        assert_eq!(decision["behavior"], "allow");
        assert_eq!(decision["updatedInput"]["questions"], questions);
        assert_eq!(
            decision["updatedInput"]["answers"],
            json!({"Which color?": "Blue"})
        );

        // Several questions at once are shown as waiting, and left to the screen.
        let two = json!([{"question": "A?", "options": []}, {"question": "B?", "options": []}]);
        let ask = ev(
            "PermissionRequest",
            json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": two}}),
        );
        let (_, got) = fire(&mut h, ask);
        let Event::Asked(q) = got.last().unwrap() else {
            panic!("{got:?}")
        };
        assert!(q.options.is_empty() && !q.free_text);
        assert!(h.answer(q, None, "x").is_err());
    }

    #[test]
    fn suggestions_read_as_options() {
        let rules = json!({"type": "addRules", "behavior": "allow", "destination": "localSettings",
            "rules": [{"toolName": "Bash", "ruleContent": "npm test:*"}]});
        assert_eq!(
            suggestion_label(&rules),
            "Yes, and don't ask again for Bash(npm test:*) (localSettings)"
        );
        let dirs =
            json!({"type": "addDirectories", "directories": ["/p"], "destination": "session"});
        assert_eq!(
            suggestion_label(&dirs),
            "Yes, and always allow access to /p (session)"
        );
    }
}
