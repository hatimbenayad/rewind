use anyhow::{bail, Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Maximum individual file size captured in a snapshot (50 MiB).
pub const MAX_FILE_SIZE: u64 = 50 * 1024 * 1024;

/// Default file mode used on non-Unix platforms (regular file, rw-r--r--).
#[cfg(not(unix))]
pub const DEFAULT_FILE_MODE: u32 = 0o100644;

/// Metadata about the active Git repository state (if any).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitMetadata {
    pub head: Option<String>,
    pub branch: Option<String>,
}

/// A tracked regular file discovered during a `.gitignore`-aware workspace scan.
#[derive(Debug, Clone)]
pub struct TrackedFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub mode: u32,
}

/// Resolved workspace and storage locations for `rewind`.
#[derive(Debug, Clone)]
pub struct RepoContext {
    pub root: PathBuf,
    pub store_dir: PathBuf,
    pub git_dir: Option<PathBuf>,
    pub git_common_dir: Option<PathBuf>,
}

/// Fast path filter used by the filesystem watcher to ignore `.git/`, store
/// internals, and `.gitignore`-matched paths without re-walking the workspace.
pub struct IgnoreChecker {
    root: PathBuf,
    store_dir: PathBuf,
    gitignore: Gitignore,
}

impl IgnoreChecker {
    pub fn is_ignored(&self, abs_path: &Path, is_dir: bool) -> bool {
        let normalized = normalize_path(abs_path);

        // Always ignore store directory and anything inside it.
        if normalized == self.store_dir || normalized.starts_with(&self.store_dir) {
            return true;
        }

        // Must reside inside workspace root.
        let rel = match normalized.strip_prefix(&self.root) {
            Ok(r) => r,
            Err(_) => return true,
        };

        if rel.as_os_str().is_empty() {
            return false;
        }

        // Always ignore `.git` and `.rewind` anywhere in the path.
        for comp in rel.components() {
            if let Component::Normal(name) = comp {
                if name == ".git" || name == ".rewind" {
                    return true;
                }
            }
        }

        // Never ignore `.gitignore` files themselves so changes are captured
        // and trigger a matcher refresh.
        if !is_dir
            && normalized
                .file_name()
                .map(|n| n == ".gitignore")
                .unwrap_or(false)
        {
            return false;
        }

        self.gitignore
            .matched_path_or_any_parents(&normalized, is_dir)
            .is_ignore()
    }
}

impl RepoContext {
    /// Discover workspace root and snapshot store directory starting from
    /// `start_dir` (or current working directory when `None`).
    ///
    /// Inside a Git repository (including worktrees and submodules), snapshots
    /// live in `<git-common-dir>/rewind`. Outside Git, snapshots live in
    /// `<start_dir>/.rewind`.
    pub fn discover(start_dir: Option<&Path>) -> Result<Self> {
        let start = match start_dir {
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir().context("failed to read current working directory")?,
        };
        let canonical_start = canonicalize_clean(&start).with_context(|| {
            format!("failed to resolve workspace directory: {}", start.display())
        })?;

        // Walk upward looking for `.git` directory or `.git` pointer file.
        for ancestor in canonical_start.ancestors() {
            let dot_git = ancestor.join(".git");
            if dot_git.is_dir() {
                let git_dir = canonicalize_clean(&dot_git)?;
                let git_common_dir = resolve_common_dir(&git_dir)?;
                let store_dir = git_common_dir.join("rewind");
                return Ok(Self {
                    root: ancestor.to_path_buf(),
                    store_dir,
                    git_dir: Some(git_dir),
                    git_common_dir: Some(git_common_dir),
                });
            } else if dot_git.is_file() {
                if let Some(git_dir) = parse_gitdir_file(ancestor, &dot_git)? {
                    let git_common_dir = resolve_common_dir(&git_dir)?;
                    let store_dir = git_common_dir.join("rewind");
                    return Ok(Self {
                        root: ancestor.to_path_buf(),
                        store_dir,
                        git_dir: Some(git_dir),
                        git_common_dir: Some(git_common_dir),
                    });
                }
            }
        }

        // Fallback outside any Git repository.
        let store_dir = canonical_start.join(".rewind");
        Ok(Self {
            root: canonical_start,
            store_dir,
            git_dir: None,
            git_common_dir: None,
        })
    }

