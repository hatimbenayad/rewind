use similar::{ChangeTag, TextDiff};

/// Classification of a rendered line inside a unified diff preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Context,
    Insert,
    Delete,
    Meta,
}

/// A single rendered line in a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_lineno: Option<usize>,
    pub new_lineno: Option<usize>,
    pub content: String,
}

/// Unified diff representation for a single file.
#[derive(Debug, Clone)]
pub struct FileDiff {
    pub path: String,
    pub insertions: usize,
    pub deletions: usize,
    pub is_binary: bool,
    pub lines: Vec<DiffLine>,
}

/// Heuristically detect whether raw file bytes represent binary content
/// (contains a NUL byte in the first 8 KiB or is not valid UTF-8).
pub fn is_binary(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(8192);
    if bytes[..probe_len].contains(&0) {
        return true;
    }
    std::str::from_utf8(bytes).is_err()
}

/// Compute `(insertions, deletions)` line counts between optional old/new blobs.
/// Binary files return `(0, 0)`.
pub fn line_stats(old: Option<&[u8]>, new: Option<&[u8]>) -> (usize, usize) {
    if old.map(is_binary).unwrap_or(false) || new.map(is_binary).unwrap_or(false) {
        return (0, 0);
    }

    let old_str = old.and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
    let new_str = new.and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");

    if old_str == new_str {
        return (0, 0);
    }

    let diff = TextDiff::from_lines(old_str, new_str);
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => insertions += 1,
            ChangeTag::Delete => deletions += 1,
            ChangeTag::Equal => {}
        }
    }
    (insertions, deletions)
}

/// Generate a syntax-clean unified diff for a single file.
pub fn diff_file(
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
    context_lines: usize,
) -> FileDiff {
    let mut lines = Vec::new();

    let old_header = if old.is_some() {
        format!("--- a/{path}")
    } else {
        "--- /dev/null".to_string()
    };
    let new_header = if new.is_some() {
        format!("+++ b/{path}")
    } else {
        "+++ /dev/null".to_string()
    };

    lines.push(DiffLine {
        kind: DiffLineKind::FileHeader,
        old_lineno: None,
        new_lineno: None,
        content: old_header,
    });
    lines.push(DiffLine {
        kind: DiffLineKind::FileHeader,
        old_lineno: None,
        new_lineno: None,
        content: new_header,
    });

    // Handle binary blobs cleanly without garbled bytes.
    if old.map(is_binary).unwrap_or(false) || new.map(is_binary).unwrap_or(false) {
        let msg = match (old, new) {
            (None, Some(n)) => format!("Binary file added ({})", format_bytes(n.len() as u64)),
            (Some(o), None) => format!("Binary file deleted ({})", format_bytes(o.len() as u64)),
            (Some(o), Some(n)) => format!(
                "Binary file differs ({} -> {})",
                format_bytes(o.len() as u64),
                format_bytes(n.len() as u64)
            ),
            (None, None) => "No changes".to_string(),
        };
        lines.push(DiffLine {
            kind: DiffLineKind::Meta,
            old_lineno: None,
            new_lineno: None,
            content: msg,
        });
        return FileDiff {
            path: path.to_string(),
            insertions: 0,
            deletions: 0,
            is_binary: true,
            lines,
        };
    }

    let old_str = old.and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");
    let new_str = new.and_then(|b| std::str::from_utf8(b).ok()).unwrap_or("");

    if old_str == new_str {
        lines.push(DiffLine {
            kind: DiffLineKind::Meta,
            old_lineno: None,
            new_lineno: None,
            content: "(mode changed, content identical)".to_string(),
        });
        return FileDiff {
            path: path.to_string(),
            insertions: 0,
            deletions: 0,
            is_binary: false,
            lines,
        };
    }

    let diff = TextDiff::from_lines(old_str, new_str);
    let mut insertions = 0usize;
    let mut deletions = 0usize;

    let mut unified = diff.unified_diff();
    unified.context_radius(context_lines);

    for hunk in unified.iter_hunks() {
        let header = hunk.header().to_string();
        lines.push(DiffLine {
            kind: DiffLineKind::HunkHeader,
            old_lineno: None,
            new_lineno: None,
            content: header.trim_end_matches(&['\r', '\n'][..]).to_string(),
        });

        for change in hunk.iter_changes() {
            let kind = match change.tag() {
                ChangeTag::Equal => DiffLineKind::Context,
                ChangeTag::Insert => {
                    insertions += 1;
                    DiffLineKind::Insert
                }
                ChangeTag::Delete => {
                    deletions += 1;
                    DiffLineKind::Delete
                }
            };
            let raw = change
                .value()
                .trim_end_matches(&['\r', '\n'][..])
                .replace('\t', "    ");
            lines.push(DiffLine {
                kind,
                old_lineno: change.old_index().map(|i| i + 1),
                new_lineno: change.new_index().map(|i| i + 1),
                content: raw,
            });
        }
    }

    FileDiff {
        path: path.to_string(),
        insertions,
        deletions,
        is_binary: false,
        lines,
    }
}

/// Format a byte count into a concise human-readable string.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;

    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculates_text_line_stats_and_hunks() {
        let old = b"line 1\nline 2\nline 3\n";
        let new = b"line 1\nline 2 edited\nline 3\nline 4\n";

        let (ins, del) = line_stats(Some(old), Some(new));
        assert_eq!((ins, del), (2, 1));

        let fd = diff_file("src/demo.rs", Some(old), Some(new), 3);
        assert!(!fd.is_binary);
        assert_eq!(fd.insertions, 2);
        assert_eq!(fd.deletions, 1);
        assert!(fd
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::HunkHeader && l.content.starts_with("@@")));
        assert!(fd
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Insert && l.content == "line 2 edited"));
        assert!(fd
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Delete && l.content == "line 2"));
    }

    #[test]
    fn detects_binary_files_gracefully() {
        let old = b"\x00\x01\x02\xffbinary";
        let new = b"\x00\x01\x02\xffbinary-updated";
        assert!(is_binary(old));
        assert_eq!(line_stats(Some(old), Some(new)), (0, 0));

        let fd = diff_file("assets/logo.png", Some(old), Some(new), 3);
        assert!(fd.is_binary);
        assert!(fd
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Meta && l.content.contains("Binary file differs")));
    }

    #[test]
    fn formats_bytes_human_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1_258_291), "1.2 MB");
    }
}
