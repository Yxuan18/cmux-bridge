//! cmux-bridge: ACP server that drives existing Claude Code sessions in cmux.
//!
//! Invoked with no arguments (how cc-connect runs it) it serves ACP over stdio.
//! `cmux-bridge list` and `cmux-bridge version` are the read-only debugging CLI.
//! `cmux-bridge check|preflight|install` provision a cc-connect config
//! (single-binary replacement for `scripts/enable_production.py`).

mod acp;
mod claim;
mod config;
mod control;
mod discovery;
mod events;
mod location_cache;
mod messages;
mod provision;
mod state;
mod transcript;
mod util;

#[cfg(test)]
mod testutil;

use config::Config;

fn cli(cfg: &Config, args: &[String]) -> i32 {
    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            println!("usage: cmux-bridge [list | version | check | preflight | install]");
            println!("  list       show live Claude Code sessions in cmux (same data the ACP session/list returns)");
            println!("  version    print version");
            println!("  check      report whether the cc-connect config is wired to cmux-bridge");
            println!(
                "  preflight  handshake initialize + session/list against the bridge (no prompt)"
            );
            println!("  install    preview/apply a cc-connect config (alias: enable; --help for options)");
            println!("(no arguments: serve ACP over stdio, as cc-connect expects)");
            0
        }
        "check" => provision::cli_check(&args[1..]),
        "preflight" => provision::cli_preflight(&args[1..]),
        "install" | "enable" => provision::cli_install(&args[1..]),
        "version" => {
            println!("{}", acp::VERSION);
            0
        }
        "list" => match discovery::list_live_sessions(cfg, true) {
            Err(e) => {
                eprintln!("error: {}", e);
                1
            }
            Ok(live) => {
                if live.is_empty() {
                    println!("(no live Claude Code sessions in cmux)");
                    return 0;
                }
                for (i, s) in live.iter().enumerate() {
                    println!(
                        "{:02}. {} · {} | session={} surface={} pid={} cwd={}",
                        i + 1,
                        s.name,
                        s.state,
                        util::truncate_chars(&s.session_id, 8),
                        util::truncate_chars(&s.surface_id, 8),
                        s.pid,
                        s.cwd
                    );
                }
                0
            }
        },
        other => {
            eprintln!("unknown command: {}", other);
            2
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = Config::from_env();
    if args.is_empty() {
        std::process::exit(acp::run_acp(&cfg));
    } else {
        std::process::exit(cli(&cfg, &args));
    }
}
