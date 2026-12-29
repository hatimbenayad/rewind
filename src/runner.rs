use crate::diff::format_bytes;
use crate::store::Store;
use crate::watcher::{WatcherConfig, WatcherHandle};
use anyhow::{bail, Context, Result};
use std::io::ErrorKind;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Run `<cmd> [args...]` transparently while recording debounced file mutations.
///
/// Returns the wrapped command's exit code.
pub fn run_command(
    store: &Store,
    cmd: &[String],
    debounce: Duration,
    label: Option<String>,
) -> Result<i32> {
    if cmd.is_empty() {
        bail!("no command provided; usage: rewind run -- <cmd> [args...]");
    }

    let program = &cmd[0];
    let args = &cmd[1..];

    // Capture baseline snapshot before the wrapped process runs.
    let baseline_label = label.or_else(|| Some(format!("baseline: {program}")));
    let had_steps = store.latest_snapshot()?.is_some();
    let baseline_recorded = if !had_steps {
        store.capture_snapshot(baseline_label, true)?.is_some()
    } else {
        store.capture_snapshot(baseline_label, false)?.is_some()
    };

    // Start silent background watcher (no stderr output while child controls terminal).
    let watcher = WatcherHandle::start(store.clone(), WatcherConfig::new(debounce, false))?;

    // Keep parent alive on Ctrl+C so the wrapped interactive process handles it
    // and rewind still flushes final edits + prints its exit summary.
    let _ = ctrlc::set_handler(|| {});

    let spawn_result = spawn_passthrough(program, args);
    let mut child = match spawn_result {
        Ok(c) => c,
        Err(err) => {
            let _ = watcher.stop();
            return Err(err);
        }
    };

    let status = child
        .wait()
        .with_context(|| format!("failed waiting for child command '{program}'"))?;
    let exit_code = status.code().unwrap_or(1);

    let stats = watcher.stop()?;
    let total_steps = stats.steps_recorded + usize::from(baseline_recorded && had_steps);
    let reported_steps = if stats.steps_recorded > 0 {
        stats.steps_recorded
    } else {
        total_steps
    };

    let usage = store.store_disk_usage().unwrap_or(0);
    let step_word = if reported_steps == 1 { "step" } else { "steps" };
    eprintln!(
        "[rewind] recorded {} {} ({}). Run 'rewind' to scrub timeline.",
        reported_steps,
        step_word,
        format_bytes(usage)
    );

    Ok(exit_code)
}

fn spawn_passthrough(program: &str, args: &[String]) -> Result<Child> {
    let direct = Command::new(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();

    match direct {
        Ok(child) => Ok(child),
        Err(err) if cfg!(windows) && err.kind() == ErrorKind::NotFound => {
            // On Windows, `.cmd` / `.bat` shims (e.g. `claude`, `codex`, `npm`, `npx`)
            // and shell builtins need `cmd.exe /C`.
            Command::new("cmd.exe")
                .arg("/C")
                .arg(program)
                .args(args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .with_context(|| format!("failed to launch command '{program}'"))
        }
        Err(err) => Err(err).with_context(|| format!("failed to launch command '{program}'")),
    }
}
