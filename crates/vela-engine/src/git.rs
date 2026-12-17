//! Read-only Git status and diff for the active workspace.
//!
//! Commands run directly (`git` with `-C`, never through a shell), paths are
//! validated as workspace-relative, and output is bounded. Mutating Git
//! operations remain out of scope until they can reuse Vela's recovery and
//! confirmation policies.

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::files::{self, FileError};

pub const MAX_GIT_OUTPUT: usize = 2 * 1024 * 1024;
const BASELINE_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const BASELINE_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_GIT_STDERR: usize = 2_000;

/// Baseline reads may run for paths outside a repository. They never invoke a
/// shell or fetch missing objects, and both output and process lifetime are
/// bounded. `HEAD:./` keeps nested-workspace paths relative to the Git cwd.
pub(crate) fn head_file(root: &Path, rel: &str) -> Option<String> {
    if !files::is_safe_rel(rel) || rel.is_empty() {
        return None;
    }
    String::from_utf8(baseline_git(root, &["show", &format!("HEAD:./{rel}")])?).ok()
}

pub(crate) fn is_worktree(root: &Path) -> bool {
    baseline_git(root, &["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|output| output.starts_with(b"true"))
}

struct BoundedGit {
    success: bool,
    stdout: Option<Vec<u8>>,
    stderr: Vec<u8>,
    timed_out: bool,
}

fn run_git_bounded(
    root: &Path,
    arguments: &[&str],
    quotepath: bool,
    stdout_limit: usize,
    timeout: Duration,
) -> std::io::Result<BoundedGit> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root);
    if quotepath {
        command.args(["-c", "core.quotepath=false"]);
    }
    command
        .args(arguments)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_reader = std::thread::Builder::new()
        .name("vela-git-stdout".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = match stdout {
                Some(pipe) => pipe
                    .take(stdout_limit as u64 + 1)
                    .read_to_end(&mut bytes)
                    .ok()
                    .filter(|_| bytes.len() <= stdout_limit)
                    .map(|_| bytes),
                None => None,
            };
            let _ = stdout_tx.send(result);
        });
    let (stderr_tx, stderr_rx) = mpsc::channel();
    let stderr_reader = std::thread::Builder::new()
        .name("vela-git-stderr".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = stderr {
                let _ = pipe
                    .take(MAX_GIT_STDERR as u64 + 1)
                    .read_to_end(&mut bytes);
                if bytes.len() > MAX_GIT_STDERR {
                    bytes.truncate(MAX_GIT_STDERR);
                }
            }
            let _ = stderr_tx.send(bytes);
        });
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None)
                if Instant::now() < deadline
                    && stdout_reader.is_ok()
                    && stderr_reader.is_ok() =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            _ => {
                timed_out = true;
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let stdout = stdout_rx
        .recv_timeout(Duration::from_millis(250))
        .ok()
        .flatten();
    let stderr = stderr_rx
        .recv_timeout(Duration::from_millis(250))
        .ok()
        .unwrap_or_default();
    Ok(BoundedGit {
        success,
        stdout,
        stderr,
        timed_out,
    })
}

