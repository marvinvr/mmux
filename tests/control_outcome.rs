use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Drive only the CLI against a fixture socket; no TUI or live session is involved.
fn run(args: &[&str], response: Option<Value>) -> Output {
    run_sequence(args, vec![response])
}

fn run_sequence(args: &[&str], responses: Vec<Option<Value>>) -> Output {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "mmux-outcome-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ctl.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let accept = || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    break stream;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "missing CLI connection");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        // Discovery first probes the socket with a bare connect-and-close.
        drop(accept());
        for response in responses {
            let mut stream = accept();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let _: Value = serde_json::from_str(&line).unwrap();
            if let Some(response) = response {
                writeln!(stream, "{response}").unwrap();
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_mmux"))
        .args(args)
        .env("MMUX_SOCKET", &path)
        .env_remove("MMUX_SESSION")
        .env_remove("MMUX_DEPTH")
        .output()
        .unwrap();
    server.join().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    output
}

fn idle_agent() -> Value {
    json!({
        "id": "s1", "name": "Claude #1", "kind": "agent",
        "project": "fixture", "project_dir": "/tmp", "status": "running",
        "working": false, "attention": false, "idle_for_ms": 2000,
        "input_age_ms": 9000, "worked_since_input": true, "input_pending": false
    })
}

fn status_response() -> Option<Value> {
    let mut data = idle_agent();
    data["status_line"] = json!([]);
    Some(json!({"ok": true, "data": data}))
}

fn last_response() -> Option<Value> {
    last_screen("the answer")
}

fn last_screen(text: &str) -> Option<Value> {
    Some(json!({"ok": true, "data": {
        "id": "s1", "name": "Claude #1", "cwd": "/tmp", "screen": text
    }}))
}

fn json_docs(bytes: &[u8]) -> Vec<Value> {
    serde_json::Deserializer::from_slice(bytes)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|e| panic!("json: {e}; {}", String::from_utf8_lossy(bytes)))
}

fn unknown_response() -> Option<Value> {
    Some(json!({
        "ok": false, "error": "request may still be applied",
        "outcome_unknown": true
    }))
}

/// A running agent blocked on Claude Code's optionless notice (T-0076's reproduction):
/// the server has read it into `needs_input` — `wait` must stop for it, not settle.
fn notice_blocked_agent() -> Option<Value> {
    let mut data = idle_agent();
    data["needs_input"] = json!({
        "since_ms": 800,
        "prompt": {
            "question": "We're changing auto mode to no longer charge for classifier requests.",
            "notice": true
        },
        "screen": ["Enter to continue · Esc to cancel"]
    });
    data["status_line"] = json!([]);
    Some(json!({"ok": true, "data": data}))
}

/// A running agent blocked on a question with choices — the exit-3 report.
fn asking_agent() -> Option<Value> {
    let mut data = idle_agent();
    data["needs_input"] = json!({
        "since_ms": 800,
        "prompt": {
            "question": "Do you want to proceed?",
            "choices": [
                {"n": 1, "label": "Yes", "selected": true},
                {"n": 2, "label": "No"}
            ]
        },
        "screen": ["$ rm -rf build"]
    });
    data["status_line"] = json!([]);
    Some(json!({"ok": true, "data": data}))
}

fn working_agent() -> Option<Value> {
    let mut data = idle_agent();
    data["working"] = json!(true);
    data["idle_for_ms"] = json!(0);
    data["status_line"] = json!([]);
    Some(json!({"ok": true, "data": data}))
}

fn failed_process() -> Option<Value> {
    let mut data = idle_agent();
    data["kind"] = json!("process");
    data["name"] = json!("TestFlight");
    data["status"] = json!("exited");
    data["exit_code"] = json!(7);
    data["status_line"] = json!([]);
    Some(json!({"ok": true, "data": data}))
}

fn assert_unknown(output: &Output, json: bool) {
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    if json {
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["outcome_unknown"], true);
    } else {
        assert!(String::from_utf8_lossy(&output.stderr).contains("may still be applied"));
    }
}

#[test]
fn wait_reports_unknown_or_lost_transcript_replies() {
    for json in [false, true] {
        for reply in [unknown_response(), None] {
            let mut args = vec!["wait", "s1"];
            if json {
                args.push("--json");
            }
            let output = run_sequence(&args, vec![status_response(), reply]);
            assert_unknown(&output, json);
        }
    }
}

