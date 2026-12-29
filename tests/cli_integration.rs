use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn rewind_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rewind"))
}

fn init_fake_git_repo(dir: &Path) {
    let git_dir = dir.join(".git");
    fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/develop\n").unwrap();
    fs::write(
        git_dir.join("refs/heads/develop"),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
    )
    .unwrap();
}

#[test]
fn end_to_end_run_log_restore_clean_flow() {
    let dir = TempDir::new().unwrap();
    init_fake_git_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "ignored.log\n").unwrap();
    fs::write(dir.path().join("src.txt"), "version 0\n").unwrap();

    // 1. Run a child process that performs two distinct edits separated past debounce window.
    let mut cmd = rewind_bin();
    cmd.current_dir(dir.path())
        .args(["run", "--debounce-ms", "150", "--"]);

    if cfg!(windows) {
        cmd.args([
            "powershell",
            "-NoProfile",
            "-Command",
            "Start-Sleep -Milliseconds 120; Set-Content -Path 'src.txt' -Value 'version 1'; Start-Sleep -Milliseconds 350; Set-Content -Path 'src.txt' -Value 'version 2 broken'; Set-Content -Path 'extra.txt' -Value 'temp'; Set-Content -Path 'ignored.log' -Value 'keep me'",
        ]);
    } else {
        cmd.args([
            "sh",
            "-c",
            "sleep 0.12 && printf 'version 1\n' > src.txt && sleep 0.35 && printf 'version 2 broken\n' > src.txt && printf 'temp\n' > extra.txt && printf 'keep me\n' > ignored.log",
        ]);
    }

    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "rewind run failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[rewind] recorded "),
        "missing exit summary: {stderr}"
    );
    assert!(
        stderr.contains("Run 'rewind' to scrub timeline."),
        "missing scrub hint: {stderr}"
    );

    // Verify store lives inside `.git/rewind` and NOT `.rewind` (zero git pollution).
    assert!(dir.path().join(".git/rewind/steps").is_dir());
    assert!(!dir.path().join(".rewind").exists());

    // 2. Inspect timeline via `rewind log --json`.
    let log_out = rewind_bin()
        .current_dir(dir.path())
        .args(["log", "--json"])
        .output()
        .unwrap();
    assert!(log_out.status.success());
    let parsed: Vec<Value> = serde_json::from_slice(&log_out.stdout).unwrap();
    assert!(
        parsed.len() >= 3,
        "expected baseline + at least 2 edit steps, got {}",
        parsed.len()
    );
    assert_eq!(parsed[0]["git_branch"], "develop");

    // 3. Restore to baseline #0 using `--yes`.
    let restore_out = rewind_bin()
        .current_dir(dir.path())
        .args(["restore", "#0", "--yes"])
        .output()
        .unwrap();
    assert!(
        restore_out.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    let restore_stdout = String::from_utf8_lossy(&restore_out.stdout);
    assert!(restore_stdout.contains("saved safety snapshot"));
    assert_eq!(
        fs::read_to_string(dir.path().join("src.txt")).unwrap(),
        "version 0\n"
    );
    assert!(!dir.path().join("extra.txt").exists());
    // Gitignored file MUST survive full restore!
    assert!(dir.path().join("ignored.log").exists());

    // 4. Verify `pre-rewind` safety snapshot exists and can undo the rewind!
    let log_after = rewind_bin()
        .current_dir(dir.path())
        .args(["log", "--limit", "1", "--json"])
        .output()
        .unwrap();
    let latest: Vec<Value> = serde_json::from_slice(&log_after.stdout).unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0]["label"], "pre-rewind");
    let pre_rewind_id = latest[0]["id"].as_u64().unwrap();

    // Restore single file `extra.txt` from the pre-rewind backup!
    let single_restore = rewind_bin()
        .current_dir(dir.path())
        .args([
            "restore",
            &pre_rewind_id.to_string(),
            "--file",
            "extra.txt",
            "--yes",
        ])
        .output()
        .unwrap();
    assert!(single_restore.status.success());
    assert!(dir.path().join("extra.txt").exists());
    // `src.txt` remains at step #0 because only `extra.txt` was restored.
    assert_eq!(
        fs::read_to_string(dir.path().join("src.txt")).unwrap(),
        "version 0\n"
    );

    // 5. Prune timeline with `rewind clean --keep 2` and then `--all`.
    let clean_keep = rewind_bin()
        .current_dir(dir.path())
        .args(["clean", "--keep", "2"])
        .output()
        .unwrap();
    assert!(clean_keep.status.success());
    let log_kept = rewind_bin()
        .current_dir(dir.path())
        .args(["log", "--json"])
        .output()
        .unwrap();
    let kept: Vec<Value> = serde_json::from_slice(&log_kept.stdout).unwrap();
    assert_eq!(kept.len(), 2);

    let clean_all = rewind_bin()
        .current_dir(dir.path())
        .args(["clean", "--all"])
        .output()
        .unwrap();
    assert!(clean_all.status.success());
    let log_empty = rewind_bin()
        .current_dir(dir.path())
        .args(["log", "--json"])
        .output()
        .unwrap();
    let empty: Vec<Value> = serde_json::from_slice(&log_empty.stdout).unwrap();
    assert!(empty.is_empty());
}

#[test]
fn run_propagates_nonzero_exit_code() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("hello.txt"), "hi\n").unwrap();

    let mut cmd = rewind_bin();
    cmd.current_dir(dir.path()).args(["run", "--"]);
    if cfg!(windows) {
        cmd.args(["cmd.exe", "/C", "exit 42"]);
    } else {
        cmd.args(["sh", "-c", "exit 42"]);
    }

    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(42));
}
