//! Session discovery socket addressing and the startup lock.
//!
//! The startup lock is a blocking `flock` on `<worktree>/apg/.trans/session.lock`,
//! a regular file — no `sun_path` limit applies to it. The OS releases the flock
//! when the process dies, so a leftover lock file is harmless. The lock elects
//! one spawner: concurrent first callers queue on it, and the ones that lose the
//! election wait and attach to the elected session.

use std::fs::File;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// The 16-lowercase-hex FNV-1a 64-bit digest of the canonical `main_root`
/// path — the `<root-hash>` segment of the session socket name.
///
/// The path is canonicalized first (falling back to the lexical path when
/// canonicalization fails), so two spellings of one main checkout name the
/// same socket prefix.
pub fn root_hash(main_root: &Path) -> String {
    let canonical = crate::git::state::canonical(main_root);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in canonical.to_string_lossy().as_bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The 16-lowercase-hex FNV-1a 64-bit digest of the project id (`main` for
/// the main checkout, the registered project name otherwise) — the
/// `<project-hash>` segment of the session socket name.
pub fn project_hash(project_id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in project_id.as_bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `/tmp/apg_<root-hash>_<project-hash>_` prefix shared by every session
/// socket of one main checkout and project id; callers match it to discover the
/// live `<seed>.sock` and the elected spawner sweeps stale sockets under it.
pub fn socket_prefix(main_root: &Path, project_id: &str) -> String {
    format!(
        "/tmp/apg_{}_{}_",
        root_hash(main_root),
        project_hash(project_id)
    )
}

/// The session's Unix domain socket path,
/// `/tmp/apg_<root-hash>_<project-hash>_<seed>.sock` — the shared prefix
/// followed by a four-character alphanumeric `<seed>` drawn from OS entropy at
/// session creation.
pub fn socket_path(main_root: &Path, project_id: &str) -> anyhow::Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; 4];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let seed: String = bytes
        .iter()
        .map(|byte| ALPHABET[usize::from(*byte) % ALPHABET.len()] as char)
        .collect();
    Ok(format!(
        "{}{seed}.sock",
        socket_prefix(main_root, project_id)
    ))
}

/// Discovers the live session socket for `main_root` and `project_id`: scans
/// `/tmp` entries matching the shared [`socket_prefix`] and returns the first
/// one that accepts a connection, or `None` when none is live.
pub fn discover(main_root: &Path, project_id: &str) -> Option<UnixStream> {
    let prefix = socket_prefix(main_root, project_id);
    for entry in std::fs::read_dir("/tmp").ok()? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        if let Ok(stream) = UnixStream::connect(&path) {
            return Some(stream);
        }
    }
    None
}

/// Sweeps stale session sockets under the shared [`socket_prefix`]: every
/// `/tmp` entry matching the prefix whose Unix socket refuses a connection is
/// unlinked, while a socket that accepts a connection is left live. An already
/// removed path (a concurrent sweep) is ignored.
pub fn sweep_stale(main_root: &Path, project_id: &str) {
    let prefix = socket_prefix(main_root, project_id);
    let Ok(entries) = std::fs::read_dir("/tmp") else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !path.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let Err(err) = UnixStream::connect(&path) else {
            continue;
        };
        if err.kind() != std::io::ErrorKind::ConnectionRefused {
            continue;
        }
        if let Err(err) = std::fs::remove_file(&path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "could not remove stale session socket {}: {err}",
                path.display()
            );
        }
    }
}

/// Spawns the worktree's session process — the `apg` binary's hidden
/// `apg session serve --worktree <worktree> --startup-lock-held` subcommand —
/// detached from the caller: stdin and stdout are `/dev/null`, stderr is
/// `<worktree>/.trans/session-stderr.log` (created/truncated so a child start
/// error is recorded for the caller to surface on spawn timeout) and the
/// child runs in its own process group, and the caller returns without waiting
/// for it.
///
/// The binary is `current_exe()` when its file name is `apg`; otherwise the
/// nearest existing sibling file named `apg` found by walking up the
/// ancestor directories (the `target/<profile>/deps/<harness>` →
/// `target/<profile>/apg` layout a test harness sees). No `apg` found is an
/// error naming the search origin, never a spawn of a non-`apg` binary.
///
/// `_lock` is the held [`StartupLock`]: passing it makes the spawn happen only
/// under the caller's startup-lock critical section, so concurrent first
/// callers elect one spawner and the others discover the elected session. The
/// trailing `--startup-lock-held` tells the child the spawner holds the
/// startup lock, so the child skips re-acquiring it.
pub fn spawn_detached(_lock: &StartupLock, worktree: &Path) -> anyhow::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use anyhow::Context as _;

    let exe = std::env::current_exe().context("resolve apg binary path for session spawn")?;
    let binary = if exe.file_name().is_some_and(|name| name == "apg") {
        exe
    } else {
        let mut dir = exe.parent();
        let mut found = None;
        while let Some(d) = dir {
            let candidate = d.join("apg");
            if candidate.is_file() {
                found = Some(candidate);
                break;
            }
            dir = d.parent();
        }
        found.ok_or_else(|| {
            anyhow::anyhow!(
                "could not locate the `apg` binary for session spawn: {} is not named `apg` and no sibling `apg` exists in its ancestor directories — run `cargo build` first",
                exe.display()
            )
        })?
    };
    let stderr_path = worktree
        .join(crate::specs::TRANS)
        .join("session-stderr.log");
    let stderr = File::create(&stderr_path)
        .with_context(|| format!("create session stderr log {}", stderr_path.display()))?;
    Command::new(binary)
        .args(["session", "serve", "--worktree"])
        .arg(worktree)
        .arg("--startup-lock-held")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn()
        .with_context(|| format!("spawn session process for {}", worktree.display()))?;
    Ok(())
}

/// A held startup lock: the blocking exclusive `flock` on the worktree's
/// `apg/.trans/session.lock` that elects one session spawner.
///
/// The held [`File`] is the flock's open file description; dropping the guard
/// releases the flock explicitly and closes it.
#[must_use = "dropping the guard immediately releases the startup lock"]
pub struct StartupLock {
    file: File,
}

impl Drop for StartupLock {
    fn drop(&mut self) {
        // SAFETY: `self.file` is a live file whose fd is valid for the call, and
        // the flock unlocked here was acquired in `StartupLock::acquire`.
        unsafe {
            libc::flock(
                std::os::unix::io::AsRawFd::as_raw_fd(&self.file),
                libc::LOCK_UN,
            );
        }
    }
}

impl StartupLock {
    /// Acquires the exclusive startup lock for the layout root `apg_root`
    /// (`<apg_root>/.trans/session.lock`), **blocking** until every other holder
    /// has released it so a concurrent caller queues instead of failing.
    ///
    /// The lock file is a regular file and is not unlinked on release: the OS
    /// releases the flock on process death, so a leftover lock file is harmless.
    pub fn acquire(apg_root: &Path) -> anyhow::Result<StartupLock> {
        let dir = apg_root.join(".trans");
        std::fs::create_dir_all(&dir)?;
        let lock_path = dir.join("session.lock");
        let file = File::create(&lock_path)?;
        #[cfg(unix)]
        {
            // SAFETY: `file` is a just-created live file whose fd is valid for the call and kept
            // in the returned guard for its lifetime.
            let rc =
                unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
            if rc != 0 {
                anyhow::bail!("could not acquire session lock {}", lock_path.display());
            }
        }
        Ok(StartupLock { file })
    }
}
