use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::settings::{BackendSettings, DreamSkinThemeConfig, SettingsStore};

const THEMES_DIR: &str = "dream-skin/themes";
const THEME_CONFIG_FILE: &str = "theme.json";
const THEME_CONFIG_LIMIT: u64 = 256 * 1024;
pub const BUILTIN_THEME_KEY: &str = "builtin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DreamSkinThemeKind {
    Builtin,
    Stored,
    ActiveUnsaved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeSummary {
    pub key: String,
    pub id: String,
    pub name: String,
    pub preview_path: String,
    pub kind: DreamSkinThemeKind,
    pub builtin: bool,
    pub active: bool,
    pub modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeDraft {
    pub config: DreamSkinThemeConfig,
    pub image_path: String,
    pub builtin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeLibrary {
    pub themes: Vec<DreamSkinThemeSummary>,
    pub active_draft: DreamSkinThemeDraft,
    #[serde(default)]
    pub builtin_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeSaveOutcome {
    pub summary: DreamSkinThemeSummary,
    pub library: DreamSkinThemeLibrary,
}

/// 判断 ID 是否指向内置默认主题（兼容 key `"builtin"` 与默认主题 ID `"dream-neutral"`）。
pub fn is_builtin_theme_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed == BUILTIN_THEME_KEY || trimmed == DreamSkinThemeConfig::default().id
}

/// 皮肤是否处于启用且未暂停状态（正在生效中）。
pub fn is_dream_skin_enabled(settings: &BackendSettings) -> bool {
    settings.codex_app_dream_skin_enabled && !settings.codex_app_dream_skin_paused
}

/// 当前配置是否指向内置默认主题。
/// 设置里残留的图片路径可能已失效（issue #3949）：配置仍是内置主题但图片文件
/// 不存在时同样视为正在使用内置主题，避免主题列表冒出 active-unsaved，也保证
/// 删除/就地编辑内置主题的保护与列表判定一致。目录路径不算有效图片。
pub fn is_builtin_theme_current(settings: &BackendSettings) -> bool {
    settings.codex_app_dream_skin_theme_config == DreamSkinThemeConfig::default()
        && (settings.codex_app_dream_skin_image_path.trim().is_empty()
            || !Path::new(settings.codex_app_dream_skin_image_path.trim()).is_file())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinActivation {
    pub config: DreamSkinThemeConfig,
    pub active_image_path: String,
}

/// 新实例仅复制当前选中的主题；不共享主实例路径，也不复制整个主题库。
/// 先完整读取和校验，再在新状态目录里发布快照；已有快照一律不覆盖。
pub fn prepare_instance_theme_snapshot(
    source_state: &Path,
    target_state: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<DreamSkinActivation> {
    std::fs::create_dir_all(target_state)?;
    reject_symlink(target_state)?;
    let target_state = target_state.canonicalize()?;
    let source_state = source_state.canonicalize()?;
    if source_state == target_state {
        bail!("instance theme snapshot requires a separate state directory");
    }
    let config = settings.codex_app_dream_skin_theme_config.clone();
    let image = settings.codex_app_dream_skin_image_path.trim();
    if image.is_empty() {
        return Ok(DreamSkinActivation {
            config,
            active_image_path: String::new(),
        });
    }
    let source = Path::new(image);
    if !crate::dream_skin::is_managed_dream_skin_image(source, &source_state)
        && stored_theme_image_extension(&source_state, source).is_none()
    {
        bail!("instance theme image is outside the source state directory");
    }
    let draft = DreamSkinThemeDraft {
        config: config.clone(),
        image_path: image.into(),
        builtin: false,
    };
    validate_theme_draft(&draft)?;
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|_| supported_image_extension(source))
        .context("unsupported instance theme image")?;
    let video = crate::dream_skin::video_mime(&extension).is_some();
    let limit = if video { crate::dream_skin::DREAM_SKIN_PREPARED_LIMIT } else { 32 * 1024 * 1024 };
    let image_bytes = read_snapshot_asset(source, &source_state, limit)?;
    if video { crate::dream_skin::validate_skin_video(&image_bytes, &extension)?; }
    let css_source = if crate::dream_skin::is_managed_dream_skin_image(source, &source_state) {
        source.with_file_name("current.css")
    } else {
        source.with_file_name("theme.css")
    };
    let css = if css_source.try_exists()? {
        let bytes = read_snapshot_asset(&css_source, &source_state, THEME_CONFIG_LIMIT)?;
        crate::dream_skin_package::validate_safe_css(std::str::from_utf8(&bytes)?)?;
        Some(bytes)
    } else {
        None
    };
    let mut auxiliary = Vec::new();
    for name in ["manifest.json", "LICENSE.txt"] {
        let path = source_state.join(THEMES_DIR).join(&config.id).join(name);
        if path.try_exists()? {
            auxiliary.push((
                name,
                read_snapshot_asset(&path, &source_state, THEME_CONFIG_LIMIT)?,
            ));
        }
    }
    let target = target_state.join("dream-skin");
    if std::fs::symlink_metadata(&target).is_ok() {
        bail!("instance theme snapshot already exists");
    }
    let staging = target_state.join(format!(".dream-skin-snapshot-{}", unique_suffix()));
    std::fs::create_dir(&staging)?;
    let active = staging.join("theme");
    let stored = staging.join("themes").join(&config.id);
    std::fs::create_dir_all(&active)?;
    std::fs::create_dir_all(&stored)?;
    crate::settings::atomic_write(&active.join(format!("current.{extension}")), &image_bytes)?;
    crate::settings::atomic_write(&stored.join(format!("image.{extension}")), &image_bytes)?;
    crate::settings::atomic_write(
        &stored.join(THEME_CONFIG_FILE),
        &serde_json::to_vec_pretty(&config)?,
    )?;
    if let Some(css) = &css {
        crate::settings::atomic_write(&active.join("current.css"), css)?;
        crate::settings::atomic_write(&stored.join("theme.css"), css)?;
    }
    for (name, bytes) in &auxiliary {
        crate::settings::atomic_write(&stored.join(name), bytes)?;
    }
    // 复制各文件期间主实例可能切换主题；发布前再核对同一份输入，拒绝混合快照。
    if read_snapshot_asset(source, &source_state, limit)? != image_bytes
        || css.as_ref().is_some_and(|bytes| {
            read_snapshot_asset(&css_source, &source_state, THEME_CONFIG_LIMIT)
                .ok()
                .as_ref()
                != Some(bytes)
        })
        || auxiliary.iter().any(|(name, bytes)| {
            read_snapshot_asset(
                &source_state.join(THEMES_DIR).join(&config.id).join(name),
                &source_state,
                THEME_CONFIG_LIMIT,
            )
            .ok()
            .as_ref()
                != Some(bytes)
        })
    {
        bail!("source theme changed during instance snapshot");
    }
    if std::fs::symlink_metadata(&target).is_ok() {
        bail!("instance theme snapshot already exists");
    }
    std::fs::rename(&staging, &target).context("failed to publish instance theme snapshot")?;
    Ok(DreamSkinActivation {
        config,
        active_image_path: target
            .join("theme")
            .join(format!("current.{extension}"))
            .to_string_lossy()
            .into_owned(),
    })
}

fn read_snapshot_asset(path: &Path, root: &Path, limit: u64) -> anyhow::Result<Vec<u8>> {
    use std::io::Read;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > limit
        || !path.canonicalize()?.starts_with(root)
    {
        bail!("invalid instance theme asset: {}", path.display());
    }
    let file = std::fs::File::open(path)?;
    let opened = file.metadata()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    let after = std::fs::symlink_metadata(path)?;
    if bytes.len() as u64 > limit
        || opened.len() != metadata.len()
        || opened.modified()? != metadata.modified()?
        || after.len() != metadata.len()
        || after.modified()? != metadata.modified()?
        || after.file_type().is_symlink()
    {
        bail!(
            "instance theme asset changed during snapshot: {}",
            path.display()
        );
    }
    Ok(bytes)
}

pub fn list_dream_skin_themes(
    state_dir: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<DreamSkinThemeLibrary> {
    let default_theme = DreamSkinThemeConfig::default();
    let active_config = settings.codex_app_dream_skin_theme_config.clone();
    let active_image_path = settings.codex_app_dream_skin_image_path.trim().to_string();
    // 设置里残留的图片路径可能已失效（issue #3949）：配置仍是内置主题但图片文件不存在时，
    // 视为正在使用内置主题，避免主题列表多出一个不可删除的 active-unsaved 重复项。
    // 判定统一收口在 is_builtin_theme_current，与删除/就地编辑的保护共用同一语义。
    let is_default_active = is_builtin_theme_current(settings);
    let skin_enabled = is_dream_skin_enabled(settings);
    // 内置主题被隐藏后，仅当皮肤已启用且确实正在使用内置主题时照常显示；
    // 皮肤未启用/已暂停时不再展示，也不冒出 active-unsaved（#3888）。
    let show_builtin = !settings.codex_app_dream_skin_builtin_hidden
        || (skin_enabled && is_default_active);

    let mut themes = Vec::new();
    if show_builtin {
        themes.push(DreamSkinThemeSummary {
            key: BUILTIN_THEME_KEY.to_string(),
            id: default_theme.id.clone(),
            name: default_theme.name.clone(),
            preview_path: String::new(),
            kind: DreamSkinThemeKind::Builtin,
            builtin: true,
            active: is_default_active,
            modified: false,
        });
    }

    let themes_dir = state_dir.join(THEMES_DIR);
    if themes_dir.is_dir() {
        for entry in std::fs::read_dir(&themes_dir)
            .with_context(|| format!("failed to read {}", themes_dir.display()))?
        {
            let entry = entry?;
            if let Some(summary) =
                read_theme_summary(state_dir, &entry.path(), &active_config, &active_image_path)
            {
                themes.push(summary);
            }
        }
    }

    let suppress_unsaved_default = !show_builtin && is_default_active && !skin_enabled;
    if !suppress_unsaved_default && !themes.iter().any(|theme| theme.active) {
        themes.push(DreamSkinThemeSummary {
            key: "active-unsaved".to_string(),
            id: active_config.id.clone(),
            name: active_config.name.clone(),
            preview_path: active_image_path.clone(),
            kind: DreamSkinThemeKind::ActiveUnsaved,
            builtin: false,
            active: true,
            modified: true,
        });
    }

    // 有内置项时固定首位，其余项按名称/ID 排序；无内置项时从 0 开始排序，避免空列表 panic 或漏排。
    let sort_start = usize::from(show_builtin);
    if sort_start < themes.len() {
        themes[sort_start..].sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        });
    }

    Ok(DreamSkinThemeLibrary {
        themes,
        active_draft: DreamSkinThemeDraft {
            config: active_config,
            image_path: active_image_path,
            builtin: false,
        },
        builtin_hidden: !show_builtin,
    })
}

fn read_theme_summary(
    state_dir: &Path,
    directory: &Path,
    active_config: &DreamSkinThemeConfig,
    active_image_path: &str,
) -> Option<DreamSkinThemeSummary> {
    let metadata = std::fs::symlink_metadata(directory).ok()?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return None;
    }
    let id = directory.file_name()?.to_str()?;
    if !valid_theme_id(id) {
        return None;
    }
    let config_path = directory.join(THEME_CONFIG_FILE);
    let config_metadata = std::fs::symlink_metadata(&config_path).ok()?;
    if !config_metadata.file_type().is_file()
        || config_metadata.file_type().is_symlink()
        || config_metadata.len() > THEME_CONFIG_LIMIT
    {
        return None;
    }
    let config: DreamSkinThemeConfig =
        serde_json::from_slice(&std::fs::read(&config_path).ok()?).ok()?;
    if config.id != id || config.name.trim().is_empty() {
        return None;
    }
    let image_path = find_theme_image(directory)?;
    let active = config.id == active_config.id;
    let modified = active
        && (config != *active_config || !image_matches_active(state_dir, &image_path, active_image_path));
    Some(DreamSkinThemeSummary {
        key: format!("stored:{id}"),
        id: config.id,
        name: config.name,
        preview_path: image_path.to_string_lossy().into_owned(),
        kind: DreamSkinThemeKind::Stored,
        builtin: false,
        active,
        modified,
    })
}

fn find_theme_image(directory: &Path) -> Option<PathBuf> {
    let mut images = std::fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Ok(metadata) = std::fs::symlink_metadata(path) else {
                return false;
            };
            metadata.file_type().is_file()
                && !metadata.file_type().is_symlink()
                && supported_image_extension(path)
        });
    let image = images.next()?;
    if images.next().is_some() {
        return None;
    }
    Some(image)
}

