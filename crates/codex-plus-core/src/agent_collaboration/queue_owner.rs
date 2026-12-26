//! 协作任务监督者的存活标记（#2772）。
//!
//! 排队任务由提交它的进程定期续租，但电脑睡眠或进程卡顿超过租约后，只看时间会把仍存活进程
//! 自己的排队任务误判为失联。每个监督任务独占一份标记，监督结束或取消时立即释放；
//! 进程崩溃时由操作系统释放。其他进程可在租约过期后判断该任务是否仍有监督者。

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;

const LOCK_EXTENSION: &str = "lock";

/// 协作状态文件对应的持有者标记目录（与状态文件同级）。
pub(super) fn owners_dir(store_path: &Path) -> PathBuf {
    let name = store_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agent-collaboration".to_string());
    store_path.with_file_name(format!("{name}.owners"))
}

#[derive(Debug)]
pub(super) struct Owner {
    token: String,
    path: PathBuf,
    file: File,
}

impl Owner {
    pub(super) fn acquire(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        sweep_stale(dir);
        let token = uuid::Uuid::new_v4().to_string();
        let path = dir.join(format!("{token}.{LOCK_EXTENSION}"));
        // 锁住临时文件后再发布，避免清理者在创建与加锁之间把它当成过期标记。
        let temporary = dir.join(format!("{token}.tmp"));
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&temporary)?;
        if let Err(error) = file
            .try_lock_exclusive()
            .and_then(|()| std::fs::rename(&temporary, &path))
        {
            let _ = std::fs::remove_file(temporary);
            return Err(error);
        }
        Ok(Self { token, path, file })
    }

    pub(super) fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `token` 对应的持有进程是否还在。标记文件还被锁着即仍存活；文件不存在或能被锁住即已退出
/// （顺手删掉该文件）。`token` 不是本模块生成的 id 或无法判断时返回 false，退回只按租约判断。
pub(super) fn is_alive(dir: &Path, token: &str) -> bool {
    // 只接受规范的 uuid，防止状态文件里的内容拼出目录外的路径。
    if uuid::Uuid::parse_str(token).map(|id| id.hyphenated().to_string()) != Ok(token.to_string()) {
        return false;
    }
    let path = dir.join(format!("{token}.{LOCK_EXTENSION}"));
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    match file.try_lock_exclusive() {
        Ok(()) => {
            drop(file);
            let _ = std::fs::remove_file(&path);
            false
        }
        Err(error) => error.kind() == fs2::lock_contended_error().kind(),
    }
}

fn sweep_stale(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() != Some(OsStr::new(LOCK_EXTENSION)) {
            continue;
        }
        if let Some(token) = path.file_stem().and_then(OsStr::to_str) {
            // 已退出进程的标记文件会在检查时删掉；仍存活的不动。
            let _ = is_alive(dir, token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 等锁真正放开再下结论。锁是跟着「打开的文件」走的：测试并行跑时，别的线程正在启动子进程的那一瞬间，
    /// 子进程带着这个描述符的副本，这边关掉之后锁要等那份也关掉才空出来（实测 4000 次里约 46 次）。
    /// 这时 `is_alive` 报「还在」是对的，生产里下一轮检查就会更正；测试要的是最终结果，所以等一等。
    fn eventually(mut attempt: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if attempt() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        attempt()
    }

    /// 另一个进程持有的标记：锁着时算存活，锁释放（进程退出）后算已退出并删掉标记文件。
    #[test]
    fn foreign_owner_is_alive_only_while_its_marker_is_locked() {
        let temp = tempfile::tempdir().unwrap();
        let dir = owners_dir(&temp.path().join("collaboration.sqlite3"));
        std::fs::create_dir_all(&dir).unwrap();
        let token = uuid::Uuid::new_v4().to_string();
        let path = dir.join(format!("{token}.{LOCK_EXTENSION}"));
        let marker = File::create(&path).unwrap();
        marker.try_lock_exclusive().unwrap();
        assert!(is_alive(&dir, &token));
        assert!(path.exists());

        drop(marker);
        assert!(eventually(|| !is_alive(&dir, &token)));
        assert!(!path.exists(), "已退出持有者的标记文件应被清掉");
        assert!(!is_alive(&dir, &token), "标记文件不存在时同样算已退出");
    }

    #[test]
    fn own_marker_stays_alive_and_invalid_tokens_are_never_alive() {
        let temp = tempfile::tempdir().unwrap();
        let dir = owners_dir(&temp.path().join("collaboration.sqlite3"));
        // 已退出进程留下的标记在本进程首次登记时被清掉。
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join(format!("{}.{LOCK_EXTENSION}", uuid::Uuid::new_v4()));
        File::create(&stale).unwrap();

        let owner = Owner::acquire(&dir).unwrap();
        let token = owner.token().to_owned();
        let other = Owner::acquire(&dir).unwrap();
        assert_ne!(other.token(), token);
        assert!(is_alive(&dir, &token));
        assert!(dir.join(format!("{token}.{LOCK_EXTENSION}")).exists());
        assert!(!stale.exists());
        drop(owner);
        assert!(!is_alive(&dir, &token));
        assert!(is_alive(&dir, other.token()));

        for invalid in ["", "../escape", "not-a-uuid"] {
            assert!(!is_alive(&dir, invalid), "{invalid}");
        }
        let braced = format!("{{{token}}}");
        assert!(!is_alive(&dir, &braced));
    }
}
