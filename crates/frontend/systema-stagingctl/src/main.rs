use std::collections::BTreeMap;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, ValueEnum};
use colored::*;
use regex::Regex;
use serde_json::Value;
use sysa::l10n;
use sysa::proto::StagingAreaEntry;
use sysa::staging_admin::StagingAdmin;
use sysa_pager::{pager_eprintln, pager_print, pager_println, PagerConfig, PagerGuard};

#[derive(Parser)]
#[command(
    name = "systema-stagingctl",
    about = "System A — Staging Area Controller"
)]
struct Args {
    #[arg(long, global = true, help = "Output in JSON format")]
    json: bool,

    #[arg(long, global = true, short = 'D', help = "Enable debug-level logging")]
    debug: bool,

    #[arg(
        long,
        global = true,
        default_value = "warn",
        help = "Log level (trace, debug, info, warn, error)"
    )]
    log_level: String,

    #[arg(
        long,
        global = true,
        help = "Log file to append to; without it, nothing is written to a file"
    )]
    log_file: Option<std::path::PathBuf>,

    #[arg(long, global = true, help = "Do not pipe output into a pager")]
    no_pager: bool,

    #[arg(
        long,
        global = true,
        help = "Talk to the per-user instance (systema-sysu) instead of the system instance"
    )]
    user: bool,

    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = ColorChoice::Auto,
        help = "When to use colors"
    )]
    color: ColorChoice,

    #[arg(
        long,
        global = true,
        short = 'v',
        help = "Print version information and exit"
    )]
    version: bool,

    #[arg(
        long,
        global = true,
        help = "Print full version: build options and compile-time paths"
    )]
    full_version: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum ColorChoice {
    Always,
    Auto,
    Never,
}

#[derive(clap::Subcommand)]
enum Commands {
    #[command(about = "List staging areas and their contents")]
    List {
        #[arg(help = "Regex pattern(s) to match staging area name")]
        regex: Vec<String>,
    },

    #[command(about = "Commit staging areas into the active unit set")]
    Commit,
}

fn parse_units_json(bytes: &[u8]) -> Result<BTreeMap<String, Value>> {
    if bytes.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_slice(bytes).context(l10n::t_("Failed to parse units JSON."))
}

fn print_json(entries: &[StagingAreaEntry]) -> Result<()> {
    let list: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            let units = parse_units_json(&e.units_json).unwrap_or_default();
            serde_json::json!({
                "name": e.name,
                "unit_count": e.unit_count,
                "units": units,
            })
        })
        .collect();
    let output = serde_json::to_string_pretty(&list)?;
    pager_println!("{output}");
    Ok(())
}

fn print_entry_friendly(entry: &StagingAreaEntry) -> Result<()> {
    pager_println!("  {} {}", "Name:".bold().cyan(), entry.name.bold(),);

    let units = parse_units_json(&entry.units_json)?;
    if units.is_empty() {
        pager_println!(
            "  {} {}",
            "Units:".bold().yellow(),
            l10n::t_("(none)").dimmed()
        );
        pager_println!();
        return Ok(());
    }

    pager_println!(
        "  {} {}:",
        "Units".bold().yellow(),
        format!("({})", units.len()).bold().yellow()
    );

    for (unit_id, unit_ir) in &units {
        pager_println!("    {}", unit_id.bold().yellow());
        print_value(unit_ir, "      ");
    }
    pager_println!();
    Ok(())
}