fn supported_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|extension| {
            matches!(
                extension.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "mp4" | "webm"
            )
        })
}

fn stored_theme_image_extension(state_dir: &Path, source: &Path) -> Option<String> {
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|_| supported_image_extension(source))?;
    let source = std::fs::canonicalize(source).ok()?;
    let themes_dir = std::fs::canonicalize(state_dir.join(THEMES_DIR)).ok()?;
    let theme_dir = source.parent()?;
    if theme_dir.parent()? != themes_dir {
        return None;
    }
    let theme_id = theme_dir.file_name()?.to_str()?;
    valid_theme_id(theme_id).then_some(extension)
}

fn valid_theme_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        })
}

fn allocate_stored_theme_id(state_dir: &Path, name: &str) -> String {
    let mut base = slugify_theme_id(name);
    if base.len() > 50 {
        base.truncate(50);
        base = base.trim_end_matches('-').to_string();
    }
    if base.is_empty() {
        base = format!("theme-{}", unique_suffix());
    }
    let base = if is_builtin_theme_id(&base) {
        format!("{base}-custom")
    } else {
        base
    };
    let themes_dir = state_dir.join(THEMES_DIR);
    let mut id = base.clone();
    let mut suffix = 2usize;
    while is_builtin_theme_id(&id) || themes_dir.join(&id).exists() {
        id = format!("{base}-{suffix}");
        suffix += 1;
    }
    id
}

