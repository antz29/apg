//! `apg session` — the hidden session-process subcommand surface.
//!
//! The one subcommand, `apg session serve --worktree <path>`, is the live
//! session process itself: [`spawn_detached`](crate::session::socket::spawn_detached)
//! launches this same binary with those exact arguments. The process is titled
//! `apg-session <project>` and then serves the worktree until its idle close.

use std::path::Path;

/// `apg session` — the argv handler for the hidden session subcommand.
///
/// Accepts only `serve --worktree <path> [--startup-lock-held]`, titles the
/// process `apg-session <project>` — `<project>` is the same project id
/// [`serve_worktree`](crate::session::server::serve_worktree) addresses the
/// session socket by (`main` on the main checkout; on a linked worktree the
/// registered project name, else the branch, else the directory name) — and
/// serves the worktree's session, telling the server whether the caller already
/// holds the startup lock. The command is hidden — it has no Commands entry in
/// `apg --help` — while the help text's Sessions prose names
/// `apg session serve --worktree <path>`.
pub fn cmd_session(args: &[String]) -> anyhow::Result<()> {
    let (worktree, startup_lock_held) = match args {
        [sub, flag, worktree] if sub == "serve" && flag == "--worktree" => {
            (worktree.as_str(), false)
        }
        [sub, flag, worktree, lock]
            if sub == "serve" && flag == "--worktree" && lock == "--startup-lock-held" =>
        {
            (worktree.as_str(), true)
        }
        _ => anyhow::bail!(
            "usage: apg session serve --worktree <path> [--startup-lock-held] (got `{}`)",
            args.join(" ")
        ),
    };
    let worktree = Path::new(worktree);

    // The project id the session socket is addressed by, derived by the shared
    // helper `serve_worktree` also uses.
    let apg_root = if worktree.join(crate::specs::TRANS).is_dir() {
        worktree.to_path_buf()
    } else {
        worktree.join(crate::specs::LAYOUT)
    };
    let identity = crate::git::repo_identity(&apg_root)?;
    let project_id = crate::session::project_id(&identity)?;

    // Title the process `apg-session <project>`: the OS comm name. Linux keeps
    // 15 bytes of comm (PR_SET_NAME); macOS keeps 63 (pthread_setname_np).
    let title = format!("apg-session {project_id}");
    let name_for = |limit: usize| {
        let mut name = String::new();
        for ch in title.chars() {
            if name.len() + ch.len_utf8() > limit {
                break;
            }
            name.push(ch);
        }
        std::ffi::CString::new(name).unwrap_or_default()
    };
    #[cfg(target_os = "linux")]
    {
        let name = name_for(15);
        // SAFETY: `name` is a live NUL-terminated C string for the call; PR_SET_NAME copies it into the kernel comm.
        unsafe {
            libc::prctl(libc::PR_SET_NAME, name.as_ptr());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let name = name_for(63);
        // SAFETY: `name` is a live NUL-terminated C string for the call.
        unsafe {
            libc::pthread_setname_np(name.as_ptr());
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = &name_for;

    crate::session::server::serve_worktree_with_lock(worktree, startup_lock_held)
}
