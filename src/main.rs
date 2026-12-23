mod cache;
mod cli;
mod gui_ipc;
mod target;
mod wa;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use clap::Parser;
use serde::Serialize;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::cache::{CliCache, DeviceSummary};
use crate::cli::{Cli, Command, StatusArgs};

#[derive(Debug, Serialize)]
struct StatusReport {
    session_db: String,
    session_exists: bool,
    cache_db: String,
    using_zapfast_session: bool,
    desktop_running: bool,
    desktop_socket: Option<String>,
    device: Option<DeviceSummary>,
    stats: crate::cache::CacheStats,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(cli.verbose);

    match &cli.command {
        Command::Gui(args) => {
            return match &args.target {
                Some(t) => gui_ipc::invoke_desktop(&[t.as_str()]),
                None => gui_ipc::invoke_desktop(&[]),
            };
        }
        Command::GuiQuit => return gui_ipc::invoke_desktop(&["quit"]),
        Command::GuiReloadThemes => return gui_ipc::invoke_desktop(&["reload-themes"]),
        _ => {}
    }

    let (session_db, cache_db, reusing_zapfast) = cache::resolve_paths(
        cli.db.as_deref(),
        cli.cache.as_deref(),
        cli.use_zapfast_session.as_deref(),
    )?;

    match cli.command {
        Command::Status(args) => run_status(&session_db, &cache_db, reusing_zapfast, &args),
        Command::Contacts(args) => {
            let cache = CliCache::open(&cache_db)?;
            let rows = cache.list_contacts(args.query.as_deref())?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No cached contacts yet. Run `zapfast-cli link` then `zapfast-cli sync`.");
            } else {
                for r in &rows {
                    let name = if r.name.is_empty() { "(unnamed)" } else { &r.name };
                    let lid_tag = if r.lid.is_empty() {
                        String::new()
                    } else {
                        format!(" [lid: {}]", r.lid)
                    };
                    println!("{name:28} {:30}{lid_tag}", r.jid);
                }
            }
            Ok(())
        }
        Command::Chats(args) => {
            let cache = CliCache::open(&cache_db)?;
            let rows = cache.list_chats(args.query.as_deref(), args.limit)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No cached chats yet. Run `zapfast-cli sync`.");
            } else {
                for r in &rows {
                    let title = if r.title.is_empty() { &r.jid } else { &r.title };
                    let ts = format_ts(r.last_ts);
                    println!("[{}] [{}] {:28} {:28} | {}", r.kind, ts, title, r.jid, r.last_message);
                }
            }
            Ok(())
        }
        Command::History(args) => {
            let cache = CliCache::open(&cache_db)?;
            let jid = target::resolve_target(&args.target, &cache)?;
            let msgs = cache.list_messages(&jid.to_string(), args.limit)?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&msgs)?);
            } else if msgs.is_empty() {
                println!("No cached messages for {jid}.");
            } else {
                for m in &msgs {
                    let who = if m.from_me {
                        "me".to_string()
                    } else if !m.sender_name.is_empty() {
                        m.sender_name.clone()
                    } else {
                        m.sender_jid.clone()
                    };
                    println!("[{}] {}: {}", format_ts(m.ts), who, m.body);
                }
            }
            Ok(())
        }
        Command::Groups(args) => {
            let cache = CliCache::open(&cache_db)?;
            let rows = if args.refresh {
                ensure_session_safe(reusing_zapfast)?;
                let shared = Arc::new(Mutex::new(cache));
                let list = wa::cmd_refresh_groups(&session_db, shared).await?;
                match args.query.as_deref().map(str::to_lowercase) {
                    Some(q) if !q.is_empty() => list
                        .into_iter()
                        .filter(|g| {
                            g.title.to_lowercase().contains(&q) || g.jid.to_lowercase().contains(&q)
                        })
                        .collect(),
                    _ => list,
                }
            } else {
                cache.list_groups(args.query.as_deref())?
            };

            if args.json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No groups found (pass `--refresh` to fetch live from WhatsApp).");
            } else {
                for g in &rows {
                    let title = if g.title.is_empty() { "(untitled)" } else { &g.title };
                    let members = g
                        .participant_count
                        .map(|n| format!("{n} members"))
                        .unwrap_or_else(|| "? members".to_string());
                    println!("{title:36} {:30} ({members})", g.jid);
                }
            }
            Ok(())
        }
        Command::Link(args) => {
            ensure_session_safe(reusing_zapfast)?;
            let cache = Arc::new(Mutex::new(CliCache::open(&cache_db)?));
            wa::cmd_link(&session_db, cache, &args).await
        }
        Command::Sync(args) => {
            ensure_session_safe(reusing_zapfast)?;
            let cache = CliCache::open(&cache_db)?;
            seed_cache_from_session_mappings(&session_db, &cache);
            let shared = Arc::new(Mutex::new(cache));
            let batches = wa::cmd_sync(&session_db, shared, args.seconds, args.quiet).await?;
            if !args.quiet {
                println!("Sync finished ({batches} HistorySync batch(es) ingested).");
            }
            Ok(())
        }
        Command::Send(args) => {
            ensure_session_safe(reusing_zapfast)?;
            let cache = CliCache::open(&cache_db)?;
            let jid = target::resolve_target(&args.target, &cache)?;
            let text = read_message_text(&args.message)?;
            let shared = Arc::new(Mutex::new(cache));
            let res = wa::cmd_send(&session_db, shared, jid, &text).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("Sent message {} to {}", res.message_id, res.to);
            }
            Ok(())
        }
        Command::SendFile(args) => {
            ensure_session_safe(reusing_zapfast)?;
            let cache = CliCache::open(&cache_db)?;
            let jid = target::resolve_target(&args.target, &cache)?;
            let shared = Arc::new(Mutex::new(cache));
            let res = wa::cmd_send_file(&session_db, shared, jid, &args).await?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "Sent {} ({}) -> {} (id: {})",
                    res.file.as_deref().unwrap_or("attachment"),
                    res.kind,
                    res.to,
                    res.message_id
                );
            }
            Ok(())
        }
        Command::Listen(args) => {
            ensure_session_safe(reusing_zapfast)?;
            let cache = Arc::new(Mutex::new(CliCache::open(&cache_db)?));
            wa::cmd_listen(&session_db, cache, &args).await
        }
        Command::Gui(_) | Command::GuiQuit | Command::GuiReloadThemes => unreachable!(),
    }
}