pub fn create_dream_skin_theme_from_image(
    source: &Path,
    state_dir: &Path,
) -> anyhow::Result<DreamSkinThemeDraft> {
    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("Dream Skin");
    let id = allocate_stored_theme_id(state_dir, stem);
    let mut config = DreamSkinThemeConfig::default();
    config.id = id;
    config.name = stem.to_string();
    let draft = DreamSkinThemeDraft {
        config,
        image_path: source.to_string_lossy().into_owned(),
        builtin: false,
    };
    save_dream_skin_theme(state_dir, &draft)?;
    load_stored_dream_skin_theme(state_dir, &draft.config.id)
}

fn copy_theme_attachments(directory: &Path, staging: &Path, id: &str) -> anyhow::Result<()> {
    if !directory.try_exists()? {
        return Ok(());
    }
    reject_symlink(directory)?;
    ensure_known_theme_directory(directory)?;
    let root = directory.canonicalize()?;
    for name in ["manifest.json", "theme.css", "LICENSE.txt"] {
        let path = directory.join(name);
        if !path.try_exists()? {
            continue;
        }
        let bytes = read_snapshot_asset(&path, &root, THEME_CONFIG_LIMIT)?;
        if name == "manifest.json" {
            let manifest: crate::dream_skin_package::DreamSkinPackageManifest =
                serde_json::from_slice(&bytes).context("本地主题包清单无效")?;
            if manifest.theme_id != id || !directory.join("theme.css").is_file() {
                bail!("本地主题包清单与主题不匹配或样式文件缺失");
            }
        } else if name == "theme.css" {
            crate::dream_skin_package::validate_safe_css(std::str::from_utf8(&bytes)?)?;
        }
        crate::settings::atomic_write(&staging.join(name), &bytes)?;
    }
    Ok(())
}

