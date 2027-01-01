use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The CLI half of the direct connections, against a fixture socket: what `send`,
/// `wait` and `mmux hook` make of a server's answers. No TUI, no agent.
struct Run {
    output: Output,
    /// Every request the fixture was sent, in order.
    requests: Vec<Value>,
}

/// Run `mmux <args>` against a socket that answers with `responses` in turn.
/// `pane`: the caller is a pane of that mmux (`MMUX_SESSION`), as a hook's is.
/// `probe`: the control verbs open and close the socket once before their request.
fn run(args: &[&str], stdin: &str, pane: bool, probe: bool, responses: Vec<Value>) -> Run {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mmux-link-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ctl.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    // Set once the CLI has exited: answers it never asked for are simply left over
    // (how many times a `wait` polls before its timeout is not exact).
    let exited = Arc::new(AtomicBool::new(false));
    let over = exited.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let accept = || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    break Some(stream);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if over.load(Ordering::Relaxed) {
                        break None;
                    }
                    assert!(Instant::now() < deadline, "missing CLI connection");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        if probe {
            drop(accept());
        }
        let mut requests = Vec::new();
        for response in responses {
            let Some(mut stream) = accept() else {
                break;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            requests.push(serde_json::from_str(&line).unwrap());
            writeln!(stream, "{response}").unwrap();
        }
        requests
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mmux"));
    cmd.args(args)
        .env("MMUX_SOCKET", &path)
        .env_remove("MMUX_SESSION")
        .env_remove("MMUX_DEPTH")
        .env_remove("CLAUDE_PID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if pane {
        cmd.env("MMUX_SESSION", "s1");
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    exited.store(true, Ordering::Relaxed);
    let requests = server.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    Run { output, requests }
}

fn ctl(args: &[&str], responses: Vec<Value>) -> Run {
    run(args, "", false, true, responses)
}

fn stdout(r: &Run) -> String {
    String::from_utf8_lossy(&r.output.stdout).into_owned()
}

fn stderr(r: &Run) -> String {
    String::from_utf8_lossy(&r.output.stderr).into_owned()
}

/// A linked agent's `SessionInfo`: its link state, whether a turn runs, and what
/// became of the last prompt.
fn agent(state: &str, turn: bool, delivery: Option<(&str, Option<&str>)>) -> Value {
    let mut link = json!({"via": "codex app-server", "state": state, "turn": turn});
    if state == "broken" {
        link["error"] = json!("the app-server went away");
    }
    if let Some((state, error)) = delivery {
        link["delivery"] = json!({"seq": 1, "state": state});
        if let Some(error) = error {
            link["delivery"]["error"] = json!(error);
        }
    }
    json!({
        "id": "s1", "name": "Codex #1", "kind": "agent",
        "project": "fixture", "project_dir": "/tmp", "status": "running",
        "working": turn, "attention": false, "idle_for_ms": if turn { 0 } else { 2000 },
        "input_age_ms": 100, "worked_since_input": false, "input_pending": false,
        "link": link
    })
}

fn done(session: Value) -> Value {
    let mut data = session;
    data["message"] = json!("sent a prompt to Codex #1");
    json!({"ok": true, "data": data})
}

/// The verb's own fields of a request, without who asked.
fn verb(request: &Value) -> Value {
    let mut v = request.clone();
    for key in ["caller", "cwd", "depth"] {
        v.as_object_mut().unwrap().remove(key);
    }
    v
}

fn status(session: Value) -> Value {
    let mut data = session;
    data["status_line"] = json!([]);
    json!({"ok": true, "data": data})
}

#[test]
fn send_reports_what_became_of_the_prompt() {
    // Pending when the request returns; the turn then starts.
    let r = ctl(
        &["send", "s1", "fix", "it"],
        vec![
            done(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", true, Some(("accepted", None)))),
        ],
    );
    assert!(r.output.status.success(), "{}", stderr(&r));
    assert_eq!(stdout(&r).trim(), "s1 Codex #1 — accepted");
    assert_eq!(
        verb(&r.requests[0]),
        json!({"cmd": "send", "target": "s1", "text": "fix it", "enter": true})
    );

    // Typed behind a running turn: that is an answer already.
    let r = ctl(
        &["send", "s1", "next"],
        vec![done(agent("ready", true, Some(("queued", None))))],
    );
    assert!(r.output.status.success());
    assert_eq!(
        stdout(&r).trim(),
        "s1 Codex #1 — queued behind its running turn"
    );

    let r = ctl(
        &["send", "s1", "go"],
        vec![
            done(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("failed", Some("no thread"))))),
        ],
    );
    assert_eq!(r.output.status.code(), Some(1));
    assert!(stderr(&r).contains("failed: no thread"), "{}", stderr(&r));

    let r = ctl(
        &["--json", "send", "s1", "go"],
        vec![
            done(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("unconfirmed", None)))),
        ],
    );
    assert_eq!(r.output.status.code(), Some(5));
    let out: Value = serde_json::from_str(&stdout(&r)).unwrap();
    assert_eq!(
        (
            &out["ok"],
            &out["outcome_unknown"],
            &out["data"]["delivery"]
        ),
        (&json!(false), &json!(true), &json!("unconfirmed"))
    );
}

