//! systema-sysh.console — System H, the boot-log console frontend.
//!
//! Prints one line for every unit whose start reached a terminal state,
//! success or failure:
//!
//! ```text
//! [      4821] sshd.service OK [        82ms]
//! [      5102] NetworkManager.service FAIL [      1016ms]
//! ```
//!
//! # Joining the notify channel
//!
//! System A publishes `/run/systema/notify.socket` once it has finished
//! loading; every consumer joins by *connecting* to it
//! ([`sysa::notify::NotifyClient`]).  Events arrive as `key=value` lines on
//! that stream.  The console may well be launched before the socket exists
//! (from a getty, a service, or a boot hook), so connecting retries every
//! [`RETRY_INTERVAL`] until it works, and stays completely silent while it
//! does: one warning per attempt would flood the very console this program
//! writes to.
//!
//! # Output contract
//!
//! * the start time is milliseconds on the monotonic clock (time since boot,
//!   suspend excluded), right-aligned in a ten-column field;
//! * the duration is the elapsed milliseconds since the start was announced
//!   (completion minus starting), right-aligned in the same ten-column field
//!   before the `ms` suffix;
//! * `OK` is green, `FAIL` is red, the unit name is white and both bracketed
//!   fields are gray;
//! * ANSI sequences are emitted unconditionally — stdout is never probed
//!   for a tty, so redirecting to a file or a pipe keeps the escapes.
//!
//! A completion whose announcement was never seen (the console joined
//! mid-job, or the datagram was dropped) is still printed, with its
//! completion time standing in for the start and a 0 ms duration, so every
//! completed start appears exactly once.

use std::collections::HashMap;
use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use clap::Parser;

/// How long to wait between connection attempts while the notify socket is
/// still missing.  Also used as the pause after an unexpected receive error
/// so a broken connection cannot spin the CPU.
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Width of the timestamp column, in characters.
const TIME_WIDTH: usize = 10;

const RESET: &str = "\x1b[0m";
const GRAY: &str = "\x1b[90m";
const WHITE: &str = "\x1b[97m";
const GREEN: &str = "\x1b[92m";
const RED: &str = "\x1b[91m";

#[derive(Parser)]
#[command(
    name = "systema-sysh.console",
    about = "System H — boot-log console frontend"
)]
struct Args {
    #[arg(long, short = 'D', help = "Enable debug-level logging")]
    debug: bool,

    #[arg(
        long,
        default_value = "warn",
        help = "Log level (trace, debug, info, warn, error)"
    )]
    log_level: String,

    #[arg(
        long,
        help = "Path of this process's log file (\"-\" writes to stderr only)"
    )]
    log_file: Option<std::path::PathBuf>,

    #[arg(long, short = 'v', help = "Print version information and exit")]
    version: bool,

    #[arg(
        long,
        help = "Print full version: build options and compile-time paths"
    )]
    full_version: bool,
}

/// Build the localized CLI (same pattern as the other System Alphabet
/// binaries: `mut_arg` + `t_()` for every user-visible string).
fn build_args() -> Args {
    use clap::{CommandFactory, FromArgMatches};
    let cmd = Args::command()
        .about(sysa::l10n::t_("System H — boot-log console frontend"))
        .mut_arg("debug", |a| {
            a.help(sysa::l10n::t_("Enable debug-level logging."))
        })
        .mut_arg("log_level", |a| {
            a.help(sysa::l10n::t_(
                "Log level (trace, debug, info, warn, error).",
            ))
        })
        .mut_arg("log_file", |a| {
            a.help(sysa::l10n::t_(
                "Path of this process's log file (\"-\" writes to stderr only).",
            ))
        })
        .mut_arg("version", |a| {
            a.help(sysa::l10n::t_("Print version information and exit."))
        })
        .mut_arg("full_version", |a| {
            a.help(sysa::l10n::t_(
                "Print full version: build options and compile-time paths.",
            ))
        });
    Args::from_arg_matches(&cmd.get_matches()).unwrap_or_else(|e| e.exit())
}