pub fn save_dream_skin_theme(
    state_dir: &Path,
    draft: &DreamSkinThemeDraft,
) -> anyhow::Result<DreamSkinThemeSummary> {
    validate_theme_draft(draft)?;
    if is_builtin_theme_id(&draft.config.id) {
        bail!("built-in Dream Skin theme id is reserved");
    }
    let themes_dir = state_dir.join(THEMES_DIR);
    std::fs::create_dir_all(&themes_dir)
        .with_context(|| format!("failed to create {}", themes_dir.display()))?;
    reject_symlink(&themes_dir)?;

    let target = themes_dir.join(&draft.config.id);
    let suffix = unique_suffix();
    let staging = themes_dir.join(format!(".stage-{}-{suffix}", draft.config.id));
    std::fs::create_dir(&staging).with_context(|| {
        format!(
            "failed to create theme staging directory {}",
            staging.display()
        )
    })?;

    let staged = (|| -> anyhow::Result<()> {
        copy_theme_attachments(&target, &staging, &draft.config.id)?;
        if draft.image_path.trim().is_empty() {
            let (mime, bytes) = crate::assets::dream_skin_default_image_at(state_dir);
            let filename = if mime == "image/jpeg" { "image.jpg" } else { "image.png" };
            crate::settings::atomic_write(&staging.join(filename), &bytes)?;
        } else {
            let source = Path::new(draft.image_path.trim());
            // 已入库的主题图片直接原样复制，避免重命名或仅改文字配色时被二次转码导致字节变化。
            if let Some(extension) = stored_theme_image_extension(state_dir, source) {
                let bytes = if crate::dream_skin::video_mime(&extension).is_some() {
                    crate::dream_skin::read_skin_video(source, &extension)?
                } else {
                    std::fs::read(source).with_context(|| {
                        format!("failed to read Dream Skin image {}", source.display())
                    })?
                };
                crate::settings::atomic_write(&staging.join(format!("image.{extension}")), &bytes)?;
            } else {
                crate::dream_skin::prepare_dream_skin_image_for_directory(
                    source,
                    &staging,
                    "image",
                )?;
            }
        }
        let config = serde_json::to_vec_pretty(&draft.config)?;
        if config.len() as u64 > THEME_CONFIG_LIMIT {
            bail!("Dream Skin theme config exceeds 256 KiB");
        }
        crate::settings::atomic_write(&staging.join(THEME_CONFIG_FILE), &config)?;
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = remove_known_theme_directory(&staging);
        return Err(error);
    }

    if let Err(error) = replace_theme_directory(&staging, &target, &suffix) {
        let _ = remove_known_theme_directory(&staging);
        return Err(error);
    }
    let stored = load_stored_dream_skin_theme(state_dir, &draft.config.id)?;
    Ok(summary_from_draft(&stored, false, false))
}

pub fn save_validated_dream_skin_package(
    state_dir: &Path,
    package: &crate::dream_skin_package::ValidatedDreamSkinPackage,
) -> anyhow::Result<DreamSkinThemeSummary> {
    let config: DreamSkinThemeConfig = serde_json::from_value(package.theme.clone())
        .context("主题包 theme.json 与 Codex++ 主题配置不兼容")?;
    let draft = DreamSkinThemeDraft {
        config: config.clone(),
        image_path: String::new(),
        builtin: false,
    };
    validate_theme_draft(&draft)?;
    if is_builtin_theme_id(&draft.config.id) {
        bail!("built-in Dream Skin theme id is reserved");
    }

    let themes_dir = state_dir.join(THEMES_DIR);
    std::fs::create_dir_all(&themes_dir)
        .with_context(|| format!("failed to create {}", themes_dir.display()))?;
    reject_symlink(&themes_dir)?;
    let target = themes_dir.join(&config.id);
    if target.exists() {
        let existing = load_stored_dream_skin_theme(state_dir, &config.id)
            .context("同 ID 本地主题无法确认身份，已拒绝覆盖")?;
        if existing.config.id != config.id {
            bail!("同 ID 本地主题身份不一致，已拒绝覆盖");
        }
    }
    let suffix = unique_suffix();
    let staging = themes_dir.join(format!(".stage-{}-{suffix}", config.id));
    std::fs::create_dir(&staging).with_context(|| {
        format!(
            "failed to create Dream Skin package staging directory {}",
            staging.display()
        )
    })?;
    let staged = (|| -> anyhow::Result<()> {
        let image_extension = match package.image_name.as_str() {
            "background.webp" => "webp",
            "background.jpg" => "jpg",
            "background.png" => "png",
            other => bail!("unsupported Dream Skin package image: {other}"),
        };
        crate::settings::atomic_write(
            &staging.join(format!("image.{image_extension}")),
            &package.image_bytes,
        )?;
        crate::settings::atomic_write(
            &staging.join(THEME_CONFIG_FILE),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        crate::settings::atomic_write(&staging.join("theme.css"), package.css.as_bytes())?;
        crate::settings::atomic_write(&staging.join("manifest.json"), &package.manifest_bytes)?;
        if let Some(license) = &package.license_bytes {
            crate::settings::atomic_write(&staging.join("LICENSE.txt"), license)?;
        }
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = remove_known_theme_directory(&staging);
        return Err(error);
    }
    if let Err(error) = replace_theme_directory(&staging, &target, &suffix) {
        let _ = remove_known_theme_directory(&staging);
        return Err(error);
    }
    let stored = load_stored_dream_skin_theme(state_dir, &config.id)?;
    Ok(summary_from_draft(&stored, false, false))
}

pub fn load_stored_dream_skin_theme(
    state_dir: &Path,
    id: &str,
) -> anyhow::Result<DreamSkinThemeDraft> {
    if !valid_theme_id(id) {
        bail!("invalid Dream Skin theme id");
    }
    let directory = state_dir.join(THEMES_DIR).join(id);
    let metadata = std::fs::symlink_metadata(&directory)
        .with_context(|| format!("Dream Skin theme not found: {id}"))?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        bail!("Dream Skin theme path is not a safe directory");
    }
    let config_path = directory.join(THEME_CONFIG_FILE);
    let metadata = std::fs::symlink_metadata(&config_path)
        .with_context(|| format!("Dream Skin theme config not found: {id}"))?;
    if !metadata.file_type().is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() > THEME_CONFIG_LIMIT
    {
        bail!("invalid Dream Skin theme config");
    }
    let config: DreamSkinThemeConfig = serde_json::from_slice(&std::fs::read(&config_path)?)?;
    if config.id != id {
        bail!("Dream Skin theme id does not match directory");
    }
    let image = find_theme_image(&directory)
        .ok_or_else(|| anyhow::anyhow!("Dream Skin theme must contain exactly one image"))?;
    let draft = DreamSkinThemeDraft {
        config,
        image_path: image.to_string_lossy().into_owned(),
        builtin: false,
    };
    validate_theme_draft(&draft)?;
    Ok(draft)
}

pub fn rename_dream_skin_theme(
    state_dir: &Path,
    id: &str,
    name: &str,
) -> anyhow::Result<DreamSkinThemeSummary> {
    let mut draft = load_stored_dream_skin_theme(state_dir, id)?;
    draft.config.name = name.trim().to_string();
    save_dream_skin_theme(state_dir, &draft)
}

/// 保存主题（支持就地编辑内置主题：落成新 ID 的 stored 主题并隐藏内置模板，
/// 若保存前内置主题正是当前主题则同步接替成为当前主题，#3888）。
pub fn save_dream_skin_theme_with_settings(
    state_dir: &Path,
    store: &SettingsStore,
    draft: &DreamSkinThemeDraft,
    replace_builtin: bool,
) -> anyhow::Result<DreamSkinThemeSaveOutcome> {
    let settings = store.load()?;
    let replacing_builtin = replace_builtin || draft.builtin || is_builtin_theme_id(&draft.config.id);
    if !replacing_builtin {
        let summary = save_dream_skin_theme(state_dir, draft)?;
        let library = list_dream_skin_themes(state_dir, &settings)?;
        return Ok(DreamSkinThemeSaveOutcome { summary, library });
    }

    let was_builtin_current = is_builtin_theme_current(&settings);
    let mut stored_draft = draft.clone();
    stored_draft.builtin = false;
    stored_draft.config.name = stored_draft.config.name.trim().to_string();
    if stored_draft.config.name.is_empty() {
        bail!("Dream Skin theme name is empty");
    }
    let new_id = allocate_stored_theme_id(state_dir, &stored_draft.config.name);
    stored_draft.config.id = new_id.clone();

    let summary = save_dream_skin_theme(state_dir, &stored_draft)?;
    let mut patch = serde_json::Map::new();
    patch.insert("codexAppDreamSkinBuiltinHidden".to_string(), json!(true));
    if was_builtin_current {
        // 与编辑正在使用的 stored 主题对齐：由新主题 ID 接替当前主题身份，
        // 其余运行态配置留待「应用 / 保存并应用」时同步，避免未应用前出现半成品状态。
        let mut next_active = settings.codex_app_dream_skin_theme_config.clone();
        next_active.id = new_id;
        patch.insert(
            "codexAppDreamSkinThemeConfig".to_string(),
            serde_json::to_value(&next_active)?,
        );
    }
    let updated = store.update(serde_json::Value::Object(patch))?;
    let library = list_dream_skin_themes(state_dir, &updated)?;
    Ok(DreamSkinThemeSaveOutcome { summary, library })
}

/// 重命名主题（支持内置主题：落成新 ID 的 stored 主题并隐藏内置模板，#3888）。
pub fn rename_dream_skin_theme_with_settings(
    state_dir: &Path,
    store: &SettingsStore,
    id: &str,
    name: &str,
) -> anyhow::Result<DreamSkinThemeSaveOutcome> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        bail!("Dream Skin theme name is empty");
    }
    let settings = store.load()?;
    if is_builtin_theme_id(id) {
        let was_builtin_current = is_builtin_theme_current(&settings);
        let new_id = allocate_stored_theme_id(state_dir, trimmed_name);
        let mut config = DreamSkinThemeConfig::default();
        config.id = new_id.clone();
        config.name = trimmed_name.to_string();
        let draft = DreamSkinThemeDraft {
            config,
            image_path: String::new(),
            builtin: false,
        };
        let summary = save_dream_skin_theme(state_dir, &draft)?;
        let mut patch = serde_json::Map::new();
        patch.insert("codexAppDreamSkinBuiltinHidden".to_string(), json!(true));
        if was_builtin_current {
            let mut next_active = settings.codex_app_dream_skin_theme_config.clone();
            next_active.id = new_id;
            next_active.name = trimmed_name.to_string();
            patch.insert(
                "codexAppDreamSkinThemeConfig".to_string(),
                serde_json::to_value(&next_active)?,
            );
        }
        let updated = store.update(serde_json::Value::Object(patch))?;
        let library = list_dream_skin_themes(state_dir, &updated)?;
        return Ok(DreamSkinThemeSaveOutcome { summary, library });
    }

    let id = id.trim();
    let summary = rename_dream_skin_theme(state_dir, id, trimmed_name)?;
    let updated = if settings.codex_app_dream_skin_theme_config.id == id {
        let mut next_active = settings.codex_app_dream_skin_theme_config.clone();
        next_active.name = trimmed_name.to_string();
        store.update(json!({
            "codexAppDreamSkinThemeConfig": serde_json::to_value(&next_active)?,
        }))?
    } else {
        settings
    };
    let library = list_dream_skin_themes(state_dir, &updated)?;
    Ok(DreamSkinThemeSaveOutcome { summary, library })
}

