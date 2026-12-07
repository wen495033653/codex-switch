use crate::paths::{codex_dir, codex_state_db_path};
use std::path::{Path, PathBuf};

pub(super) const GLOBAL_STATE_FILE_NAME: &str = ".codex-global-state.json";
pub(super) const GLOBAL_STATE_SQLITE_FILE_NAME: &str = ".codex-global-state.sqlite";

pub(super) fn state_db_path() -> Result<PathBuf, String> {
    codex_state_db_path()
}

pub(super) fn resolve_global_state_path_for_root(root: &Path) -> PathBuf {
    let sqlite_path = root.join(GLOBAL_STATE_SQLITE_FILE_NAME);
    if sqlite_path.exists() {
        sqlite_path
    } else {
        root.join(GLOBAL_STATE_FILE_NAME)
    }
}

pub(super) fn global_state_path() -> Result<PathBuf, String> {
    Ok(resolve_global_state_path_for_root(&codex_dir()?))
}

pub(super) fn provider_log_value(provider: &str) -> String {
    let provider = provider.trim();
    if provider.is_empty() {
        "(未设置)".to_string()
    } else {
        provider.to_string()
    }
}
