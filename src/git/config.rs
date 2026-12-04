//! Repo-local git config writes for registration that must stay additive.
//!
//! `apg init` and `apg project start` register the durable-spec merge driver by
//! setting `merge.<driver>.driver` in the repository's own config. A second run
//! must never overwrite a value the user has since changed, so the write goes
//! through [`ensure_repo_config_value`], which writes only a missing key. The
//! git CLI is never shelled out to — all of it is git2.

/// Set `key` to `value` in `repo`'s config, but only when the key is absent; an
/// existing value — in the repository config or inherited from a higher-level
/// one — is left untouched.
///
/// Returns `Ok(true)` when the value was written, `Ok(false)` when the key was
/// already present, so the caller can tell whether it changed anything.
pub fn ensure_repo_config_value(
    repo: &git2::Repository,
    key: &str,
    value: &str,
) -> anyhow::Result<bool> {
    let mut config = repo.config()?;
    match config.get_string(key) {
        Ok(_) => return Ok(false),
        Err(e) if e.code() == git2::ErrorCode::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    config.set_str(key, value)?;
    Ok(true)
}