/// 删除主题（支持内置主题与普通主题；仅当皮肤已启用且正在使用该主题时禁止删除，#3888）。
pub fn delete_dream_skin_theme_with_settings(
    state_dir: &Path,
    store: &SettingsStore,
    id: &str,
) -> anyhow::Result<DreamSkinThemeLibrary> {
    let id = id.trim();
    let settings = store.load()?;
    let skin_enabled = is_dream_skin_enabled(&settings);

    if is_builtin_theme_id(id) {
        if skin_enabled && is_builtin_theme_current(&settings) {
            bail!("current Dream Skin theme cannot be deleted");
        }
        let updated = store.update(json!({
            "revision": settings.settings_revision,
            "codexAppDreamSkinBuiltinHidden": true,
        }))?;
        return list_dream_skin_themes(state_dir, &updated);
    }

    let is_current = settings.codex_app_dream_skin_theme_config.id == id;
    if skin_enabled && is_current {
        bail!("current Dream Skin theme cannot be deleted");
    }
    let updated = if is_current {
        let mut next = settings;
        next.codex_app_dream_skin_theme_config = DreamSkinThemeConfig::default();
        next.codex_app_dream_skin_image_path.clear();
        let write = store.write_lock()?;
        next.settings_revision = write.save_with_prepared_commit(&next, |_| Ok(()), |_| {
            delete_dream_skin_theme(state_dir, id, None)
        })?;
        let _ = crate::dream_skin::clear_managed_dream_skin_image(state_dir);
        next
    } else {
        store.with_current_revision(&settings.settings_revision, || {
            delete_dream_skin_theme(state_dir, id, None)
        })?;
        settings
    };
    list_dream_skin_themes(state_dir, &updated)
}