#[test]
fn send_to_a_session_without_a_link_reads_as_before() {
    // A terminal, an agent of a tool with no adapter, or a pre-1.0 server.
    let mut session = agent("ready", false, None);
    session.as_object_mut().unwrap().remove("link");
    let r = ctl(&["send", "s1", "ls"], vec![done(session)]);
    assert!(r.output.status.success());
    assert_eq!(r.requests.len(), 1);
    assert!(
        stdout(&r).contains("sent a prompt to Codex #1"),
        "{}",
        stdout(&r)
    );
}

#[test]
fn steer_and_interrupt_are_requests_of_their_own() {
    let r = ctl(
        &["steer", "s1", "use", "tabs"],
        vec![done(agent("ready", true, Some(("accepted", None))))],
    );
    assert!(r.output.status.success(), "{}", stderr(&r));
    assert_eq!(
        verb(&r.requests[0]),
        json!({"cmd": "steer", "target": "s1", "text": "use tabs"})
    );
    assert_eq!(stdout(&r).trim(), "s1 Codex #1 — accepted");

    let r = ctl(
        &["interrupt", "s1"],
        vec![done(agent("ready", false, None))],
    );
    assert!(r.output.status.success(), "{}", stderr(&r));
    assert_eq!(
        verb(&r.requests[0]),
        json!({"cmd": "interrupt", "target": "s1"})
    );

    // A refusal — no turn to steer — is the server's message and exit 1.
    let r = ctl(
        &["steer", "s1", "x"],
        vec![json!({"ok": false, "error": "no turn is running — use `mmux send`"})],
    );
    assert_eq!(r.output.status.code(), Some(1));
    assert!(stderr(&r).contains("no turn is running"));
}

#[test]
fn wait_ends_when_the_link_says_the_turn_ended() {
    let last =
        json!({"ok": true, "data": {"id": "s1", "name": "Codex #1", "cwd": "/tmp", "screen": ""}});
    let r = ctl(
        &["wait", "s1"],
        vec![
            status(agent("ready", true, Some(("accepted", None)))),
            last.clone(),
            status(agent("ready", true, Some(("accepted", None)))),
            status(agent("ready", false, Some(("accepted", None)))),
        ],
    );
    assert!(r.output.status.success(), "{}", stderr(&r));
    assert!(stdout(&r).contains("s1 Codex #1 — idle"), "{}", stdout(&r));

    // A prompt still on its way in is not "done", however quiet the agent looks.
    let r = ctl(
        &["wait", "s1", "-t", "1s"],
        vec![
            status(agent("ready", false, Some(("pending", None)))),
            last.clone(),
            status(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("pending", None)))),
            status(agent("ready", false, Some(("pending", None)))),
        ],
    );
    assert_eq!(r.output.status.code(), Some(2), "{}", stdout(&r));

    // A prompt typed in and never heard of again: not "done", and not known — exit 5.
    let r = ctl(
        &["wait", "s1"],
        vec![
            status(agent("ready", false, Some(("unconfirmed", None)))),
            last.clone(),
        ],
    );
    assert_eq!(r.output.status.code(), Some(5), "{}", stdout(&r));
    assert!(
        stderr(&r).contains("never reported a turn starting"),
        "{}",
        stderr(&r)
    );

    // Background work keeps it waiting, unless told not to.
    let mut busy = agent("ready", false, Some(("accepted", None)));
    busy["background"] = json!({"agents": 0, "shells": 1, "monitors": 0, "tasks": 0});
    let r = ctl(
        &["wait", "s1", "--no-background"],
        vec![status(busy), last.clone()],
    );
    assert!(r.output.status.success(), "{}", stderr(&r));
}

