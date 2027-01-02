use crate::retention_state::{
    RetentionStateStore, UndoStatus, checked_entry, metadata_is_link, private_lock,
    valid_normalized_id,
};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const COPY_BUFFER_BYTES: usize = 64 * 1024;

/// 至少保留的最新备份份数。
const RETAINED_BACKUP_MANIFESTS: usize = 10;
/// 超过这个时长、且不在最新 [`RETAINED_BACKUP_MANIFESTS`] 份之内的备份才回收。
/// 按时长而不是只按份数：一次批量删除几十个会话时，同一次操作的备份必须全部保留。
const BACKUP_RETENTION_SECS: u64 = 7 * 24 * 60 * 60;

fn normalize_existing_path(path: &Path) -> PathBuf {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    codex_plus_core::paths::strip_verbatim_prefix(&path)
}

#[derive(Debug, Clone)]
pub struct BackupStore {
    root: PathBuf,
    file_byte_limit: Option<u64>,
    #[cfg(test)]
    fail_before_manifest: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupFileSource {
    pub path: PathBuf,
    pub original_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupTokenInspection {
    pub token: String,
    pub db_path: Option<String>,
    pub session_id: Option<String>,
    pub status: UndoStatus,
    pub reason: Option<String>,
}

struct PendingBackupFiles {
    created: Vec<PathBuf>,
    committed: bool,
}
impl Drop for PendingBackupFiles {
    fn drop(&mut self) {
        if !self.committed {
            // 只清理本次 create_new 获得的 blob；不遍历、不清理历史备份或用户源文件。
            for path in &self.created {
                let _ = fs::remove_file(path);
            }
        }
    }
}

impl BackupStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            file_byte_limit: None,
            #[cfg(test)]
            fail_before_manifest: false,
        }
    }

    pub(crate) fn lock_writes(&self) -> anyhow::Result<File> {
        private_lock(&self.root.join(".session-backups.lock"))
    }

    pub(crate) fn retention_state(&self, home: &Path) -> anyhow::Result<RetentionStateStore> {
        RetentionStateStore::in_backup_dir(&self.root, home)
    }

    /// 默认保留原有撤销能力；显式预算超限时拒绝删除，不自动清理历史备份。
    pub fn with_file_byte_limit(mut self, limit: u64) -> Self {
        self.file_byte_limit = Some(limit);
        self
    }

    pub fn write_backup(
        &self,
        session_id: &str,
        source_db: &Path,
        tables: Value,
    ) -> anyhow::Result<String> {
        Ok(self
            .write_backup_with_files(session_id, source_db, tables, &[])?
            .0)
    }

    pub(crate) fn write_backup_with_files(
        &self,
        session_id: &str,
        source_db: &Path,
        tables: Value,
        files: &[BackupFileSource],
    ) -> anyhow::Result<(String, Vec<Value>)> {
        let token = self.reserve_token();
        let _guard = self.lock_writes()?;
        let result = self.publish(&token, session_id, source_db, tables, files, false)?;
        self.prune_for_manual_write(&token);
        Ok(result)
    }

    pub fn reserve_token(&self) -> String {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("{epoch}-{}", Uuid::new_v4().simple())
    }

    pub fn write_backup_with_reserved_token(
        &self,
        token: &str,
        session_id: &str,
        source_db: &Path,
        tables: Value,
        files: &[BackupFileSource],
    ) -> anyhow::Result<(String, Vec<Value>)> {
        let guard = self.lock_writes()?;
        let result = self.publish_reserved(&guard, token, session_id, source_db, tables, files)?;
        self.prune_for_manual_write(token);
        Ok(result)
    }

    fn prune_for_manual_write(&self, token: &str) {
        let _ = self.prune_retained_backups(Some(token));
    }

    pub(crate) fn publish_reserved(
        &self,
        _guard: &File,
        token: &str,
        session_id: &str,
        source_db: &Path,
        tables: Value,
        files: &[BackupFileSource],
    ) -> anyhow::Result<(String, Vec<Value>)> {
        self.publish(token, session_id, source_db, tables, files, true)
    }

    fn publish(
        &self,
        token: &str,
        session_id: &str,
        source_db: &Path,
        mut tables: Value,
        files: &[BackupFileSource],
        reserved: bool,
    ) -> anyhow::Result<(String, Vec<Value>)> {
        ensure!(backup_token_epoch(token).is_some(), "invalid reserved backup token");
        let manifest = self.path_for(token);
        ensure!(checked_entry(&manifest, false)?.is_none(), "backup token already published");
        let estimated = files
            .iter()
            .try_fold(0_u64, |size, file| -> anyhow::Result<u64> {
                let metadata = fs::metadata(&file.path)?;
                if !metadata.is_file() {
                    anyhow::bail!("backup source is not a file: {}", file.path.display());
                }
                size.checked_add(metadata.len())
                    .ok_or_else(|| anyhow::anyhow!("backup size overflow"))
            })?;
        let budget = self
            .file_byte_limit
            .unwrap_or(u64::MAX)
            .min(fs2::available_space(&self.root)?);
        if estimated > budget {
            anyhow::bail!(
                "backup requires {estimated} bytes, available file budget is {budget}; original data was not deleted"
            );
        }
        let mut entries = Vec::new();
        let mut copied_total = 0_u64;
        let mut pending = PendingBackupFiles {
            created: Vec::new(),
            committed: false,
        };
        if !files.is_empty() {
            let directory = self.root.join(format!("{token}.files"));
            private_directory(&directory, true)?;
            for file in files {
                let name = format!("{}.blob", Uuid::new_v4().simple());
                let blob = directory.join(&name);
                let mut input = File::open(&file.path)?;
                let mut output = new_private_file(&blob)?;
                pending.created.push(blob.clone());
                let (size, sha256) =
                    copy_hashed(&mut input, &mut output, budget.saturating_sub(copied_total))?;
                output.sync_all()?;
                copied_total = copied_total
                    .checked_add(size)
                    .ok_or_else(|| anyhow::anyhow!("backup size overflow"))?;
                // 读取完成后再检查实际源内容，变化中的 rollout 不可被当成完整备份。
                if hash_file(&file.path)? != (size, sha256.clone()) {
                    anyhow::bail!("rollout changed while backing up: {}", file.path.display());
                }
                let mut entry = json!({"path": file.path, "blob_ref": format!("{token}.files/{name}"), "size_bytes": size, "sha256": sha256});
                if file.path.to_string_lossy() != file.original_path {
                    entry["source_path"] = json!(file.original_path);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    entry["unix_mode"] = json!(input.metadata()?.permissions().mode());
                }
                entries.push(entry);
            }
            tables
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("backup tables must be an object"))?
                .insert("__files".into(), Value::Array(entries.clone()));
        }
        #[cfg(test)]
        if self.fail_before_manifest {
            anyhow::bail!("fixture manifest publication failure");
        }
        if !files.is_empty() {
            sync_directory(&self.root.join(format!("{token}.files")))?;
        }
        let payload = json!({"version": 2, "token": token, "session_id": session_id, "source_db": source_db, "tables": tables});
        // blob 完整并持久化后再发布 manifest；调用方只有拿到 token 才可删除数据库行。
        let bytes = serde_json::to_vec_pretty(&payload)?;
        if reserved {
            let staging = self.root.join(format!(".manifest-{}", Uuid::new_v4().simple()));
            let mut output = new_private_file(&staging)?;
            let publication = (|| -> anyhow::Result<()> {
                output.write_all(&bytes)?;
                output.sync_all()?;
                drop(output);
                fs::hard_link(&staging, &manifest).context("cannot publish reserved backup")?;
                pending.committed = true;
                sync_directory(&self.root)?;
                Ok(())
            })();
            let _ = fs::remove_file(&staging);
            publication?;
        } else {
            private_atomic_write(&manifest, &bytes)?;
            pending.committed = true;
            sync_file(&manifest)?;
        }
        // 删除会话的撤销只发生在删除之后，旧备份没有长期价值；但历史上这里
        // 从不清理，单份会话备份含全部消息时可以到 GB 级（issue #2544）。
        // 清理失败不影响本次备份：调用方已拿到可用 token。
        Ok((token.to_owned(), entries))
    }

    /// 回收旧的会话备份（manifest + blob 目录）。
    ///
    /// - 只识别本 store 写出的 token（`{秒级时间戳}-{32 位十六进制}`），同目录下其它
    ///   功能的备份（如 `env-conflicts-*.json`）不参与；
    /// - 按 token 里的时间而不是文件 mtime 排序，时钟回拨或拷贝来的备份不会把新备份挤掉；
    /// - 刚写出的 `current` 永远保留；其余只有既不在最新 N 份、又超过保留时长才删除。
    ///
    /// 逐条删除而不 `remove_dir_all`：目录里若混入了别的条目，不应连带删除。
    pub(crate) fn prune_retained_backups(
        &self,
        current: Option<&str>,
    ) -> anyhow::Result<()> {
        self.visit_expired(current, &mut |paths| {
            let (manifest, blobs) = paths.split_first().expect("each backup has a manifest");
            if fs::remove_file(manifest).is_ok() {
                for blob in blobs {
                    let _ = fs::remove_file(blob);
                }
                if let Some(directory) = blobs.first().and_then(|blob| blob.parent()) {
                    let _ = fs::remove_dir(directory);
                }
            }
        })
    }

    /// 缓存扫描和确认清理都在备份写锁、恢复状态锁内重新枚举。第一项是清单，
    /// 后续只含该清单登记的正文。调用方按整份快照决定是否清理。
    pub fn visit_expired_backups(
        root: &Path,
        visit: &mut dyn FnMut(&[PathBuf]),
    ) -> anyhow::Result<()> {
        let store = Self::new(root);
        let _writes = store.lock_writes()?;
        store.visit_expired(None, visit)
    }

    fn visit_expired(
        &self,
        current: Option<&str>,
        visit: &mut dyn FnMut(&[PathBuf]),
    ) -> anyhow::Result<()> {
        let _state = private_lock(&self.root.join("session-retention.lock"))?;
        let protected = RetentionStateStore::protected_backup_tokens(&self.root)?;
        let mut manifests = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(token) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            if let Some(epoch) = backup_token_epoch(token)
                && Some(token) != current && entry.file_type()?.is_file()
            {
                manifests.push((epoch, token.to_owned()));
            }
        }
        if manifests.len() < RETAINED_BACKUP_MANIFESTS {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        manifests.sort_unstable_by(|left, right| right.cmp(left));
        // current 占用一个保留名额。
        for (epoch, token) in manifests.into_iter().skip(RETAINED_BACKUP_MANIFESTS - usize::from(current.is_some())) {
            if protected.contains(&token) || now.saturating_sub(epoch) < BACKUP_RETENTION_SECS {
                continue;
            }
            if let Ok(paths) = self.backup_files(&token) {
                visit(&paths);
            }
        }
        Ok(())
    }

    fn backup_files(&self, token: &str) -> anyhow::Result<Vec<PathBuf>> {
        let path = self.path_for(token);
        checked_entry(&path, false)?.context("missing backup manifest")?;
        let manifest = self.read_backup(token)?;
        ensure!(
            matches!(manifest["version"].as_u64(), Some(1 | 2))
                && manifest["token"].as_str() == Some(token)
                && manifest["session_id"].is_string()
                && manifest["source_db"].is_string()
                && manifest["tables"].is_object(),
            "invalid backup manifest"
        );
        let mut paths = vec![path];
        if let Some(files) = manifest["tables"].get("__files") {
            let mut names = BTreeSet::new();
            for file in files.as_array().context("invalid backup file list")? {
                if file["content_b64"].is_string() && file.get("blob_ref").is_none() {
                    continue;
                }
                let blob = self.blob_path(token, file)?;
                let name = blob.file_name().and_then(|s| s.to_str()).context("missing blob name")?;
                let id = name.strip_suffix(".blob").context("invalid blob name")?;
                ensure!(id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
                    && names.insert(name.to_owned()), "invalid or duplicate blob");
                paths.push(self.root.join(format!("{token}.files")).join(name));
            }
        }
        Ok(paths)
    }

    pub fn read_backup(&self, token: &str) -> anyhow::Result<Value> {
        let text = fs::read_to_string(self.path_for(token))
            .with_context(|| format!("Backup token not found: {token}"))?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn inspect_backup_token(
        &self,
        token: &str,
        allowed_db_paths: &[PathBuf],
    ) -> BackupTokenInspection {
        self.inspect_manifest(token, allowed_db_paths).0
    }

    pub(crate) fn inspect_manifest(
        &self,
        token: &str,
        allowed_db_paths: &[PathBuf],
    ) -> (BackupTokenInspection, Option<Value>) {
        let mut part = BackupTokenInspection {
            token: token.into(),
            db_path: None,
            session_id: None,
            status: UndoStatus::Corrupt,
            reason: None,
        };
        let read = (|| -> anyhow::Result<Option<Value>> {
            ensure!(backup_token_epoch(token).is_some(), "invalid backup token");
            let path = self.path_for(token);
            if checked_entry(&path, false)?.is_none() {
                return Ok(None);
            }
            let backup: Value = serde_json::from_slice(&fs::read(path)?)?;
            ensure!(matches!(backup["version"].as_u64(), Some(1 | 2)), "unsupported backup version");
            ensure!(backup["token"].as_str() == Some(token), "backup token does not match manifest");
            let session_id = backup["session_id"].as_str().context("missing backup session ID")?;
            ensure!(
                valid_normalized_id(session_id.strip_prefix("local:").unwrap_or(session_id)),
                "invalid backup session ID"
            );
            part.session_id = Some(session_id.into());
            let db_path = PathBuf::from(backup["source_db"].as_str().context("missing backup DB path")?);
            part.db_path = db_path.to_str().map(str::to_owned);
            let normalized_db_path = normalize_existing_path(&db_path);
            ensure!(
                db_path.is_absolute() && checked_entry(&db_path, false)?.is_some()
                    && allowed_db_paths
                        .iter()
                        .any(|path| normalize_existing_path(path) == normalized_db_path),
                "backup database is missing or not allowed"
            );
            crate::storage::validate_restore_backup(&backup)?;
            if let Some(files) = backup["tables"]["__files"].as_array() {
                for file in files {
                    ensure!(backup["version"] != 2 || file.get("content_b64").is_none(), "version 2 requires a hashed blob");
                    self.validate_file_backup(token, file)?;
                }
            }
            Ok(Some(backup))
        })();
        match read {
            Ok(Some(backup)) => {
                part.status = UndoStatus::Available;
                (part, Some(backup))
            }
            Ok(None) => {
                part.status = UndoStatus::Missing;
                part.reason = Some("backup manifest is missing".into());
                (part, None)
            }
            Err(err) => {
                part.reason = Some(err.to_string());
                (part, None)
            }
        }
    }

    pub fn path_for(&self, token: &str) -> PathBuf {
        let safe: String = token
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
            .collect();
        self.root.join(format!("{safe}.json"))
    }

    fn blob_path(&self, token: &str, entry: &Value) -> anyhow::Result<PathBuf> {
        if token.is_empty()
            || !token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            anyhow::bail!("invalid blob backup token");
        }
        let relative = Path::new(
            entry["blob_ref"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing blob reference"))?,
        );
        let parts = relative.components().collect::<Vec<_>>();
        if parts.len() != 2
            || !parts
                .iter()
                .all(|part| matches!(part, Component::Normal(_)))
            || parts[0].as_os_str() != std::ffi::OsStr::new(&format!("{token}.files"))
        {
            anyhow::bail!("blob reference escapes owning backup");
        }
        let directory = self.root.join(format!("{token}.files"));
        let path = self.root.join(relative);
        if checked_entry(&directory, true)?.is_none()
            || checked_entry(&path, false)?.is_none()
        {
            anyhow::bail!("blob symlinks are not supported");
        }
        let root = fs::canonicalize(&self.root)?;
        let canonical_dir = fs::canonicalize(&directory)?;
        let canonical = fs::canonicalize(&path)?;
        if canonical_dir.parent() != Some(root.as_path())
            || canonical.parent() != Some(canonical_dir.as_path())
            || !canonical.is_file()
        {
            anyhow::bail!("blob reference escapes owning backup");
        }
        Ok(canonical)
    }

    pub(crate) fn validate_file_backup(&self, token: &str, entry: &Value) -> anyhow::Result<()> {
        if let Some(content) = entry.get("content_b64").and_then(Value::as_str) {
            let mut reader = base64::read::DecoderReader::new(
                content.as_bytes(),
                &base64::engine::general_purpose::STANDARD,
            );
            std::io::copy(&mut reader, &mut std::io::sink())?;
            return Ok(());
        }
        let path = self.blob_path(token, entry)?;
        let (bytes, hash) = hash_file(&path)?;
        if entry["size_bytes"].as_u64() != Some(bytes)
            || entry["sha256"].as_str() != Some(hash.as_str())
        {
            anyhow::bail!("backup blob size/hash mismatch");
        }
        Ok(())
    }

    /// 路径已迁移的归档、仅索引会话额外校验备份正文，不能只信任清单中的目标路径。
    pub(crate) fn verify_rollout_blob(
        &self,
        token: &str,
        entry: &Value,
        id: &str,
        in_place_compression: bool,
    ) -> anyhow::Result<()> {
        let file = File::open(self.blob_path(token, entry)?)?;
        let path = Path::new(entry["path"].as_str().context("missing rollout path")?);
        let header = if crate::rollout::compressed(path) {
            crate::rollout::header_from(std::io::BufReader::new(zstd::stream::read::Decoder::new(file)?))?
        } else {
            crate::rollout::header_from(std::io::BufReader::new(file))?
        };
        // 旧库可直接登记无头正文。只有登记位置的压缩替名能继承相同的归属依据。
        let verified = match header {
            Some(meta) => meta.id == id,
            None => in_place_compression
                && Uuid::parse_str(id).is_err()
                && crate::rollout::physical_id(path).is_none(),
        };
        ensure!(verified, "unverified backup rollout owner");
        Ok(())
    }

    pub(crate) fn source_file_unchanged(&self, entry: &Value) -> anyhow::Result<()> {
        let path = Path::new(
            entry["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing original file path"))?,
        );
        let (bytes, hash) = hash_file(path)?;
        if let Some(content) = entry.get("content_b64").and_then(Value::as_str) {
            let mut reader = base64::read::DecoderReader::new(
                content.as_bytes(), &base64::engine::general_purpose::STANDARD,
            );
            let expected = copy_hashed(&mut reader, &mut std::io::sink(), u64::MAX)?;
            ensure!((bytes, hash) == expected, "rollout changed after backup: {}", path.display());
            return Ok(());
        }
        if entry["size_bytes"].as_u64() != Some(bytes)
            || entry["sha256"].as_str() != Some(hash.as_str())
        {
            anyhow::bail!("rollout changed after backup: {}", path.display());
        }
        Ok(())
    }

    pub(crate) fn restore_file(&self, token: &str, entry: &Value) -> anyhow::Result<()> {
        self.validate_file_backup(token, entry)?;
        let path = Path::new(
            entry["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing restore path"))?,
        );
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("restore path has no parent"))?;
        fs::create_dir_all(parent)?;
        let temporary = parent.join(format!(".codex-restore-{}", Uuid::new_v4().simple()));
        let result = (|| -> anyhow::Result<()> {
            let mut output = new_private_file(&temporary)?;
            if let Some(content) = entry.get("content_b64").and_then(Value::as_str) {
                let mut reader = base64::read::DecoderReader::new(
                    content.as_bytes(),
                    &base64::engine::general_purpose::STANDARD,
                );
                std::io::copy(&mut reader, &mut output)?;
            } else {
                let mut reader = File::open(self.blob_path(token, entry)?)?;
                let (size, hash) = copy_hashed(
                    &mut reader,
                    &mut output,
                    entry["size_bytes"]
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("missing backup size"))?,
                )?;
                if entry["size_bytes"].as_u64() != Some(size)
                    || entry["sha256"].as_str() != Some(hash.as_str())
                {
                    anyhow::bail!("backup changed while restoring");
                }
            }
            #[cfg(unix)]
            if let Some(mode) = entry["unix_mode"].as_u64() {
                use std::os::unix::fs::PermissionsExt;
                output.set_permissions(fs::Permissions::from_mode(mode as u32))?;
            }
            output.sync_all()?;
            drop(output);
            // 硬链接发布是 create-if-absent；并发重建的目标不会被 rename 覆盖。
            fs::hard_link(&temporary, path).context("restore target exists or filesystem does not support atomic non-replacing publication")?;
            sync_directory(parent)?;
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        result
    }
}

