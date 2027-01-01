//! The Codex adapter: one private `codex app-server` per session, the normal TUI
//! running against it (`codex --remote unix://…`), and mmux as a second JSON-RPC
//! client on the same socket.
//!
//! What the protocol gives, as verified against codex-cli 0.167 and 0.178:
//!
//! - **The thread.** `thread/started` (and `thread/loaded/list` + `thread/read` for a
//!   connection that came late) names the TUI's thread; `threadSource: "user"` and
//!   `ephemeral: false` tell it from the title-generation helper that shares the server.
//! - **Subscribing.** Turn and item notifications only reach a connection that called
//!   `thread/resume`, and that fails on a thread with no message yet ("no rollout
//!   found"). So: try on adoption, and again when the thread first goes active.
//! - **Sending.** `turn/start` starts a turn — or, while one runs, adds to it; the
//!   reply carries the turn's id either way. `turn/steer` and `turn/interrupt` need
//!   that id.
//! - **Approvals** are server requests (`item/…/requestApproval`) sent to every
//!   subscribed client; the first answer wins and `serverRequest/resolved` tells the
//!   rest. mmux answers one only when `mmux answer` says so, and never replies to a
//!   request that isn't an approval it offered (token refresh, tool calls: the TUI's).
//! - **Questions** (`request_user_input`) arrive as an agent message carrying
//!   `questions`; the answer is simply the next user message.
//!
//! The app-server is labelled experimental. A method it doesn't know comes back as an
//! "unknown variant" error, which is reported as a version mismatch and breaks the
//! link rather than leaving it half-working.

use super::ws;
use super::{Act, Adapter, Event, Launch, Question};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the app-server gets to start listening.
const CONNECT_WAIT: Duration = Duration::from_secs(15);
/// mmux initializes a moment after the socket appears, so the TUI — started the same
/// instant — is the server's first client: Codex stamps the first client's name on the
/// threads and rollouts it writes, and that should stay the TUI's.
const AFTER_TUI: Duration = Duration::from_millis(1200);
/// How often an undiscovered thread is looked for.
const FIND_EVERY: Duration = Duration::from_secs(1);
/// How long a terminated app-server gets to exit before it is killed.
const EXIT_WAIT: Duration = Duration::from_millis(300);

/// Holds the TUI back until the app-server's socket exists (at most ~10 s — past
/// that, Codex reports the failure itself), then becomes it.
const WAIT_SCRIPT: &str =
    r#"n=0; until [ -S "$0" ] || [ "$n" -ge 200 ]; do sleep 0.05; n=$((n+1)); done; exec "$@""#;

const DOWN: &str = "the codex app-server connection is down";

/// What the reader thread hands over.
enum Msg {
    /// Connected and initialized: the writer, and the server's `userAgent`.
    Up(ws::Sender, String),
    Frame(Value),
    Down(String),
}

/// What a request mmux sent was, so its response can be read.
enum Pending {
    List,
    Read,
    Resume,
    Send(u64),
    Other,
}

pub struct Codex {
    server: Child,
    sock: PathBuf,
    rx: Receiver<Msg>,
    stop: Arc<AtomicBool>,
    tx: Option<ws::Sender>,
    /// The server's version, from its `userAgent`.
    version: String,
    /// The server process was seen gone, or the connection reported down.
    dead: bool,
    /// The conversation a resume will open, adopted as soon as it is loaded.
    expect: Option<String>,
    thread: Option<String>,
    /// Threads already looked at (helpers, mostly).
    seen: HashSet<String>,
    subscribed: bool,
    resuming: bool,
    /// The running turn's id.
    turn: Option<String>,
    /// The last turn that completed — `cancel` reports its completion twice.
    completed: Option<String>,
    /// The latest final (else any) agent message of the running turn.
    message: Option<String>,
    /// The agent-message question that is open, if any.
    asked: Option<String>,
    /// Pending approvals by question id: the request's JSON-RPC id and the decision
    /// each offered option stands for.
    requests: HashMap<String, (Value, Vec<Value>)>,
    /// The file changes last announced, for the approval that follows them.
    changes: Option<(String, String)>,
    pending: HashMap<u64, Pending>,
    next_id: u64,
    find_at: Instant,
    /// Events raised outside [`poll`](Adapter::poll) (a write that failed mid-send),
    /// handed over by the next one.
    late: Vec<Event>,
}

/// The files of one session's private app-server: `<base>.<handle>.cx` and its
/// `.pid`/`.log` neighbours, in mmux's own `0700` run directory.
fn socket_for(handle: &str) -> Result<PathBuf, String> {
    let dir = crate::control::run_dir().ok_or("can't locate ~/.mmux (is HOME set?)")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    Ok(dir.join(format!("{}.{handle}.cx", base())))
}

/// What names this mmux's app-server files: its control socket's stem (the tmux
/// session name), so a reopened session finds what a crashed one left; else its pid.
fn base() -> String {
    if let Some(name) = SESSION.get() {
        return name.clone();
    }
    crate::control::advertised_socket()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("p{}", std::process::id()))
}

/// The directory's session name, when this mmux is known to be its only one
/// without serving a control socket (`control: enabled: false`).
static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Name this mmux's app-server files after the session rooted at `root` and stop
/// what a crashed one left there, for an mmux that serves no control socket: a
/// pid in the names would hide a crash's leftovers from the session reopened after it.
pub fn adopt_session(root: &Path) {
    if let Some(stem) = crate::control::socket_path(root)
        .as_deref()
        .and_then(Path::file_stem)
    {
        let _ = SESSION.set(stem.to_string_lossy().into_owned());
        reap_stale();
    }
}

fn sibling(sock: &Path, ext: &str) -> PathBuf {
    PathBuf::from(format!("{}.{ext}", sock.display()))
}

