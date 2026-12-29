use crate::diff::{self, FileDiff};
use crate::repo::{apply_file_mode, RepoContext};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// File entry recorded inside a snapshot tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub sha256: String,
    pub size: u64,
    pub mode: u32,
}

/// Type of mutation recorded for a file between a snapshot and its parent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// Summary of a single file change recorded in a snapshot manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub insertions: usize,
    pub deletions: usize,
}

/// Immutable timeline snapshot manifest persisted at `steps/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: u64,
    pub parent_id: Option<u64>,
    pub timestamp: DateTime<Utc>,
    pub label: Option<String>,
    pub git_head: Option<String>,
    pub git_branch: Option<String>,
    pub tree: BTreeMap<String, FileEntry>,
    pub changes: Vec<FileChange>,
}

impl Snapshot {
    pub fn total_insertions(&self) -> usize {
        self.changes.iter().map(|c| c.insertions).sum()
    }

    pub fn total_deletions(&self) -> usize {
        self.changes.iter().map(|c| c.deletions).sum()
    }

    /// Short human-friendly summary of changed file names.
    pub fn short_files_summary(&self, max_files: usize) -> String {
        if self.changes.is_empty() {
            return "(no file changes)".to_string();
        }
        let shown: Vec<&str> = self
            .changes
            .iter()
            .take(max_files)
            .map(|c| c.path.as_str())
            .collect();
        if self.changes.len() > max_files {
            format!(
                "{} (+{} more)",
                shown.join(", "),
                self.changes.len() - max_files
            )
        } else {
            shown.join(", ")
        }
    }
}

/// Summary returned after restoring the working tree or a single file.
#[derive(Debug, Clone)]
pub struct RestoreReport {
    pub target_id: u64,
    pub safety_snapshot_id: u64,
    pub files_written: usize,
    pub files_deleted: usize,
    pub files_unchanged: usize,
}

/// Summary returned after pruning snapshots and garbage-collecting blobs.
#[derive(Debug, Clone)]
pub struct CleanReport {
    pub steps_removed: usize,
    pub steps_kept: usize,
    pub blobs_removed: usize,
    pub bytes_freed: u64,
    pub store_bytes_after: u64,
}

/// Content-addressed snapshot store rooted at `<git-common-dir>/rewind/`
/// (or `<workspace>/.rewind/` outside a Git repo).
#[derive(Debug, Clone)]
pub struct Store {
    repo: RepoContext,
}

impl Store {
    pub fn new(repo: RepoContext) -> Self {
        Self { repo }
    }

    pub fn repo(&self) -> &RepoContext {
        &self.repo
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.repo.store_dir.join("blobs")
    }

    pub fn steps_dir(&self) -> PathBuf {
        self.repo.store_dir.join("steps")
    }

    fn lock_path(&self) -> PathBuf {
        self.repo.store_dir.join("store.lock")
    }

    /// Ensure the store directories exist on disk.
    pub fn ensure_initialized(&self) -> Result<()> {
        fs::create_dir_all(self.blobs_dir()).with_context(|| {
            format!(
                "failed to create blobs dir at {}",
                self.blobs_dir().display()
            )
        })?;
        fs::create_dir_all(self.steps_dir()).with_context(|| {
            format!(
                "failed to create steps dir at {}",
                self.steps_dir().display()
            )
        })?;
        Ok(())
    }

    fn acquire_lock(&self) -> Result<File> {
        self.ensure_initialized()?;
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .with_context(|| format!("failed to open lock file {}", self.lock_path().display()))?;
        lock_file
            .lock_exclusive()
            .context("failed to acquire rewind store lock")?;
        Ok(lock_file)
    }

    fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("invalid blob hash: {sha256}");
        }
        Ok(self.blobs_dir().join(&sha256[..2]).join(sha256))
    }

    fn step_path(&self, id: u64) -> PathBuf {
        self.steps_dir().join(format!("{id}.json"))
    }

    /// Compress and persist raw bytes into the content-addressed blob store.
    /// Identical blobs are deduplicated automatically.
    pub fn write_blob(&self, data: &[u8]) -> Result<String> {
        let hash = sha256_hex(data);
        let dest = self.blob_path(&hash)?;
        if dest.exists() {
            return Ok(hash);
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(data)?;
        let compressed = encoder.finish()?;

        atomic_write_immutable(&dest, &compressed)?;
        Ok(hash)
    }

    /// Read and decompress a blob by its SHA-256 hex digest.
    pub fn read_blob(&self, sha256: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(sha256)?;
        let compressed = fs::read(&path)
            .with_context(|| format!("missing blob {sha256} at {}", path.display()))?;
        let mut decoder = ZlibDecoder::new(compressed.as_slice());
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .with_context(|| format!("failed to decompress blob {sha256}"))?;
        Ok(out)
    }

    /// List all existing snapshot IDs in ascending numerical order.
    pub fn list_step_ids(&self) -> Result<Vec<u64>> {
        let steps_dir = self.steps_dir();
        if !steps_dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&steps_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Ok(id) = stem.parse::<u64>() {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Load a single snapshot manifest by step ID.
    pub fn load_snapshot(&self, id: u64) -> Result<Snapshot> {
        let path = self.step_path(id);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("snapshot #{id} not found at {}", path.display()))?;
        let snap: Snapshot = serde_json::from_str(&raw)
            .with_context(|| format!("corrupt snapshot manifest #{id}"))?;
        Ok(snap)
    }

    /// Load all snapshots in ascending step ID order.
    pub fn load_all_snapshots(&self) -> Result<Vec<Snapshot>> {
        let ids = self.list_step_ids()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.load_snapshot(id)?);
        }
        Ok(out)
    }

    /// Load the latest recorded snapshot, if any exists.
    pub fn latest_snapshot(&self) -> Result<Option<Snapshot>> {
        let ids = self.list_step_ids()?;
        match ids.last() {
            Some(&id) => Ok(Some(self.load_snapshot(id)?)),
            None => Ok(None),
        }
    }

    /// Scan the working tree and persist a new snapshot manifest.
    ///
    /// When `force` is `false` and a previous snapshot exists with an identical
    /// file tree, returns `Ok(None)` without writing a duplicate step.
    pub fn capture_snapshot(&self, label: Option<String>, force: bool) -> Result<Option<Snapshot>> {
        let _lock = self.acquire_lock()?;
        self.capture_snapshot_locked(label, force)
    }

    fn capture_snapshot_locked(
        &self,
        label: Option<String>,
        force: bool,
    ) -> Result<Option<Snapshot>> {
        let existing_ids = self.list_step_ids()?;
        let parent = match existing_ids.last() {
            Some(&last_id) => Some(self.load_snapshot(last_id)?),
            None => None,
        };

        let walked = self.repo.walk_files()?;
        let mut new_tree = BTreeMap::new();
        let mut changed_new_bytes: HashMap<String, Vec<u8>> = HashMap::new();

        for tf in walked {
            let bytes = match fs::read(&tf.abs_path) {
                Ok(b) => b,
                Err(_) => continue, // File vanished mid-scan; skip gracefully.
            };
            let sha256 = self.write_blob(&bytes)?;
            let entry = FileEntry {
                sha256: sha256.clone(),
                size: bytes.len() as u64,
                mode: tf.mode,
            };

            let needs_diff_bytes = match &parent {
                None => true,
                Some(p) => match p.tree.get(&tf.rel_path) {
                    None => true,
                    Some(old) => old.sha256 != sha256,
                },
            };
            if needs_diff_bytes {
                changed_new_bytes.insert(tf.rel_path.clone(), bytes);
            }
            new_tree.insert(tf.rel_path, entry);
        }

        // Compute file-level changes against parent.
        let mut changes = Vec::new();
        match &parent {
            None => {
                for path in new_tree.keys() {
                    let bytes = changed_new_bytes.get(path).map(|v| v.as_slice());
                    let (insertions, deletions) = diff::line_stats(None, bytes);
                    changes.push(FileChange {
                        path: path.clone(),
                        kind: ChangeKind::Added,
                        insertions,
                        deletions,
                    });
                }
            }
            Some(p) => {
                for (path, new_entry) in &new_tree {
                    match p.tree.get(path) {
                        None => {
                            let bytes = changed_new_bytes.get(path).map(|v| v.as_slice());
                            let (insertions, deletions) = diff::line_stats(None, bytes);
                            changes.push(FileChange {
                                path: path.clone(),
                                kind: ChangeKind::Added,
                                insertions,
                                deletions,
                            });
                        }
                        Some(old_entry) => {
                            if old_entry.sha256 != new_entry.sha256 {
                                let old_bytes = self.read_blob(&old_entry.sha256).ok();
                                let new_bytes = changed_new_bytes.get(path).map(|v| v.as_slice());
                                let (insertions, deletions) =
                                    diff::line_stats(old_bytes.as_deref(), new_bytes);
                                changes.push(FileChange {
                                    path: path.clone(),
                                    kind: ChangeKind::Modified,
                                    insertions,
                                    deletions,
                                });
                            } else if old_entry.mode != new_entry.mode {
                                changes.push(FileChange {
                                    path: path.clone(),
                                    kind: ChangeKind::Modified,
                                    insertions: 0,
                                    deletions: 0,
                                });
                            }
                        }
                    }
                }
                for (path, old_entry) in &p.tree {
                    if !new_tree.contains_key(path) {
                        let old_bytes = self.read_blob(&old_entry.sha256).ok();
                        let (insertions, deletions) = diff::line_stats(old_bytes.as_deref(), None);
                        changes.push(FileChange {
                            path: path.clone(),
                            kind: ChangeKind::Deleted,
                            insertions,
                            deletions,
                        });
                    }
                }
            }
        }

        changes.sort_by(|a, b| a.path.cmp(&b.path));

        if !force && parent.is_some() && changes.is_empty() {
            return Ok(None);
        }

        let next_id = existing_ids.last().map(|id| id + 1).unwrap_or(0);
        let git_meta = self.repo.git_metadata();
        let snapshot = Snapshot {
            id: next_id,
            parent_id: parent.as_ref().map(|p| p.id),
            timestamp: Utc::now(),
            label,
            git_head: git_meta.head,
            git_branch: git_meta.branch,
            tree: new_tree,
            changes,
        };

        let serialized = serde_json::to_vec_pretty(&snapshot)?;
        let dest = self.step_path(next_id);
        atomic_write_immutable(&dest, &serialized)?;

        Ok(Some(snapshot))
    }

    /// Safely restore either the full working tree or a single file (`--file`)
    /// to `target_id`.
    ///
    /// ALWAYS captures a `pre-rewind` safety snapshot before modifying disk.
    pub fn restore(&self, target_id: u64, single_file: Option<&str>) -> Result<RestoreReport> {
        let _lock = self.acquire_lock()?;

        // Verify target snapshot exists before recording the safety snapshot.
        let target = self.load_snapshot(target_id)?;

        // Normalize single-file argument before touching the store.
        let single_rel = match single_file {
            Some(raw) => Some(self.repo.normalize_user_path(raw)?),
            None => None,
        };

        // Always take a `pre-rewind` safety snapshot first so the rewind is undoable.
        let safety = self
            .capture_snapshot_locked(Some("pre-rewind".to_string()), true)?
            .ok_or_else(|| anyhow!("failed to capture pre-rewind safety snapshot"))?;

        let mut files_written = 0usize;
        let mut files_deleted = 0usize;
        let mut files_unchanged = 0usize;

        if let Some(rel_path) = single_rel {
            if let Some(entry) = target.tree.get(&rel_path) {
                let abs_path = self.repo.resolve_rel_path(&rel_path)?;
                let already_same = safety.tree.get(&rel_path) == Some(entry) && abs_path.is_file();
                if already_same {
                    files_unchanged = 1;
                } else {
                    let bytes = self.read_blob(&entry.sha256)?;
                    write_working_file(&abs_path, &bytes, entry.mode)?;
                    files_written = 1;
                }
            } else {
                // File did not exist at `target_id`. Only delete if tracked in timeline.
                let was_tracked_after = self.is_tracked_after(target_id, &safety, &rel_path)?;
                let abs_path = self.repo.resolve_rel_path(&rel_path)?;
                if was_tracked_after && abs_path.exists() {
                    fs::remove_file(&abs_path)
                        .with_context(|| format!("failed to delete {}", abs_path.display()))?;
                    prune_empty_parents(&self.repo.root, abs_path.parent());
                    files_deleted = 1;
                } else {
                    bail!(
                        "file '{}' was not present in step #{} and is not tracked later in the timeline",
                        rel_path,
                        target_id
                    );
                }
            }
        } else {
            // Collect every path tracked in `safety` or any snapshot recorded after `target_id`.
            let mut tracked_post_target = BTreeSet::new();
            for path in safety.tree.keys() {
                tracked_post_target.insert(path.clone());
            }
            for id in self.list_step_ids()? {
                if id > target_id && id != safety.id {
                    if let Ok(snap) = self.load_snapshot(id) {
                        for path in snap.tree.keys() {
                            tracked_post_target.insert(path.clone());
                        }
                    }
                }
            }

            // 1. Delete tracked files created after `target_id` (never touches gitignored files).
            for rel_path in tracked_post_target {
                if !target.tree.contains_key(&rel_path) {
                    if let Ok(abs_path) = self.repo.resolve_rel_path(&rel_path) {
                        if abs_path.is_file() {
                            fs::remove_file(&abs_path).with_context(|| {
                                format!("failed to delete {}", abs_path.display())
                            })?;
                            prune_empty_parents(&self.repo.root, abs_path.parent());
                            files_deleted += 1;
                        }
                    }
                }
            }

            // 2. Restore all files present in `target.tree`.
            for (rel_path, entry) in &target.tree {
                let abs_path = self.repo.resolve_rel_path(rel_path)?;
                let already_same = safety.tree.get(rel_path) == Some(entry) && abs_path.is_file();
                if already_same {
                    files_unchanged += 1;
                    continue;
                }
                let bytes = self.read_blob(&entry.sha256)?;
                write_working_file(&abs_path, &bytes, entry.mode)?;
                files_written += 1;
            }
        }

        Ok(RestoreReport {
            target_id,
            safety_snapshot_id: safety.id,
            files_written,
            files_deleted,
            files_unchanged,
        })
    }

    fn is_tracked_after(&self, target_id: u64, safety: &Snapshot, rel_path: &str) -> Result<bool> {
        if safety.tree.contains_key(rel_path) {
            return Ok(true);
        }
        for id in self.list_step_ids()? {
            if id > target_id && id != safety.id {
                if let Ok(snap) = self.load_snapshot(id) {
                    if snap.tree.contains_key(rel_path) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Prune old snapshots and garbage-collect unreferenced blobs.
    pub fn clean(&self, keep: Option<usize>, all: bool) -> Result<CleanReport> {
        let _lock = self.acquire_lock()?;
        let ids = self.list_step_ids()?;

        let to_remove: Vec<u64> = if all {
            ids.clone()
        } else if let Some(keep_n) = keep {
            if ids.len() > keep_n {
                ids[..ids.len() - keep_n].to_vec()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        let mut bytes_freed = 0u64;
        for id in &to_remove {
            let path = self.step_path(*id);
            if let Ok(meta) = fs::metadata(&path) {
                bytes_freed += meta.len();
            }
            let _ = fs::remove_file(&path);
        }

        // Gather all blob hashes still referenced by surviving snapshots.
        let remaining_ids = self.list_step_ids()?;
        let mut reachable = HashSet::new();
        for id in &remaining_ids {
            if let Ok(snap) = self.load_snapshot(*id) {
                for entry in snap.tree.values() {
                    reachable.insert(entry.sha256.clone());
                }
            }
        }

        // Sweep unreferenced blobs.
        let mut blobs_removed = 0usize;
        let blobs_dir = self.blobs_dir();
        if blobs_dir.is_dir() {
            for prefix_entry in fs::read_dir(&blobs_dir)? {
                let prefix_entry = prefix_entry?;
                let prefix_path = prefix_entry.path();
                if !prefix_path.is_dir() {
                    continue;
                }
                for blob_entry in fs::read_dir(&prefix_path)? {
                    let blob_entry = blob_entry?;
                    let blob_path = blob_entry.path();
                    if !blob_path.is_file() {
                        continue;
                    }
                    let name = blob_entry.file_name();
                    let name_str = name.to_string_lossy();
                    if !reachable.contains(name_str.as_ref()) {
                        if let Ok(meta) = fs::metadata(&blob_path) {
                            bytes_freed += meta.len();
                        }
                        if fs::remove_file(&blob_path).is_ok() {
                            blobs_removed += 1;
                        }
                    }
                }
                // Remove empty prefix directory.
                if fs::read_dir(&prefix_path)?.next().is_none() {
                    let _ = fs::remove_dir(&prefix_path);
                }
            }
        }

        let store_bytes_after = self.store_disk_usage()?;
        Ok(CleanReport {
            steps_removed: to_remove.len(),
            steps_kept: remaining_ids.len(),
            blobs_removed,
            bytes_freed,
            store_bytes_after,
        })
    }

    /// Compute total on-disk bytes occupied by the snapshot store.
    pub fn store_disk_usage(&self) -> Result<u64> {
        dir_size(&self.repo.store_dir)
    }

    /// Generate unified diffs for `step` relative to its parent snapshot.
    pub fn diff_step_vs_parent(
        &self,
        step: &Snapshot,
        context_lines: usize,
    ) -> Result<Vec<FileDiff>> {
        let parent_snap = match step.parent_id {
            Some(pid) => self.load_snapshot(pid).ok(),
            None => None,
        };

        // If the exact parent exists (normal case), iterate `step.changes`.
        // If parent was pruned, compare against an empty tree or fallback safely.
        let mut diffs = Vec::new();
        if let Some(parent) = parent_snap {
            for change in &step.changes {
                let old_bytes = parent
                    .tree
                    .get(&change.path)
                    .and_then(|e| self.read_blob(&e.sha256).ok());
                let new_bytes = step
                    .tree
                    .get(&change.path)
                    .and_then(|e| self.read_blob(&e.sha256).ok());
                diffs.push(diff::diff_file(
                    &change.path,
                    old_bytes.as_deref(),
                    new_bytes.as_deref(),
                    context_lines,
                ));
            }
        } else if step.parent_id.is_none() {
            // Baseline step #0: diff all added files against /dev/null.
            for (path, entry) in &step.tree {
                let new_bytes = self.read_blob(&entry.sha256).ok();
                diffs.push(diff::diff_file(
                    path,
                    None,
                    new_bytes.as_deref(),
                    context_lines,
                ));
            }
        } else {
            // Parent was pruned via `rewind clean --keep`: show changed paths from manifest.
            for change in &step.changes {
                let new_bytes = step
                    .tree
                    .get(&change.path)
                    .and_then(|e| self.read_blob(&e.sha256).ok());
                diffs.push(diff::diff_file(
                    &change.path,
                    None,
                    new_bytes.as_deref(),
                    context_lines,
                ));
            }
        }

        Ok(diffs)
    }

    /// Generate unified diffs comparing `step` (old) against the live working tree (new).
    pub fn diff_step_vs_working_tree(
        &self,
        step: &Snapshot,
        context_lines: usize,
    ) -> Result<Vec<FileDiff>> {
        let walked = self.repo.walk_files()?;
        let mut live_map: BTreeMap<String, (Vec<u8>, String, u32)> = BTreeMap::new();
        for tf in walked {
            if let Ok(bytes) = fs::read(&tf.abs_path) {
                let hash = sha256_hex(&bytes);
                live_map.insert(tf.rel_path, (bytes, hash, tf.mode));
            }
        }

        let mut all_paths = BTreeSet::new();
        for p in step.tree.keys() {
            all_paths.insert(p.clone());
        }
        for p in live_map.keys() {
            all_paths.insert(p.clone());
        }

        let mut diffs = Vec::new();
        for path in all_paths {
            let old_entry = step.tree.get(&path);
            let new_live = live_map.get(&path);
            match (old_entry, new_live) {
                (Some(old), Some((new_bytes, new_hash, new_mode))) => {
                    if &old.sha256 == new_hash && old.mode == *new_mode {
                        continue;
                    }
                    let old_bytes = self.read_blob(&old.sha256).ok();
                    diffs.push(diff::diff_file(
                        &path,
                        old_bytes.as_deref(),
                        Some(new_bytes.as_slice()),
                        context_lines,
                    ));
                }
                (Some(old), None) => {
                    let old_bytes = self.read_blob(&old.sha256).ok();
                    diffs.push(diff::diff_file(
                        &path,
                        old_bytes.as_deref(),
                        None,
                        context_lines,
                    ));
                }
                (None, Some((new_bytes, _, _))) => {
                    diffs.push(diff::diff_file(
                        &path,
                        None,
                        Some(new_bytes.as_slice()),
                        context_lines,
                    ));
                }
                (None, None) => {}
            }
        }

        Ok(diffs)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn atomic_write_immutable(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("destination has no parent: {}", dest.display()))?;
    fs::create_dir_all(parent)?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".tmp-{}-{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }

    match fs::rename(&tmp_path, dest) {
        Ok(()) => Ok(()),
        Err(err) => {
            // On Windows, renaming onto an existing immutable blob returns an error.
            // If destination now exists, remove our temp file and succeed.
            if dest.exists() {
                let _ = fs::remove_file(&tmp_path);
                Ok(())
            } else {
                let _ = fs::remove_file(&tmp_path);
                Err(err).with_context(|| {
                    format!(
                        "failed to move {} into {}",
                        tmp_path.display(),
                        dest.display()
                    )
                })
            }
        }
    }
}

fn write_working_file(abs_path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if let Some(parent) = abs_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::write(abs_path, bytes)
        .with_context(|| format!("failed to write {}", abs_path.display()))?;
    apply_file_mode(abs_path, mode)?;
    Ok(())
}

fn prune_empty_parents(root: &Path, mut current: Option<&Path>) {
    while let Some(dir) = current {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        match fs::read_dir(dir) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    if fs::remove_dir(dir).is_err() {
                        break;
                    }
                    current = dir.parent();
                } else {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn dir_size(path: &Path) -> Result<u64> {
    if !path.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(curr) = stack.pop() {
        let Ok(entries) = fs::read_dir(&curr) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file() {
                    total += meta.len();
                }
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn snapshot_deduplicates_blobs_and_skips_unchanged() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "hello\nworld\n").unwrap();
        fs::write(dir.path().join("b.txt"), "hello\nworld\n").unwrap();

        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);

        let s0 = store
            .capture_snapshot(Some("baseline".into()), false)
            .unwrap()
            .unwrap();
        assert_eq!(s0.id, 0);
        assert_eq!(s0.tree.len(), 2);
        assert_eq!(s0.tree["a.txt"].sha256, s0.tree["b.txt"].sha256);

        // No changes -> returns None when force=false
        assert!(store.capture_snapshot(None, false).unwrap().is_none());

        // Modify a.txt -> creates step #1
        fs::write(dir.path().join("a.txt"), "hello\nrust\nworld\n").unwrap();
        let s1 = store.capture_snapshot(None, false).unwrap().unwrap();
        assert_eq!(s1.id, 1);
        assert_eq!(s1.parent_id, Some(0));
        assert_eq!(s1.changes.len(), 1);
        assert_eq!(s1.changes[0].kind, ChangeKind::Modified);
        assert_eq!(s1.changes[0].insertions, 1);
        assert_eq!(s1.changes[0].deletions, 0);
    }

    #[test]
    fn restore_creates_pre_rewind_and_preserves_gitignored_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.tmp\ntarget/\n").unwrap();
        fs::write(dir.path().join("main.rs"), "v1\n").unwrap();

        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);

        // Step #0: main.rs = v1
        let s0 = store.capture_snapshot(None, false).unwrap().unwrap();
        assert_eq!(s0.id, 0);

        // Step #1: edit main.rs, add extra/new.rs, and create gitignored artifact
        fs::write(dir.path().join("main.rs"), "v2 broken\n").unwrap();
        fs::create_dir_all(dir.path().join("extra")).unwrap();
        fs::write(dir.path().join("extra/new.rs"), "temp file\n").unwrap();
        fs::write(dir.path().join("ignored.tmp"), "do not delete me").unwrap();
        let s1 = store.capture_snapshot(None, false).unwrap().unwrap();
        assert_eq!(s1.id, 1);

        // Unsaved dirty edit before restore
        fs::write(dir.path().join("main.rs"), "v3 unsaved\n").unwrap();

        // Restore to #0
        let report = store.restore(0, None).unwrap();
        assert_eq!(report.target_id, 0);
        assert_eq!(report.safety_snapshot_id, 2);
        assert_eq!(
            fs::read_to_string(dir.path().join("main.rs")).unwrap(),
            "v1\n"
        );
        assert!(!dir.path().join("extra/new.rs").exists());
        assert!(!dir.path().join("extra").exists()); // empty parent pruned
                                                     // Gitignored file untouched!
        assert_eq!(
            fs::read_to_string(dir.path().join("ignored.tmp")).unwrap(),
            "do not delete me"
        );

        // Undo the rewind by restoring to the pre-rewind safety snapshot #2!
        let safety = store.load_snapshot(2).unwrap();
        assert_eq!(safety.label.as_deref(), Some("pre-rewind"));
        store.restore(2, None).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("main.rs")).unwrap(),
            "v3 unsaved\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("extra/new.rs")).unwrap(),
            "temp file\n"
        );
    }

    #[test]
    fn single_file_restore_only_touches_target_file() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "a1\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b1\n").unwrap();

        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);
        store.capture_snapshot(None, false).unwrap();

        fs::write(dir.path().join("a.txt"), "a2\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b2\n").unwrap();
        store.capture_snapshot(None, false).unwrap();

        store.restore(0, Some("a.txt")).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "a1\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "b2\n"
        );
    }

    #[test]
    fn clean_prunes_steps_and_gc_blobs() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("file.txt"), "step 0 unique content\n").unwrap();
        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);
        let s0 = store.capture_snapshot(None, false).unwrap().unwrap();
        let old_hash = s0.tree["file.txt"].sha256.clone();

        fs::write(dir.path().join("file.txt"), "step 1 unique content\n").unwrap();
        store.capture_snapshot(None, false).unwrap();
        fs::write(dir.path().join("file.txt"), "step 2 unique content\n").unwrap();
        store.capture_snapshot(None, false).unwrap();

        let report = store.clean(Some(1), false).unwrap();
        assert_eq!(report.steps_removed, 2);
        assert_eq!(report.steps_kept, 1);
        assert_eq!(report.blobs_removed, 2);
        assert!(store.read_blob(&old_hash).is_err());

        let report_all = store.clean(None, true).unwrap();
        assert_eq!(report_all.steps_removed, 1);
        assert_eq!(report_all.steps_kept, 0);
        assert_eq!(report_all.blobs_removed, 1);
    }
}
