//! 旧版示例壁纸只在用户确认时安装。地址、文件名和校验值都不接受前端输入。
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

const SOURCE: &str = "https://raw.githubusercontent.com/BigPizzaV3/CodexPlusPlus/1d54863e2708a687bca09022a8261ab02166cc00/assets/inject/upstream/dream-skin";
const LIMIT: usize = 2 * 1024 * 1024;

#[cfg(windows)]
const SAMPLE: (&str, &str, &str, &str) = (
    "windows/dream-reference.jpg",
    "legacy-sample.jpg",
    "image/jpeg",
    "ada9d14333d0b8a08ce59d64bed1ffc33e6503ed3b141ab4dc9d1721c47af192",
);
#[cfg(not(windows))]
const SAMPLE: (&str, &str, &str, &str) = (
    "macos/portal-hero.png",
    "legacy-sample.png",
    "image/png",
    "31bde93bb02d6723e0b6aa0ead675577604120acb0a6799163dd37f5cdd0a08e",
);

fn path(state_dir: &Path) -> Result<PathBuf> {
    let directory = state_dir.join("dream-skin");
    let meta = directory.symlink_metadata()?;
    ensure!(meta.is_dir() && !meta.is_symlink(), "示例壁纸目录不可用");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(meta.file_attributes() & 0x400 == 0, "示例壁纸目录不可用");
    }
    Ok(directory.join(SAMPLE.1))
}

fn read_checked(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && meta.len() <= LIMIT as u64, "示例壁纸文件无效");
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    super::verify_sha256(&bytes, SAMPLE.3, "示例壁纸")?;
    Ok(bytes)
}

pub fn installed(state_dir: &Path) -> Option<(&'static str, Vec<u8>)> {
    let bytes = read_checked(&path(state_dir).ok()?).ok()?;
    Some((SAMPLE.2, bytes))
}

pub async fn install(state_dir: &Path) -> Result<()> {
    if installed(state_dir).is_some() {
        return Ok(());
    }
    let client = super::market_http_client()?;
    let url = format!("{SOURCE}/{}", SAMPLE.0);
    let bytes = super::download_limited(&client, &url, LIMIT).await?;
    save_verified(state_dir, &bytes)
}

fn save_verified(state_dir: &Path, bytes: &[u8]) -> Result<()> {
    super::verify_sha256(bytes, SAMPLE.3, "示例壁纸")?;
    std::fs::create_dir_all(state_dir.join("dream-skin"))?;
    let target = path(state_dir)?;
    if target.symlink_metadata().is_ok() {
        read_checked(&target).context("同名文件并非旧版示例壁纸，已保留原文件")?;
        return Ok(());
    }
    crate::settings::atomic_write(&target, bytes)
}

/// 只有经校验的单个示例文件可以卸载。用户主题里的副本和自定义媒体始终独立。
pub fn uninstall(state_dir: &Path) -> Result<()> {
    let target = path(state_dir)?;
    read_checked(&target).context("无法确认是旧版示例壁纸，已保留原文件")?;
    std::fs::remove_file(target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/inject/upstream/dream-skin").join(SAMPLE.0)).unwrap()
    }

    #[test]
    fn sample_is_opt_in_verified_and_independent_of_custom_media() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path();
        assert!(installed(state).is_none());
        assert!(save_verified(state, b"not a sample").is_err());
        assert!(!state.join("dream-skin").exists());
        let original = fixture();
        let blank = crate::assets::dream_skin_default_image_at(state);
        save_verified(state, &original).unwrap();
        assert_eq!(crate::assets::dream_skin_default_image_at(state).1, original);
        let user_image = state.join("dream-skin/current.png");
        std::fs::write(&user_image, b"mine").unwrap();
        assert_eq!(installed(state).unwrap().1, original);
        uninstall(state).unwrap();
        assert_eq!(crate::assets::dream_skin_default_image_at(state), blank);
        assert!(installed(state).is_none());
        assert_eq!(std::fs::read(&user_image).unwrap(), b"mine");
        std::fs::write(path(state).unwrap(), b"unrelated").unwrap();
        assert!(uninstall(state).is_err());
        assert!(save_verified(state, &original).is_err());
        assert_eq!(std::fs::read(path(state).unwrap()).unwrap(), b"unrelated");
    }

    #[tokio::test]
    #[ignore = "downloads the pinned sample from the public repository"]
    async fn pinned_wallpaper_installs_only_in_the_selected_directory() {
        let root = tempfile::tempdir().unwrap();
        install(root.path()).await.unwrap();
        assert_eq!(installed(root.path()).unwrap().1, fixture());
    }

    #[cfg(unix)]
    #[test]
    fn redirected_sample_directory_is_never_read_or_changed() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join(SAMPLE.1);
        std::fs::write(&target, fixture()).unwrap();
        std::os::unix::fs::symlink(other.path(), root.path().join("dream-skin")).unwrap();
        assert!(installed(root.path()).is_none());
        assert!(uninstall(root.path()).is_err());
        assert!(save_verified(root.path(), &fixture()).is_err());
        assert!(target.exists());
    }
}