/// Stop app-servers a crashed mmux for this directory left behind. Codex keeps a
/// thread open in the server that loaded it, and refuses to resume it anywhere else
/// ("open in another app") — so an orphan would block the very restore that follows.
/// Only call when this process is the directory's one mmux (its control socket bound).
pub fn reap_stale() {
    let Some(dir) = crate::control::run_dir() else {
        return;
    };
    let prefix = format!("{}.", base());
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(sock) = name
            .strip_suffix(".cx.pid")
            .filter(|_| name.starts_with(&prefix))
            .map(|stem| dir.join(format!("{stem}.cx")))
        else {
            continue;
        };
        if let Some(pid) = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            // The pid may have been reused: only a process still serving this very
            // socket is ours to stop.
            let serving = Command::new("ps")
                .args(["-p", &pid.to_string(), "-o", "command="])
                .output()
                .is_ok_and(|o| {
                    let cmd = String::from_utf8_lossy(&o.stdout).into_owned();
                    cmd.contains("app-server") && cmd.contains(&*sock.to_string_lossy())
                });
            if serving {
                terminate(pid);
            }
        }
        for path in [entry.path(), sibling(&sock, "log"), sock] {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn terminate(pid: u32) {
    let _ = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Start the app-server for a launch and begin connecting to it. Returns the adapter,
/// the wrapper that holds the TUI back until the socket exists, and the TUI's extra
/// arguments.
pub fn open(launch: &Launch) -> Result<(Codex, Vec<String>, Vec<String>), String> {
    let sock = socket_for(launch.handle)?;
    for path in [sock.clone(), sibling(&sock, "log")] {
        let _ = std::fs::remove_file(path);
    }
    let program = match launch.cmd.contains('/') {
        true => launch.cwd.join(launch.cmd),
        false => PathBuf::from(launch.cmd),
    };
    let listen = format!("unix://{}", sock.display());
    let log = std::fs::File::create(sibling(&sock, "log")).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(program);
    cmd.arg("app-server").args(["--listen", &listen]);
    // The thread's instructions are the server's to set; the TUI's own `-c` would
    // not reach a thread the server creates.
    if let Some(note) = launch.note {
        cmd.args(crate::agent::Tool::Codex.context_args(note));
    }
    // Commands the agent runs are the server's children, so it gets the pane's
    // environment (its `MMUX_*` identity included) and working directory — and none
    // of the inner process's own markers.
    cmd.current_dir(launch.cwd)
        .envs(launch.env)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("MMUX_INNER")
        .env_remove("MMUX_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    if !launch.env.contains_key("MMUX_SOCKET") {
        cmd.env_remove("MMUX_SOCKET");
    }
    let server = cmd
        .spawn()
        .map_err(|e| format!("couldn't start `{} app-server`: {e}", launch.cmd))?;
    let _ = std::fs::write(sibling(&sock, "pid"), server.id().to_string());

    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (sock, stop) = (sock.clone(), stop.clone());
        std::thread::spawn(move || {
            if let Err(why) = read_loop(&sock, &tx, &stop) {
                let _ = tx.send(Msg::Down(why));
            }
        });
    }
    let wrap = vec![
        "sh".to_string(),
        "-c".to_string(),
        WAIT_SCRIPT.to_string(),
        sock.to_string_lossy().into_owned(),
    ];
    let args = vec!["--remote".to_string(), listen];
    Ok((
        Codex {
            server,
            sock,
            rx,
            stop,
            tx: None,
            version: String::new(),
            dead: false,
            expect: launch.resume.map(str::to_string),
            thread: None,
            seen: HashSet::new(),
            subscribed: false,
            resuming: false,
            turn: None,
            completed: None,
            message: None,
            asked: None,
            requests: HashMap::new(),
            changes: None,
            pending: HashMap::new(),
            next_id: 1,
            find_at: Instant::now(),
            late: Vec::new(),
        },
        wrap,
        args,
    ))
}

/// The reader thread: connect (retrying while the server boots), initialize, then
/// forward every frame until the connection ends. `Err` is why it ended.
fn read_loop(sock: &Path, tx: &mpsc::Sender<Msg>, stop: &AtomicBool) -> Result<(), String> {
    let deadline = Instant::now() + CONNECT_WAIT;
    let (sender, mut receiver) = loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match ws::connect(sock) {
            Ok(pair) => break pair,
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("codex app-server never started listening ({e})"))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    std::thread::sleep(AFTER_TUI);
    let hello = json!({"id": 0, "method": "initialize", "params": {
        "clientInfo": {"name": "mmux", "title": "mmux", "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {"experimentalApi": false, "requestAttestation": false},
    }});
    sender
        .send(&hello.to_string())
        .map_err(|e| format!("codex app-server connection failed ({e})"))?;
    let agent = loop {
        let text = receiver
            .recv()
            .map_err(|e| format!("codex app-server closed the connection ({e})"))?;
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        if v["id"] == 0 && v.get("method").is_none() {
            if let Some(e) = v["error"]["message"].as_str() {
                return Err(format!("codex app-server refused mmux ({e})"));
            }
            break v["result"]["userAgent"]
                .as_str()
                .unwrap_or_default()
                .to_string();
        }
    };
    let _ = sender.send(&json!({"method": "initialized"}).to_string());
    if tx.send(Msg::Up(sender, agent)).is_err() {
        return Ok(());
    }
    loop {
        match receiver.recv() {
            Ok(text) => {
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if tx.send(Msg::Frame(v)).is_err() {
                    return Ok(());
                }
            }
            Err(_) if stop.load(Ordering::Relaxed) => return Ok(()),
            Err(e) => return Err(format!("codex app-server connection closed ({e})")),
        }
    }
}

/// `0.178.0` out of `codex-tui/0.178.0 (Mac OS …) …`.
fn version_of(user_agent: &str) -> String {
    user_agent
        .split_once('/')
        .map(|(_, rest)| {
            rest.chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect()
        })
        .unwrap_or_default()
}

/// A thread the user talks to, as opposed to a helper the server runs beside it.
fn user_thread(thread: &Value) -> bool {
    thread["threadSource"] == "user" && thread["ephemeral"] != true
}

fn text_input(text: &str) -> Value {
    json!([{"type": "text", "text": text, "text_elements": []}])
}

impl Codex {
    /// Send a request; `false` (and a broken link) if the connection won't take it.
    fn request(
        &mut self,
        method: &str,
        params: Value,
        what: Pending,
        out: &mut Vec<Event>,
    ) -> bool {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, what);
        self.write(json!({"id": id, "method": method, "params": params}), out)
    }

    fn write(&mut self, frame: Value, out: &mut Vec<Event>) -> bool {
        let sent = self
            .tx
            .as_ref()
            .is_some_and(|tx| tx.send(&frame.to_string()).is_ok());
        if !sent && !self.dead {
            self.dead = true;
            out.push(Event::Broken(
                "couldn't write to the codex app-server".into(),
            ));
        }
        sent
    }

    fn resume(&mut self, out: &mut Vec<Event>) {
        let Some(thread) = self.thread.clone().filter(|_| !self.resuming) else {
            return;
        };
        self.resuming = true;
        self.request(
            "thread/resume",
            json!({"threadId": thread, "excludeTurns": true}),
            Pending::Resume,
            out,
        );
    }

    /// Take `thread` as this session's conversation and try to subscribe to it.
    fn adopt(&mut self, thread: &Value, out: &mut Vec<Event>) {
        let Some(id) = thread["id"].as_str() else {
            return;
        };
        self.seen.insert(id.to_string());
        if self.thread.as_deref() == Some(id) {
            return;
        }
        self.thread = Some(id.to_string());
        self.expect = None;
        (self.subscribed, self.resuming) = (false, false);
        self.turn = None;
        out.push(Event::Ready(Some(id.to_string())));
        self.resume(out);
    }

    fn ours(&self, params: &Value) -> bool {
        self.thread.is_some() && params["threadId"].as_str() == self.thread.as_deref()
    }

    fn on_notification(&mut self, method: &str, p: &Value, out: &mut Vec<Event>) {
        if method == "thread/started" {
            if user_thread(&p["thread"]) {
                self.adopt(&p["thread"], out);
            }
            return;
        }
        if !self.ours(p) {
            return;
        }
        match method {
            "thread/status/changed" => match p["status"]["type"].as_str() {
                // Its first message is what makes a fresh thread resumable.
                Some("active") if !self.subscribed => self.resume(out),
                _ => {}
            },
            "thread/closed" => {
                // `/new` in the TUI: the next user thread takes over.
                self.thread = None;
                (self.subscribed, self.resuming) = (false, false);
                if self.turn.take().is_some() {
                    out.push(Event::Ended {
                        reply: None,
                        failure: Some("its conversation was closed".into()),
                    });
                }
            }
            "turn/started" => {
                self.turn = p["turn"]["id"].as_str().map(str::to_string);
                self.message = None;
                out.push(Event::Started { prompt: None });
            }
            "turn/completed" => {
                let turn = &p["turn"];
                let id = turn["id"].as_str().map(str::to_string);
                if id.is_some() && id == self.completed {
                    return;
                }
                self.completed = id;
                self.turn = None;
                let summary = turn["items"].as_array().and_then(|items| {
                    items
                        .iter()
                        .rev()
                        .filter(|i| i["type"] == "agentMessage")
                        .find_map(|i| i["text"].as_str())
                        .map(str::to_string)
                });
                let failure = match turn["status"].as_str() {
                    Some("interrupted") => Some("interrupted".to_string()),
                    Some("failed") => Some(
                        turn["error"]["message"]
                            .as_str()
                            .unwrap_or("failed")
                            .to_string(),
                    ),
                    _ => None,
                };
                out.push(Event::Ended {
                    reply: summary
                        .or(self.message.take())
                        .filter(|t| !t.trim().is_empty()),
                    failure,
                });
            }
            "item/started" => {
                let item = &p["item"];
                match item["type"].as_str() {
                    // Any user message answers an open question.
                    Some("userMessage") => {
                        if let Some(id) = self.asked.take() {
                            out.push(Event::Settled(Some(id)));
                        }
                    }
                    Some("fileChange") => {
                        let paths: Vec<&str> = item["changes"]
                            .as_array()
                            .map(|c| c.iter().filter_map(|c| c["path"].as_str()).collect())
                            .unwrap_or_default();
                        if let Some(id) = item["id"].as_str() {
                            self.changes = Some((id.to_string(), paths.join(", ")));
                        }
                    }
                    _ => {}
                }
            }
            "item/completed" => {
                let item = &p["item"];
                if item["type"] != "agentMessage" {
                    return;
                }
                let text = item["text"].as_str().unwrap_or_default();
                if item["phase"] == "final_answer" || self.message.is_none() {
                    self.message = Some(text.to_string());
                }
                let Some(q) = item["questions"].as_array().and_then(|q| q.first()) else {
                    return;
                };
                let id = format!("msg:{}", item["id"].as_str().unwrap_or_default());
                self.asked = Some(id.clone());
                out.push(Event::Asked(Question {
                    id,
                    text: q["title"].as_str().unwrap_or(text).to_string(),
                    detail: None,
                    options: q["options"]
                        .as_array()
                        .map(|o| {
                            o.iter()
                                .filter_map(|o| o.as_str().or(o["label"].as_str()))
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                    free_text: true,
                    lasting: true,
                    since: Instant::now(),
                }));
            }
            "serverRequest/resolved" => {
                let id = format!("req:{}", p["requestId"]);
                if self.requests.remove(&id).is_some() {
                    out.push(Event::Settled(Some(id)));
                }
            }
            _ => {}
        }
    }

    /// A request from the server. Approvals for this thread become questions; the
    /// rest is the TUI's business and gets no reply from here, not even an error.
    fn on_request(&mut self, method: &str, rpc_id: Value, p: &Value, out: &mut Vec<Event>) {
        if !self.ours(p) {
            return;
        }
        let id = format!("req:{rpc_id}");
        let (text, detail, decisions): (String, Option<String>, Vec<Value>) = match method {
            "item/commandExecution/requestApproval" => {
                let mut offered = p["availableDecisions"]
                    .as_array()
                    .cloned()
                    .unwrap_or_else(|| vec![json!("accept"), json!("acceptForSession")]);
                // Declining is always possible, listed or not; cancelling goes last.
                offered.retain(|d| d != "decline" && d != "cancel");
                offered.extend([json!("decline"), json!("cancel")]);
                (
                    p["reason"]
                        .as_str()
                        .unwrap_or("Run this command?")
                        .to_string(),
                    p["command"].as_str().map(str::to_string),
                    offered,
                )
            }
            "item/fileChange/requestApproval" => (
                p["reason"]
                    .as_str()
                    .unwrap_or("Make these file changes?")
                    .to_string(),
                self.changes
                    .as_ref()
                    .filter(|(item, _)| p["itemId"].as_str() == Some(item))
                    .map(|(_, paths)| paths.clone()),
                ["accept", "acceptForSession", "decline", "cancel"]
                    .map(|d| json!(d))
                    .to_vec(),
            ),
            "item/tool/requestUserInput" => {
                let questions = p["questions"].as_array().cloned().unwrap_or_default();
                let q = questions.first().cloned().unwrap_or_default();
                let options: Vec<Value> = match questions.len() {
                    // Each option's decision is the whole response it stands for.
                    1 => q["options"]
                        .as_array()
                        .map(|o| o.iter().map(|o| o["label"].clone()).collect())
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                self.requests.insert(id.clone(), (rpc_id, options.clone()));
                out.push(Event::Asked(Question {
                    id: format!("{id}:{}", q["id"].as_str().unwrap_or_default()),
                    text: q["question"].as_str().unwrap_or("Codex asks").to_string(),
                    detail: (questions.len() > 1)
                        .then(|| "several questions — answer them on its screen".to_string()),
                    options: options
                        .iter()
                        .filter_map(|o| o.as_str().map(str::to_string))
                        .collect(),
                    free_text: questions.len() == 1,
                    lasting: false,
                    since: Instant::now(),
                }));
                return;
            }
            // Something that blocks on a person, in a shape mmux doesn't answer:
            // say it is waiting, and leave the answering to the screen.
            "item/permissions/requestApproval"
            | "mcpServer/elicitation/request"
            | "applyPatchApproval"
            | "execCommandApproval" => (
                p["reason"]
                    .as_str()
                    .unwrap_or("Codex is waiting for an approval")
                    .to_string(),
                Some("answer this one on its screen".to_string()),
                Vec::new(),
            ),
            _ => return,
        };
        let options = decisions.iter().filter_map(decision_label).collect();
        let decisions = decisions
            .into_iter()
            .filter(|d| decision_label(d).is_some())
            .collect();
        self.requests.insert(id.clone(), (rpc_id, decisions));
        out.push(Event::Asked(Question {
            id,
            text,
            detail,
            options,
            free_text: false,
            lasting: false,
            since: Instant::now(),
        }));
    }

    fn on_response(&mut self, id: u64, v: &Value, out: &mut Vec<Event>) {
        let Some(what) = self.pending.remove(&id) else {
            return;
        };
        let error = v["error"]["message"].as_str();
        // An app-server that doesn't know a method mmux relies on is another version
        // of the protocol: say so instead of limping on.
        if let Some(e) = error.filter(|e| e.contains("unknown variant")) {
            let method = e.split('`').nth(1).unwrap_or("a method");
            self.dead = true;
            out.push(Event::Broken(format!(
                "codex {} app-server doesn't support `{method}` — this mmux speaks the protocol \
                 of codex 0.167–0.178",
                self.version
            )));
            return;
        }
        let result = &v["result"];
        match what {
            Pending::List => {
                let ids: Vec<String> = result["data"]
                    .as_array()
                    .map(|d| {
                        d.iter()
                            .filter_map(|i| i.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                for id in ids {
                    if self.expect.as_deref() == Some(&id) {
                        self.adopt(&json!({"id": id}), out);
                    } else if self.seen.insert(id.clone()) {
                        self.request(
                            "thread/read",
                            json!({"threadId": id, "includeTurns": false}),
                            Pending::Read,
                            out,
                        );
                    }
                }
            }
            Pending::Read => {
                if self.thread.is_none() && user_thread(&result["thread"]) {
                    self.adopt(&result["thread"], out);
                }
            }
            Pending::Resume => {
                self.resuming = false;
                // "no rollout found": no message yet — its first turn retries this.
                if error.is_some() {
                    return;
                }
                self.subscribed = true;
                if result["thread"]["status"]["type"] == "active" && self.turn.is_none() {
                    out.push(Event::Started { prompt: None });
                }
            }
            Pending::Send(seq) => match (error, result["turn"]["id"].as_str()) {
                (Some(e), _) => out.push(Event::Delivered(seq, Err(e.to_string()))),
                (None, turn) => {
                    let turn = turn.map(str::to_string);
                    // A turn that already ran to its end isn't running again.
                    if turn.is_some() && turn != self.completed {
                        self.turn = turn;
                        out.push(Event::Started { prompt: None });
                    }
                    out.push(Event::Delivered(seq, Ok(())));
                }
            },
            Pending::Other => {}
        }
    }

    /// Start (or add to) a turn with `text`, subscribing on the way if that is still
    /// owed — a fresh thread only becomes resumable with its first message.
    fn turn_start(&mut self, seq: u64, text: &str, out: &mut Vec<Event>) -> Result<(), String> {
        let thread = self.thread.clone().ok_or(
            "codex hasn't opened its conversation yet (a start-up dialog may be waiting on its screen)",
        )?;
        let sent = self.request(
            "turn/start",
            json!({"threadId": thread, "input": text_input(text)}),
            Pending::Send(seq),
            out,
        );
        if !sent {
            return Err(DOWN.into());
        }
        if !self.subscribed {
            self.resume(out);
        }
        Ok(())
    }
}

/// How an approval decision reads as an option; `None` for one mmux doesn't offer.
fn decision_label(decision: &Value) -> Option<String> {
    if let Some(words) =
        decision["acceptWithExecpolicyAmendment"]["execpolicy_amendment"].as_array()
    {
        let prefix: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
        return Some(format!(
            "Yes, and don't ask again for commands that start with `{}`",
            prefix.join(" ")
        ));
    }
    Some(
        match decision.as_str()? {
            "accept" => "Yes, proceed",
            "acceptForSession" => "Yes, and don't ask again this session",
            "decline" => "No, decline it",
            "cancel" => "Cancel the turn",
            _ => return None,
        }
        .to_string(),
    )
}

impl Adapter for Codex {
    fn via(&self) -> &'static str {
        "codex app-server"
    }

    fn poll(&mut self) -> Vec<Event> {
        let mut out = std::mem::take(&mut self.late);
        if !self.dead {
            if let Ok(Some(status)) = self.server.try_wait() {
                self.dead = true;
                self.tx = None;
                let log = std::fs::read_to_string(sibling(&self.sock, "log")).unwrap_or_default();
                let last = log.lines().rev().find(|l| !l.trim().is_empty());
                out.push(Event::Broken(match last {
                    Some(line) => format!("codex app-server exited ({status}): {}", line.trim()),
                    None => format!("codex app-server exited ({status})"),
                }));
            }
        }
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Up(tx, agent) => {
                    self.tx = Some(tx);
                    self.version = version_of(&agent);
                    self.find_at = Instant::now();
                }
                Msg::Frame(v) => match (v["method"].as_str(), v.get("id")) {
                    (Some(m), Some(id)) => self.on_request(m, id.clone(), &v["params"], &mut out),
                    (Some(m), None) => self.on_notification(m, &v["params"], &mut out),
                    (None, Some(id)) => {
                        if let Some(id) = id.as_u64() {
                            self.on_response(id, &v, &mut out);
                        }
                    }
                    _ => {}
                },
                Msg::Down(why) => {
                    self.tx = None;
                    if !self.dead {
                        self.dead = true;
                        out.push(Event::Broken(why));
                    }
                }
            }
        }
        // Until the TUI's thread is known, keep looking: it is created only once any
        // start-up dialog has been answered, and a resumed one announces nothing.
        if self.thread.is_none() && self.tx.is_some() && Instant::now() >= self.find_at {
            self.find_at = Instant::now() + FIND_EVERY;
            self.request("thread/loaded/list", json!({}), Pending::List, &mut out);
        }
        out
    }

    fn send(&mut self, seq: u64, text: &str) -> Result<Act, String> {
        let mut out = Vec::new();
        let sent = self.turn_start(seq, text, &mut out);
        self.late.append(&mut out);
        sent.map(|()| Act::Done)
    }

    fn steer(&mut self, seq: u64, text: &str) -> Result<Act, String> {
        let mut out = Vec::new();
        // Without the turn's id (mmux subscribed mid-turn), `turn/start` does the
        // same thing: Codex adds it to the turn that is running.
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.turn.clone()) else {
            let sent = self.turn_start(seq, text, &mut out);
            self.late.append(&mut out);
            return sent.map(|()| Act::Done);
        };
        let params = json!({"threadId": thread, "expectedTurnId": turn, "input": text_input(text)});
        let sent = self.request("turn/steer", params, Pending::Send(seq), &mut out);
        self.late.append(&mut out);
        match sent {
            true => Ok(Act::Done),
            false => Err(DOWN.into()),
        }
    }

    fn interrupt(&mut self) -> Result<Act, String> {
        let (Some(thread), Some(turn)) = (self.thread.clone(), self.turn.clone()) else {
            // Subscribed mid-turn, its id was never announced: Escape does it.
            return Ok(Act::Key("Escape"));
        };
        let params = json!({"threadId": thread, "turnId": turn});
        let mut out = Vec::new();
        let sent = self.request("turn/interrupt", params, Pending::Other, &mut out);
        self.late.append(&mut out);
        match sent {
            true => Ok(Act::Done),
            false => Err(DOWN.into()),
        }
    }

    fn answer(&mut self, q: &Question, pick: Option<usize>, text: &str) -> Result<Act, String> {
        let mut out = Vec::new();
        let chosen = pick.and_then(|i| q.options.get(i)).map(String::as_str);
        if q.id.starts_with("msg:") {
            // A question asked in a message is answered by the next message.
            let sent = self.turn_start(0, chosen.unwrap_or(text), &mut out);
            self.late.append(&mut out);
            return sent.map(|()| Act::Done);
        }
        let key: String = q.id.splitn(3, ':').take(2).collect::<Vec<_>>().join(":");
        let (rpc_id, decisions) = self
            .requests
            .get(&key)
            .cloned()
            .ok_or("that question is no longer open")?;
        let result = match q.id.splitn(3, ':').nth(2) {
            // `item/tool/requestUserInput`: answers keyed by the question's id.
            Some(question) if q.free_text => {
                json!({"answers": {question: {"answers": [chosen.unwrap_or(text)]}}})
            }
            _ => {
                let decision = pick.and_then(|i| decisions.get(i)).ok_or_else(|| {
                    match q.options.is_empty() {
                        true => "this one can only be answered on the agent's screen".to_string(),
                        false => "pick one of its options".to_string(),
                    }
                })?;
                json!({"decision": decision})
            }
        };
        let sent = self.write(json!({"id": rpc_id, "result": result}), &mut out);
        self.late.append(&mut out);
        match sent {
            true => Ok(Act::Done),
            false => Err(DOWN.into()),
        }
    }

    fn carries_questions(&self) -> bool {
        true
    }
}

impl Drop for Codex {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // No goodbye frame: a server too stuck to read it would hold this up, and
        // it is about to be stopped anyway.
        if let Some(tx) = self.tx.take() {
            tx.hang_up();
        }
        // SIGTERM first: the server then removes its socket and lock itself.
        if matches!(self.server.try_wait(), Ok(None)) {
            terminate(self.server.id());
            let deadline = Instant::now() + EXIT_WAIT;
            while matches!(self.server.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
        for path in [
            sibling(&self.sock, "pid"),
            sibling(&self.sock, "log"),
            self.sock.clone(),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ws::tests::{accept, client_frame, server_frame, socket_path};
    use super::*;
    use std::io::Write;
    use std::os::unix::net::{UnixListener, UnixStream};

    /// A `Codex` wired to a fixture server instead of a real app-server: `sleep`
    /// stands in for the child process, and the fixture plays the protocol.
    fn connected(tag: &str, resume: Option<&str>) -> (Codex, UnixStream, PathBuf) {
        let sock = socket_path(tag);
        let listener = UnixListener::bind(&sock).unwrap();
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (sock, stop) = (sock.clone(), stop.clone());
            std::thread::spawn(move || {
                if let Err(why) = read_loop(&sock, &tx, &stop) {
                    let _ = tx.send(Msg::Down(why));
                }
            });
        }
        let (mut stream, _) = listener.accept().unwrap();
        accept(&mut stream);
        let hello = read(&mut stream);
        assert_eq!(hello["method"], "initialize");
        assert_eq!(hello["params"]["clientInfo"]["name"], "mmux");
        say(
            &mut stream,
            json!({"id": 0, "result": {"userAgent": "codex-tui/0.178.0 (Mac OS; arm64)"}}),
        );
        assert_eq!(read(&mut stream)["method"], "initialized");
        let codex = Codex {
            server: Command::new("sleep").arg("30").spawn().unwrap(),
            sock: sock.clone(),
            rx,
            stop,
            tx: None,
            version: String::new(),
            dead: false,
            expect: resume.map(str::to_string),
            thread: None,
            seen: HashSet::new(),
            subscribed: false,
            resuming: false,
            turn: None,
            completed: None,
            message: None,
            asked: None,
            requests: HashMap::new(),
            changes: None,
            pending: HashMap::new(),
            next_id: 1,
            find_at: Instant::now(),
            late: Vec::new(),
        };
        (codex, stream, sock)
    }

    fn read(stream: &mut UnixStream) -> Value {
        let (_, payload) = client_frame(stream).unwrap();
        serde_json::from_slice(&payload).unwrap()
    }

    /// The next frame mmux writes, polling the adapter meanwhile (most writes
    /// happen in reaction to something `poll` reads).
    fn next(codex: &mut Codex, stream: &mut UnixStream) -> Value {
        stream
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let polled = codex.poll();
            codex.late.extend(polled);
            if let Ok((_, payload)) = client_frame(stream) {
                stream.set_read_timeout(None).unwrap();
                return serde_json::from_slice(&payload).unwrap();
            }
            assert!(Instant::now() < deadline, "mmux wrote nothing");
        }
    }

    fn say(stream: &mut UnixStream, v: Value) {
        stream
            .write_all(&server_frame(0x1, true, v.to_string().as_bytes()))
            .unwrap();
    }

    /// Poll until `done` says the collected events are enough.
    fn events(codex: &mut Codex, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        loop {
            all.extend(codex.poll());
            if done(&all) {
                return all;
            }
            assert!(
                Instant::now() < deadline,
                "fixture never got there: {all:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn thread(id: &str, source: &str, ephemeral: bool) -> Value {
        json!({"id": id, "threadSource": source, "ephemeral": ephemeral, "status": {"type": "idle"}})
    }

    /// Up to the point where the TUI's thread is adopted and subscribed.
    fn subscribed(tag: &str) -> (Codex, UnixStream, PathBuf) {
        let (mut codex, mut s, sock) = connected(tag, None);
        say(
            &mut s,
            json!({"method": "thread/started", "params": {"thread": thread("t1", "user", false)}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Ready(Some("t1".into()))]);
        // The first frames are the thread search and the subscribe, in either order.
        loop {
            let req = next(&mut codex, &mut s);
            if req["method"] == "thread/resume" {
                assert_eq!(req["params"]["threadId"], "t1");
                say(
                    &mut s,
                    json!({"id": req["id"], "result": {"thread": thread("t1", "user", false)}}),
                );
                break;
            }
        }
        events(&mut codex, |_| true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !codex.subscribed {
            codex.poll();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        (codex, s, sock)
    }

    #[test]
    fn reads_the_version_and_labels_decisions() {
        assert_eq!(
            version_of("codex-tui/0.178.0 (Mac OS 27; arm64) x"),
            "0.178.0"
        );
        assert_eq!(version_of("nonsense"), "");
        assert_eq!(decision_label(&json!("accept")).unwrap(), "Yes, proceed");
        assert!(decision_label(
            &json!({"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["touch", "y.txt"]}})
        )
        .unwrap()
        .ends_with("`touch y.txt`"));
        assert_eq!(
            decision_label(&json!({"applyNetworkPolicyAmendment": {}})),
            None
        );
    }

    #[test]
    fn finds_the_user_thread_among_helpers_when_it_connected_late() {
        let (mut codex, mut s, sock) = connected("cxfind", None);
        let list = next(&mut codex, &mut s);
        assert_eq!(list["method"], "thread/loaded/list");
        say(
            &mut s,
            json!({"id": list["id"], "result": {"data": ["h1", "t1"], "nextCursor": null}}),
        );
        let mut readers = Vec::new();
        for _ in 0..2 {
            let req = next(&mut codex, &mut s);
            assert_eq!(req["method"], "thread/read");
            readers.push(req);
        }
        for req in readers {
            let id = req["params"]["threadId"].as_str().unwrap();
            let t = match id {
                "h1" => thread("h1", "thread_title", true),
                _ => thread("t1", "user", false),
            };
            say(&mut s, json!({"id": req["id"], "result": {"thread": t}}));
        }
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Ready(Some("t1".into()))]);
        // Fresh thread, no message yet: the subscribe is refused and retried when
        // the thread first goes active.
        let resume = next(&mut codex, &mut s);
        assert_eq!(resume["method"], "thread/resume");
        say(
            &mut s,
            json!({"id": resume["id"], "error": {"code": -32600, "message": "no rollout found for thread id t1"}}),
        );
        say(
            &mut s,
            json!({"method": "thread/status/changed", "params": {"threadId": "h1", "status": {"type": "active", "activeFlags": []}}}),
        );
        say(
            &mut s,
            json!({"method": "thread/status/changed", "params": {"threadId": "t1", "status": {"type": "active", "activeFlags": []}}}),
        );
        let again = next(&mut codex, &mut s);
        assert_eq!(again["method"], "thread/resume");
        say(
            &mut s,
            json!({"id": again["id"], "result": {"thread": {"id": "t1", "status": {"type": "active", "activeFlags": []}}}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Started { prompt: None }]);
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn a_resumed_conversation_is_adopted_from_the_loaded_list() {
        let (mut codex, mut s, sock) = connected("cxres", Some("t9"));
        let list = next(&mut codex, &mut s);
        say(
            &mut s,
            json!({"id": list["id"], "result": {"data": ["t9"]}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Ready(Some("t9".into()))]);
        assert_eq!(next(&mut codex, &mut s)["method"], "thread/resume");
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn a_sent_prompt_runs_a_turn_and_ends_with_its_final_message() {
        let (mut codex, mut s, sock) = subscribed("cxturn");
        assert_eq!(codex.send(7, "say ok"), Ok(Act::Done));
        let start = read(&mut s);
        assert_eq!(start["method"], "turn/start");
        assert_eq!(start["params"]["input"][0]["text"], "say ok");
        say(
            &mut s,
            json!({"id": start["id"], "result": {"turn": {"id": "u1", "status": "inProgress"}}}),
        );
        say(
            &mut s,
            json!({"method": "turn/started", "params": {"threadId": "t1", "turn": {"id": "u1"}}}),
        );
        let got = events(&mut codex, |e| e.len() >= 3);
        assert_eq!(
            got,
            [
                Event::Started { prompt: None },
                Event::Delivered(7, Ok(())),
                Event::Started { prompt: None }
            ]
        );
        // Mid-turn: steer and interrupt name the running turn.
        codex.steer(8, "also kiwi").unwrap();
        let steer = read(&mut s);
        assert_eq!(steer["method"], "turn/steer");
        assert_eq!(steer["params"]["expectedTurnId"], "u1");
        assert_eq!(codex.interrupt(), Ok(Act::Done));
        let stop = read(&mut s);
        assert_eq!(stop["method"], "turn/interrupt");
        assert_eq!(stop["params"]["turnId"], "u1");

        say(
            &mut s,
            json!({"method": "item/completed", "params": {"threadId": "t1", "item": {"type": "agentMessage", "id": "m0", "text": "thinking aloud", "phase": "commentary"}}}),
        );
        say(
            &mut s,
            json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "completed", "items": [{"type": "agentMessage", "text": "ok", "phase": "final_answer"}]}}}),
        );
        // `cancel` reports the same completion twice.
        say(
            &mut s,
            json!({"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "completed", "items": []}}}),
        );
        say(
            &mut s,
            json!({"method": "turn/completed", "params": {"threadId": "other", "turn": {"id": "x", "status": "completed", "items": []}}}),
        );
        say(
            &mut s,
            json!({"method": "thread/name/updated", "params": {"threadId": "t1"}}),
        );
        std::thread::sleep(Duration::from_millis(100));
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(
            got,
            [Event::Ended {
                reply: Some("ok".into()),
                failure: None
            }]
        );
        assert_eq!(codex.interrupt(), Ok(Act::Key("Escape")));
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn a_refused_prompt_fails_its_delivery() {
        let (mut codex, mut s, sock) = subscribed("cxfail");
        codex.send(3, "hi").unwrap();
        let start = read(&mut s);
        say(
            &mut s,
            json!({"id": start["id"], "error": {"code": -32600, "message": "thread is archived"}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Delivered(3, Err("thread is archived".into()))]);
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn approvals_are_questions_answered_only_when_told_and_settled_by_anyone() {
        let (mut codex, mut s, sock) = subscribed("cxask");
        let ask = json!({"method": "item/commandExecution/requestApproval", "id": 4, "params": {
            "threadId": "t1", "turnId": "u1", "itemId": "e1",
            "reason": "Do you want to allow `touch y.txt`?", "command": "/bin/zsh -lc 'touch y.txt'",
            "availableDecisions": ["accept", {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["touch", "y.txt"]}}, "cancel"]}});
        say(&mut s, ask.clone());
        // Not mmux's to answer, ever: the TUI owns these.
        say(
            &mut s,
            json!({"method": "account/chatgptAuthTokens/refresh", "id": 5, "params": {}}),
        );
        say(
            &mut s,
            json!({"method": "item/tool/call", "id": 6, "params": {"threadId": "t1"}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        let Event::Asked(q) = &got[0] else {
            panic!("{got:?}")
        };
        assert_eq!(q.text, "Do you want to allow `touch y.txt`?");
        assert_eq!(q.detail.as_deref(), Some("/bin/zsh -lc 'touch y.txt'"));
        assert_eq!(
            q.options,
            [
                "Yes, proceed",
                "Yes, and don't ask again for commands that start with `touch y.txt`",
                "No, decline it",
                "Cancel the turn"
            ]
        );
        assert!(!q.free_text);
        assert!(
            codex.answer(q, None, "sure").is_err(),
            "an approval takes a pick"
        );

        // Nothing has been written back so far: the next frame is the answer.
        assert_eq!(codex.answer(q, Some(2), ""), Ok(Act::Done));
        assert_eq!(
            read(&mut s),
            json!({"id": 4, "result": {"decision": "decline"}})
        );
        say(
            &mut s,
            json!({"method": "serverRequest/resolved", "params": {"threadId": "t1", "requestId": 4}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Settled(Some("req:4".into()))]);
        assert!(codex.answer(q, Some(0), "").is_err(), "already settled");

        // Answered on the TUI instead: the same settlement, no reply from mmux.
        say(
            &mut s,
            json!({"method": "item/started", "params": {"threadId": "t1", "item": {"type": "fileChange", "id": "f1", "changes": [{"path": "/p/x.txt"}]}}}),
        );
        say(
            &mut s,
            json!({"method": "item/fileChange/requestApproval", "id": 7, "params": {"threadId": "t1", "itemId": "f1", "reason": null}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        let Event::Asked(q) = &got[0] else {
            panic!("{got:?}")
        };
        assert_eq!(q.detail.as_deref(), Some("/p/x.txt"));
        assert_eq!(q.options.len(), 4);
        say(
            &mut s,
            json!({"method": "serverRequest/resolved", "params": {"threadId": "t1", "requestId": 7}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Settled(Some("req:7".into()))]);
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn a_question_in_a_message_is_answered_by_the_next_message() {
        let (mut codex, mut s, sock) = subscribed("cxq");
        say(
            &mut s,
            json!({"method": "item/completed", "params": {"threadId": "t1", "item": {
            "type": "agentMessage", "id": "call_1", "text": "Which color?\n- Red\n- Blue", "phase": "final_answer",
            "questions": [{"title": "Which color?", "options": ["Red", "Blue"]}]}}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        let Event::Asked(q) = &got[0] else {
            panic!("{got:?}")
        };
        assert_eq!((q.text.as_str(), q.free_text), ("Which color?", true));
        assert_eq!(q.options, ["Red", "Blue"]);
        codex.answer(q, Some(1), "").unwrap();
        let start = read(&mut s);
        assert_eq!(start["method"], "turn/start");
        assert_eq!(start["params"]["input"][0]["text"], "Blue");
        say(
            &mut s,
            json!({"method": "item/started", "params": {"threadId": "t1", "item": {"type": "userMessage", "id": "m2"}}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        assert_eq!(got, [Event::Settled(Some("msg:call_1".into()))]);
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn an_unknown_method_is_a_version_mismatch_and_a_closed_socket_a_break() {
        let (mut codex, mut s, sock) = connected("cxver", None);
        let list = next(&mut codex, &mut s);
        say(
            &mut s,
            json!({"id": list["id"], "error": {"code": -32600, "message": "Invalid request: unknown variant `thread/loaded/list`, expected one of `initialize`"}}),
        );
        let got = events(&mut codex, |e| !e.is_empty());
        let Event::Broken(why) = &got[0] else {
            panic!("{got:?}")
        };
        assert!(
            why.contains("codex 0.178.0") && why.contains("`thread/loaded/list`"),
            "{why}"
        );
        let _ = std::fs::remove_file(sock);

        let (mut codex, s, sock) = subscribed("cxdown");
        drop(s);
        let got = events(&mut codex, |e| !e.is_empty());
        assert!(
            matches!(&got[0], Event::Broken(why) if why.contains("connection closed")),
            "{got:?}"
        );
        assert!(codex.send(1, "hi").is_err());
        let _ = std::fs::remove_file(sock);
    }

    #[test]
    fn a_dead_server_process_breaks_the_link_with_its_last_words() {
        let (mut codex, _s, sock) = subscribed("cxdead");
        std::fs::write(
            sibling(&sock, "log"),
            "starting\nerror: unrecognized subcommand 'app-server'\n",
        )
        .unwrap();
        codex.server.kill().unwrap();
        let got = events(&mut codex, |e| !e.is_empty());
        assert!(
            matches!(&got[0], Event::Broken(why) if why.contains("exited") && why.contains("unrecognized subcommand")),
            "{got:?}"
        );
    }
}