/// An agent blocked on an optionless notice ends the wait with exit 3 and a report
/// naming continue as the answer — the idle agent beside it still finishes with 0.
#[test]
fn wait_stops_with_needs_input_for_a_blocked_notice_and_real_done_still_returns() {
    let output = run_sequence(
        &["wait", "s1"],
        vec![notice_blocked_agent(), last_response()],
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(out.contains("needs input"), "{out}");
    assert!(out.contains("Enter to continue · Esc to cancel"), "{out}");
    assert!(
        out.contains(
            "answer: mmux answer s1 continue (presses Enter), or `mmux keys s1 Escape` to cancel"
        ),
        "{out}"
    );

    // The same agent without the notice: genuine completion still returns 0.
    let done = run_sequence(&["wait", "s1"], vec![status_response(), last_response()]);
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    assert!(
        String::from_utf8_lossy(&done.stdout).contains("idle"),
        "{done:?}"
    );

    // …and in JSON the blocked wait carries the session state as `data`.
    let json = run_sequence(
        &["wait", "s1", "--json"],
        vec![notice_blocked_agent(), last_response()],
    );
    assert_eq!(json.status.code(), Some(3), "{json:?}");
    let response: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(response["ok"], false);
    assert_eq!(response["data"]["needs_input"]["prompt"]["notice"], true);
}

#[test]
fn ask_close_reports_unknown_or_lost_cleanup_replies_and_keeps_the_answer() {
    for json in [false, true] {
        for reply in [unknown_response(), None] {
            let mut args = vec!["ask", "hello", "--close"];
            if json {
                args.push("--json");
            }
            let mut done = idle_agent();
            done["message"] = json!("created");
            let output = run_sequence(
                &args,
                vec![
                    Some(json!({"ok": true, "data": done})),
                    status_response(),
                    last_response(),
                    last_response(),
                    reply,
                ],
            );
            assert_unknown(&output, json);
            if json {
                let response: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(response["data"]["reply"], "the answer");
            }
        }
    }
}

/// `--last` appends the reply `mmux last` prints after a finished wait, and leaves
/// the needs-input, timeout, and process-failure reports alone.
#[test]
fn wait_last_prints_the_reply_only_when_the_agent_finishes() {
    let done = run_sequence(
        &["wait", "s1", "--last"],
        vec![
            status_response(),
            last_screen("gate-only"),
            last_screen("the answer"),
        ],
    );
    assert_eq!(done.status.code(), Some(0), "{done:?}");
    let out = String::from_utf8_lossy(&done.stdout);
    let status_at = out.find("s1 Claude #1 — idle 2s").expect(&out);
    let reply_at = out.find("the answer").expect(&out);
    assert!(status_at < reply_at, "{out}");
    assert!(!out.contains("gate-only"), "{out}");

    let plain = run_sequence(
        &["wait", "s1"],
        vec![status_response(), last_screen("gate-only")],
    );
    assert_eq!(plain.status.code(), Some(0), "{plain:?}");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain_out.contains("s1 Claude #1 — idle 2s"), "{plain_out}");
    assert!(!plain_out.contains("gate-only"), "{plain_out}");
    assert!(!plain_out.contains("the answer"), "{plain_out}");

    let json = run_sequence(
        &["wait", "s1", "--last", "--json"],
        vec![
            status_response(),
            last_screen("gate-only"),
            last_screen("the answer"),
        ],
    );
    assert_eq!(json.status.code(), Some(0), "{json:?}");
    let docs = json_docs(&json.stdout);
    assert_eq!(docs.len(), 2, "{}", String::from_utf8_lossy(&json.stdout));
    assert_eq!(docs[0]["ok"], true);
    assert_eq!(docs[0]["data"]["id"], "s1");
    assert_eq!(docs[1]["ok"], true);
    assert_eq!(docs[1]["data"]["reply"], "the answer");
    assert_eq!(docs[1]["data"]["source"], "screen");

    let asking = run_sequence(
        &["wait", "s1", "--last"],
        vec![asking_agent(), last_screen("not-the-reply")],
    );
    assert_eq!(asking.status.code(), Some(3), "{asking:?}");
    let ask_out = String::from_utf8_lossy(&asking.stdout);
    assert!(
        ask_out.contains("asks: Do you want to proceed?"),
        "{ask_out}"
    );
    assert!(ask_out.contains("choices:"), "{ask_out}");
    assert!(ask_out.contains("1. Yes"), "{ask_out}");
    assert!(!ask_out.contains("not-the-reply"), "{ask_out}");

    let asking_json = run_sequence(
        &["wait", "s1", "--last", "--json"],
        vec![asking_agent(), last_screen("not-the-reply")],
    );
    assert_eq!(asking_json.status.code(), Some(3), "{asking_json:?}");
    let docs = json_docs(&asking_json.stdout);
    assert_eq!(
        docs.len(),
        1,
        "{}",
        String::from_utf8_lossy(&asking_json.stdout)
    );
    let error = docs[0]["error"].as_str().unwrap();
    assert!(error.contains("asks:"), "{error}");
    assert!(error.contains("choices:"), "{error}");
    assert!(!error.contains("not-the-reply"), "{error}");

    let timed = run_sequence(
        &["wait", "s1", "--last", "-t", "0"],
        vec![working_agent(), last_screen("not-the-reply")],
    );
    assert_eq!(timed.status.code(), Some(2), "{timed:?}");
    let err = String::from_utf8_lossy(&timed.stderr);
    assert!(err.contains("timed out"), "{err}");
    assert!(!String::from_utf8_lossy(&timed.stdout).contains("not-the-reply"));

    let failed = run_sequence(&["wait", "TestFlight", "--last"], vec![failed_process()]);
    assert_eq!(failed.status.code(), Some(4), "{failed:?}");
    let failed_out = String::from_utf8_lossy(&failed.stdout);
    assert!(failed_out.contains("exit status 7"), "{failed_out}");
    assert!(!failed_out.contains("the answer"), "{failed_out}");
}