#[test]
fn wait_fails_on_a_broken_link_instead_of_guessing() {
    let last =
        json!({"ok": true, "data": {"id": "s1", "name": "Codex #1", "cwd": "/tmp", "screen": ""}});
    let r = ctl(
        &["wait", "s1"],
        vec![status(agent("broken", false, None)), last],
    );
    assert_eq!(r.output.status.code(), Some(1));
    let err = stderr(&r);
    assert!(
        err.contains("codex app-server connection is lost (the app-server went away)"),
        "{err}"
    );
    assert!(err.contains("mmux restart s1"), "{err}");

    let r = ctl(
        &["ls"],
        vec![json!({"ok": true, "data": {
        "name": "fixture", "root": "/tmp", "active": "s1",
        "projects": [{"name": "fixture", "dir": "/tmp", "active": true, "agents": []}],
        "sessions": [agent("broken", false, None)]}})],
    );
    assert!(stdout(&r).contains("disconnected"), "{}", stdout(&r));
}

#[test]
fn last_prefers_the_reply_the_link_delivered() {
    let r = ctl(
        &["--json", "last", "s1"],
        vec![
            json!({"ok": true, "data": {"id": "s1", "name": "Codex #1", "cwd": "/tmp",
            "screen": "a screen", "reply": "All done."}}),
        ],
    );
    let out: Value = serde_json::from_str(&stdout(&r)).unwrap();
    assert_eq!(
        (&out["data"]["reply"], &out["data"]["source"]),
        (&json!("All done."), &json!("link"))
    );
}

#[test]
fn a_hook_reports_its_event_and_stays_silent() {
    let event = r#"{"hook_event_name":"Stop","last_assistant_message":"ok"}"#;
    let r = run(
        &["hook", "claude"],
        event,
        true,
        false,
        vec![json!({"ok": true, "data": null})],
    );
    assert!(r.output.status.success());
    assert!(r.output.stdout.is_empty() && r.output.stderr.is_empty());
    assert_eq!(r.requests[0]["caller"], "s1");
    assert_eq!(r.requests[0]["cmd"], "hook");
    let sent = &r.requests[0]["event"];
    assert_eq!(
        (&sent["hook_event_name"], &sent["mmux_tool"]),
        (&json!("Stop"), &json!("claude"))
    );

    // Grok's hook passes the agent's process id along.
    let r = run(
        &["hook", "grok", "4242"],
        r#"{"hookEventName":"stop","hook_event_name":"Stop"}"#,
        true,
        false,
        vec![json!({"ok": true, "data": null})],
    );
    assert_eq!(r.requests[0]["event"]["mmux_pid"], 4242);
}