fn main() {
    sysa::paths::init();
    sysa::l10n::init(sysa::paths::instance().locale_dir);

    let args = build_args();
    if args.version {
        sysa::version::print_version();
        return;
    }
    if args.full_version {
        sysa::version::print_full_version();
        return;
    }

    // Interactive-tool logging policy: no default file, stderr only with
    // `--debug`; System Init passes `--log-file`, which adds the file sink.
    let log_level = if args.debug { "debug" } else { &args.log_level };
    sysa::logging::init_tool(
        "systema-sysh.console",
        args.log_file.clone(),
        log_level,
        args.debug,
    );

    let notify_socket = sysa::paths::instance().notify_socket;
    let mut client = sysa::notify::NotifyClient::connect_waiting(notify_socket, || false)
        .expect("notify connect is never cancelled");

    let mut console = Console::new();
    loop {
        match client.recv_event() {
            Ok(Some(body)) => {
                if sysa::notify::is_shutdown(&body) {
                    // System A is exiting and waits for this client to
                    // disconnect before it leaves.
                    break;
                }
                if let Some(line) = console.on_datagram(&body, monotonic_ms()) {
                    println!("{}", line.render());
                    // stdout is line-buffered by std, but the console is
                    // often piped into a logger that must see each line as
                    // soon as the unit finished.
                    let _ = io::stdout().flush();
                }
            }
            // System A closed the connection: nothing more will arrive.
            Ok(None) => break,
            // A signal delivered while blocked in read(2); just go again.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // Warnings are off by contract — pause so a persistently broken
            // connection does not turn the loop into a busy spin.
            Err(_) => thread::sleep(RETRY_INTERVAL),
        }
    }
}

// ---------------------------------------------------------------------------
// Event decoding
// ---------------------------------------------------------------------------

/// Milliseconds on the monotonic clock: time since boot, with suspended
/// time excluded.  Absolute rather than relative to this process, so a
/// console started mid-boot reports timestamps on the same scale as the
/// rest of the boot log.
fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime(CLOCK_MONOTONIC, &ts) writes one timespec into
    // an aligned, fully owned local; it cannot fail for this clock id.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
}

/// One completed start, ready to print.
struct Line {
    unit: String,
    start: u64,
    elapsed: u64,
    ok: bool,
}

impl Line {
    /// `[<start>] <unit> <OK|FAIL> [<elapsed>ms]`, with the color contract of
    /// the module documentation.  Padding is computed on the digits, so the
    /// escape sequences never disturb the ten-column alignment.
    fn render(&self) -> String {
        let status = if self.ok {
            format!("{GREEN}OK{RESET}")
        } else {
            format!("{RED}FAIL{RESET}")
        };
        format!(
            "{GRAY}[{:>WIDTH$}]{RESET} {WHITE}{}{RESET} {status} {GRAY}[{:>WIDTH$}ms]{RESET}",
            self.start,
            self.unit,
            self.elapsed,
            WIDTH = TIME_WIDTH,
        )
    }
}

/// Start-time bookkeeping for units that were announced but have not
/// finished starting yet.
struct Console {
    starts: HashMap<String, u64>,
}

impl Console {
    fn new() -> Self {
        Console {
            starts: HashMap::new(),
        }
    }