    /// Read current Git branch and HEAD commit SHA directly from `.git`
    /// without invoking external `git` subprocesses.
    pub fn git_metadata(&self) -> GitMetadata {
        let Some(git_dir) = &self.git_dir else {
            return GitMetadata::default();
        };
        let common_dir = self.git_common_dir.as_deref().unwrap_or(git_dir);

        let head_file = git_dir.join("HEAD");
        let Ok(content) = fs::read_to_string(&head_file) else {
            return GitMetadata::default();
        };
        let trimmed = content.trim();

        if let Some(ref_name) = trimmed.strip_prefix("ref:") {
            let ref_name = ref_name.trim();
            let branch = ref_name
                .strip_prefix("refs/heads/")
                .unwrap_or(ref_name)
                .to_string();
            let head = resolve_git_ref(git_dir, common_dir, ref_name);
            GitMetadata {
                head,
                branch: Some(branch),
            }
        } else if !trimmed.is_empty() {
            GitMetadata {
                head: Some(trimmed.to_string()),
                branch: None,
            }
        } else {
            GitMetadata::default()
        }
    }

    /// Walk all non-ignored regular files in the workspace root, sorted by
    /// normalized POSIX relative path.
    pub fn walk_files(&self) -> Result<Vec<TrackedFile>> {
        let store_dir = self.store_dir.clone();
        let mut builder = WalkBuilder::new(&self.root);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .parents(true)
            .require_git(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                let path = entry.path();
                if path == store_dir || path.starts_with(&store_dir) {
                    return false;
                }
                if let Some(name) = entry.file_name().to_str() {
                    if name == ".git" || name == ".rewind" {
                        return false;
                    }
                }
                true
            });

        let mut files = Vec::new();
        for result in builder.build() {
            let entry = match result {
                Ok(e) => e,
                Err(_) => continue,
            };

            // Only include regular files (never directories or symlinks).
            let Some(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }

            let abs_path = normalize_path(entry.path());
            let Ok(meta) = fs::symlink_metadata(&abs_path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let size = meta.len();
            if size > MAX_FILE_SIZE {
                continue;
            }

            let Ok(rel_path) = to_relative_posix(&self.root, &abs_path) else {
                continue;
            };
            let mode = file_mode(&meta);

            files.push(TrackedFile {
                rel_path,
                abs_path,
                mode,
            });
        }

        files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(files)
    }

    /// Build a `.gitignore`-aware path checker for the filesystem watcher.
    pub fn build_ignore_checker(&self) -> IgnoreChecker {
        let mut builder = GitignoreBuilder::new(&self.root);

        // Load git exclude file if inside a git repo.
        if let Some(common_dir) = &self.git_common_dir {
            let exclude = common_dir.join("info").join("exclude");
            if exclude.is_file() {
                let _ = builder.add(&exclude);
            }
        }

        // Load root and nested `.gitignore` files discovered via a fast walk.
        let store_dir = self.store_dir.clone();
        let mut walker = WalkBuilder::new(&self.root);
        walker
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .parents(true)
            .require_git(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                let path = entry.path();
                if path == store_dir || path.starts_with(&store_dir) {
                    return false;
                }
                if let Some(name) = entry.file_name().to_str() {
                    if name == ".git" || name == ".rewind" {
                        return false;
                    }
                }
                true
            });