/// 恢复被隐藏的内置默认主题（#3888）。
pub fn restore_builtin_dream_skin_theme(
    state_dir: &Path,
    store: &SettingsStore,
) -> anyhow::Result<DreamSkinThemeLibrary> {
    let updated = store.update(json!({
        "codexAppDreamSkinBuiltinHidden": false,
    }))?;
    list_dream_skin_themes(state_dir, &updated)
}

pub fn prepare_dream_skin_activation(
    state_dir: &Path,
    draft: &DreamSkinThemeDraft,
) -> anyhow::Result<DreamSkinActivation> {
    let prepared = PreparedActivation::stage(state_dir, draft)?;
    prepared.publish()?;
    Ok(prepared.activation.clone())
}

/// 设置写入成功后才替换整套托管资源，目录替换失败由设置事务恢复上一版本。
pub fn activate_dream_skin_theme_with_settings(
    state_dir: &Path,
    store: &SettingsStore,
    previous: &BackendSettings,
    draft: &DreamSkinThemeDraft,
) -> anyhow::Result<BackendSettings> {
    let write = store.write_lock()?;
    let prepared = PreparedActivation::stage(state_dir, draft)?;
    let mut next = previous.clone();
    next.codex_app_dream_skin_theme_config = prepared.activation.config.clone();
    next.codex_app_dream_skin_image_path = prepared.activation.active_image_path.clone();
    next.settings_revision = write.save_with_prepared_commit(&next, |_| Ok(()), |_| prepared.publish())?;
    Ok(next)
}

struct PreparedActivation {
    staging: PathBuf,
    target: PathBuf,
    activation: DreamSkinActivation,
    _lock: crate::settings::SettingsFileLock,
}

impl PreparedActivation {
    fn stage(state_dir: &Path, draft: &DreamSkinThemeDraft) -> anyhow::Result<Self> {
        let root = state_dir.join("dream-skin");
        std::fs::create_dir_all(&root)?;
        reject_symlink(&root)?;
        let lock = crate::settings::lock_json_file(&root.join("activation.json"))?;
        let staging = root.join(format!(".activation-{}", unique_suffix()));
        std::fs::create_dir(&staging)?;
        let activation = match stage_activation(state_dir, draft, &staging) {
            Ok(value) => value,
            Err(error) => {
                let _ = remove_activation_directory(&staging);
                return Err(error);
            }
        };
        Ok(Self { staging, target: root.join("theme"), activation, _lock: lock })
    }

    fn publish(&self) -> anyhow::Result<()> {
        let backup = self.target.with_file_name(format!(".previous-{}", unique_suffix()));
        let existing = self.target.try_exists()?;
        if existing {
            activation_files(&self.target)?;
            std::fs::rename(&self.target, &backup)?;
        }
        if !self.activation.active_image_path.is_empty()
            && let Err(error) = std::fs::rename(&self.staging, &self.target)
        {
            if existing {
                std::fs::rename(&backup, &self.target)
                    .with_context(|| format!("恢复原皮肤失败，文件保留在 {}", backup.display()))?;
            }
            return Err(error).context("替换托管皮肤目录失败");
        }
        if existing {
            let _ = remove_activation_directory(&backup);
        }
        Ok(())
    }
}