#[test]
fn a_waiting_hook_prints_only_the_decision_someone_gave() {
    let decision = json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest",
        "decision": {"behavior": "allow"}}});
    let event = r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#;
    let r = run(
        &["hook", "claude"],
        event,
        true,
        false,
        vec![
            json!({"ok": true, "data": {"wait": "ask:1"}}),
            json!({"ok": true, "data": {"wait": "ask:1"}}),
            json!({"ok": true, "data": {"output": decision}}),
        ],
    );
    assert!(r.output.status.success());
    assert_eq!(
        serde_json::from_str::<Value>(&stdout(&r)).unwrap(),
        decision
    );
    assert_eq!(r.requests[1]["event"], json!({"mmux_poll": "ask:1"}));

    // Answered on the agent's screen instead: the hook is sent away with nothing.
    let r = run(
        &["hook", "claude"],
        event,
        true,
        false,
        vec![
            json!({"ok": true, "data": {"wait": "ask:1"}}),
            json!({"ok": true, "data": null}),
        ],
    );
    assert!(r.output.status.success() && r.output.stdout.is_empty());
}

#[test]
fn a_hook_with_no_mmux_to_report_to_does_nothing() {
    let event = r#"{"hook_event_name":"Stop"}"#;
    let quiet = |out: Output| {
        assert!(out.status.success());
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    };
    let hook = |socket: Option<&str>, session: Option<&str>, stdin: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mmux"));
        cmd.args(["hook", "claude"])
            .env_remove("MMUX_SOCKET")
            .env_remove("MMUX_SESSION")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(socket) = socket {
            cmd.env("MMUX_SOCKET", socket);
        }
        if let Some(session) = session {
            cmd.env("MMUX_SESSION", session);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    // Outside mmux; its mmux gone; not a pane of it; junk on stdin.
    quiet(hook(None, None, event));
    quiet(hook(
        Some("/tmp/mmux-no-such-socket.sock"),
        Some("s1"),
        event,
    ));
    quiet(hook(Some("/tmp/mmux-no-such-socket.sock"), None, event));
    quiet(hook(
        Some("/tmp/mmux-no-such-socket.sock"),
        Some("s1"),
        "not json",
    ));

    // A server that refuses (an older mmux that knows no `hook`) is no failure either.
    let r = run(
        &["hook", "claude"],
        event,
        true,
        false,
        vec![json!({"ok": false, "error": "unknown variant `hook`"})],
    );
    quiet(r.output);
}

#[test]
fn wait_does_not_call_an_agent_done_while_it_asks() {
    // A question younger than the needs-input settle, the turn already over: not
    // idle. Once it has lasted, it is reported — exit 3, never 0.
    let asking = |since_ms: u64| {
        let mut s = agent("ready", false, Some(("accepted", None)));
        s["needs_input"] = json!({"since_ms": since_ms, "screen": [],
            "prompt": {"question": "Which colour?", "choices": [], "yes_no": false,
                       "keyed": true, "write_in": "", "notice": false}});
        s
    };
    let last =
        json!({"ok": true, "data": {"id": "s1", "name": "Codex #1", "cwd": "/tmp", "screen": ""}});
    let r = ctl(
        &["wait", "s1"],
        vec![
            status(asking(450)),
            last,
            status(asking(450)),
            status(asking(900)),
        ],
    );
    assert_eq!(
        r.output.status.code(),
        Some(3),
        "{}{}",
        stdout(&r),
        stderr(&r)
    );
}

#[test]
fn ask_fails_when_the_agent_refused_the_prompt() {
    let refused = agent("ready", false, Some(("failed", Some("no such model"))));
    let r = ctl(
        &["ask", "--to", "s1", "again"],
        vec![
            status(agent("ready", false, None)),
            done(agent("ready", false, Some(("pending", None)))),
            status(refused.clone()),
            json!({"ok": true, "data": {"id": "s1", "name": "Codex #1", "cwd": "/tmp", "screen": ""}}),
            status(refused.clone()),
            status(refused),
        ],
    );
    assert_eq!(r.output.status.code(), Some(1), "{}", stdout(&r));
    assert!(
        stderr(&r).contains("the prompt failed: no such model"),
        "{}",
        stderr(&r)
    );
    assert!(stdout(&r).is_empty(), "no older reply: {}", stdout(&r));
}