fn baseline_git(root: &Path, arguments: &[&str]) -> Option<Vec<u8>> {
    let output = run_git_bounded(
        root,
        arguments,
        false,
        BASELINE_OUTPUT_LIMIT,
        BASELINE_TIMEOUT,
    )
    .ok()?;
    if output.timed_out || !output.success {
        return None;
    }
    output.stdout
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GitEntry {
    pub path: String,
    pub code: String,
    pub label: String,
    pub staged: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("{0}")]
    Invalid(String),
    #[error("git is unavailable: {0}")]
    Unavailable(String),
    #[error("git command failed: {0}")]
    Command(String),
    #[error(transparent)]
    File(#[from] FileError),
}

pub type Result<T> = std::result::Result<T, GitError>;

struct GitOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn git(root: &Path, arguments: &[&str]) -> std::result::Result<GitOutput, GitError> {
    let output = run_git_bounded(root, arguments, true, MAX_GIT_OUTPUT, GIT_TIMEOUT)
        .map_err(|error| GitError::Unavailable(error.to_string()))?;
    if output.timed_out {
        return Err(GitError::Command("git command timed out".into()));
    }
    let Some(stdout) = output.stdout else {
        return Err(GitError::Invalid("git output is too large".into()));
    };
    Ok(GitOutput {
        success: output.success,
        stdout,
        stderr: output.stderr,
    })
}

pub fn status(root: &Path, rel: &str) -> Result<Vec<GitEntry>> {
    if !rel.is_empty() && !files::is_safe_rel(rel) {
        return Err(GitError::Invalid("invalid workspace path".into()));
    }
    let output = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !output.success {
        return Err(GitError::Command(
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(2_000)
                .collect(),
        ));
    }
    let mut parts = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty());
    let mut entries = Vec::new();
    while let Some(record) = parts.next() {
        if record.len() < 4 {
            continue;
        }
        let code = String::from_utf8_lossy(&record[..2]).to_string();
        let path = String::from_utf8_lossy(&record[3..]).to_string();
        // Rename/copy records are followed by the original path; keep the new
        // path and consume the source.
        if code.contains('R') || code.contains('C') {
            let _ = parts.next();
        }
        if !files::is_safe_rel(&path) {
            continue;
        }
        if !rel.is_empty() && !path.starts_with(rel.trim_end_matches('/')) {
            continue;
        }
        let staged = !code.starts_with(' ') && !code.starts_with('?');
        let label = match code.as_str() {
            "??" => "untracked",
            "!!" => "ignored",
            "MM" | " M" | "AM" => "modified",
            "M " => "staged",
            "A " => "added",
            " D" | "D " => "deleted",
            "R " | " R" | "RM" => "renamed",
            _ => "changed",
        };
        entries.push(GitEntry {
            path,
            code,
            label: label.into(),
            staged,
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

pub fn diff(root: &Path, rel: &str) -> Result<String> {
    if !files::is_safe_rel(rel) || rel.is_empty() {
        return Err(GitError::Invalid("invalid workspace path".into()));
    }
    let entries = status(root, rel)?;
    let untracked = entries
        .iter()
        .any(|entry| entry.code == "??" && entry.path == rel);
    if untracked {
        let content = files::read_file(root, rel)?;
        let mut out = format!(
            "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{} @@\n",
            content.lines().count()
        );
        for line in content.lines() {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        return Ok(out);
    }
    let mut output = git(
        root,
        &["diff", "--no-color", "--unified=3", "HEAD", "--", rel],
    )?;
    if !output.success || output.stdout.is_empty() {
        output = git(root, &["diff", "--no-color", "--unified=3", "--", rel])?;
    }
    if !output.success {
        return Err(GitError::Command(
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(2_000)
                .collect(),
        ));
    }
    if output.stdout.is_empty() {
        output = git(
            root,
            &["diff", "--cached", "--no-color", "--unified=3", "--", rel],
        )?;
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The paths and revision belong to one refresh. Read blobs only for
/// visible files and pin their base even if HEAD moves during a diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

pub struct ReviewIndex {
    pub head: Option<String>,
    pub paths: std::collections::BTreeMap<String, ChangeKind>,
}

pub fn review_index(root: &Path) -> Result<Option<ReviewIndex>> {
    if !is_worktree(root) {
        return Ok(None);
    }
    let head = baseline_git(root, &["rev-parse", "--verify", "HEAD^{commit}"])
        .and_then(|data| String::from_utf8(data).ok())
        .map(|hash| hash.trim().to_owned());
    let mut paths = std::collections::BTreeMap::new();
    let read = |args: &[&str]| {
        baseline_git(root, args).ok_or_else(|| GitError::Command("Cannot list workspace changes".into()))
    };
    if let Some(base) = head.as_deref() {
        let records = read(&["diff", "--no-ext-diff", "--no-textconv", "--no-renames",
            "--relative", "--name-status", "-z", base, "--", "."])?;
        let mut parts = records.split(|b| *b == 0);
        while let (Some(code), Some(raw)) = (parts.next(), parts.next()) {
            let Ok(path) = std::str::from_utf8(raw) else { continue; };
            if path.is_empty() || !files::is_safe_rel(path) { continue; }
            let kind = match code {
                b"A" => ChangeKind::Added,
                b"D" => ChangeKind::Deleted,
                _ => ChangeKind::Modified,
            };
            paths.insert(path.to_owned(), kind);
        }
    }
    let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard"];
    if head.is_none() {
        args.push("--cached");
    }
    args.extend(["--", "."]);
    for raw in read(&args)?.split(|b| *b == 0) {
        let Ok(path) = std::str::from_utf8(raw) else { continue; };
        if path.is_empty() || !files::is_safe_rel(path) || (head.is_none() && !root.join(path).exists()) {
            continue;
        }
        // A staged deletion can be followed by recreating the same path.
        paths.entry(path.to_owned()).and_modify(|kind| *kind = ChangeKind::Modified)
            .or_insert(ChangeKind::Added);
    }
    Ok(Some(ReviewIndex { head, paths }))
}

pub fn review_text(root: &Path, head: Option<&str>, rel: &str, kind: ChangeKind) -> Option<(String, String)> {
    if !files::is_safe_rel(rel) || rel.is_empty() { return None; }
    let before = if kind == ChangeKind::Added {
        String::new()
    } else {
        let hash = head?;
        if hash.is_empty() || !hash.bytes().all(|c| c.is_ascii_hexdigit()) { return None; }
        let data = baseline_git(root, &["cat-file", "blob", &format!("{hash}:./{rel}")])?;
        if data.len() > MAX_GIT_OUTPUT || data.contains(&0) { return None; }
        String::from_utf8(data).ok()?
    };
    let after = if kind == ChangeKind::Deleted {
        String::new()
    } else {
        use std::io::Read;
        let path = files::confine(root, rel).ok()?;
        if !path.is_file() { return None; }
        let mut data = Vec::new();
        std::fs::File::open(path).ok()?.take(MAX_GIT_OUTPUT as u64 + 1).read_to_end(&mut data).ok()?;
        if data.len() > MAX_GIT_OUTPUT || data.contains(&0) { return None; }
        String::from_utf8(data).ok()?
    };
    Some((before, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(temp.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(temp.path().join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(temp.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(temp.path().join("new.txt"), "hello\n").unwrap();
        temp
    }

    #[test]
    fn review_includes_existing_staged_unstaged_and_nested_changes() {
        let temp = repo();
        let root = temp.path();
        let run = |args: &[&str]| assert!(Command::new("git").current_dir(root).args(args).status().unwrap().success());
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/file name"), "initial").unwrap();
        run(&["add", "src"]);
        run(&["commit", "-qm", "nested"]);
        std::fs::write(root.join("src/file name"), "next").unwrap();
        run(&["add", "src"]);
        std::fs::write(root.join("src/file name"), "final").unwrap();
        let nested = root.join("src");
        let index = review_index(&nested).unwrap().unwrap();
        assert_eq!(index.paths.len(), 1);
        assert_eq!(review_text(&nested, index.head.as_deref(), "file name", index.paths["file name"]),
            Some(("initial".into(), "final".into())));
        std::fs::remove_file(root.join("a.txt")).unwrap();
        let index = review_index(root).unwrap().unwrap();
        assert_eq!(index.paths["a.txt"], ChangeKind::Deleted);
        assert_eq!(index.paths["new.txt"], ChangeKind::Added);
        assert_eq!(review_text(root, index.head.as_deref(), "a.txt", ChangeKind::Deleted),
            Some(("one\n".into(), String::new())));
        run(&["add", "-A"]);
        run(&["commit", "-qm", "clean"]);
        assert!(review_index(root).unwrap().unwrap().paths.is_empty());
    }

    #[test]
    fn reports_modified_and_untracked_files() {
        let temp = repo();
        let entries = status(temp.path(), "").unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "a.txt" && entry.label == "modified")
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "new.txt" && entry.code == "??")
        );
    }

    #[test]
    fn produces_tracked_and_untracked_diffs() {
        let temp = repo();
        let tracked = diff(temp.path(), "a.txt").unwrap();
        assert!(tracked.contains("+two"));
        let untracked = diff(temp.path(), "new.txt").unwrap();
        assert!(untracked.contains("new file mode"));
        assert!(untracked.contains("+hello"));
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let temp = repo();
        assert!(diff(temp.path(), "../etc/passwd").is_err());
    }

    #[test]
    fn rejects_git_output_over_the_limit() {
        let temp = repo();
        let root = temp.path();
        std::fs::write(root.join("a.txt"), "x".repeat(MAX_GIT_OUTPUT + 1024)).unwrap();
        let error = diff(root, "a.txt").unwrap_err();
        assert!(matches!(error, GitError::Invalid(_)));
    }
}