impl Drop for PreparedActivation {
    fn drop(&mut self) {
        let _ = remove_activation_directory(&self.staging);
    }
}

fn activation_files(directory: &Path) -> anyhow::Result<Vec<PathBuf>> {
    reject_symlink(directory)?;
    let mut files = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file()
            || !(crate::dream_skin::is_managed_image_name(&path)
                || entry.file_name() == ".dream-skin-import.jpg")
        {
            bail!("未知的托管皮肤文件：{}", path.display());
        }
        files.push(path);
    }
    Ok(files)
}

fn remove_activation_directory(directory: &Path) -> anyhow::Result<()> {
    for path in activation_files(directory)? {
        std::fs::remove_file(path)?;
    }
    std::fs::remove_dir(directory)?;
    Ok(())
}

fn stage_activation(
    state_dir: &Path,
    draft: &DreamSkinThemeDraft,
    staging: &Path,
) -> anyhow::Result<DreamSkinActivation> {
    if draft.builtin {
        if draft.config != DreamSkinThemeConfig::default() || !draft.image_path.trim().is_empty() {
            bail!("invalid built-in Dream Skin theme draft");
        }
        return Ok(DreamSkinActivation {
            config: draft.config.clone(),
            active_image_path: String::new(),
        });
    }
    validate_theme_draft(draft)?;
    let managed_dir = state_dir.join("dream-skin/theme");
    let image_path = draft.image_path.trim();
    let source = Path::new(image_path);
    // 设置里残留的图片路径可能已失效（例如异常回滚后 managed 图片被清掉，issue #3949）：
    // 仅空路径或指向托管 current.* 槽位的失效路径才回退（主题库有同 ID 主题用存档图片，
    // 配置仍是内置主题则按内置激活）；调用方显式传入的外部路径缺失一律直接报错，
    // 保留现有 current.* 不变，掩盖选图失效的问题。
    let is_managed_slot =
        crate::dream_skin::is_managed_image_name(source) && source.starts_with(&managed_dir);
    let source = if source.is_file() {
        source.to_path_buf()
    } else if image_path.is_empty() || is_managed_slot {
        if let Ok(stored) = load_stored_dream_skin_theme(state_dir, &draft.config.id) {
            PathBuf::from(stored.image_path)
        } else if draft.config == DreamSkinThemeConfig::default() {
            return Ok(DreamSkinActivation {
                config: draft.config.clone(),
                active_image_path: String::new(),
            });
        } else if image_path.is_empty() {
            bail!("Dream Skin theme image is missing");
        } else {
            bail!(
                "Dream Skin theme image is missing: {}",
                source.display()
            );
        }
    } else {
        bail!(
            "Dream Skin theme image is missing: {}",
            source.display()
        );
    };
    let active_image = if let Some(extension) = stored_theme_image_extension(state_dir, &source) {
        let destination = staging.join(format!("current.{extension}"));
        let bytes = if crate::dream_skin::video_mime(&extension).is_some() {
            crate::dream_skin::read_skin_video(&source, &extension)?
        } else {
            let root = state_dir.join(THEMES_DIR).canonicalize()?;
            let bytes = read_snapshot_asset(&source, &root, crate::dream_skin::DREAM_SKIN_PREPARED_LIMIT)?;
            if bytes.is_empty() {
                bail!("Dream Skin image is empty");
            }
            bytes
        };
        crate::settings::atomic_write(&destination, &bytes).with_context(|| {
            format!("failed to store Dream Skin image {}", destination.display())
        })?;
        destination
    } else {
        crate::dream_skin::prepare_dream_skin_image_for_directory(&source, staging, "current")?
    };
    let active_css = managed_dir.join("current.css");
    // 当前草稿引用的是 current 图片；重复应用不能因此丢掉已激活的 CSS。
    let source_css = if crate::dream_skin::is_managed_dream_skin_image(&source, state_dir) {
        if active_css.try_exists()? || active_css.is_symlink() {
            Some(active_css.clone())
        } else {
            load_stored_dream_skin_theme(state_dir, &draft.config.id)
                .ok()
                .map(|stored| PathBuf::from(stored.image_path).with_file_name("theme.css"))
        }
    } else {
        source.parent().map(|parent| parent.join("theme.css"))
    };
    if let Some(source_css) = source_css {
        if source_css.try_exists()? || source_css.is_symlink() {
            let root = source_css.parent().context("主题样式路径缺少父目录")?.canonicalize()?;
            let css = read_snapshot_asset(&source_css, &root, THEME_CONFIG_LIMIT)?;
            crate::dream_skin_package::validate_safe_css(
                std::str::from_utf8(&css).context("Dream Skin Safe CSS is not valid UTF-8")?,
            )?;
            crate::settings::atomic_write(&staging.join("current.css"), &css)?;
        } else if source_css.with_file_name("manifest.json").is_file()
            && stored_theme_image_extension(state_dir, &source).is_some()
        {
            bail!("主题包缺少 theme.css");
        }
    }
    let file_name = active_image.file_name().context("缺少托管皮肤图片名称")?;
    Ok(DreamSkinActivation {
        config: draft.config.clone(),
        active_image_path: managed_dir.join(file_name).to_string_lossy().into_owned(),
    })
}

