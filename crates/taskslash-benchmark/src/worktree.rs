//! The worktrees of the commits form: one fresh directory under `$TMPDIR` per call, holding a
//! detached worktree per revision, removed on drop whatever way the benchmark ends.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

/// The worktrees of one call. Dropping it removes them and their directory.
#[derive(Debug)]
pub struct Worktrees {
    /// Where git runs from: the repository the call was made in.
    repo: PathBuf,
    /// `$TMPDIR/benchmark-<id>`, until it is removed.
    dir: Option<PathBuf>,
    paths: Vec<PathBuf>,
}

impl Worktrees {
    /// Checks out each of `revs` (resolved in the repository around the current directory) in a
    /// detached worktree of its own under `$TMPDIR/benchmark-<id>`.
    pub fn add(revs: &[String], id: &str) -> Result<Self, String> {
        let here =
            env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
        let repo = PathBuf::from(
            git(&here, &["rev-parse", "--show-toplevel"])
                .map_err(|e| format!("--commits needs a git repository: {e}"))?,
        );
        let mut commits = Vec::new();
        for rev in revs {
            let commit = git(
                &repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{rev}^{{commit}}"),
                ],
            )
            .map_err(|_| format!("git knows no commit {rev}"))?;
            commits.push(commit);
        }
        let dir = env::temp_dir().join(format!("benchmark-{id}"));
        fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let mut trees = Self {
            repo,
            dir: Some(dir.clone()),
            paths: Vec::new(),
        };
        for (i, commit) in commits.iter().enumerate() {
            let path = dir.join(format!("side-{i}"));
            let target = path.to_string_lossy().into_owned();
            git(
                &trees.repo,
                &["worktree", "add", "--detach", "--quiet", &target, commit],
            )
            .map_err(|e| format!("cannot check out {} at {target}: {e}", revs[i]))?;
            trees.paths.push(path);
        }
        Ok(trees)
    }

    /// The worktree of revision `i`.
    pub fn path(&self, i: usize) -> &Path {
        &self.paths[i]
    }

    /// Removes the worktrees and their directory; the second call does nothing.
    pub fn remove(&mut self) {
        for path in self.paths.drain(..) {
            let target = path.to_string_lossy().into_owned();
            if let Err(e) = git(&self.repo, &["worktree", "remove", "--force", &target]) {
                eprintln!("taskslash benchmark: cannot remove the worktree {target}: {e}");
            }
        }
        if let Some(dir) = self.dir.take() {
            if let Err(e) = fs::remove_dir_all(&dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("taskslash benchmark: cannot remove {}: {e}", dir.display());
            }
            // A worktree whose directory went some other way leaves its record behind.
            let _ = git(&self.repo, &["worktree", "prune"]);
        }
    }
}

impl Drop for Worktrees {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Runs git in `dir` and returns its stdout, trimmed, or its stderr when it fails.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}
