mod cli;
mod diff;
mod repo;
mod runner;
mod store;
mod tui;
mod watcher;

use anyhow::Result;
use chrono::Local;
use clap::Parser;
use cli::{Cli, Commands};
use diff::format_bytes;
use repo::RepoContext;
use serde::Serialize;
use std::io::{self, Write};
use std::time::Duration;
use store::{FileChange, Store};

fn main() {
    if let Err(err) = run() {
        eprintln!("[rewind] error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let repo = RepoContext::discover(cli.dir.as_deref())?;
    let store = Store::new(repo);

    match cli.command {
        None | Some(Commands::Ui) => tui::run_tui(&store)?,
        Some(Commands::Run {
            debounce_ms,
            label,
            cmd,
        }) => {
            let code =
                runner::run_command(&store, &cmd, Duration::from_millis(debounce_ms), label)?;
            std::process::exit(code);
        }
        Some(Commands::Watch { debounce_ms }) => {
            watcher::run_watch(&store, Duration::from_millis(debounce_ms))?;
        }
        Some(Commands::Log { limit, json }) => {
            cmd_log(&store, limit, json)?;
        }
        Some(Commands::Restore { step_id, file, yes }) => {
            cmd_restore(&store, step_id, file.as_deref(), yes)?;
        }
        Some(Commands::Clean { keep, all }) => {
            cmd_clean(&store, keep, all)?;
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct LogEntryJson {
    id: u64,
    parent_id: Option<u64>,
    timestamp: String,
    label: Option<String>,
    git_head: Option<String>,
    git_branch: Option<String>,
    file_count: usize,
    changed_files: usize,
    insertions: usize,
    deletions: usize,
    changes: Vec<FileChange>,
}

fn cmd_log(store: &Store, limit: Option<usize>, json: bool) -> Result<()> {
    let mut snapshots = store.load_all_snapshots()?;
    snapshots.reverse(); // Newest first
    if let Some(n) = limit {
        snapshots.truncate(n);
    }

    if json {
        let entries: Vec<LogEntryJson> = snapshots
            .into_iter()
            .map(|s| {
                let insertions = s.total_insertions();
                let deletions = s.total_deletions();
                let file_count = s.tree.len();
                let changed_files = s.changes.len();
                LogEntryJson {
                    id: s.id,
                    parent_id: s.parent_id,
                    timestamp: s.timestamp.to_rfc3339(),
                    label: s.label,
                    git_head: s.git_head,
                    git_branch: s.git_branch,
                    file_count,
                    changed_files,
                    insertions,
                    deletions,
                    changes: s.changes,
                }
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    if snapshots.is_empty() {
        println!(
            "No snapshots recorded yet. Run 'rewind run -- <cmd>' or 'rewind watch' to start recording."
        );
        return Ok(());
    }

    let no_color = std::env::var_os("NO_COLOR")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        || std::env::var("CLICOLOR").map(|v| v == "0").unwrap_or(false);

    for snap in &snapshots {
        let ts = snap
            .timestamp
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S");
        let changed = snap.changes.len();
        let ins = snap.total_insertions();
        let del = snap.total_deletions();
        let summary = snap.short_files_summary(3);
        let label = snap
            .label
            .as_deref()
            .map(|l| format!(" [{l}]"))
            .unwrap_or_default();

        if no_color {
            println!(
                "#{:<4}  {}  {:>3} {}  +{}/-{}  {}{}",
                snap.id,
                ts,
                changed,
                if changed == 1 { "file " } else { "files" },
                ins,
                del,
                summary,
                label
            );
        } else {
            println!(
                "\x1b[1;33m#{:<4}\x1b[0m  \x1b[90m{}\x1b[0m  {:>3} {}  \x1b[32m+{}\x1b[0m/\x1b[31m-{}\x1b[0m  {}\x1b[33m{}\x1b[0m",
                snap.id,
                ts,
                changed,
                if changed == 1 { "file " } else { "files" },
                ins,
                del,
                summary,
                label
            );
        }
    }

    let usage = store.store_disk_usage().unwrap_or(0);
    println!(
        "\nStore: {} ({} shown)",
        format_bytes(usage),
        snapshots.len()
    );
    Ok(())
}

fn cmd_restore(store: &Store, step_id: u64, file: Option<&str>, yes: bool) -> Result<()> {
    // Verify snapshot exists before asking for confirmation.
    let target = store.load_snapshot(step_id)?;
    let ts = target
        .timestamp
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S");

    if !yes {
        match file {
            Some(path) => {
                println!("Restore file '{path}' to step #{step_id} ({ts})?");
            }
            None => {
                println!(
                    "Restore working tree to step #{step_id} ({ts}, {} files)?",
                    target.tree.len()
                );
            }
        }
        println!(
            "A 'pre-rewind' safety snapshot of your current working tree will be saved first."
        );
        print!("Proceed? [y/N]: ");
        io::stdout().flush()?;

        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        let ans = answer.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("[rewind] restore cancelled.");
            return Ok(());
        }
    }

    let report = store.restore(step_id, file)?;
    println!(
        "[rewind] saved safety snapshot #{} (pre-rewind)",
        report.safety_snapshot_id
    );
    match file {
        Some(path) => {
            if report.files_deleted > 0 {
                println!(
                    "[rewind] removed '{path}' to match step #{}",
                    report.target_id
                );
            } else {
                println!("[rewind] restored '{path}' to step #{}", report.target_id);
            }
        }
        None => {
            println!(
                "[rewind] restored working tree to step #{} ({} written, {} deleted, {} unchanged)",
                report.target_id,
                report.files_written,
                report.files_deleted,
                report.files_unchanged
            );
        }
    }
    Ok(())
}

fn cmd_clean(store: &Store, keep: Option<usize>, all: bool) -> Result<()> {
    let report = store.clean(keep, all)?;
    println!(
        "[rewind] pruned {} {}, removed {} unreferenced {}, freed {} (store: {}, {} {} kept)",
        report.steps_removed,
        if report.steps_removed == 1 {
            "step"
        } else {
            "steps"
        },
        report.blobs_removed,
        if report.blobs_removed == 1 {
            "blob"
        } else {
            "blobs"
        },
        format_bytes(report.bytes_freed),
        format_bytes(report.store_bytes_after),
        report.steps_kept,
        if report.steps_kept == 1 {
            "step"
        } else {
            "steps"
        }
    );
    Ok(())
}