        for entry in walker.build().flatten() {
            if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false)
                && entry.file_name() == ".gitignore"
            {
                let _ = builder.add(entry.path());
            }
        }

        let gitignore = builder.build().unwrap_or_else(|_| Gitignore::empty());
        IgnoreChecker {
            root: self.root.clone(),
            store_dir: self.store_dir.clone(),
            gitignore,
        }
    }

    /// Resolve a user-supplied path (relative or absolute) into a normalized
    /// POSIX path relative to `self.root`, preventing path traversal.
    pub fn normalize_user_path(&self, raw: &str) -> Result<String> {
        let candidate = Path::new(raw);
        let abs = if candidate.is_absolute() {
            normalize_path(candidate)
        } else {
            // Convert backslashes to platform separator before joining.
            let cleaned = raw.replace('\\', "/");
            let mut full = self.root.clone();
            for part in cleaned.split('/') {
                match part {
                    "" | "." => continue,
                    ".." => {
                        bail!("path escapes workspace root: {raw}");
                    }
                    seg => full.push(seg),
                }
            }
            full
        };

        let abs = if abs.exists() {
            canonicalize_clean(&abs).unwrap_or(abs)
        } else {
            abs
        };

        to_relative_posix(&self.root, &abs)
            .with_context(|| format!("path must be inside workspace root: {raw}"))
    }

    /// Convert a stored POSIX relative path safely back into an absolute path
    /// inside `self.root`.
    pub fn resolve_rel_path(&self, rel_posix: &str) -> Result<PathBuf> {
        if rel_posix.is_empty() || rel_posix.starts_with('/') {
            bail!("invalid relative path: {rel_posix}");
        }
        let mut full = self.root.clone();
        for seg in rel_posix.split('/') {
            if seg.is_empty()
                || seg == "."
                || seg == ".."
                || seg.contains('\\')
                || seg.contains(':')
            {
                bail!("unsafe path segment in snapshot path: {rel_posix}");
            }
            full.push(seg);
        }
        Ok(full)
    }

    /// Short display name for the workspace root folder.
    pub fn display_name(&self) -> String {
        self.root
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.root.display().to_string())
    }
}

/// Extract Unix file mode bits (or default regular-file mode on Windows).
pub fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        DEFAULT_FILE_MODE
    }
}

/// Apply stored executable permissions on Unix (no-op on Windows).
pub fn apply_file_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(mode & 0o777);
        fs::set_permissions(path, perms)
            .with_context(|| format!("failed to set permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

/// Convert an absolute path under `root` to a POSIX `/`-separated relative path.
pub fn to_relative_posix(root: &Path, abs_path: &Path) -> Result<String> {
    let rel = abs_path
        .strip_prefix(root)
        .with_context(|| format!("{} is not inside {}", abs_path.display(), root.display()))?;

    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => {
                let s = os
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path: {}", abs_path.display()))?;
                parts.push(s);
            }
            Component::CurDir => {}
            _ => bail!("unsupported path component in {}", abs_path.display()),
        }
    }
    if parts.is_empty() {
        bail!("empty relative path");
    }
    Ok(parts.join("/"))
}

/// Canonicalize a path and strip Windows `\\?\` verbatim prefixes so paths work
/// consistently with `notify`, `ignore`, and user display.
pub fn canonicalize_clean(path: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    Ok(strip_windows_verbatim(canonical))
}

/// Normalize a path by stripping any Windows verbatim prefix without requiring
/// the path to exist on disk.
pub fn normalize_path(path: &Path) -> PathBuf {
    strip_windows_verbatim(path.to_path_buf())
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn parse_gitdir_file(repo_root: &Path, dot_git_file: &Path) -> Result<Option<PathBuf>> {
    let content = fs::read_to_string(dot_git_file)
        .with_context(|| format!("failed to read {}", dot_git_file.display()))?;
    for line in content.lines() {
        if let Some(raw) = line.trim().strip_prefix("gitdir:") {
            let raw = raw.trim();
            let raw_path = Path::new(raw);
            let resolved = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                repo_root.join(raw_path)
            };
            if resolved.is_dir() {
                return Ok(Some(canonicalize_clean(&resolved)?));
            }
        }
    }
    Ok(None)
}

fn resolve_common_dir(git_dir: &Path) -> Result<PathBuf> {
    let commondir_file = git_dir.join("commondir");
    if commondir_file.is_file() {
        let content = fs::read_to_string(&commondir_file)?;
        let raw = content.trim();
        if !raw.is_empty() {
            let raw_path = Path::new(raw);
            let resolved = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                git_dir.join(raw_path)
            };
            if resolved.is_dir() {
                return canonicalize_clean(&resolved);
            }
        }
    }
    Ok(git_dir.to_path_buf())
}

