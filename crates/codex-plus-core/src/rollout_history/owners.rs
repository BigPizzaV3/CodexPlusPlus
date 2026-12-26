//! 批量维护核对所有登记。只读查询只解析同名候选，避免每次轮询访问所有会话文件。
use super::{Registration, physical_id, recorded_path, registrations_in};
use anyhow::{Context, ensure};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RolloutOwner {
    Known(String),
    Absent,
    Ambiguous,
}

pub fn recorded_owners_in(
    home: &Path,
    paths: impl IntoIterator<Item = PathBuf>,
) -> anyhow::Result<HashMap<PathBuf, RolloutOwner>> {
    let mut owners = HashMap::new();
    for row in registrations_in(paths, None)? {
        let raw = row.path.to_str().context("invalid rollout path")?;
        let Some(path) = recorded_path(Some(home), raw)? else {
            continue;
        };
        let owner = RolloutOwner::Known(row.id);
        owners
            .entry(fs::canonicalize(path)?)
            .and_modify(|old| {
                if *old != owner {
                    *old = RolloutOwner::Ambiguous;
                }
            })
            .or_insert(owner);
    }
    Ok(owners)
}

pub struct RegistrationIndex {
    records: Vec<Registration>,
    latest: HashMap<String, usize>,
    by_fragment: HashMap<String, Vec<usize>>,
}

type FileStamp = Option<(Option<SystemTime>, Option<SystemTime>, u64)>;
type DbStamp = (PathBuf, FileStamp, FileStamp);

fn file_stamp(path: &Path) -> anyhow::Result<FileStamp> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some((
            meta.modified().ok(),
            meta.created().ok(),
            meta.len(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn database_stamps(paths: Vec<PathBuf>) -> anyhow::Result<Vec<DbStamp>> {
    paths
        .into_iter()
        .map(|path| {
            let [_, wal, _] = crate::codex_sqlite::codex_sqlite_sidecar_paths(&path);
            let stamp = file_stamp(&path)?;
            Ok((path, stamp, file_stamp(&wal)?))
        })
        .collect()
}

// 仅作预筛。WSL 的路径分隔符、压缩替名和大小写差异都要在真实路径核对前保留。
fn fragment_key(path: &Path) -> String {
    if let Some(id) = physical_id(path) {
        return id.to_string();
    }
    let raw = path.to_string_lossy();
    let name = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    name.strip_suffix(".zst").unwrap_or(name).to_lowercase()
}

impl RegistrationIndex {
    pub fn load(paths: impl IntoIterator<Item = PathBuf>) -> anyhow::Result<Self> {
        Ok(Self::from_records(registrations_in(paths, None)?))
    }

    /// 只读轮询共享登记快照。先核对所有候选库与 WAL，空库、新增库和路径变化也会使缓存失效。
    pub(crate) fn snapshot(
        home: &Path,
        candidates: impl Fn() -> anyhow::Result<Vec<PathBuf>>,
        load: impl Fn() -> anyhow::Result<Self>,
    ) -> anyhow::Result<Arc<Self>> {
        type Snapshot = (Vec<DbStamp>, Arc<RegistrationIndex>);
        static CACHE: LazyLock<crate::rollout_read_cache::RolloutReadCache<Snapshot, 4>> =
            LazyLock::new(Default::default);
        let slot = CACHE.slot(home);
        let mut cached = slot.lock().unwrap_or_else(|error| error.into_inner());
        let mut before = database_stamps(candidates()?)?;
        if let Some((known, index)) = cached.as_ref()
            && *known == before
        {
            return Ok(Arc::clone(index));
        }
        // 读取期间可能正好切库或追加 WAL。重新取一次稳定快照再允许归属判断。
        for _ in 0..2 {
            let index = Arc::new(load()?);
            let after = database_stamps(candidates()?)?;
            if before == after {
                *cached = Some((before, Arc::clone(&index)));
                return Ok(index);
            }
            before = after;
        }
        anyhow::bail!("读取时会话登记已变更")
    }

    pub fn cached_in(home: &Path, paths: &[PathBuf]) -> anyhow::Result<Arc<Self>> {
        Self::snapshot(
            home,
            || Ok(paths.to_vec()),
            || Self::load(paths.iter().cloned()),
        )
    }

    /// 复用已按更新时间降序读取的登记，避免批量核对时重复扫描数据库。
    pub fn from_records(records: Vec<Registration>) -> Self {
        let mut latest = HashMap::new();
        let mut by_fragment = HashMap::<String, Vec<usize>>::new();
        for (index, row) in records.iter().enumerate() {
            latest.entry(row.id.clone()).or_insert(index);
            by_fragment
                .entry(fragment_key(&row.path))
                .or_default()
                .push(index);
        }
        Self {
            records,
            latest,
            by_fragment,
        }
    }

    pub(crate) fn path_for(&self, home: &Path, id: &str) -> anyhow::Result<PathBuf> {
        let index = self
            .latest
            .get(id)
            .with_context(|| format!("会话 {id} 没有 rollout 文件"))?;
        let raw = self.records[*index]
            .path
            .to_str()
            .context("invalid rollout path")?;
        recorded_path(Some(home), raw)?.with_context(|| format!("会话 {id} 没有 rollout 文件"))
    }

    /// 只核对登记冲突，调用方还需用文件头确认逻辑 ID。没有单独登记的父分片是合法的。
    pub fn verify(&self, home: &Path, id: &str, path: &Path) -> anyhow::Result<()> {
        let Some(candidates) = self.by_fragment.get(&fragment_key(path)) else {
            return Ok(());
        };
        for &index in candidates {
            let row = &self.records[index];
            if row.id == id {
                continue;
            }
            let raw = row.path.to_str().context("invalid rollout path")?;
            if let Some(other) = recorded_path(Some(home), raw)? {
                ensure!(
                    fs::canonicalize(other)? != fs::canonicalize(path)?,
                    "ambiguous rollout ownership"
                );
            } else {
                // 移入归档后旧登记仍引用同一物理 UUID，不能因为原文件消失就忽略冲突。
                ensure!(
                    physical_id(path).is_none(),
                    "ambiguous archived rollout ownership"
                );
            }
        }
        Ok(())
    }
}