pub(crate) fn new_private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(crate) fn private_directory(path: &Path, exclusive: bool) -> std::io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(std::io::Error::other(
            "managed backup directory must not be a symlink",
        ));
    }
    if exclusive {
        fs::create_dir(path)?;
    } else {
        fs::create_dir_all(path)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

pub(crate) fn private_atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    codex_plus_core::settings::atomic_write_with(path, |file| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    })?;
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

/// 把已写好的文件刷到磁盘。
///
/// 必须用可写句柄：Windows 的 `FlushFileBuffers` 要求 `GENERIC_WRITE`，
/// `File::open` 拿到的只读句柄刷盘必然返回 `ERROR_ACCESS_DENIED (5)`，
/// provider 同步因此整次 skipped（#2612）。不截断、不创建，只为刷盘而打开。
pub(crate) fn sync_file(path: &Path) -> std::io::Result<()> {
    OpenOptions::new().read(true).write(true).open(path)?.sync_all()
}

pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(if path.as_os_str().is_empty() { Path::new(".") } else { path })?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(crate) struct RolloutFileIdentity {
    key: (u64, u64),
    pub bytes: u64,
    pub links: u64,
}

pub(crate) fn rollout_file_identity(path: &Path) -> anyhow::Result<RolloutFileIdentity> {
    checked_entry(path, false)?.context("rollout file disappeared")?;
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && !metadata_is_link(&metadata), "invalid rollout file");
    #[cfg(unix)]
    let (key, links) = {
        use std::os::unix::fs::MetadataExt;
        ((metadata.dev(), metadata.ino()), metadata.nlink())
    };
    #[cfg(windows)]
    let (key, links) = {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        (
            (u64::from(info.dwVolumeSerialNumber), u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow)),
            u64::from(info.nNumberOfLinks),
        )
    };
    #[cfg(not(any(unix, windows)))]
    let (key, links) = anyhow::bail!("rollout identity is unsupported on this platform");
    Ok(RolloutFileIdentity { key, bytes: metadata.len(), links })
}

