use std::path::Path;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

pub fn sanitize_slug(input: &str) -> String {
    let mut slug: String = input
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

async fn run_git(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .await
        .with_context(|| format!("failed to run git {:?} in {}", args, repo.display()))
}

pub async fn is_git_repo(repo: &Path) -> bool {
    run_git(repo, &["rev-parse", "--is-inside-work-tree"])
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub async fn current_branch(repo: &Path) -> Result<String> {
    let out = run_git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    if out.status.success() {
        let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !branch.is_empty() {
            return Ok(branch);
        }
    }

    let sym = run_git(repo, &["symbolic-ref", "--short", "HEAD"]).await?;
    if sym.status.success() {
        let branch = String::from_utf8_lossy(&sym.stdout).trim().to_string();
        if !branch.is_empty() {
            return Ok(branch);
        }
    }

    let sym_err = String::from_utf8_lossy(&sym.stderr);
    let rev_err = String::from_utf8_lossy(&out.stderr);
    let err_msg = if !sym_err.trim().is_empty() {
        sym_err.trim()
    } else {
        rev_err.trim()
    };
    bail!("git rev-parse / symbolic-ref HEAD failed: {err_msg}");
}

pub async fn head_sha(repo: &Path) -> Result<Option<String>> {
    let out = run_git(repo, &["rev-parse", "--short", "HEAD"]).await?;
    if !out.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        Ok(None)
    } else {
        Ok(Some(sha))
    }
}

/// Ensures work does not happen directly on `main` or `master` unless `allow_main` is set.
/// Creates or switches to `wip/quotanap-<task_id>` if currently on a protected branch.
pub async fn ensure_safe_branch(repo: &Path, task_id: &str, allow_main: bool) -> Result<String> {
    let branch = current_branch(repo).await?;
    if allow_main || (branch != "main" && branch != "master") {
        return Ok(branch);
    }

    let wip_branch = format!("wip/quotanap-{}", sanitize_slug(task_id));
    let exists = run_git(repo, &["rev-parse", "--verify", &wip_branch])
        .await?
        .status
        .success();

    let checkout = if exists {
        run_git(repo, &["checkout", &wip_branch]).await?
    } else {
        run_git(repo, &["checkout", "-b", &wip_branch]).await?
    };

    if !checkout.status.success() {
        bail!(
            "failed to switch to branch {wip_branch}: {}",
            String::from_utf8_lossy(&checkout.stderr).trim()
        );
    }

    Ok(wip_branch)
}

/// Stages all changes and creates a WIP checkpoint commit if anything changed.
/// Returns the resulting short HEAD SHA (even if there were no new changes).
pub async fn commit_checkpoint(repo: &Path, message: &str) -> Result<Option<String>> {
    let add = run_git(repo, &["add", "-A"]).await?;
    if !add.status.success() {
        bail!(
            "git add -A failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        );
    }

    let diff_quiet = run_git(repo, &["diff", "--cached", "--quiet"]).await?;
    if diff_quiet.status.success() {
        return head_sha(repo).await;
    }

    let commit = run_git(repo, &["commit", "-m", message]).await?;
    if !commit.status.success() {
        bail!(
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        );
    }

    head_sha(repo).await
}

/// Stashes tracked and untracked changes on emergency circuit trip.
/// Returns `Some(stash_ref)` if a stash was created, or `None` if tree was clean.
pub async fn emergency_stash(repo: &Path, label: &str) -> Result<Option<String>> {
    let status = run_git(repo, &["status", "--porcelain"]).await?;
    if !status.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        );
    }
    if status.stdout.is_empty() {
        return Ok(None);
    }

    let stash = run_git(repo, &["stash", "push", "-u", "-m", label]).await?;
    if !stash.status.success() {
        bail!(
            "git stash push failed: {}",
            String::from_utf8_lossy(&stash.stderr).trim()
        );
    }

    let list = run_git(repo, &["stash", "list", "-n", "1", "--format=%gd:%h"]).await?;
    if list.status.success() {
        let entry = String::from_utf8_lossy(&list.stdout).trim().to_string();
        if !entry.is_empty() {
            return Ok(Some(entry));
        }
    }
    Ok(Some("stash@{0}".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn current_branch_handles_unborn_head_and_non_repo() {
        let tmp = TempDir::new().unwrap();
        assert!(current_branch(tmp.path()).await.is_err());

        let init = run_git(tmp.path(), &["init", "-b", "main"]).await.unwrap();
        assert!(init.status.success());

        let branch = current_branch(tmp.path()).await.unwrap();
        assert_eq!(branch, "main");
    }
}