    /// Apply one notify datagram.  `now` is the monotonic time of receipt,
    /// used both for a fresh announcement and for the completion itself.
    ///
    /// Returns the line to print when the datagram reports a completed
    /// start; every other event (worker readiness, stops, …) is ignored.
    fn on_datagram(&mut self, body: &str, now: u64) -> Option<Line> {
        let mut starting = None;
        let mut started = None;
        let mut stopped = None;
        let mut result = None;
        for line in body.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "UNIT_STARTING" => starting = Some(value),
                "UNIT_STARTED" => started = Some(value),
                "UNIT_STOPPED" => stopped = Some(value),
                "RESULT" => result = Some(value),
                _ => {}
            }
        }

        // A stop abandons any start still in flight for that unit; a fresh
        // announcement (a restart) replaces the recorded time.
        if let Some(unit) = stopped {
            self.starts.remove(unit);
        }
        if let Some(unit) = starting {
            self.starts.insert(unit.to_string(), now);
        }

        let unit = started?;
        let start = self.starts.remove(unit).unwrap_or(now);
        Some(Line {
            unit: unit.to_string(),
            start,
            elapsed: now.saturating_sub(start),
            ok: result == Some("success"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Strip SGR sequences so assertions read as the terminal shows them.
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

    #[test]
    fn start_then_completion_reports_both_times() {
        let mut console = Console::new();
        assert!(console
            .on_datagram("UNIT_STARTING=sshd.service\n", 1_234)
            .is_none());
        let line = console
            .on_datagram("UNIT_STARTED=sshd.service\nRESULT=success\n", 1_300)
            .expect("completion prints a line");
        assert_eq!(
            plain(&line.render()),
            "[      1234] sshd.service OK [        66ms]"
        );
    }

    #[test]
    fn failed_start_reports_fail() {
        let mut console = Console::new();
        console.on_datagram("UNIT_STARTING=broken.service\n", 10);
        let line = console
            .on_datagram("UNIT_STARTED=broken.service\nRESULT=failed\n", 20)
            .unwrap();
        assert!(!line.ok);
        assert_eq!(
            plain(&line.render()),
            "[        10] broken.service FAIL [        10ms]"
        );
    }

    #[test]
    fn completion_without_announcement_uses_its_own_time() {
        let mut console = Console::new();
        let line = console
            .on_datagram("UNIT_STARTED=late.service\nRESULT=success\n", 4_821)
            .unwrap();
        assert_eq!(line.start, 4_821);
        assert_eq!(line.elapsed, 0);
    }

    #[test]
    fn stop_drops_a_pending_start() {
        let mut console = Console::new();
        console.on_datagram("UNIT_STARTING=flapping.service\n", 100);
        assert!(console
            .on_datagram("UNIT_STOPPED=flapping.service\nRESULT=success\n", 200)
            .is_none());
        let line = console
            .on_datagram("UNIT_STARTED=flapping.service\nRESULT=success\n", 900)
            .unwrap();
        assert_eq!(line.start, 900);
    }

    #[test]
    fn unrelated_events_are_ignored() {
        let mut console = Console::new();
        for body in [
            "MANAGER_READY=1\n",
            "STATUS=ipc-ready\n",
            "WORKER_READY=system-s-1\n",
            "UNIT_STOPPING=sshd.service\n",
            "nonsense\n",
            "",
        ] {
            assert!(console.on_datagram(body, 5).is_none(), "body: {body:?}");
        }
    }

    #[test]
    fn times_are_right_aligned_in_ten_columns() {
        let line = Line {
            unit: "a.service".to_string(),
            start: 7,
            elapsed: 1_234_567_890,
            ok: true,
        };
        assert_eq!(
            plain(&line.render()),
            "[         7] a.service OK [1234567890ms]"
        );
        // Ten-digit values are not truncated: the field simply grows.
        let wide = Line {
            unit: "b.service".to_string(),
            start: 12_345_678_901,
            elapsed: 12_345_678_902,
            ok: true,
        };
        assert!(plain(&wide.render()).starts_with("[12345678901] b.service OK ["));
    }

    #[test]
    fn colors_are_always_emitted() {
        let line = Line {
            unit: "a.service".to_string(),
            start: 1,
            elapsed: 2,
            ok: true,
        };
        let rendered = line.render();
        assert!(rendered.contains("\x1b[90m["));
        assert!(rendered.contains("\x1b[97ma.service\x1b[0m"));
        assert!(rendered.contains("\x1b[92mOK\x1b[0m"));

        let failed = Line {
            unit: "a.service".to_string(),
            start: 1,
            elapsed: 2,
            ok: false,
        };
        assert!(failed.render().contains("\x1b[91mFAIL\x1b[0m"));
    }
}
