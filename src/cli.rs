use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "rewind",
    version,
    about = "Time-travel flight recorder for coding agents",
    long_about = "Silently snapshot uncommitted file edits into a compact, content-addressed timeline without touching git history, then scrub and restore any working state in one keystroke."
)]
pub struct Cli {
    /// Target workspace directory (defaults to current working directory)
    #[arg(long, global = true, value_name = "PATH")]
    pub dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Launch the interactive TUI timeline scrubber (default when run with no subcommand)
    Ui,

    /// Run a command with interactive passthrough while recording debounced file edits
    Run {
        /// Debounce window in milliseconds for grouping rapid edit bursts
        #[arg(long, default_value_t = 400, value_name = "MS")]
        debounce_ms: u64,

        /// Optional label attached to the baseline snapshot
        #[arg(long, value_name = "TEXT")]
        label: Option<String>,

        /// Command and arguments to execute (place after `--`)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Standalone foreground watcher for agents running in another terminal or IDE
    Watch {
        /// Debounce window in milliseconds for grouping rapid edit bursts
        #[arg(long, default_value_t = 400, value_name = "MS")]
        debounce_ms: u64,
    },

    /// Print the recorded timeline non-interactively
    Log {
        /// Maximum number of most recent snapshots to display
        #[arg(long, short = 'n', value_name = "N")]
        limit: Option<usize>,

        /// Output timeline entries as a JSON array
        #[arg(long)]
        json: bool,
    },

    /// Restore the working tree (or a single file) to a prior step (saves a pre-rewind backup first)
    Restore {
        /// Target snapshot step ID (e.g. 14 or #14)
        #[arg(value_name = "STEP_ID", value_parser = parse_step_id)]
        step_id: u64,

        /// Restore only a single file path instead of the entire working tree
        #[arg(long, short = 'f', value_name = "PATH")]
        file: Option<String>,

        /// Skip interactive confirmation prompt
        #[arg(long, short = 'y')]
        yes: bool,
    },

    /// Prune old snapshots and garbage-collect unreferenced blobs
    Clean {
        /// Keep only the N most recent snapshots and remove older ones
        #[arg(long, value_name = "N", conflicts_with = "all")]
        keep: Option<usize>,

        /// Remove all snapshots and blobs from the rewind store
        #[arg(long, conflicts_with = "keep")]
        all: bool,
    },
}

fn parse_step_id(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    trimmed
        .parse::<u64>()
        .map_err(|_| format!("invalid step ID '{raw}' (expected a non-negative integer like 14)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_step_id_with_or_without_hash() {
        assert_eq!(parse_step_id("14").unwrap(), 14);
        assert_eq!(parse_step_id("#0").unwrap(), 0);
        assert!(parse_step_id("abc").is_err());
    }

    #[test]
    fn parses_run_command_with_passthrough_flags() {
        let cli = Cli::try_parse_from([
            "rewind",
            "run",
            "--debounce-ms",
            "250",
            "--",
            "claude",
            "--print",
            "fix bug",
        ])
        .unwrap();

        match cli.command {
            Some(Commands::Run {
                debounce_ms,
                label,
                cmd,
            }) => {
                assert_eq!(debounce_ms, 250);
                assert!(label.is_none());
                assert_eq!(cmd, vec!["claude", "--print", "fix bug"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
