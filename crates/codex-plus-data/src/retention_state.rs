use crate::backup::{private_atomic_write, private_directory};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub const RETENTION_STATE_VERSION: u32 = 1;
pub const MAX_RETENTION_RECORDS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RetentionRecordStatus {
    Pending,
    Deleted,
    Partial,
    Restored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SweepStatus {
    Disabled,
    Completed,
    Deferred,
    Partial,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UndoStatus {
    Available,
    Missing,
    Corrupt,
    Conflict,
    Partial,
    AlreadyRestored,
    Unverified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionRecord {
    pub operation_id: String,
    pub thread_id: String,
    pub group_key: String,
    pub created_at_ms: i64,
    pub tokens: Vec<String>,
    pub status: RetentionRecordStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepSummary {
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub status: SweepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_reason: Option<String>,
    pub scanned: u64,
    pub eligible: u64,
    pub deleted: u64,
    pub skipped: BTreeMap<String, u64>,
    pub failed: u64,
    pub backup_bytes: u64,
    pub operation_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RetentionState {
    pub version: u32,
    pub home_fingerprint: String,
    pub records: Vec<RetentionRecord>,
    pub protected_until_ms: BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pending_restore_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sweep: Option<SweepSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoPartInspection {
    pub token: String,
    pub db_path: Option<String>,
    pub status: UndoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UndoInspection {
    pub operation_id: String,
    pub thread_id: String,
    pub status: UndoStatus,
    pub parts: Vec<UndoPartInspection>,
    pub can_undo: bool,
}

#[derive(Debug, Clone)]
pub struct RetentionStateStore {
    path: PathBuf,
    home_fingerprint: String,
}

impl RetentionStateStore {
    pub fn for_codex_home(codex_home: &Path) -> anyhow::Result<Self> {
        Self::in_backup_dir(
            &codex_plus_core::paths::default_app_state_dir().join("backups"),
            codex_home,
        )
    }

    pub fn new(path: impl Into<PathBuf>, codex_home: &Path) -> anyhow::Result<Self> {
        let path = path.into();
        ensure!(
            path.is_absolute()
                && path.file_name().is_some()
                && path.file_name() != Some(std::ffi::OsStr::new("session-retention.lock"))
                && !path.components().any(|c| c == Component::ParentDir),
            "invalid retention state path"
        );
        Ok(Self {
            path,
            home_fingerprint: home_fingerprint(codex_home)?,
        })
    }

    pub fn in_backup_dir(root: &Path, codex_home: &Path) -> anyhow::Result<Self> {
        let root = std::path::absolute(root)?;
        let fingerprint = home_fingerprint(codex_home)?;
        let mut path = root.join(format!("session-retention-{fingerprint}.json"));
        // 旧版本只有一个状态文件。只允许原目录继续使用，其他目录各自建档。
        let legacy = root.join("session-retention.json");
        if checked_entry(&path, false)?.is_none() && checked_entry(&legacy, false)?.is_some() {
            let state: RetentionState = serde_json::from_slice(&fs::read(&legacy)?)?;
            if state.home_fingerprint == fingerprint {
                path = legacy;
            }
        }
        Ok(Self { path, home_fingerprint: fingerprint })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn backup_root(&self) -> &Path {
        self.path.parent().expect("absolute state file path")
    }

    pub(crate) fn check_home(&self, home: &Path) -> anyhow::Result<()> {
        ensure!(
            self.home_fingerprint == home_fingerprint(home)?,
            "retention home fingerprint mismatch"
        );
        Ok(())
    }

    /// Atomic publication allows readers to inspect without creating a lock file.
    pub fn load(&self) -> anyhow::Result<RetentionState> {
        checked_entry(&self.backup_root().join("session-retention.lock"), false)?;
        let state = if checked_entry(&self.path, false)?.is_some() {
            serde_json::from_slice(&fs::read(&self.path)?).context("invalid retention state")?
        } else {
            RetentionState {
                version: RETENTION_STATE_VERSION,
                home_fingerprint: self.home_fingerprint.clone(),
                records: Vec::new(),
                protected_until_ms: BTreeMap::new(),
                pending_restore_ids: BTreeSet::new(),
                last_sweep: None,
            }
        };
        self.validate(&state)?;
        Ok(state)
    }

    pub fn update<T>(
        &self,
        edit: impl FnOnce(&mut RetentionState) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _guard = private_lock(&self.backup_root().join("session-retention.lock"))?;
        let mut state = self.load()?;
        let result = edit(&mut state)?;
        self.validate(&state)?;
        checked_entry(&self.path, false)?;
        private_atomic_write(&self.path, &serde_json::to_vec_pretty(&state)?)?;
        Ok(result)
    }

    fn validate(&self, state: &RetentionState) -> anyhow::Result<()> {
        ensure!(
            state.version == RETENTION_STATE_VERSION,
            "unsupported retention state version"
        );
        ensure!(
            state.home_fingerprint == self.home_fingerprint,
            "retention home fingerprint mismatch"
        );
        ensure!(
            state.records.len() <= MAX_RETENTION_RECORDS,
            "retention state exceeds record capacity"
        );
        let mut operations = HashSet::new();
        let mut tokens = HashSet::new();
        for record in &state.records {
            ensure!(
                !record.operation_id.is_empty()
                    && operations.insert(record.operation_id.as_str())
                    && valid_normalized_id(&record.thread_id)
                    && !record.tokens.is_empty()
                    && record
                        .tokens
                        .iter()
                        .all(|token| crate::backup::backup_token_epoch(token).is_some()
                            && tokens.insert(token.as_str())),
                "invalid or duplicate retention record"
            );
        }
        ensure!(
            state
                .pending_restore_ids
                .iter()
                .all(|id| valid_normalized_id(id))
                && state
                    .protected_until_ms
                    .keys()
                    .all(|id| valid_normalized_id(id)),
            "invalid protected session ID"
        );
        Ok(())
    }

    /// 备份目录由多个 Codex home 共用，任一状态无法核实时都不回收备份。
    pub(crate) fn protected_backup_tokens(root: &Path) -> anyhow::Result<HashSet<String>> {
        let mut protected = HashSet::new();
        if checked_entry(root, true)?.is_none() {
            return Ok(protected);
        }
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if name != "session-retention.json"
                && !(name.starts_with("session-retention-") && name.ends_with(".json"))
            {
                continue;
            }
            checked_entry(&path, false)?.context("retention state disappeared")?;
            let state: RetentionState = serde_json::from_slice(&fs::read(&path)?)?;
            let fingerprint = &state.home_fingerprint;
            ensure!(name == "session-retention.json" || name == format!("session-retention-{fingerprint}.json"),
                "retention home fingerprint mismatch");
            Self { path, home_fingerprint: fingerprint.clone() }.validate(&state)?;
            for record in state.records {
                if matches!(record.status, RetentionRecordStatus::Pending | RetentionRecordStatus::Partial) {
                    protected.extend(record.tokens);
                }
            }
        }
        Ok(protected)
    }
}

pub(crate) fn valid_normalized_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.starts_with("local:") && !id.contains('\0')
}

fn home_fingerprint(home: &Path) -> anyhow::Result<String> {
    ensure!(home.is_absolute(), "expected an absolute Codex home");
    let home = fs::canonicalize(home).context("cannot resolve Codex home")?;
    Ok(format!(
        "{:x}",
        Sha256::digest(home.as_os_str().as_encoded_bytes())
    ))
}

pub(crate) fn metadata_is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub(crate) fn checked_entry(path: &Path, directory: bool) -> anyhow::Result<Option<Metadata>> {
    for ancestor in path
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if let Some(metadata) = entry_metadata(ancestor)? {
            ensure!(metadata.is_dir(), "not a directory: {}", ancestor.display());
        } else {
            return Ok(None);
        }
    }
    let entry = entry_metadata(path)?;
    if let Some(metadata) = &entry {
        ensure!(
            if directory {
                metadata.is_dir()
            } else {
                metadata.is_file()
            },
            "unexpected file type: {}",
            path.display()
        );
    }
    Ok(entry)
}

fn entry_metadata(path: &Path) -> anyhow::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                !metadata_is_link(&metadata),
                "linked path: {}",
                path.display()
            );
            Ok(Some(metadata))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

pub(crate) fn private_lock(path: &Path) -> anyhow::Result<File> {
    checked_entry(path, false)?;
    private_directory(path.parent().context("lock path has no parent")?, false)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000).share_mode(0x3); // OPEN_REPARSE_POINT; no delete sharing
    }
    let lock = options.open(path)?;
    let metadata = lock.metadata()?;
    ensure!(
        metadata.is_file() && !metadata_is_link(&metadata),
        "invalid lock file"
    );
    checked_entry(path, false)?.context("lock file disappeared")?;
    lock.lock()?;
    Ok(lock)
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_state_round_trips_and_rejects_corruption_or_a_different_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        let path = tmp.path().join("backups/session-retention.json");
        let store = RetentionStateStore::new(&path, &home).unwrap();
        store
            .update(|state| {
                state.pending_restore_ids.insert("thread".into());
                Ok(())
            })
            .unwrap();
        assert!(store.load().unwrap().pending_restore_ids.contains("thread"));
        let legacy = RetentionStateStore::in_backup_dir(store.backup_root(), &home).unwrap();
        assert_eq!(legacy.path(), store.path());
        let other = RetentionStateStore::in_backup_dir(store.backup_root(), tmp.path()).unwrap();
        assert_ne!(other.path(), store.path());
        assert!(other.load().unwrap().pending_restore_ids.is_empty());
        assert!(
            RetentionStateStore::new(&path, tmp.path())
                .unwrap()
                .load()
                .is_err()
        );
        for corrupt in [b"{".as_slice(), br#"{"version":2}"#] {
            fs::write(&path, corrupt).unwrap();
            assert!(store.update(|_| Ok(())).is_err());
            assert_eq!(fs::read(&path).unwrap(), corrupt);
        }
    }
}
