//! 管理会话数据库登记的文件归属。分片定位和历史解析由 core 共享。
pub(crate) use codex_plus_core::rollout_history::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) fn home_for_db(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if parent
        .file_name()
        .is_some_and(|name| name == "sqlite" || name == "db")
    {
        parent.parent().unwrap_or(parent).to_owned()
    } else {
        parent.to_owned()
    }
}

pub(crate) fn recorded_owners(home: &Path) -> anyhow::Result<HashMap<PathBuf, RolloutOwner>> {
    recorded_owners_in(
        home,
        codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(home),
    )
}
