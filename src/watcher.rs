use crate::diff::format_bytes;
use crate::store::{Snapshot, Store};
use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Configuration for the debounced filesystem watcher.
#[derive(Debug, Clone)]
pub struct WatcherConfig {
    /// Quiet period after the last filesystem event before committing a step.
    pub debounce: Duration,
    /// Upper bound on continuous burst accumulation before forcing a snapshot.
    pub max_burst_wait: Duration,
    /// Print compact live step notifications to stderr (used by `rewind watch`).
    pub verbose: bool,
}

impl WatcherConfig {
    pub fn new(debounce: Duration, verbose: bool) -> Self {
        let max_burst_wait = (debounce.saturating_mul(10)).max(Duration::from_secs(4));
        Self {
            debounce,
            max_burst_wait,
            verbose,
        }
    }
}

/// Statistics collected during a watcher session.
#[derive(Debug, Clone, Default)]
pub struct WatcherStats {
    pub steps_recorded: usize,
    pub last_step_id: Option<u64>,
}

enum WatcherMsg {
    FsEvent(Event),
    Stop,
}

/// Handle to a running background filesystem watcher.
pub struct WatcherHandle {
    tx: Sender<WatcherMsg>,
    join: Option<JoinHandle<WatcherStats>>,
    _watcher: RecommendedWatcher,
}