fn init_logging(verbose: bool) {
    let default_filter = if verbose { "info" } else { "warn" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default_filter))
        .format_timestamp_secs()
        .init();
}

fn ensure_session_safe(reusing_zapfast: bool) -> Result<()> {
    if reusing_zapfast && gui_ipc::is_desktop_running() {
        bail!(
            "ZapFast desktop is currently running; refusing `--use-zapfast-session` to avoid corrupting active Signal ratchets or triggering StreamReplaced. Stop desktop ZapFast first, or omit `--use-zapfast-session` to use the isolated CLI session."
        );
    }
    Ok(())
}

fn run_status(
    session_db: &Path,
    cache_db: &Path,
    using_zapfast_session: bool,
    args: &StatusArgs,
) -> Result<()> {
    let cache = CliCache::open(cache_db)?;
    let stats = cache.stats(session_db)?;
    let device = cache::read_device_summary(session_db).unwrap_or(None);
    let desktop_running = gui_ipc::is_desktop_running();
    let desktop_socket = gui_ipc::desktop_socket_path()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string());

    let report = StatusReport {
        session_db: session_db.display().to_string(),
        session_exists: session_db.is_file(),
        cache_db: cache_db.display().to_string(),
        using_zapfast_session,
        desktop_running,
        desktop_socket,
        device,
        stats,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Session DB : {} ({})", report.session_db, if report.session_exists { "present" } else { "not paired yet" });
    println!("Cache DB   : {}", report.cache_db);
    println!(
        "Desktop GUI: {} {}",
        if report.desktop_running { "running" } else { "stopped" },
        report
            .desktop_socket
            .as_deref()
            .map(|s| format!("({s})"))
            .unwrap_or_default()
    );
    match &report.device {
        Some(d) => println!(
            "Account    : {} (PN: {}, LID: {})",
            if d.push_name.is_empty() { "<unset>" } else { &d.push_name },
            if d.pn.is_empty() { "<none>" } else { &d.pn },
            if d.lid.is_empty() { "<none>" } else { &d.lid }
        ),
        None => println!("Account    : <unpaired — run `zapfast-cli link`>"),
    }
    println!(
        "Local Cache: {} contacts, {} chats, {} messages, {} LID<->PN mappings",
        report.stats.contacts, report.stats.chats, report.stats.messages, report.stats.lid_mappings
    );
    Ok(())
}

fn seed_cache_from_session_mappings(session_db: &Path, cache: &CliCache) {
    if let Ok(rows) = cache::read_session_lid_mappings(session_db) {
        for (lid, phone, ts) in rows {
            if !phone.is_empty() {
                let jid = format!("{phone}@s.whatsapp.net");
                let _ = cache.upsert_contact(&jid, "", &phone, &lid, ts);
            }
        }
    }
}

fn read_message_text(parts: &[String]) -> Result<String> {
    if parts.len() == 1 && parts[0] == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed reading message body from stdin")?;
        let trimmed = buf.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            bail!("stdin message cannot be empty");
        }
        return Ok(trimmed);
    }
    let joined = parts.join(" ");
    if joined.trim().is_empty() {
        bail!("message text cannot be empty");
    }
    Ok(joined)
}

fn format_ts(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|dt| {
            let local: DateTime<Local> = dt.into();
            local.format("%Y-%m-%d %H:%M").to_string()
        })
        .unwrap_or_else(|| ts.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn resolves_default_isolated_paths() {
        let (db, cache, reusing) = cache::resolve_paths(None, None, None).unwrap();
        assert!(!reusing);
        assert!(db.ends_with(PathBuf::from("zapfast-cli/session.db")));
        assert!(cache.ends_with(PathBuf::from("zapfast-cli/cli_cache.db")));

        let (zdb, zcache, zreusing) = cache::resolve_paths(None, None, Some("1")).unwrap();
        assert!(zreusing);
        assert!(zdb.ends_with(PathBuf::from("zapfast/accounts/1/session.db")));
        assert!(zcache.ends_with(PathBuf::from("zapfast-cli/zapfast-acct-1-cache.db")));
    }

    #[test]
    fn joins_message_parts_cleanly() {
        let msg = read_message_text(&["hello".into(), "world".into()]).unwrap();
        assert_eq!(msg, "hello world");
        assert!(read_message_text(&["   ".into()]).is_err());
    }
}
