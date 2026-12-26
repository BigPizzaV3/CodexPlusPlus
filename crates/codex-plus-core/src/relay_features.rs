use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

fn path() -> PathBuf {
    crate::paths::default_app_state_dir().join("relay-features.json")
}

fn load(path: &Path) -> anyhow::Result<BTreeMap<String, BTreeMap<String, bool>>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).context("relay-features.json 读取失败"),
    };
    serde_json::from_str(&text).context("relay-features.json 解析失败")
}

pub fn stabilize_prompt_prefix(profile_id: &str) -> bool {
    read_stabilize_prompt_prefix(profile_id).unwrap_or(false)
}

pub fn read_stabilize_prompt_prefix(profile_id: &str) -> anyhow::Result<bool> {
    Ok(load(&path())?
        .get(profile_id)
        .and_then(|flags| flags.get("stabilizePromptPrefix").copied())
        .unwrap_or(false))
}

pub fn snapshot_instance_features(profile_id: &str, worker_state: &Path) -> anyhow::Result<()> {
    snapshot_instance_features_at(&path(), profile_id, worker_state)
}

fn snapshot_instance_features_at(source: &Path, profile_id: &str, worker_state: &Path) -> anyhow::Result<()> {
    let mut features = load(source)?;
    features.retain(|id, _| id == profile_id);
    crate::settings::atomic_write(
        &worker_state.join("relay-features.json"),
        &serde_json::to_vec_pretty(&features)?,
    )
}

pub fn set_stabilize_prompt_prefix(profile_id: &str, enabled: bool) -> anyhow::Result<()> {
    set_stabilize_prompt_prefix_at(&path(), profile_id, enabled)
}

fn set_stabilize_prompt_prefix_at(path: &Path, profile_id: &str, enabled: bool) -> anyhow::Result<()> {
    let profile_id = profile_id.trim();
    anyhow::ensure!(!profile_id.is_empty(), "供应商 ID 不能为空");
    let _lock = crate::settings::lock_json_file(path)?;
    let mut items = load(path)?;
    let flags = items.entry(profile_id.to_string()).or_default();
    if enabled {
        flags.insert("stabilizePromptPrefix".to_string(), true);
    } else {
        flags.remove("stabilizePromptPrefix");
        if flags.is_empty() {
            items.remove(profile_id);
        }
    }
    if items.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        crate::settings::atomic_write(path, serde_json::to_string_pretty(&items)?.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_features_follow_only_the_selected_profile_and_clear_old_values() {
        let source = tempfile::tempdir().unwrap();
        let worker = tempfile::tempdir().unwrap();
        let path = source.path().join("relay-features.json");
        let copy = worker.path().join("relay-features.json");
        set_stabilize_prompt_prefix_at(&path, "chosen", true).unwrap();
        set_stabilize_prompt_prefix_at(&path, "other", true).unwrap();
        snapshot_instance_features_at(&path, "chosen", worker.path()).unwrap();
        let selected = load(&copy).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(selected["chosen"]["stabilizePromptPrefix"]);
        set_stabilize_prompt_prefix_at(&path, "chosen", false).unwrap();
        snapshot_instance_features_at(&path, "chosen", worker.path()).unwrap();
        assert!(load(&copy).unwrap().is_empty());
        assert!(load(&path).unwrap().contains_key("other"));
    }

    #[test]
    fn unreadable_or_invalid_flags_are_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay-features.json");
        for bytes in [b"\xff".as_slice(), br#"{"other":{"flag":"invalid"}}"#, b"{"] {
            fs::write(&path, bytes).unwrap();
            assert!(load(&path).is_err());
            assert!(set_stabilize_prompt_prefix_at(&path, "new", true).is_err());
            assert!(set_stabilize_prompt_prefix_at(&path, "other", false).is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
}