pub fn delete_dream_skin_theme(
    state_dir: &Path,
    id: &str,
    active_id: Option<&str>,
) -> anyhow::Result<()> {
    if !valid_theme_id(id) {
        bail!("invalid Dream Skin theme id");
    }
    if active_id.is_some_and(|active| active == id) {
        bail!("current Dream Skin theme cannot be deleted");
    }
    let directory = state_dir.join(THEMES_DIR).join(id);
    let metadata = std::fs::symlink_metadata(&directory)
        .with_context(|| format!("Dream Skin theme not found: {id}"))?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        bail!("Dream Skin theme path is not a safe directory");
    }
    let stored = load_stored_dream_skin_theme(state_dir, id)?;
    if stored.config.id == DreamSkinThemeConfig::default().id {
        bail!("built-in Dream Skin theme cannot be deleted");
    }
    remove_known_theme_directory(&directory)
}

fn validate_theme_draft(draft: &DreamSkinThemeDraft) -> anyhow::Result<()> {
    if draft.builtin {
        bail!("built-in Dream Skin theme is read-only");
    }
    if !valid_theme_id(&draft.config.id) {
        bail!("invalid Dream Skin theme id");
    }
    if draft.config.schema_version != 1 {
        bail!("unsupported Dream Skin theme schema");
    }
    if draft.config.name.trim().is_empty() {
        bail!("Dream Skin theme name is empty");
    }
    if !draft.config.style_preset.is_empty() && !valid_theme_id(&draft.config.style_preset) {
        bail!("invalid Dream Skin style preset");
    }
    if let Some(colors) = &draft.config.colors {
        for color in [
            &colors.background,
            &colors.panel,
            &colors.panel_alt,
            &colors.accent,
            &colors.accent_alt,
            &colors.secondary,
            &colors.highlight,
            &colors.text,
            &colors.muted,
            &colors.line,
        ] {
            if !valid_css_color(color) {
                bail!("invalid Dream Skin theme color: {color}");
            }
        }
    }
    Ok(())
}

fn valid_css_color(value: &str) -> bool {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8)
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    let body = value
        .strip_prefix("rgb(")
        .or_else(|| value.strip_prefix("rgba("))
        .and_then(|value| value.strip_suffix(')'));
    body.is_some_and(|body| {
        !body.is_empty()
            && body.bytes().all(|byte| {
                byte.is_ascii_digit()
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b',' | b'.' | b'%')
            })
    })
}

fn slugify_theme_id(value: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("theme-{}", unique_suffix())
    } else {
        slug.chars().take(56).collect()
    }
}

fn unique_suffix() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

fn replace_theme_directory(staging: &Path, target: &Path, suffix: &str) -> anyhow::Result<()> {
    if !target.exists() {
        std::fs::rename(staging, target)
            .with_context(|| format!("failed to install Dream Skin theme {}", target.display()))?;
        return Ok(());
    }
    reject_symlink(target)?;
    ensure_known_theme_directory(target)?;
    let parent = target
        .parent()
        .context("Dream Skin theme target has no parent")?;
    let id = target
        .file_name()
        .and_then(|value| value.to_str())
        .context("Dream Skin theme target has invalid id")?;
    let backup = parent.join(format!(".backup-{id}-{suffix}"));
    std::fs::rename(target, &backup)
        .with_context(|| format!("failed to back up Dream Skin theme {id}"))?;
    if let Err(error) = std::fs::rename(staging, target) {
        let _ = std::fs::rename(&backup, target);
        return Err(error).context("failed to replace Dream Skin theme directory");
    }
    remove_known_theme_directory(&backup)?;
    Ok(())
}

fn ensure_known_theme_directory(directory: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        let metadata = std::fs::symlink_metadata(&path)?;
        let known = metadata.file_type().is_file()
            && !metadata.file_type().is_symlink()
            && (name == THEME_CONFIG_FILE
                || name == ".dream-skin-import.jpg"
                || (name.starts_with("image.") && supported_image_extension(&path))
                || matches!(name, "theme.css" | "manifest.json" | "LICENSE.txt"));
        if !known {
            bail!("Dream Skin theme directory contains unknown entry: {name}");
        }
    }
    Ok(())
}

fn remove_known_theme_directory(directory: &Path) -> anyhow::Result<()> {
    if !directory.exists() {
        return Ok(());
    }
    ensure_known_theme_directory(directory)?;
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        std::fs::remove_file(&path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
    }
    std::fs::remove_dir(directory)
        .with_context(|| format!("failed to remove {}", directory.display()))?;
    Ok(())
}

fn reject_symlink(path: &Path) -> anyhow::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        bail!("Dream Skin path must not be a symbolic link");
    }
    Ok(())
}

fn summary_from_draft(
    draft: &DreamSkinThemeDraft,
    active: bool,
    modified: bool,
) -> DreamSkinThemeSummary {
    DreamSkinThemeSummary {
        key: format!("stored:{}", draft.config.id),
        id: draft.config.id.clone(),
        name: draft.config.name.clone(),
        preview_path: draft.image_path.clone(),
        kind: DreamSkinThemeKind::Stored,
        builtin: false,
        active,
        modified,
    }
}

fn image_matches_active(state_dir: &Path, stored: &Path, active_path: &str) -> bool {
    let Ok(stored_bytes) = std::fs::read(stored) else {
        return false;
    };
    if active_path.trim().is_empty() {
        return stored_bytes == crate::assets::dream_skin_default_image_at(state_dir).1;
    }
    std::fs::read(active_path).is_ok_and(|active_bytes| active_bytes == stored_bytes)
}
