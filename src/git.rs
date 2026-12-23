use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

pub const DEFAULT_SECRET_DENYLIST: &[&str] = &[
    ".env*",
    "*.pem",
    "*.key",
    "id_rsa*",
    "*credentials*",
    "*.p12",
    "*.pfx",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointCommitResult {
    pub commit_sha: Option<String>,
    pub touched_files: Vec<String>,
    pub excluded_secrets: Vec<String>,
}

fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<u8> = pattern.to_ascii_lowercase().into_bytes();
    let t: Vec<u8> = text.to_ascii_lowercase().into_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }

    pi == p.len()
}

/// Returns `true` if `path` (either its full normalized path or its filename)
/// matches any `*`-glob pattern in `patterns` (case-insensitive).
pub fn matches_secret_denylist(path: &str, patterns: &[String]) -> bool {
    let normalized = path.replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);

    patterns.iter().any(|pat| {
        let pat = pat.trim();
        if pat.is_empty() {
            return false;
        }
        glob_match_ci(pat, &normalized) || glob_match_ci(pat, file_name)
    })
}

/// Pure-Rust FIPS 180-4 SHA-256 streaming hasher (zero external crates).
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_bits: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            let take = need.min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];

            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_bits;
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer.fill(0);
            self.buffer_len = 0;
        } else {
            self.buffer[self.buffer_len..56].fill(0);
        }

        self.buffer[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buffer;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Computes the lowercase hexadecimal SHA-256 digest of a file on disk.
pub fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for SHA-256 hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read {} for SHA-256 hashing", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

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

/// Returns `git diff --shortstat` output if non-empty, or `None` otherwise.
pub async fn diff_shortstat(repo: &Path) -> Option<String> {
    let out = run_git(repo, &["diff", "--shortstat"]).await.ok()?;
    if !out.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Stages all changes, unstages any path matching `denylist`, commits the remaining
/// staged files (if any), and returns the resulting commit SHA, committed file paths,
/// and excluded secret paths. Never aborts the save if a secret is excluded.
pub async fn commit_checkpoint_with_denylist(
    repo: &Path,
    message: &str,
    denylist: &[String],
) -> Result<CheckpointCommitResult> {
    let add = run_git(repo, &["add", "-A"]).await?;
    if !add.status.success() {
        bail!(
            "git add -A failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        );
    }

    let staged_out = run_git(repo, &["diff", "--cached", "--name-only"]).await?;
    if !staged_out.status.success() {
        bail!(
            "git diff --cached --name-only failed: {}",
            String::from_utf8_lossy(&staged_out.stderr).trim()
        );
    }

    let staged_files: Vec<String> = String::from_utf8_lossy(&staged_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    let mut excluded_secrets = Vec::new();
    let mut touched_files = Vec::new();

    for path in staged_files {
        if matches_secret_denylist(&path, denylist) {
            let reset = run_git(repo, &["reset", "HEAD", "--", &path]).await?;
            if !reset.status.success() {
                // Unborn HEAD has no `HEAD` ref; fall back to `git rm --cached`.
                let _ = run_git(repo, &["rm", "--cached", "--quiet", "--", &path]).await;
            }
            excluded_secrets.push(path);
        } else {
            touched_files.push(path);
        }
    }

    let diff_quiet = run_git(repo, &["diff", "--cached", "--quiet"]).await?;
    if diff_quiet.status.success() {
        return Ok(CheckpointCommitResult {
            commit_sha: head_sha(repo).await?,
            touched_files,
            excluded_secrets,
        });
    }

    let commit = run_git(repo, &["commit", "-m", message]).await?;
    if !commit.status.success() {
        bail!(
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        );
    }

    Ok(CheckpointCommitResult {
        commit_sha: head_sha(repo).await?,
        touched_files,
        excluded_secrets,
    })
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

    #[test]
    fn matches_secret_denylist_handles_filenames_paths_and_case() {
        let patterns: Vec<String> = DEFAULT_SECRET_DENYLIST
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        assert!(matches_secret_denylist(".env", &patterns));
        assert!(matches_secret_denylist(".env.local", &patterns));
        assert!(matches_secret_denylist("config/.ENV.production", &patterns));
        assert!(matches_secret_denylist("certs/server.PEM", &patterns));
        assert!(matches_secret_denylist("keys/id_rsa.pub", &patterns));
        assert!(matches_secret_denylist("gcp_Credentials.json", &patterns));
        assert!(matches_secret_denylist("store/cert.p12", &patterns));
        assert!(matches_secret_denylist("store/cert.pfx", &patterns));

        assert!(!matches_secret_denylist("src/main.rs", &patterns));
        assert!(!matches_secret_denylist("README.md", &patterns));
    }

    #[test]
    fn sha256_file_hex_matches_fips_180_4_vectors() {
        let tmp = TempDir::new().unwrap();

        let empty = tmp.path().join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            sha256_file_hex(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        let abc = tmp.path().join("abc.txt");
        std::fs::write(&abc, b"abc").unwrap();
        assert_eq!(
            sha256_file_hex(&abc).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn commit_checkpoint_with_denylist_excludes_env_and_commits_code() {
        let tmp = TempDir::new().unwrap();
        assert!(
            run_git(tmp.path(), &["init", "-b", "main"])
                .await
                .unwrap()
                .status
                .success()
        );
        assert!(
            run_git(tmp.path(), &["config", "user.email", "test@example.com"])
                .await
                .unwrap()
                .status
                .success()
        );
        assert!(
            run_git(tmp.path(), &["config", "user.name", "Test User"])
                .await
                .unwrap()
                .status
                .success()
        );

        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(tmp.path().join(".env"), "SECRET_KEY=hunter2\n").unwrap();

        let denylist: Vec<String> = DEFAULT_SECRET_DENYLIST
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        let result = commit_checkpoint_with_denylist(tmp.path(), "wip: checkpoint", &denylist)
            .await
            .unwrap();

        assert!(result.commit_sha.is_some());
        assert_eq!(result.touched_files, vec!["src/main.rs".to_string()]);
        assert_eq!(result.excluded_secrets, vec![".env".to_string()]);

        // Verify .env is NOT in the committed tree, while src/main.rs IS.
        let committed = run_git(tmp.path(), &["ls-tree", "-r", "--name-only", "HEAD"])
            .await
            .unwrap();
        assert!(committed.status.success());
        let tree_files: Vec<&str> = std::str::from_utf8(&committed.stdout)
            .unwrap()
            .lines()
            .collect();
        assert!(tree_files.contains(&"src/main.rs"));
        assert!(!tree_files.contains(&".env"));
    }
}