impl WatcherHandle {
    /// Start watching `store.repo().root` recursively and snapshotting debounced bursts.
    pub fn start(store: Store, config: WatcherConfig) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<WatcherMsg>();
        let event_tx = tx.clone();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                let _ = event_tx.send(WatcherMsg::FsEvent(event));
            }
        })
        .context("failed to initialize filesystem watcher")?;

        watcher
            .watch(&store.repo().root, RecursiveMode::Recursive)
            .with_context(|| {
                format!(
                    "failed to watch workspace root {}",
                    store.repo().root.display()
                )
            })?;

        let join = thread::Builder::new()
            .name("rewind-watcher".to_string())
            .spawn(move || watcher_loop(store, config, rx))
            .context("failed to spawn watcher thread")?;

        Ok(Self {
            tx,
            join: Some(join),
            _watcher: watcher,
        })
    }

    /// Stop the watcher, flush any trailing workspace edits, and return session statistics.
    pub fn stop(mut self) -> Result<WatcherStats> {
        let _ = self.tx.send(WatcherMsg::Stop);
        if let Some(handle) = self.join.take() {
            match handle.join() {
                Ok(stats) => Ok(stats),
                Err(_) => anyhow::bail!("watcher thread panicked"),
            }
        } else {
            Ok(WatcherStats::default())
        }
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(WatcherMsg::Stop);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn watcher_loop(
    store: Store,
    config: WatcherConfig,
    rx: mpsc::Receiver<WatcherMsg>,
) -> WatcherStats {
    let mut checker = store.repo().build_ignore_checker();
    let mut stats = WatcherStats::default();
    let mut dirty_since: Option<Instant> = None;
    let mut last_event: Option<Instant> = None;
    let mut gitignore_touched = false;

    loop {
        let msg = if let (Some(first), Some(last)) = (dirty_since, last_event) {
            let now = Instant::now();
            let debounce_deadline = last + config.debounce;
            let burst_deadline = first + config.max_burst_wait;
            let deadline = debounce_deadline.min(burst_deadline);
            let wait = deadline.saturating_duration_since(now);
            match rx.recv_timeout(wait) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => {
                    if gitignore_touched {
                        checker = store.repo().build_ignore_checker();
                        gitignore_touched = false;
                    }
                    flush_snapshot(&store, &mut stats, config.verbose);
                    dirty_since = None;
                    last_event = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };

        match msg {
            Some(WatcherMsg::FsEvent(ev)) => {
                // Pure read/access events should never trigger a snapshot.
                if matches!(ev.kind, EventKind::Access(_)) {
                    continue;
                }

                let mut relevant = false;
                for path in &ev.paths {
                    if path.file_name().map(|n| n == ".gitignore").unwrap_or(false) {
                        gitignore_touched = true;
                        relevant = true;
                        break;
                    }
                    let is_dir = path.is_dir();
                    if !checker.is_ignored(path, is_dir) {
                        relevant = true;
                        break;
                    }
                }

                if relevant {
                    let now = Instant::now();
                    dirty_since.get_or_insert(now);
                    last_event = Some(now);
                }
            }
            Some(WatcherMsg::Stop) => {
                // Briefly wait for any trailing OS write notifications, drain queue, and do a final scan.
                thread::sleep(Duration::from_millis(50));
                while rx.try_recv().is_ok() {}
                flush_snapshot(&store, &mut stats, config.verbose);
                break;
            }
            None => break,
        }
    }

    stats
}

fn flush_snapshot(store: &Store, stats: &mut WatcherStats, verbose: bool) {
    match store.capture_snapshot(None, false) {
        Ok(Some(snap)) => {
            stats.steps_recorded += 1;
            stats.last_step_id = Some(snap.id);
            if verbose {
                print_step_event(&snap);
            }
        }
        Ok(None) => {}
        Err(err) => {
            if verbose {
                eprintln!("[rewind] warning: snapshot failed: {err}");
            }
        }
    }
}

fn print_step_event(snap: &Snapshot) {
    let files = snap.changes.len();
    let ins = snap.total_insertions();
    let del = snap.total_deletions();
    let summary = snap.short_files_summary(3);
    let label = snap
        .label
        .as_deref()
        .map(|l| format!(" [{l}]"))
        .unwrap_or_default();
    eprintln!(
        "[rewind] #{:<4} {} {}  +{}/-{}  {}{}",
        snap.id,
        files,
        if files == 1 { "file " } else { "files" },
        ins,
        del,
        summary,
        label
    );
}

/// Foreground standalone watcher (`rewind watch`).
pub fn run_watch(store: &Store, debounce: Duration) -> Result<()> {
    // Ensure a baseline snapshot exists before recording live mutations.
    let had_steps = store.latest_snapshot()?.is_some();
    if !had_steps {
        if let Some(base) = store.capture_snapshot(Some("baseline".to_string()), true)? {
            print_step_event(&base);
        }
    } else if let Some(pending) = store.capture_snapshot(None, false)? {
        print_step_event(&pending);
    }

    eprintln!(
        "[rewind] watching {} (debounce: {}ms). Press Ctrl+C to stop.",
        store.repo().root.display(),
        debounce.as_millis()
    );

    let handle = WatcherHandle::start(store.clone(), WatcherConfig::new(debounce, true))?;

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })
    .context("failed to install Ctrl+C handler")?;

    // Wait cleanly until Ctrl+C.
    let _ = stop_rx.recv();

    let stats = handle.stop()?;
    let usage = store.store_disk_usage().unwrap_or(0);
    let step_word = if stats.steps_recorded == 1 {
        "step"
    } else {
        "steps"
    };
    eprintln!(
        "\n[rewind] recorded {} {} ({}). Run 'rewind' to scrub timeline.",
        stats.steps_recorded,
        step_word,
        format_bytes(usage)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::RepoContext;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn watcher_groups_rapid_burst_and_ignores_gitignored_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(dir.path().join("app.txt"), "initial\n").unwrap();

        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);
        store
            .capture_snapshot(Some("baseline".into()), true)
            .unwrap();

        let handle = WatcherHandle::start(
            store.clone(),
            WatcherConfig::new(Duration::from_millis(180), false),
        )
        .unwrap();

        // Give OS watcher a brief moment to register directory handle.
        thread::sleep(Duration::from_millis(120));

        // Burst of 3 rapid edits to tracked files -> should coalesce into 1 step.
        fs::write(dir.path().join("app.txt"), "burst 1\n").unwrap();
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.path().join("app.txt"), "burst 2\n").unwrap();
        thread::sleep(Duration::from_millis(25));
        fs::write(dir.path().join("other.txt"), "new file\n").unwrap();

        // Wait past debounce window.
        thread::sleep(Duration::from_millis(450));

        // Write to an ignored file -> should NOT produce a new step.
        fs::write(dir.path().join("ignored.log"), "noise\n").unwrap();
        thread::sleep(Duration::from_millis(300));

        let stats = handle.stop().unwrap();
        assert_eq!(stats.steps_recorded, 1);

        let all = store.load_all_snapshots().unwrap();
        assert_eq!(all.len(), 2); // #0 baseline + #1 burst
        assert_eq!(
            store.read_blob(&all[1].tree["app.txt"].sha256).unwrap(),
            b"burst 2\n"
        );
        assert!(all[1].tree.contains_key("other.txt"));
        assert!(!all[1].tree.contains_key("ignored.log"));
    }
}
