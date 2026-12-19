//! `mmux` outside every workspace: one live socket is used, several still ask for `-C`.
//! Fixture sockets only — nothing here talks to a real session.

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn scratch(prefix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = PathBuf::from(format!(
        "/tmp/{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// Answer `hello` (and `ls`, if the client comes back) and report the verbs it sent.
fn serve(listener: UnixListener, root: &str, projects: Vec<String>) -> JoinHandle<Vec<String>> {
    let hello = serde_json::json!({
        "ok": true,
        "data": { "version": "test", "pid": 1, "root": root, "projects": projects }
    })
    .to_string();
    let ls = serde_json::json!({
        "ok": true,
        "data": { "name": "t", "root": root, "projects": [], "sessions": [] }
    })
    .to_string();
    std::thread::spawn(move || {
        let mut cmds = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut idle_since: Option<Instant> = None;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            if idle_since.is_some_and(|since| since.elapsed() >= Duration::from_millis(800)) {
                break;
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut line = String::new();
                    if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                        continue;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let cmd = req["cmd"].as_str().unwrap_or("").to_string();
                    let body = if cmd == "ls" { &ls } else { &hello };
                    writeln!(stream, "{body}").unwrap();
                    stream.flush().unwrap();
                    let done = cmd == "ls";
                    cmds.push(cmd);
                    if done {
                        break;
                    }
                    idle_since = Some(Instant::now());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        }
        cmds
    })
}

fn bind(run: &std::path::Path, name: &str) -> UnixListener {
    let listener = UnixListener::bind(run.join(name)).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn mmux(home: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mmux"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("MMUX_SOCKET")
        .env_remove("MMUX_SESSION")
        .env_remove("MMUX_DEPTH")
        .env_remove("MMUX_PROJECT")
        .output()
        .unwrap()
}

#[test]
fn one_running_mmux_is_used_from_outside_its_tree() {
    let home = scratch("mmux-home");
    let cwd = scratch("mmux-out");
    let run = home.join(".mmux/run");
    std::fs::create_dir_all(&run).unwrap();
    let server = serve(
        bind(&run, "a.sock"),
        "/mmux-fixture/app",
        vec!["/mmux-fixture/app".into()],
    );
    let output = mmux(&home, &cwd, &["ls", "--json"]);
    let cmds = server.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(cmds, vec!["hello".to_string(), "ls".to_string()]);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn several_running_mmuxes_still_ask_for_c() {
    let home = scratch("mmux-home");
    let cwd = scratch("mmux-out");
    let run = home.join(".mmux/run");
    std::fs::create_dir_all(&run).unwrap();
    let a = serve(
        bind(&run, "a.sock"),
        "/mmux-fixture/app",
        vec!["/mmux-fixture/app".into()],
    );
    let b = serve(
        bind(&run, "b.sock"),
        "/mmux-fixture/other",
        vec!["/mmux-fixture/other".into()],
    );
    let output = mmux(&home, &cwd, &["ls"]);
    let mut cmds = a.join().unwrap();
    cmds.extend(b.join().unwrap());
    cmds.sort();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(cmds, vec!["hello".to_string(), "hello".to_string()]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("no running mmux found"), "{err}");
    assert!(err.contains("/mmux-fixture/app"), "{err}");
    assert!(err.contains("/mmux-fixture/other"), "{err}");
    assert!(err.contains("pass -C <dir>"), "{err}");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn a_directory_inside_one_session_is_chosen_when_several_are_running() {
    let home = scratch("mmux-home");
    let cwd = scratch("mmux-out");
    let project = std::fs::canonicalize(&cwd).unwrap();
    let run = home.join(".mmux/run");
    std::fs::create_dir_all(&run).unwrap();
    let inside = serve(
        bind(&run, "inside.sock"),
        "/mmux-fixture/app",
        vec![project.to_string_lossy().into_owned()],
    );
    let outside = serve(
        bind(&run, "outside.sock"),
        "/mmux-fixture/other",
        vec!["/mmux-fixture/other".into()],
    );
    let output = mmux(&home, &cwd, &["ls", "--json"]);
    let inside_cmds = inside.join().unwrap();
    let outside_cmds = outside.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        inside_cmds,
        vec!["hello".to_string(), "ls".to_string()],
        "the session whose project contains the directory"
    );
    assert_eq!(outside_cmds, vec!["hello".to_string()]);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn an_explicit_dir_with_no_session_does_not_use_the_only_running_mmux() {
    let home = scratch("mmux-home");
    let cwd = scratch("mmux-out");
    let named = scratch("mmux-c");
    let run = home.join(".mmux/run");
    std::fs::create_dir_all(&run).unwrap();
    let server = serve(
        bind(&run, "a.sock"),
        "/mmux-fixture/app",
        vec!["/mmux-fixture/app".into()],
    );
    let named_arg = named.to_string_lossy().into_owned();
    let output = mmux(&home, &cwd, &["ls", "-C", &named_arg]);
    let cmds = server.join().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(cmds, vec!["hello".to_string()]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("no running mmux found"), "{err}");
    assert!(
        err.contains(named.file_name().unwrap().to_str().unwrap()),
        "{err}"
    );
    assert!(err.contains("pass -C <dir>"), "{err}");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&named);
}

#[test]
fn no_running_mmux_says_so() {
    let home = scratch("mmux-home");
    let cwd = scratch("mmux-out");
    std::fs::create_dir_all(home.join(".mmux/run")).unwrap();
    let output = mmux(&home, &cwd, &["ls"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("none is running"), "{err}");
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn last_flag_on_ls_is_rejected_before_discovery() {
    let home = scratch("mmux-home");
    let output = Command::new(env!("CARGO_BIN_EXE_mmux"))
        .args(["ls", "--last"])
        .env("HOME", &home)
        .env_remove("MMUX_SOCKET")
        .env_remove("MMUX_SESSION")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("`--last` requires"), "{err}");
}
