//! 拓展和 dsh 安装共用的目录切换。调用方持有对应写锁，只在最后一步成功后才清理暂存。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

pub(crate) fn lock_file(path: &Path) -> anyhow::Result<fs::File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("无法打开写锁 {}", path.display()))?;
    fs2::FileExt::lock_exclusive(&file)
        .with_context(|| format!("无法获取写锁 {}", path.display()))?;
    Ok(file)
}

pub(crate) fn entry_exists(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("无法检查 {}", path.display())),
    }
}

/// 不把权限错误、目录冲突等当作跨卷复制；只切换同卷的完整目录。
fn rename(from: &Path, to: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(!entry_exists(to)?, "{} 已存在，未覆盖", to.display());
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(from, to).with_context(|| format!("无法将 {} 移到 {}", from.display(), to.display()))
}

enum Undo {
    Move {
        from: PathBuf,
        to: PathBuf,
    },
    File {
        path: PathBuf,
        original: Option<Vec<u8>>,
    },
}

pub(crate) struct PackageTransaction {
    undo: Vec<Undo>,
}

impl PackageTransaction {
    pub(crate) fn run<T>(apply: impl FnOnce(&mut Self) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let mut transaction = Self { undo: Vec::new() };
        match apply(&mut transaction) {
            Ok(value) => Ok(value),
            Err(mut error) => {
                for undo in transaction.undo.into_iter().rev() {
                    let restored = match undo {
                        Undo::Move { from, to } => rename(&from, &to),
                        Undo::File {
                            path,
                            original: Some(bytes),
                        } => crate::settings::atomic_write_secret(&path, &bytes),
                        Undo::File {
                            path,
                            original: None,
                        } => fs::remove_file(&path)
                            .with_context(|| format!("无法撤回 {}", path.display())),
                    };
                    if let Err(restore) = restored {
                        error = error.context(format!("安装回滚失败：{restore:#}"));
                    }
                }
                Err(error)
            }
        }
    }

    pub(crate) fn rename(&mut self, from: &Path, to: &Path) -> anyhow::Result<()> {
        rename(from, to)?;
        self.undo.push(Undo::Move {
            from: to.to_owned(),
            to: from.to_owned(),
        });
        Ok(())
    }

    pub(crate) fn write_json(
        &mut self,
        path: &Path,
        value: &impl serde::Serialize,
    ) -> anyhow::Result<()> {
        let original = if entry_exists(path)? {
            Some(fs::read(path)?)
        } else {
            None
        };
        let bytes = serde_json::to_vec_pretty(value)?;
        if original.as_deref() == Some(&bytes) {
            return Ok(());
        }
        crate::settings::atomic_write_secret(path, &bytes)?;
        self.undo.push(Undo::File {
            path: path.to_owned(),
            original,
        });
        Ok(())
    }
}

/// 临时目录本身不含清单，扫描器不会将候选包或备份识别成另一个拓展。
pub(crate) struct WriteStaging {
    root: PathBuf,
    pub(crate) candidate: PathBuf,
}

impl WriteStaging {
    pub(crate) fn new(root: &Path, existing: Option<&Path>) -> anyhow::Result<Self> {
        let root = root.join(format!(".codexpp-write-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root)?;
        let staging = Self {
            candidate: root.join("candidate"),
            root,
        };
        if let Some(current) = existing {
            copy_existing_package(current, &staging.candidate)?;
        } else {
            fs::create_dir(&staging.candidate)?;
        }
        Ok(staging)
    }

    pub(crate) fn publish(
        &self,
        target: &Path,
        replacing: bool,
        before_publish: impl FnOnce(&mut PackageTransaction) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let backup = self.root.join("previous");
        PackageTransaction::run(|transaction| {
            if replacing {
                transaction.rename(target, &backup)?;
            }
            before_publish(transaction)?;
            transaction.rename(&self.candidate, target)
        })?;
        if replacing {
            let _ = fs::remove_dir_all(backup);
        }
        Ok(())
    }
}

impl Drop for WriteStaging {
    fn drop(&mut self) {
        // 回滚本身出错时 previous 可能是唯一的旧包，只删除本次创建的候选。
        let _ = fs::remove_dir_all(&self.candidate);
        let _ = fs::remove_dir(&self.root);
    }
}

/// 旧包里未编辑的文件也必须保留（含 .git 和二进制资源）。不跟随包内链接。
fn copy_existing_package(source: &Path, target: &Path) -> anyhow::Result<()> {
    let mut pending = vec![(source.to_owned(), target.to_owned())];
    while let Some((from, to)) = pending.pop() {
        fs::create_dir(&to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let path = entry.path();
            let destination = to.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push((path, destination));
            } else if kind.is_file() {
                fs::copy(&path, &destination)
                    .with_context(|| format!("无法暂存拓展文件 {}", path.display()))?;
            } else {
                anyhow::bail!("{} 可能指向拓展包以外，未写入", path.display());
            }
        }
    }
    Ok(())
}
