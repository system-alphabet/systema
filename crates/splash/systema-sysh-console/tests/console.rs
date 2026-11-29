//! End-to-end check of the console frontend against a fake notify socket:
//! it must retry silently while the socket is missing, join System A's
//! event stream by connecting, and print completed starts with the escape
//! sequences intact even though stdout is a pipe.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("sysh-console-{}-{tag}", std::process::id()))
}

fn spawn_console(socket: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_systema-sysh.console"))
        .env("SYSTEMA_NOTIFY_SOCKET", socket)
        // The standard logging options must be accepted, exactly as System
        // Init passes them when it spawns the console.  "-" keeps the
        // console's stderr silent.
        .arg("--log-level")
        .arg("warn")
        .arg("--log-file")
        .arg("-")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn console")
}

fn wait_for<F: FnMut() -> bool>(mut cond: F, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

/// Bind the notify socket and accept the console's connection.
fn accept_console(socket: &Path) -> UnixStream {
    let listener = UnixListener::bind(socket).expect("bind fake notify socket");
    listener.accept().expect("console never connected").0
}

fn send_event(stream: &mut UnixStream, body: &str) {
    stream
        .write_all(body.as_bytes())
        .expect("write notify event");
}

/// Strip SGR sequences so the structure can be asserted as plain text.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c in chars.by_ref() {
                if c == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Assert one `[<start>] <unit> <status> [<elapsed>ms]` line and return its
/// start timestamp and elapsed milliseconds.
fn parse_line(line: &str, unit: &str, status: &str) -> (u64, u64) {
    assert!(
        line.starts_with('['),
        "line does not open with a bracket: {line:?}"
    );
    let (start, rest) = line[1..].split_once(']').expect("start bracket");
    assert_eq!(start.len(), 10, "timestamp field is not 10 wide: {line:?}");
    let start: u64 = start.trim().parse().expect("start timestamp");

    let rest = rest.strip_prefix(' ').expect("space after start bracket");
    let (head, tail) = rest.rsplit_once(" [").expect("elapsed bracket");
    assert_eq!(head, format!("{unit} {status}"));
    let tail = tail.strip_suffix("ms]").expect("ms suffix");
    assert_eq!(tail.len(), 10, "elapsed field is not 10 wide: {line:?}");
    let elapsed: u64 = tail.trim().parse().expect("elapsed");
    (start, elapsed)
}

#[test]
fn joins_the_event_stream_and_reports_completed_starts() {
    let dir = scratch("live");
    let _ = fs::remove_dir_all(&dir);
    // Occupy the parent path with a regular file first: connecting (and the
    // inotify watch) then fails, which is exactly the silent-retry path.
    // Removing the file later is what lets the console join.
    fs::write(&dir, b"blocker").unwrap();

    let socket = dir.join("notify.socket");
    let child = spawn_console(&socket);
    std::thread::sleep(Duration::from_millis(300));

    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let mut stream = accept_console(&socket);

    // A restart-style announcement, then the completion.
    send_event(&mut stream, "UNIT_STARTING=slow.service\n\n");
    std::thread::sleep(Duration::from_millis(30));
    send_event(&mut stream, "UNIT_STARTED=slow.service\nRESULT=success\n\n");
    // No announcement: the console joined too late, but the completion is
    // still reported.
    send_event(&mut stream, "UNIT_STARTED=late.service\nRESULT=failed\n\n");
    // Channel chatter that must not produce output.
    send_event(&mut stream, "UNIT_STOPPED=slow.service\nRESULT=success\n\n");
    std::thread::sleep(Duration::from_millis(200));

    let mut child = child;
    child.kill().ok();
    let output = child.wait_with_output().expect("collect console output");

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(stderr, "", "the console must stay silent on stderr");

    let rendered = plain(&stdout);
    let lines: Vec<&str> = rendered.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 2, "unexpected output: {rendered:?}");

    let (start, elapsed) = parse_line(lines[0], "slow.service", "OK");
    assert!(start > 0);
    assert!(
        elapsed >= 25,
        "elapsed {elapsed} ms does not cover the 30 ms delay"
    );
    let (late_start, late_elapsed) = parse_line(lines[1], "late.service", "FAIL");
    assert!(late_start > 0);
    assert_eq!(late_elapsed, 0, "an unannounced start reports 0 ms");

    // stdout is a pipe here, so this also proves the escapes are forced.
    assert!(stdout.contains("\x1b[90m["), "no gray bracket: {stdout:?}");
    assert!(
        stdout.contains("\x1b[97mslow.service\x1b[0m"),
        "no white unit name: {stdout:?}"
    );
    assert!(
        stdout.contains("\x1b[92mOK\x1b[0m"),
        "no green OK: {stdout:?}"
    );
    assert!(
        stdout.contains("\x1b[91mFAIL\x1b[0m"),
        "no red FAIL: {stdout:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// System A's farewell: the console closes its connection so the allocator
/// can finish its own exit.
#[test]
fn shutdown_announcement_closes_the_connection() {
    let dir = scratch("shutdown");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let socket = dir.join("notify.socket");
    let mut child = spawn_console(&socket);
    let mut stream = accept_console(&socket);

    send_event(&mut stream, "SHUTDOWN=1\n\n");

    // EOF on the server side is what System A waits for.
    let mut buf = [0u8; 16];
    assert_eq!(
        stream.read(&mut buf).expect("read after shutdown"),
        0,
        "console must close its connection on the shutdown announcement"
    );

    let exited = wait_for(
        || child.try_wait().expect("try_wait").is_some(),
        Duration::from_secs(5),
    );
    assert!(exited, "console did not exit on the shutdown announcement");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn retries_past_a_stale_socket_until_system_a_rebinds() {
    let dir = scratch("stale");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("notify.socket");

    // A dead listener leaves the file behind: connecting fails until System
    // A rebinds it.
    drop(UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let mut child = spawn_console(&socket);
    std::thread::sleep(Duration::from_millis(200));

    // Rebind at the same path; the console's wait must notice and connect.
    fs::remove_file(&socket).unwrap();
    let mut stream = accept_console(&socket);
    send_event(
        &mut stream,
        "UNIT_STARTED=stale.service\nRESULT=success\n\n",
    );
    std::thread::sleep(Duration::from_millis(200));

    child.kill().ok();
    let output = child.wait_with_output().expect("collect console output");
    let stdout = plain(&String::from_utf8_lossy(&output.stdout));
    assert!(
        stdout.contains("stale.service OK"),
        "console did not join the rebound socket: {stdout:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