fn resolve_git_ref(git_dir: &Path, common_dir: &Path, ref_name: &str) -> Option<String> {
    // 1. Loose ref in git_dir
    let loose = git_dir.join(ref_name);
    if let Ok(sha) = fs::read_to_string(&loose) {
        let trimmed = sha.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    // 2. Loose ref in common_dir (for worktrees)
    if common_dir != git_dir {
        let common_loose = common_dir.join(ref_name);
        if let Ok(sha) = fs::read_to_string(&common_loose) {
            let trimmed = sha.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    // 3. Packed refs in common_dir
    let packed = common_dir.join("packed-refs");
    if let Ok(contents) = fs::read_to_string(&packed) {
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((sha, name)) = line.split_once(' ') {
                if name.trim() == ref_name {
                    return Some(sha.trim().to_string());
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn discovers_non_git_workspace_store() {
        let dir = TempDir::new().unwrap();
        let ctx = RepoContext::discover(Some(dir.path())).unwrap();
        assert_eq!(ctx.store_dir, ctx.root.join(".rewind"));
        assert!(ctx.git_dir.is_none());
        assert_eq!(ctx.git_metadata(), GitMetadata::default());
    }

    #[test]
    fn discovers_git_repo_and_reads_metadata() {
        let dir = TempDir::new().unwrap();
        let git_dir = dir.path().join(".git");
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/develop\n").unwrap();
        fs::write(
            git_dir.join("refs/heads/develop"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();

        let sub = dir.path().join("src/nested");
        fs::create_dir_all(&sub).unwrap();

        let ctx = RepoContext::discover(Some(&sub)).unwrap();
        assert_eq!(ctx.root, canonicalize_clean(dir.path()).unwrap());
        assert_eq!(ctx.store_dir, ctx.root.join(".git").join("rewind"));
        let meta = ctx.git_metadata();
        assert_eq!(meta.branch.as_deref(), Some("develop"));
        assert_eq!(
            meta.head.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    #[test]
    fn discovers_git_worktree_commondir() {
        let dir = TempDir::new().unwrap();
        let main_git = dir.path().join("main/.git");
        let wt_git = main_git.join("worktrees/wt1");
        let wt_root = dir.path().join("wt1");
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt_root).unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(wt_git.join("HEAD"), "deadbeef\n").unwrap();
        fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let ctx = RepoContext::discover(Some(&wt_root)).unwrap();
        assert_eq!(ctx.root, canonicalize_clean(&wt_root).unwrap());
        assert_eq!(
            ctx.store_dir,
            canonicalize_clean(&main_git).unwrap().join("rewind")
        );
        let meta = ctx.git_metadata();
        assert_eq!(meta.head.as_deref(), Some("deadbeef"));
        assert!(meta.branch.is_none());
    }

    #[test]
    fn walk_files_respects_gitignore_and_includes_dotfiles() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir_all(dir.path().join("target")).unwrap();
        fs::write(dir.path().join("target/out.bin"), "ignored").unwrap();
        fs::write(dir.path().join("debug.log"), "ignored").unwrap();
        fs::write(dir.path().join(".env.example"), "KEY=val\n").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir_all(dir.path().join(".rewind")).unwrap();
        fs::write(dir.path().join(".rewind/secret.json"), "{}").unwrap();

        let ctx = RepoContext::discover(Some(dir.path())).unwrap();
        let files: Vec<String> = ctx
            .walk_files()
            .unwrap()
            .into_iter()
            .map(|f| f.rel_path)
            .collect();

        assert_eq!(files, vec![".env.example", ".gitignore", "src/main.rs"]);

        let checker = ctx.build_ignore_checker();
        assert!(checker.is_ignored(&ctx.root.join("target/out.bin"), false));
        assert!(checker.is_ignored(&ctx.root.join("debug.log"), false));
        assert!(checker.is_ignored(&ctx.root.join(".rewind/secret.json"), false));
        assert!(!checker.is_ignored(&ctx.root.join("src/main.rs"), false));
        assert!(!checker.is_ignored(&ctx.root.join(".gitignore"), false));
    }

    #[test]
    fn rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let ctx = RepoContext::discover(Some(dir.path())).unwrap();
        assert!(ctx.normalize_user_path("../escape.txt").is_err());
        assert!(ctx.resolve_rel_path("../escape.txt").is_err());
        assert!(ctx.resolve_rel_path("/abs/path").is_err());
    }
}