#[test]
fn ordinary_transcript_and_cleanup_refusals_keep_their_successful_fallbacks() {
    let refused = Some(json!({"ok": false, "error": "fixture refusal"}));
    let wait = run_sequence(
        &["wait", "s1", "--json"],
        vec![status_response(), refused.clone()],
    );
    assert_eq!(wait.status.code(), Some(0), "{wait:?}");
    let response: Value = serde_json::from_slice(&wait.stdout).unwrap();
    assert_eq!(response["ok"], true);
    assert!(response.get("outcome_unknown").is_none());

    for close in [refused, Some(json!({"ok": true}))] {
        let mut done = idle_agent();
        done["message"] = json!("created");
        let ask = run_sequence(
            &["ask", "hello", "--close", "--json"],
            vec![
                Some(json!({"ok": true, "data": done})),
                status_response(),
                last_response(),
                last_response(),
                close,
            ],
        );
        assert_eq!(ask.status.code(), Some(0), "{ask:?}");
        let response: Value = serde_json::from_slice(&ask.stdout).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["data"]["reply"], "the answer");
        assert!(response.get("outcome_unknown").is_none());
    }
}

#[test]
fn uncertain_outcomes_have_a_distinct_exit_in_plain_json_and_chained_commands() {
    let unknown = json!({
        "ok": false,
        "error": "request may still be applied; check `mmux ls` before retrying",
        "outcome_unknown": true
    });
    for args in [
        vec!["worktree", "new", "test"],
        vec!["worktree", "rm", "test", "--json"],
        vec!["start", "s1", "--wait", "--json"],
        vec!["ask", "hello", "--json"],
        vec!["wait", "s1", "--exit", "--json"],
    ] {
        let output = run(&args, Some(unknown.clone()));
        assert_eq!(output.status.code(), Some(5), "{args:?}: {output:?}");
        if args.contains(&"--json") {
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response, unknown);
        } else {
            assert!(String::from_utf8_lossy(&output.stderr).contains("may still be applied"));
        }
    }
    // Losing the connection after submission also leaves the operation uncertain.
    let lost = run(&["worktree", "new", "test", "--json"], None);
    assert_eq!(lost.status.code(), Some(5));
    let response: Value = serde_json::from_slice(&lost.stdout).unwrap();
    assert_eq!(response["outcome_unknown"], true);
    assert!(response["error"].as_str().unwrap().contains("mmux ls"));

    let refused = json!({"ok": false, "error": "bad target"});
    let output = run(&["worktree", "rm", "test", "--json"], Some(refused.clone()));
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        refused
    );
}