fn copy_hashed(
    reader: &mut impl Read,
    writer: &mut impl Write,
    limit: u64,
) -> anyhow::Result<(u64, String)> {
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut size = 0_u64;
    let mut hash = Sha256::new();
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| anyhow::anyhow!("backup size overflow"))?;
        if size > limit {
            anyhow::bail!("backup file byte budget exceeded; original data was not deleted");
        }
        writer.write_all(&buffer[..count])?;
        hash.update(&buffer[..count]);
    }
    Ok((size, format!("{:x}", hash.finalize())))
}
fn hash_file(path: &Path) -> anyhow::Result<(u64, String)> {
    copy_hashed(&mut File::open(path)?, &mut std::io::sink(), u64::MAX)
}

/// 解析 `write_backup_with_files` 生成的 token：`{epoch}-{uuid 简写}`。
pub(crate) fn backup_token_epoch(token: &str) -> Option<u64> {
    let (epoch, id) = token.split_once('-')?;
    if epoch.is_empty() || !epoch.bytes().all(|ch| ch.is_ascii_digit())
        || id.len() != 32 || !id.bytes().all(|ch| ch.is_ascii_hexdigit())
    {
        return None;
    }
    epoch.parse().ok()
}

/// Includes manifest payloads and slack for atomic writes and SQLite journals.
/// Each part contains its DB, tables (including index/sidebar), and rollout files.
pub fn preflight_retention_disk_space(
    backup_root: &Path,
    parts: &[(PathBuf, Value, Vec<BackupFileSource>)],
    additional_db_paths: &[PathBuf],
) -> anyhow::Result<u64> {
    const MIN_HEADROOM: u64 = 64 * 1024 * 1024;
    checked_entry(backup_root, true)?.context("retention backup directory is missing")?;
    let mut needed = 0_u64;
    let mut files = HashSet::new();
    let mut dbs = BTreeSet::new();
    for (db, tables, rollouts) in parts {
        dbs.insert(db.as_path());
        let mut metadata = Vec::new();
        for rollout in rollouts {
            let identity = rollout_file_identity(&rollout.path)?;
            let size = identity.bytes;
            if files.insert(identity.key) {
                needed = needed.checked_add(size).context("backup size overflow")?;
            }
            metadata.push(json!({
                "path": rollout.path, "source_path": rollout.original_path,
                "size_bytes": size, "sha256": "f".repeat(64), "unix_mode": u32::MAX,
                "blob_ref": format!("{}-{}.files/{}.blob", u64::MAX, "f".repeat(32), "f".repeat(32))
            }));
        }
        let mut tables = tables.as_object().context("backup tables must be an object")?.clone();
        tables.insert("__files".into(), json!(metadata));
        let tables = Value::Object(tables);
        let id = tables["threads"][0]["id"].as_str().context("missing retention thread ID")?;
        let manifest = json!({"version": 2, "token": "f".repeat(53), "source_db": db,
            "session_id": id, "tables": tables});
        needed = needed.checked_add(serde_json::to_vec_pretty(&manifest)?.len() as u64)
            .context("backup size overflow")?;
    }
    dbs.extend(additional_db_paths.iter().map(PathBuf::as_path));
    // Sum worst-case journal sizes even if the databases span multiple volumes.
    let synced = dbs.iter().try_fold(0_u64, |sum, path| {
        let size = checked_entry(path, false)?.context("source database disappeared")?.len();
        sum.checked_add(size).context("database space overflow")
    })?;
    let backup_headroom = needed.checked_add(MIN_HEADROOM.max(needed / 10))
        .and_then(|bytes| bytes.checked_add(synced)).context("backup space overflow")?;
    ensure!(fs2::available_space(backup_root)? >= backup_headroom, "insufficient backup disk space");
    let db_headroom = needed.checked_add(synced).and_then(|bytes| bytes.checked_add(MIN_HEADROOM))
        .context("database space overflow")?;
    for db in dbs {
        ensure!(
            fs2::available_space(db.parent().context("database has no parent directory")?)? >= db_headroom,
            "insufficient SQLite volume headroom"
        );
    }
    Ok(needed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_is_bounded_and_writer_failure_is_propagated() {
        struct Large {
            remaining: usize,
            largest: usize,
        }
        impl Read for Large {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.largest = self.largest.max(buffer.len());
                let size = buffer.len().min(self.remaining);
                buffer[..size].fill(1);
                self.remaining -= size;
                Ok(size)
            }
        }
        let mut source = Large {
            remaining: 9 * 1024 * 1024,
            largest: 0,
        };
        let (size, _) = copy_hashed(&mut source, &mut std::io::sink(), u64::MAX).unwrap();
        assert_eq!(size, 9 * 1024 * 1024);
        assert_eq!(source.largest, COPY_BUFFER_BYTES);
        struct Fails;
        impl Write for Fails {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("fixture full disk"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(copy_hashed(&mut &b"fixture"[..], &mut Fails, 100).is_err());
    }
    #[test]
    fn changed_source_is_detected_after_manifest_is_committed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rollout");
        fs::write(&path, b"before").unwrap();
        let store = BackupStore::new(temp.path().join("backups"));
        let (_, entries) = store
            .write_backup_with_files(
                "fixture",
                Path::new("fake.db"),
                json!({}),
                &[BackupFileSource {
                    path: path.clone(),
                    original_path: path.to_string_lossy().into(),
                }],
            )
            .unwrap();
        fs::write(&path, b"concurrent append").unwrap();
        assert!(store.source_file_unchanged(&entries[0]).is_err());
    }
    #[test]
    fn failed_manifest_does_not_leave_blob_data_or_delete_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("rollout");
        fs::write(&source, b"synthetic source").unwrap();
        let root = temp.path().join("backups");
        let mut store = BackupStore::new(&root);
        store.fail_before_manifest = true;
        assert!(
            store
                .write_backup_with_files(
                    "fixture",
                    Path::new("fake.db"),
                    json!({}),
                    &[BackupFileSource {
                        path: source.clone(),
                        original_path: source.to_string_lossy().into()
                    }]
                )
                .is_err()
        );
        assert_eq!(fs::read(&source).unwrap(), b"synthetic source");
        for entry in fs::read_dir(&root).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap() == ".session-backups.lock" {
                continue;
            }
            assert!(path.is_dir());
            assert_eq!(fs::read_dir(path).unwrap().count(), 0);
        }
    }

    #[test]
    fn sync_file_flushes_through_a_writable_handle_without_changing_content() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("manifest.json");
        fs::write(&path, b"{\"version\":2}").unwrap();
        sync_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"version\":2}", "刷盘不能截断或改写内容");
        assert!(sync_file(&temp.path().join("missing.json")).is_err(), "不存在的文件不能被创建");
        assert!(!temp.path().join("missing.json").exists());
    }

    #[test]
    fn old_backups_are_pruned_after_the_retention_limit() {
        // issue #2544：删除会话的备份从不清理，长期使用后目录可达 GB 级。
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("backups");
        let store = BackupStore::new(&root);
        fs::create_dir_all(&root).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let old_epoch = now - BACKUP_RETENTION_SECS - 3600;
        let make = |epoch: u64, index: usize| {
            let token = format!("{epoch}-{index:032x}");
            let blob = format!("{token}.files/{index:032x}.blob");
            let manifest = json!({
                "version": 2, "token": token, "session_id": "fixture", "source_db": "fake.db",
                "tables": {"__files": [{"blob_ref": blob}]}
            });
            fs::write(store.path_for(&token), manifest.to_string()).unwrap();
            fs::create_dir_all(root.join(format!("{token}.files"))).unwrap();
            fs::write(root.join(blob), b"x").unwrap();
            token
        };
        let stale: Vec<_> = (0..12).map(|index| make(old_epoch + index as u64, index)).collect();
        let foreign = root.join("env-conflicts-1700000000000.json");
        fs::write(&foreign, b"[]").unwrap();

        let source = temp.path().join("rollout.jsonl");
        fs::write(&source, b"synthetic rollout").unwrap();
        let (fresh, _) = store
            .write_backup_with_files("fixture", Path::new("fake.db"), json!({}),
                &[BackupFileSource { path: source.clone(), original_path: source.to_string_lossy().into() }])
            .unwrap();

        assert!(store.path_for(&fresh).exists(), "刚写的备份必须保留");
        assert!(root.join(format!("{fresh}.files")).is_dir());
        // 保留最新 10 份（含刚写的），其余超期的连同 blob 目录删除。
        for token in &stale[..3] {
            assert!(!store.path_for(token).exists(), "{token} 应被回收");
            assert!(!root.join(format!("{token}.files")).exists());
        }
        for token in &stale[3..] {
            assert!(store.path_for(token).exists(), "{token} 在最新 10 份内，应保留");
        }
        assert!(foreign.exists(), "其它功能的备份不能被当成会话备份回收");
    }

    #[test]
    fn recent_backups_from_one_batch_are_all_kept() {
        // 一次批量删除几十个会话：未超期的备份即使超过 10 份也全部保留。
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("backups");
        let store = BackupStore::new(&root);
        let tokens: Vec<_> = (0..15)
            .map(|_| store.write_backup("fixture", Path::new("fake.db"), json!({})).unwrap())
            .collect();
        for token in &tokens {
            assert!(store.path_for(token).exists(), "{token} 被提前回收");
        }
    }

    #[test]
    fn backup_written_after_clock_rollback_is_never_pruned() {
        // 已有 10 份「未来时间」的备份（时钟回拨后），新写的备份仍必须保留。
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("backups");
        let store = BackupStore::new(&root);
        fs::create_dir_all(&root).unwrap();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
        for index in 0..10 {
            fs::write(store.path_for(&format!("{}-{index:032x}", future + index)), b"{}").unwrap();
        }
        let token = store.write_backup("fixture", Path::new("fake.db"), json!({})).unwrap();
        assert!(store.read_backup(&token).is_ok());
    }

    #[test]
    fn reserved_backup_is_no_replace_and_inspection_detects_blob_corruption() {
        let temp = tempfile::tempdir().unwrap();
        let store = BackupStore::new(temp.path().join("backups"));
        let path = temp.path().join("rollout.jsonl");
        let db = temp.path().join("state.sqlite");
        fs::write(&path, b"source").unwrap();
        fs::write(&db, b"fixture database").unwrap();
        let token = store.reserve_token();
        let args = [BackupFileSource { path: path.clone(), original_path: path.to_str().unwrap().into() }];
        let tables = json!({"threads":[{"id":"test","rollout_path":path}]});
        let (_, entries) = store.write_backup_with_reserved_token(&token, "test", &db, tables.clone(), &args).unwrap();
        let original = fs::read(store.path_for(&token)).unwrap();
        assert!(store.write_backup_with_reserved_token(&token, "test", &db, tables.clone(), &args).is_err());
        assert!(store.write_backup_with_reserved_token("../escape", "test", &db, tables, &args).is_err());
        assert_eq!(fs::read(store.path_for(&token)).unwrap(), original);
        let allowed = [db];
        assert_eq!(store.inspect_backup_token(&token, &allowed).status, UndoStatus::Available);
        assert_eq!(store.inspect_backup_token(&token, &[]).status, UndoStatus::Corrupt);
        fs::write(store.root.join(entries[0]["blob_ref"].as_str().unwrap()), b"broken").unwrap();
        assert_eq!(store.inspect_backup_token(&token, &allowed).status, UndoStatus::Corrupt);
    }

    #[test]
    fn retention_gc_protects_unsettled_across_homes_and_skips_corrupt_state() {
        use crate::retention_state::{RetentionRecord, RetentionRecordStatus};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("backups");
        let home = temp.path().join("home");
        let other = temp.path().join("other");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&other).unwrap();
        let store = BackupStore::new(&root);
        let state = store.retention_state(&home).unwrap();
        state.update(|_| Ok(())).unwrap();
        let valid = fs::read(state.path()).unwrap();
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - BACKUP_RETENTION_SECS - 100;
        let tokens = (0..16).map(|index| {
            let token = format!("{}-{index:032x}", epoch + index);
            let guard = store.lock_writes().unwrap();
            store.publish_reserved(
                &guard, &token, "test", Path::new("fake.db"), json!({}), &[],
            ).unwrap();
            token
        }).collect::<Vec<_>>();
        fs::write(state.path(), b"{").unwrap();
        store.write_backup("test", Path::new("fake.db"), json!({})).unwrap();
        assert!(tokens.iter().all(|token| store.path_for(token).exists()));
        fs::write(state.path(), valid).unwrap();
        store.retention_state(&other).unwrap().update(|_| Ok(())).unwrap();
        state.update(|state| {
            for (index, status) in [RetentionRecordStatus::Pending, RetentionRecordStatus::Partial, RetentionRecordStatus::Deleted].into_iter().enumerate() {
                state.records.push(RetentionRecord {
                    operation_id: format!("op-{index}"), thread_id: format!("thread-{index}"),
                    group_key: "test".into(), created_at_ms: 0, tokens: vec![tokens[index].clone()],
                    status,
                });
            }
            Ok(())
        }).unwrap();
        let mut expired = Vec::new();
        BackupStore::visit_expired_backups(&root, &mut |files| expired.extend_from_slice(files)).unwrap();
        assert!(!expired.contains(&store.path_for(&tokens[0])));
        assert!(!expired.contains(&store.path_for(&tokens[1])));
        assert!(expired.contains(&store.path_for(&tokens[2])));
        assert!(!expired.contains(&store.path_for(tokens.last().unwrap())));
        store.write_backup("test", Path::new("fake.db"), json!({})).unwrap();
        assert!(store.path_for(&tokens[0]).exists());
        assert!(store.path_for(&tokens[1]).exists());
        assert!(!store.path_for(&tokens[2]).exists());
    }

    #[test]
    fn retention_preflight_counts_physical_bytes_once_and_checks_volumes() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("session.sqlite");
        let a = temp.path().join("a.jsonl");
        let b = temp.path().join("b.jsonl");
        let c = temp.path().join("c.jsonl");
        let bytes = vec![0_u8; 4096];
        fs::write(&db, b"fixture").unwrap();
        fs::write(&a, &bytes).unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&c, &bytes).unwrap();
        let files = |second: &Path| {
            [a.as_path(), second].into_iter().map(|path| BackupFileSource {
                path: path.to_owned(),
                original_path: path.to_str().unwrap().into(),
            }).collect::<Vec<_>>()
        };
        let tables = json!({"threads":[{"id":"test"}]});
        let shared = [(db.clone(), tables.clone(), files(&b))];
        let distinct = [(db, tables, files(&c))];
        let needed = preflight_retention_disk_space(temp.path(), &shared, &[]).unwrap();
        let not_shared = preflight_retention_disk_space(temp.path(), &distinct, &[]).unwrap();
        assert_eq!(not_shared - needed, bytes.len() as u64);
        assert!(needed > bytes.len() as u64); // manifests also consume space
        assert!(preflight_retention_disk_space(&temp.path().join("missing"), &shared, &[]).is_err());
        assert!(preflight_retention_disk_space(temp.path(), &shared, &[temp.path().join("missing.db")]).is_err());
    }
}