fn print_value(value: &Value, indent: &str) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in &entries {
                match v {
                    Value::Object(_) | Value::Array(_) => {
                        pager_println!("{}{}:", indent, k.bold());
                        print_value(v, &format!("  {indent}"));
                    }
                    Value::String(s) => {
                        pager_println!("{}{}: {}", indent, k.bold(), s);
                    }
                    other => {
                        pager_println!("{}{}: {}", indent, k.bold(), other);
                    }
                }
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                pager_println!("{}{}", indent, l10n::t_("(empty)").dimmed());
                return;
            }
            if arr.len() <= 3 && arr.iter().all(|v| matches!(v, Value::String(_))) {
                let items: Vec<&str> = arr.iter().map(|v| v.as_str().unwrap_or("?")).collect();
                pager_println!("{}{}", indent, items.join(", "));
                return;
            }
            for v in arr {
                pager_print!("{}  - ", indent);
                print_value(v, &format!("  {indent}"));
            }
        }
        Value::Null => {
            pager_println!("{}{}", indent, l10n::t_("(null)").dimmed());
        }
        _ => {
            pager_println!("{indent}{value}");
        }
    }
}

async fn run_list(json: bool, regex_strs: Vec<String>) -> Result<()> {
    let admin = StagingAdmin::with_socket(sysa::paths::instance().control_socket_path);

    let regexes: Vec<Regex> = regex_strs
        .iter()
        .map(|s| {
            Regex::new(s).with_context(|| {
                l10n::fmt(l10n::t_("Invalid regex '{pattern}'."), &[("pattern", s)])
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let all = admin.query_all().await?;
    if !all.success {
        anyhow::bail!("{}", all.message);
    }
    let entries: Vec<StagingAreaEntry> = if regexes.is_empty() {
        all.entries
    } else {
        all.entries
            .into_iter()
            .filter(|e| regexes.iter().any(|r| r.is_match(&e.name)))
            .collect()
    };

    if entries.is_empty() {
        pager_println!("{}", l10n::t_("No staging areas found.").dimmed());
        return Ok(());
    }

    if json {
        print_json(&entries)?;
    } else {
        for entry in &entries {
            print_entry_friendly(entry)?;
        }
    }

    Ok(())
}

async fn run_commit() -> Result<()> {
    let admin = StagingAdmin::with_socket(sysa::paths::instance().control_socket_path);
    let result = admin.commit("").await?;
    if result.success {
        pager_println!("{}", result.message.green());
    } else {
        pager_eprintln!(
            "{}",
            l10n::fmt(
                l10n::t_("Commit failed: {message}"),
                &[("message", &result.message)]
            )
            .red()
        );
    }
    Ok(())
}

fn build_localized_cli() -> clap::Command {
    Args::command()
        .about(l10n::t_("System A — Staging Area Controller"))
        .mut_arg("json", |a| a.help(l10n::t_("Output in JSON format.")))
        .mut_arg("debug", |a| a.help(l10n::t_("Enable debug-level logging.")))
        .mut_arg("log_file", |a| {
            a.help(l10n::t_(
                "Log file to append to; without it, nothing is written to a file.",
            ))
        })
        .mut_arg("log_level", |a| {
            a.help(l10n::t_("Log level (trace, debug, info, warn, error)."))
        })
        .mut_arg("no_pager", |a| {
            a.help(l10n::t_("Do not pipe output into a pager."))
        })
        .mut_arg("user", |a| {
            a.help(l10n::t_(
                "Talk to the per-user instance (systema-sysu) instead of the system instance.",
            ))
        })
        .mut_arg("color", |a| {
            a.help(l10n::t_("When to use colors (always, auto, never)."))
        })
        .mut_arg("version", |a| {
            a.help(l10n::t_("Print version information and exit."))
        })
        .mut_arg("full_version", |a| {
            a.help(l10n::t_(
                "Print full version: build options and compile-time paths.",
            ))
        })
        .mut_subcommand("list", |cmd| {
            cmd.about(l10n::t_("List staging areas and their contents."))
                .mut_arg("regex", |a| {
                    a.help(l10n::t_("Regex pattern(s) to match staging area name."))
                })
        })
        .mut_subcommand("commit", |cmd| {
            cmd.about(l10n::t_("Commit staging areas into the active unit set."))
        })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match main_impl().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            // Localized on the way out: returning the error would let
            // Rust's Termination print the kernel's English Debug form.
            sysa::errors::report(&e);
            std::process::ExitCode::FAILURE
        }
    }
}

async fn main_impl() -> Result<()> {
    // `--user` must take effect before paths::init() freezes the resolved
    // socket paths: scan argv first, then point the control socket at the
    // per-user instance.  clap still registers the flag (so `--help`
    // documents it); its parsed value is used below for the
    // "instance not running" check.
    if std::env::args().any(|a| a == "--user") {
        std::env::set_var("SYSTEMA_CONTROL_SOCKET", sysa::paths::user_control_socket());
    }
    sysa::paths::init();
    sysa::l10n::init(sysa::paths::instance().locale_dir);
    sysa::signals::install_signal_guard();

    let matches = build_localized_cli().get_matches();
    if *matches.get_one::<bool>("version").unwrap_or(&false) {
        sysa::version::print_version();
        return Ok(());
    }
    if *matches.get_one::<bool>("full_version").unwrap_or(&false) {
        sysa::version::print_full_version();
        return Ok(());
    }
    let json = *matches.get_one::<bool>("json").unwrap_or(&false);
    let debug = *matches.get_one::<bool>("debug").unwrap_or(&false);
    let log_level = matches
        .get_one::<String>("log_level")
        .map(|s| s.as_str())
        .unwrap_or("warn");
    let no_pager = *matches.get_one::<bool>("no_pager").unwrap_or(&false);
    let user = *matches.get_one::<bool>("user").unwrap_or(&false);
    let color = *matches
        .get_one::<ColorChoice>("color")
        .unwrap_or(&ColorChoice::Auto);

    let level = if debug { "debug" } else { log_level };
    // Tool policy: stderr only with -D/--debug, a file only with an
    // explicit --log-file (see the logging module).
    let log_file = matches.get_one::<std::path::PathBuf>("log_file").cloned();
    sysa::logging::init_tool("systema-stagingctl", log_file, level, debug);

    // In `--user` mode a missing socket means the per-user instance was
    // never started — and a *stale* socket file (left behind by a crash or
    // an old logout) means it is not running either.  Probe with a real
    // connect so both cases (ENOENT, ECONNREFUSED) get this message up
    // front instead of a raw error deep inside the admin client; any other
    // failure (e.g. EACCES) is left to the admin client, which renders the
    // permission hint.
    if user {
        let socket = sysa::paths::instance().control_socket_path;
        if let Err(e) = std::os::unix::net::UnixStream::connect(socket) {
            match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                    anyhow::bail!(l10n::fmt(
                        l10n::t_(
                            "No per-user instance is listening on {socket}; start one with 'systema-sysu --login'.",
                        ),
                        &[("socket", socket)]
                    ))
                }
                _ => {}
            }
        }
    }

    let use_pager = !no_pager && !json;
    let _guard: PagerGuard = sysa_pager::open(PagerConfig {
        disable: !use_pager,
    })?;

    match color {
        ColorChoice::Always => colored::control::set_override(true),
        ColorChoice::Never => colored::control::set_override(false),
        ColorChoice::Auto => {
            if use_pager {
                colored::control::set_override(true);
            }
        }
    }

    let result = match matches.subcommand() {
        Some(("list", sub_m)) => {
            let regex_strs: Vec<String> = sub_m
                .get_many::<String>("regex")
                .unwrap_or_default()
                .cloned()
                .collect();
            run_list(json, regex_strs).await
        }
        Some(("commit", _)) => run_commit().await,
        None => run_list(json, vec![]).await,
        _ => {
            let mut cmd = build_localized_cli();
            cmd.print_help()?;
            pager_println!();
            Ok(())
        }
    };

    match result {
        Err(e) => match e.downcast_ref::<std::io::Error>() {
            Some(ioe) if ioe.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
            _ => Err(e),
        },
        Ok(()) => Ok(()),
    }
}
