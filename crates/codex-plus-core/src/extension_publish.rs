//! 拓展一键发布：把本地拓展包发布成 GitHub 公开仓库（`codexpp-extension` topic + release 包文件），
//! 出现在社区栏。设计见 docs/plans/2026-10-30-extension-publish-discovery-design.md 第十节。
//!
//! 鉴权全部交给 `gh`：Codex++ 不读、不存 token，也不改用户的全局 git 配置；推送时只在那一条
//! git 命令上临时指定 `gh auth git-credential` 作凭据助手。每一步失败都停下并给出原始输出，
//! 已完成的远端步骤不回滚。本地版本和仓库仅在发布成功后写回。

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::extension_discovery::{
    CommunityStore, copy_dir_no_symlinks, extract_package, manifest_repository, package_digest, resolve_github_asset_url,
};
use crate::user_scripts::package::{PackageTransaction, WriteStaging};
use crate::user_scripts::{EXTENSION_MANIFEST_FILE, UserScriptManager, validate_extension_id, validate_extension_package};

/// dsh 导入生成的配套包带这个标记文件，不提供发布入口。
const DSH_COMPANION_MARKER: &str = "dsh-bridge.json";
const PUBLISH_DIR: &str = "extension_publish";
const PUBLISH_STATE: &str = "extension_publish.json";
const MAX_FILES: usize = crate::extension_discovery::PACKAGE_MAX_FILES;
const MAX_BYTES: u64 = crate::extension_discovery::PACKAGE_MAX_BYTES;

/// 旧发布记录没有摘要。发布器按 package_files 的相同顺序写入 ZIP，可直接按包摘要规则读取。
pub(crate) fn published_digest(config: &Path, id: &str, record: &Value) -> anyhow::Result<Option<String>> {
    use std::io::Read;
    use std::sync::{LazyLock, Mutex};
    type CachedArchive = (std::time::SystemTime, u64, String);
    static CACHE: LazyLock<Mutex<BTreeMap<PathBuf, CachedArchive>>> = LazyLock::new(Default::default);
    if let Some(digest) = record["packageDigest"].as_str() {
        return Ok(Some(digest.to_owned()));
    }
    let Some(version) = record["version"].as_str().filter(|v| is_semver(v)) else { return Ok(None) };
    validate_extension_id(id)?;
    let path = config.join(PUBLISH_DIR).join(crate::extension_discovery::asset_name(id, &format!("v{version}")));
    if !path.try_exists()? { return Ok(None) }
    let file = std::fs::File::open(&path)?;
    let metadata = file.metadata()?;
    let stamp = metadata.modified()?;
    if let Some((time, size, digest)) = CACHE.lock().unwrap().get(&path) {
        if stamp == *time && metadata.len() == *size { return Ok(Some(digest.clone())) }
    }
    let mut archive = zip::ZipArchive::new(file)?;
    if archive.len() > MAX_FILES { bail!("发布包文件过多") }
    let mut digest = Sha256::new();
    let mut remaining = MAX_BYTES;
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        digest.update(entry.name().as_bytes());
        digest.update([0]);
        let mut hash = Sha256::new();
        let size = std::io::copy(&mut entry.take(remaining + 1), &mut hash)?;
        remaining = remaining.checked_sub(size).context("发布包过大")?;
        digest.update(hash.finalize());
    }
    let digest = format!("{:x}", digest.finalize());
    CACHE.lock().unwrap().insert(path, (stamp, metadata.len(), digest.clone()));
    Ok(Some(digest))
}

/// 一处疑似密钥：只给文件与行号，不回传命中内容。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SecretHit {
    pub file: String,
    pub line: usize,
    pub kind: String,
}

/// 发布前检查的结果。`errors` 非空时不能发布。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckReport {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub secrets: Vec<SecretHit>,
    pub files: usize,
    pub bytes: u64,
    pub has_readme: bool,
    pub has_license: bool,
    pub has_preview: bool,
    pub has_screenshots: bool,
    pub preview: String,
    /// 之前发布过的仓库（`owner/repo`）。
    pub published_repo: Option<String>,
    /// 默认仓库名。
    pub suggested_repo_name: String,
    #[serde(skip)]
    source_repo: Option<String>,
    #[serde(skip)]
    screenshots: Vec<String>,
}

impl CheckReport {
    /// 同一个包可以安装在不同账号下。只在当前账号拥有来源仓库时按「发布新版本」处理。
    pub fn for_account(mut self, account: &str) -> Self {
        self.published_repo = self.source_repo.as_ref().filter(|repo| {
            repo.split_once('/').is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(account))
        }).cloned();
        self.suggested_repo_name = self.published_repo.as_deref()
            .and_then(|repo| repo.split_once('/'))
            .map(|(_, name)| name.to_string())
            .unwrap_or_else(|| format!("codexpp-{}", self.id));
        self
    }
}

/// 拓展包目录与清单；不是可发布的用户拓展包时报错。
fn package_dir(manager: &UserScriptManager, id: &str) -> anyhow::Result<(PathBuf, Value)> {
    validate_extension_id(id)?;
    let dir = manager.user_dir().join(id);
    let manifest_path = dir.join(EXTENSION_MANIFEST_FILE);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir())
        || !std::fs::symlink_metadata(&manifest_path).is_ok_and(|meta| meta.is_file())
    {
        bail!("{id} 不是用户拓展包（单文件脚本请先转成拓展包，内置拓展不能发布）");
    }
    if dir.join(DSH_COMPANION_MARKER).exists() {
        bail!("{id} 是 dsh 插件导入生成的配套包，请发布原来的 dsh 插件");
    }
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)
        .with_context(|| format!("{EXTENSION_MANIFEST_FILE} 不是合法的 JSON"))?;
    if manifest["id"] != id {
        bail!("拓展目录 {id} 与清单 id 不一致");
    }
    Ok((dir, manifest))
}

fn is_semver(version: &str) -> bool {
    // 版本还会成为 tag 和发布包文件名，预发布和构建后缀也必须是合法标识符。
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit());
    let leading_zero = |part: &str| part.len() > 1 && part.starts_with('0');
    let valid_suffix = |suffix: &str, pre: bool| suffix.split('.').all(|part| {
        !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !(pre && digits(part) && leading_zero(part))
    });
    let without_build = match version.split_once('+') {
        Some((release, build)) if valid_suffix(build, false) => release,
        Some(_) => return false,
        None => version,
    };
    let core = match without_build.split_once('-') {
        Some((core, pre)) if valid_suffix(pre, true) => core,
        Some(_) => return false,
        None => without_build,
    };
    let parts = core.split('.').collect::<Vec<_>>();
    parts.len() == 3 && parts.iter().all(|part| digits(part) && !leading_zero(part))
}

/// 包内文件（相对路径、大小），不跟随软链；遇到软链记一条错误。
pub fn package_files(dir: &Path, errors: &mut Vec<String>) -> Vec<(String, u64)> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = match std::fs::read_dir(&current).and_then(|items| items.collect::<Result<Vec<_>, _>>()) {
            Ok(entries) => entries,
            Err(error) => {
                errors.push(format!("无法遍历拓展目录：{error}"));
                continue;
            }
        };
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" || name == ".DS_Store" {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) => {
                    errors.push(format!("无法检查拓展文件 {name}：{error}"));
                    continue;
                }
            };
            let relative = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            if meta.file_type().is_symlink() {
                errors.push(format!("{relative} 是软链，发布前请换成真实文件"));
            } else if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                files.push((relative, meta.len()));
            } else {
                errors.push(format!("{relative} 不是普通文件"));
            }
        }
    }
    files
}

/// 文件名与内容的密钥扫描。精选审核也用它扫待审的包。
pub fn scan_secrets(dir: &Path, files: &[(String, u64)]) -> Vec<SecretHit> {
    let mut hits = Vec::new();
    for (file, size) in files {
        let name = file.rsplit('/').next().unwrap_or(file).to_lowercase();
        let sensitive_name = name.starts_with(".env")
            || matches!(name.as_str(), "auth.json" | "config.toml" | "user_scripts.json")
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name.starts_with("id_rsa")
            || name.starts_with("id_ed25519");
        if sensitive_name {
            hits.push(SecretHit { file: file.clone(), line: 0, kind: "敏感文件名".into() });
            continue;
        }
        if *size > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if let Some(kind) = secret_kind(line) {
                hits.push(SecretHit { file: file.clone(), line: index + 1, kind: kind.into() });
            }
        }
    }
    hits
}

fn secret_kind(line: &str) -> Option<&'static str> {
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY-----") {
        return Some("私钥");
    }
    let tokens = line.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));
    for token in tokens {
        if token.starts_with("sk-") && token.len() >= 24 {
            return Some("API 密钥（sk-）");
        }
        if (token.starts_with("ghp_") || token.starts_with("gho_") || token.starts_with("ghs_")) && token.len() >= 30 {
            return Some("GitHub token");
        }
        if token.starts_with("github_pat_") && token.len() >= 30 {
            return Some("GitHub token");
        }
        if token.starts_with("AKIA") && token.len() == 20 && token.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit()) {
            return Some("AWS 访问密钥");
        }
    }
    None
}

pub(crate) fn load_publish_state(config_dir: &Path) -> BTreeMap<String, Value> {
    read_publish_state(config_dir).unwrap_or_default()
}

fn read_publish_state(config_dir: &Path) -> anyhow::Result<BTreeMap<String, Value>> {
    match std::fs::read(config_dir.join(PUBLISH_STATE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("发布记录损坏，请先修复后重试"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).context("读取发布记录失败"),
    }
}

/// 发布前检查。
pub fn check(manager: &UserScriptManager, config_dir: &Path, id: &str) -> anyhow::Result<CheckReport> {
    let mut report = check_draft(manager, config_dir, id)?;
    if report.version.is_empty() {
        report.errors.push("清单缺少版本号（version）".into());
    } else if !is_semver(&report.version) {
        report.errors.push(format!("版本号 {} 不是 x.y.z 形式", report.version));
    }
    Ok(report)
}

/// 发布对话框可以手动修正版本，最终校验的是用户提交的草稿版本。
pub fn check_draft(manager: &UserScriptManager, config_dir: &Path, id: &str) -> anyhow::Result<CheckReport> {
    let (dir, manifest) = package_dir(manager, id)?;
    Ok(check_package(&dir, &manifest, config_dir, id))
}

fn check_package(dir: &Path, manifest: &Value, config_dir: &Path, id: &str) -> CheckReport {
    let text = |key: &str| manifest.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    for (key, label) in [("name", "名称"), ("description", "描述")] {
        if text(key).is_empty() {
            errors.push(format!("清单缺少{label}（{key}）"));
        }
    }
    if let Err(error) = validate_extension_package(dir, id) {
        errors.push(format!("{error:#}"));
    }
    // config 里 secret 字段的默认值必须为空：默认值会随包发出去。
    for (key, field) in manifest.get("config").and_then(Value::as_object).into_iter().flatten() {
        let secret = field.get("secret").and_then(Value::as_bool).unwrap_or(false);
        let default = field.get("default").map(|value| !value.is_null() && value != "").unwrap_or(false);
        if secret && default {
            errors.push(format!("配置项 {key} 标了 secret，default 必须为空"));
        }
    }
    let files = package_files(dir, &mut errors);
    let bytes = files.iter().map(|(_, size)| size).sum::<u64>();
    if files.len() > MAX_FILES {
        errors.push(format!("文件超过 {MAX_FILES} 个"));
    }
    if bytes > MAX_BYTES {
        errors.push(format!("总大小超过 {} MiB", MAX_BYTES / 1024 / 1024));
    }
    let secrets = scan_secrets(dir, &files);
    if !secrets.is_empty() {
        errors.push(format!("发现 {} 处疑似密钥或敏感文件，移除后再发布", secrets.len()));
    }
    // 只查看已入包的入口文件头；版本常量不一定代表包版本，不能自动改写源码。
    let version = text("version");
    let entries = match &manifest["renderer"] {
        Value::Array(items) => items.as_slice(),
        Value::Null => &[],
        item => std::slice::from_ref(item),
    };
    for item in entries {
        let entry = item.as_str().unwrap_or_default().trim_start_matches("./");
        if !files.iter().any(|(file, size)| file == entry && *size > 0 && *size <= MAX_BYTES) {
            errors.push(format!("发布包中缺少有效的 renderer 入口：{entry}"));
            continue;
        }
        let source = match std::fs::read_to_string(dir.join(entry)) {
            Ok(source) => source,
            Err(error) => {
                errors.push(format!("无法读取 renderer 入口 {entry}：{error}"));
                continue;
            }
        };
        for line in source.lines().take(64).map(str::trim) {
            let declared = if let Some(comment) = line.strip_prefix("//") {
                let mut parts = comment.split_whitespace();
                if parts.next() != Some("@version") { continue; }
                parts.next().unwrap_or_default()
            } else if let Some(("const VERSION", value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
                value.trim_end_matches(';').trim_matches(['"', '\''])
            } else {
                continue;
            };
            let declared = declared.trim_start_matches('v');
            if is_semver(declared) && declared != version {
                let message = format!("{entry} 声明版本 {declared}，与清单版本 {version} 不一致，发布不会改写脚本");
                if !warnings.contains(&message) {
                    warnings.push(message);
                }
            }
        }
    }
    let has = |names: &[&str]| files.iter().any(|(file, _)| names.iter().any(|name| file.eq_ignore_ascii_case(name)));
    let has_readme = has(&["README.md", "README", "README.zh.md", "README.zh-CN.md", "README.markdown"]);
    let has_license = has(&["LICENSE", "LICENSE.md", "LICENSE.txt"]);
    // 图片按实际打包的相对路径（区分大小写）核对；GitHub 图片仅检查地址，不发网络请求。
    let mut media = |field: &str, path: &str| {
        let path = path.trim();
        if path.is_empty() {
            return None;
        }
        let relative = path.trim_start_matches("./");
        if path.starts_with("https://") && !resolve_github_asset_url(path, "", "", "").is_empty() {
            return Some(path.to_string());
        }
        if crate::user_scripts::extension_asset_mime(relative).is_some_and(|mime| mime.starts_with("image/"))
            && files.iter().any(|(file, size)| file == relative && *size != 0)
        {
            return Some(relative.to_string());
        }
        let error = format!("{field}：发布包中未找到有效图片或地址不受支持：{path}");
        if !errors.contains(&error) {
            errors.push(error);
        }
        None
    };
    let preview = media("preview", &text("preview")).unwrap_or_default();
    let screenshots = manifest["screenshots"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .filter_map(|path| media("screenshots", path)).take(6).collect::<Vec<_>>();
    if preview.is_empty() && screenshots.is_empty() && errors.is_empty() {
        warnings.push("未设置封面或截图，市场卡片将没有预览图".into());
    }
    // 优先当前包；仅在旧包没有清单来源或安装记录时，兼容本机的历史发布记录。
    let published = load_publish_state(config_dir);
    let previous = published.get(id).and_then(|record| record["repo"].as_str()).and_then(manifest_repository);
    let source_repo = CommunityStore::new(config_dir).source_repo(id, manifest)
        .or_else(|| previous.map(str::to_owned));
    let published_repo = previous.filter(|repo| source_repo.as_deref().is_some_and(|source| source.eq_ignore_ascii_case(repo)));
    CheckReport {
        id: id.to_string(),
        name: text("name"),
        version: text("version"),
        description: text("description"),
        errors,
        warnings,
        secrets,
        files: files.len(),
        bytes,
        has_readme,
        has_license,
        has_preview: !preview.is_empty(),
        has_screenshots: !screenshots.is_empty(),
        preview,
        screenshots,
        suggested_repo_name: published_repo.and_then(|repo| repo.split_once('/'))
            .map(|(_, name)| name.to_string()).unwrap_or_else(|| format!("codexpp-{id}")),
        published_repo: published_repo.map(str::to_owned),
        source_repo,
    }
}

/// 按清单生成 README：名称、描述、安装方式与能力表。
pub fn generate_readme(manifest: &Value, repo: &str) -> String {
    let text = |key: &str| manifest.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let permissions = crate::extension_discovery::manifest_permissions(manifest);
    let mut rows = Vec::new();
    let list = |key: &str| -> Vec<String> {
        permissions.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(|item| format!("`{item}`")).collect()
    };
    let number = |key: &str| permissions.get(key).and_then(Value::as_u64).unwrap_or(0);
    // 与安装确认框同一个顺序：先是在页面之外运行的，再是改请求、改工具的，最后是页面里的。
    if let Some(backend) = permissions.get("backend").and_then(Value::as_str) {
        let http = if permissions["backendHttp"] == true { "（处理本机 HTTP 请求）" } else { "" };
        rows.push(format!("| 常驻后台进程 | `{backend}`{http} |"));
    }
    if number("schedules") > 0 {
        rows.push(format!("| 定时任务 | {} 条 |", number("schedules")));
    }
    for (key, label) in [("launchBefore", "启动前脚本"), ("launchAfter", "退出后脚本"), ("dsh", "dsh 插件")] {
        if let Some(script) = permissions.get(key).and_then(Value::as_str) {
            rows.push(format!("| {label} | `{script}` |"));
        }
    }
    for (key, label) in [("launchArgs", "Codex 启动参数"), ("mcpServers", "MCP 服务器")] {
        if !list(key).is_empty() {
            rows.push(format!("| {label} | {} |", list(key).join(" ")));
        }
    }
    for hook in permissions.get("hooks").and_then(Value::as_array).into_iter().flatten() {
        rows.push(format!("| Codex 钩子 | `{}` {} |", hook["event"].as_str().unwrap_or(""), hook["matcher"].as_str().unwrap_or("")));
    }
    for (key, label) in [
        ("toolPipeline", "工具调用管线"),
        ("gatewayRequest", "网关请求中间件"),
        ("gatewayResponse", "网关响应中间件"),
        ("gatewayError", "网关失败重试"),
    ] {
        if number(key) > 0 {
            rows.push(format!("| {label} | {} 个 |", number(key)));
        }
    }
    for (key, label) in [
        ("gatewayReplaces", "关掉的内置网关环节"),
        ("providers", "模型供应商"),
        ("tools", "模型工具"),
        ("skills", "Skills"),
        ("agents", "子 Agent"),
        ("prompts", "提示词"),
        ("replaces", "顶替的内置拓展"),
        ("managerReplaces", "顶替的管理器页面"),
        ("managerData", "读取的管理器数据"),
        ("routes", "本地路由"),
        ("preload", "页面最早期脚本"),
        ("renderer", "Codex 页面脚本"),
        ("claudeRenderer", "Claude Desktop 页面脚本"),
        ("claudeStyles", "Claude Desktop 页面样式"),
        ("claudeMethods", "Claude Desktop 页面后台方法"),
        ("claudeButtons", "Claude Code 按钮"),
        ("claudeTools", "Claude Code 工具"),
        ("claudeEvents", "Claude Code 事件"),
    ] {
        if !list(key).is_empty() {
            rows.push(format!("| {label} | {} |", list(key).join(" ")));
        }
    }
    if permissions["instructions"] == true {
        rows.push("| 全局指令 | 追加到 Codex 的系统指令 |".to_string());
    }
    let table = if rows.is_empty() {
        "这个拓展没有声明额外能力。".to_string()
    } else {
        format!("| 能力 | 内容 |\n| --- | --- |\n{}", rows.join("\n"))
    };
    format!(
        "# {name}\n\n{description}\n\n## 安装\n\n在 Codex++ 管理器打开「拓展 → 社区拓展」，搜索 `{id}` 点安装；\n或从 [Releases](https://github.com/{repo}/releases) 下载 `{id}-v<版本>.zip`，解压到 Codex++ 的拓展目录。\n\n## 需要的能力\n\n{table}\n\n---\n\n这是一个 [Codex++](https://github.com/BigPizzaV3/CodexPlusPlus) 拓展（topic：`codexpp-extension`）。\n",
        name = text("name"),
        description = text("description"),
        id = text("id"),
    )
}

/// 打包：压缩包根目录就是拓展包根目录。
pub fn build_archive(dir: &Path, destination: &Path) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    let files = package_files(dir, &mut errors);
    if !errors.is_empty() {
        bail!("{}", errors.join("；"));
    }
    let file = std::fs::File::create(destination)?;
    let mut writer = zip::ZipWriter::new(file);
    // 同一份包重试时必须得到同一份归档，不能把本次打包的时间写进 ZIP。
    let options = zip::write::SimpleFileOptions::default()
        .last_modified_time(zip::DateTime::default())
        .compression_method(zip::CompressionMethod::Deflated);
    for (relative, _) in files {
        let source = dir.join(&relative);
        #[cfg(unix)]
        let options = {
            use std::os::unix::fs::PermissionsExt;
            options.unix_permissions(0o644 | (source.metadata()?.permissions().mode() & 0o111))
        };
        writer.start_file(relative.as_str(), options)?;
        writer.write_all(&std::fs::read(source)?)?;
    }
    writer.finish()?;
    Ok(())
}

/// 创建 Release 前落盘。只允许匹配同一提交及实际上传内容的未完成操作补做后续步骤。
#[derive(Debug, Serialize, Deserialize)]
struct PendingRelease {
    repo: String,
    id: String,
    version: String,
    commit: String,
    archive_sha256: String,
    topic_added: bool,
}

impl PendingRelease {
    fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).context("未完成的发布记录损坏")?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("读取未完成的发布记录失败"),
        }
    }

    fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::settings::atomic_write(path, &serde_json::to_vec_pretty(self)?)
    }
}

/// 在给定目录里找命令文件：目录按给定顺序优先，同一目录内先试带扩展名的候选
/// （Windows 上 `gh` 实际是 `gh.exe`），最后试 `name` 本身；`name` 自带扩展名时
/// 不再追加扩展名。
fn locate_tool_in(
    name: &str,
    dirs: impl IntoIterator<Item = PathBuf>,
    extensions: &[String],
) -> Option<PathBuf> {
    let bare = Path::new(name).extension().is_none() && !extensions.is_empty();
    for dir in dirs {
        if bare {
            for extension in extensions {
                let candidate = dir.join(format!("{name}{extension}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// 在常见位置找命令：图形界面启动的应用拿不到 shell 的 PATH。
pub fn locate_tool(name: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // Windows 上可执行文件带扩展名（gh.exe / gh.cmd），按 PATHEXT 尝试；
        // home 在 USERPROFILE 而不是 HOME（#2995）。
        let extensions = std::env::var("PATHEXT")
            .map(|value| {
                value
                    .split(';')
                    .filter(|ext| !ext.trim().is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|_| {
                [".COM", ".EXE", ".BAT", ".CMD"]
                    .iter()
                    .map(|ext| ext.to_string())
                    .collect()
            });
        let mut dirs = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .unwrap_or_default();
        for key in ["USERPROFILE", "HOME"] {
            if let Some(home) = std::env::var_os(key) {
                dirs.push(PathBuf::from(home).join(".local").join("bin"));
            }
        }
        // winget / MSI 的常见安装位置；取不到环境变量就跳过。
        if let Some(dir) = std::env::var_os("ProgramFiles") {
            dirs.push(PathBuf::from(dir).join("GitHub CLI"));
        }
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(dir).join("Programs").join("GitHub CLI"));
        }
        return locate_tool_in(name, dirs, &extensions);
    }
    #[cfg(not(windows))]
    {
        let mut dirs = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .unwrap_or_default();
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            dirs.push(home.join(".local/bin"));
        }
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
            dirs.push(PathBuf::from(dir));
        }
        locate_tool_in(name, dirs, &[])
    }
}

/// 发布选项。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishOptions {
    /// 仅本次发布使用的版本及预检时的本地版本、账号、发布仓库。
    pub version: String,
    pub base_version: String,
    pub account: String,
    pub published_repo: Option<String>,
    /// 仓库名（不含 owner），默认 `codexpp-<id>`。
    pub repo_name: String,
    /// 没有 LICENSE 时加的许可证：`mit` / `apache-2.0`；None 或 `none` 不加。
    pub license: Option<String>,
    /// 没有 README 时生成。
    pub generate_readme: bool,
}

/// 发布器。`gh` / `git` 路径、远端地址模板、git 环境都可替换，便于测试。
#[derive(Debug, Clone)]
pub struct Publisher {
    pub gh: PathBuf,
    pub git: PathBuf,
    pub config_dir: PathBuf,
    /// 远端地址模板，`{repo}` 替换为 `owner/name`。
    pub remote_template: String,
    /// 只加给 git 命令的环境变量（测试用来指定 git 配置文件）。
    pub git_env: Vec<(String, String)>,
}

/// 一步的结果，按顺序返回给界面。
#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub step: String,
    pub ok: bool,
    pub output: String,
}

/// 发布进度：每一步开始时发一次 `running`，结束时发一次 `ok` / `error`，界面据此逐步刷新。
#[derive(Debug, Clone, Serialize)]
pub struct StepEvent {
    pub index: usize,
    pub step: String,
    pub state: &'static str,
    pub output: String,
}

/// 记录各步结果，同时把进度推给回调。
struct StepLog<'a> {
    steps: Vec<Step>,
    on_progress: &'a dyn Fn(&StepEvent),
}

/// 已有发布或标签内容冲突时，前端据 `version_taken` 提示更换版本。
#[derive(Debug)]
struct VersionTaken {
    repo: String,
    tag: String,
}

impl std::fmt::Display for VersionTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} 已经有 {}，先把版本号 +1 再发布", self.repo, self.tag)
    }
}

impl std::error::Error for VersionTaken {}

/// 发布失败时给前端的结构化错误码；没有专门处理的错误返回 None。
fn publish_error_code(error: &anyhow::Error) -> Option<&'static str> {
    error.downcast_ref::<VersionTaken>().map(|_| "version_taken")
}

impl StepLog<'_> {
    /// 跑一步并记下结果，原样返回：失败时调用方用 `?` 停下。
    fn run(&mut self, name: &str, action: impl FnOnce() -> anyhow::Result<String>) -> anyhow::Result<String> {
        let index = self.steps.len();
        (self.on_progress)(&StepEvent { index, step: name.into(), state: "running", output: String::new() });
        let result = action();
        let (ok, output) = match &result {
            Ok(text) => (true, text.clone()),
            Err(error) => (false, format!("{error:#}")),
        };
        (self.on_progress)(&StepEvent { index, step: name.into(), state: if ok { "ok" } else { "error" }, output: output.clone() });
        self.steps.push(Step { step: name.into(), ok, output });
        result
    }
}

struct PublicationLock(std::fs::File);

impl Drop for PublicationLock {
    fn drop(&mut self) {
        // 并行启动子进程时可能暂时共享文件描述符。显式解锁，不等最后一份副本关闭。
        let _ = FileExt::unlock(&self.0);
    }
}

impl Publisher {
    /// 管理器、侧栏和其他实例共用工作副本和发布记录；写操作不排队重放。
    fn lock_publication(&self) -> anyhow::Result<PublicationLock> {
        std::fs::create_dir_all(&self.config_dir)?;
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(self.config_dir.join("extension_publish.lock"))?;
        lock.try_lock_exclusive().context("无法锁定发布目录，请确认没有其他发布操作正在进行")?;
        Ok(PublicationLock(lock))
    }

    pub fn new(config_dir: impl Into<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self {
            gh: locate_tool("gh").context("请先安装 GitHub CLI，再运行 gh auth login 登录")?,
            git: locate_tool("git").context("没有找到 git")?,
            config_dir: config_dir.into(),
            remote_template: "https://github.com/{repo}.git".into(),
            git_env: Vec::new(),
        })
    }

    fn run(&self, program: &Path, args: &[&str], cwd: Option<&Path>) -> anyhow::Result<String> {
        let mut command = Command::new(program);
        command.args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        if program == self.git {
            for (key, value) in &self.git_env {
                command.env(key, value);
            }
            #[cfg(windows)]
            {
                // 空 HOME 会阻止 Git for Windows 回退到用户目录。
                let empty_home = command
                    .get_envs()
                    .find(|(key, _)| key.eq_ignore_ascii_case("HOME"))
                    .and_then(|(_, value)| value)
                    .map_or_else(
                        || std::env::var_os("HOME").is_some_and(|home| home.is_empty()),
                        std::ffi::OsStr::is_empty,
                    );
                if empty_home {
                    command.env_remove("HOME");
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::windows_create_no_window());
        }
        let output = command.output().with_context(|| format!("无法运行 {}", program.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if !output.status.success() {
            bail!("{} {} 失败：{}", program.file_name().unwrap_or_default().to_string_lossy(), args.join(" "), if stderr.is_empty() { &stdout } else { &stderr });
        }
        Ok(if stdout.is_empty() { stderr } else { stdout })
    }

    pub(crate) fn gh(&self, args: &[&str]) -> anyhow::Result<String> {
        self.run(&self.gh, args, None)
    }

    fn git(&self, args: &[&str], cwd: &Path) -> anyhow::Result<String> {
        self.run(&self.git, args, Some(cwd))
    }

    /// gh 是否登录、当前账号。
    pub fn account(&self) -> anyhow::Result<String> {
        self.gh(&["auth", "status"]).context("GitHub CLI 未登录或凭据已失效，请在终端运行 gh auth login")?;
        let login = self.gh(&["api", "user", "--jq", ".login"])?;
        if login.is_empty() {
            bail!("读不到 gh 当前账号");
        }
        Ok(login)
    }

    /// 发布。返回每一步的结果；失败时停在那一步。
    pub fn publish(&self, manager: &UserScriptManager, id: &str, options: &PublishOptions) -> Value {
        self.publish_with_progress(manager, id, options, &|_| {})
    }

    /// 同 [`Self::publish`]，每一步开始、结束时调用 `on_progress`。
    pub fn publish_with_progress(&self, manager: &UserScriptManager, id: &str, options: &PublishOptions, on_progress: &dyn Fn(&StepEvent)) -> Value {
        let mut log = StepLog { steps: Vec::new(), on_progress };
        let result = self.publish_steps(manager, id, options, &mut log);
        let steps = log.steps;
        match result {
            Ok((repo, version)) => json!({
                "ok": true, "repo": repo, "version": version,
                "url": format!("https://github.com/{repo}"),
                "steps": steps,
            }),
            Err(error) => {
                let mut value = json!({ "ok": false, "error": format!("{error:#}"), "steps": steps });
                if let Some(code) = publish_error_code(&error) {
                    value["errorCode"] = json!(code);
                }
                value
            }
        }
    }

    fn publish_steps(
        &self,
        manager: &UserScriptManager,
        id: &str,
        options: &PublishOptions,
        steps: &mut StepLog,
    ) -> anyhow::Result<(String, String)> {
        let _lock = self.lock_publication()?;
        let (dir, original) = package_dir(manager, id)?;
        let work_root = self.config_dir.join(PUBLISH_DIR);
        std::fs::create_dir_all(&work_root)?;
        // 只从正在编辑的目录复制一次。后续检查、提交和打包都基于这份快照。
        let snapshot = WriteStaging::new(&work_root, None)?;
        copy_dir_no_symlinks(&dir, &snapshot.candidate)?;
        let source_digest = package_digest(&snapshot.candidate, false)?;
        let report = check_package(&snapshot.candidate, &original, &self.config_dir, id);
        let version = options.version.clone();
        let ensure_unchanged = || -> anyhow::Result<()> {
            if package_dir(manager, id)?.1 != original {
                bail!("发布期间本地清单已变更，未覆盖本地修改");
            }
            if package_digest(&dir, false)? != source_digest {
                bail!("发布期间本地文件已变更，请重新检查后发布");
            }
            Ok(())
        };
        steps.run("发布前检查", || {
            ensure_unchanged()?;
            read_publish_state(&self.config_dir)?;
            if !report.errors.is_empty() {
                bail!("{}", report.errors.join("；"));
            }
            if options.base_version != report.version {
                bail!("本地版本已变更，请重新检查后发布");
            }
            if !is_semver(&version) {
                bail!("发布版本号不是有效的语义化版本（x.y.z）");
            }
            Ok(format!("{} 个文件，{} 字节", report.files, report.bytes))
        })?;
        let license = match options.license.as_deref().filter(|_| !report.has_license) {
            None | Some("none") => None,
            Some("mit" | "MIT") => Some("mit"),
            Some("apache-2.0" | "Apache-2.0") => Some("apache-2.0"),
            Some(other) => bail!("不支持的许可证 {other}"),
        };
        let tag = format!("v{version}");
        let owner = steps.run("确认 GitHub 账号", || {
            let owner = self.account()?;
            if !owner.eq_ignore_ascii_case(&options.account) {
                bail!("GitHub 登录账号已变更，请重新检查后发布");
            }
            Ok(owner)
        })?;
        let report = report.for_account(&owner);
        let name = if options.repo_name.trim().is_empty() { report.suggested_repo_name.clone() } else { options.repo_name.trim().to_string() };
        if name.is_empty() || name == "." || name == ".." || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')) {
            bail!("仓库名只能包含字母、数字、- _ .");
        }
        let repo = format!("{owner}/{name}");
        let asset = crate::extension_discovery::asset_name(id, &tag);
        // 同一个包可以在不同账号、仓库下分别发布，互相不能覆盖未完成的回执。
        let operation = format!("{}/{id}/{tag}", repo.to_ascii_lowercase());
        let pending_path = work_root.join(format!("{:x}.pending.json", Sha256::digest(operation)));
        let pending = PendingRelease::load(&pending_path)?;
        if let Some(record) = &pending {
            anyhow::ensure!(
                record.id == id && record.version == version && record.repo.eq_ignore_ascii_case(&repo),
                "未完成的发布记录与 {repo} {tag} 不一致，停止续发"
            );
        }
        if report.published_repo != options.published_repo
            || report.published_repo.as_ref().is_some_and(|known| !known.eq_ignore_ascii_case(&repo))
        {
            bail!("拓展来源或发布仓库已变更，请重新检查后发布");
        }
        steps.run("确认 git 身份", || {
            self.git(&["config", "--get", "user.name"], &self.config_dir)
                .and_then(|_| self.git(&["config", "--get", "user.email"], &self.config_dir))
                .map(|_| "已配置 user.name / user.email".into())
                .context("git 没有配置提交身份：在终端运行 git config --global user.name \"你的名字\" 和 git config --global user.email \"你的邮箱\"")
        })?;

        let mut exists = false;
        steps.run("检查仓库与版本", || {
            if let Err(error) = self.gh(&["repo", "view", &repo, "--json", "name"]) {
                if pending.is_some() {
                    return Err(error.context(format!("无法核对未完成的发布 {repo} {tag}")));
                }
                return Ok(format!("{repo} 还不存在，将新建"));
            }
            exists = true;
            if pending.is_none() && report.source_repo.as_ref().is_some_and(|source| !source.eq_ignore_ascii_case(&repo)) {
                bail!("仓库 {repo} 已存在，且不是当前拓展的来源。请换一个仓库名，避免覆盖已有内容。");
            }
            Ok(format!("{repo} 已存在，发布 {tag}"))
        })?;
        ensure_unchanged()?;
        let work = work_root.join(id);
        if work.exists() {
            std::fs::remove_dir_all(&work).with_context(|| format!("无法清理工作副本 {}", work.display()))?;
        }
        let remote = self.remote_template.replace("{repo}", &repo);
        let work_text = work.to_string_lossy().to_string();
        if exists {
            steps.run("取回仓库", || {
                let output = self.git(&["clone", &remote, &work_text], &work_root)?;
                // 允许重试上次创建后未推送的空仓库，已有内容的仓库必须是同一个拓展。
                for entry in std::fs::read_dir(&work)? {
                    if entry?.file_name() != ".git" {
                        let remote_manifest = self.git(&["show", "HEAD:codexpp.json"], &work)
                            .context("目标仓库已有其他内容，未找到拓展清单，停止发布")?;
                        if serde_json::from_str::<Value>(&remote_manifest)?["id"] != id {
                            bail!("目标仓库的拓展 id 不一致，停止发布");
                        }
                        break;
                    }
                }
                Ok(output)
            })?;
        } else {
            let description = report.description.clone();
            steps.run("创建仓库", || self.gh(&["repo", "create", &repo, "--public", "--description", &description]))?;
            steps.run("初始化工作副本", || self.git(&["init", "-b", "main", &work_text], &work_root).and_then(|_| self.git(&["remote", "add", "origin", &remote], &work)))?;
        }

        // 用已通过预检的快照整体替换工作副本（保留 .git）。
        for entry in std::fs::read_dir(&work)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        for entry in std::fs::read_dir(&snapshot.candidate)? {
            let entry = entry?;
            std::fs::rename(entry.path(), work.join(entry.file_name()))?;
        }
        // 提交、标签与 release 都使用同一份草稿。远端步骤完成前不修改本地拓展目录。
        let mut manifest = original.clone();
        manifest["repository"] = json!(repo);
        manifest["version"] = json!(version);
        let manifest_text = serde_json::to_string_pretty(&manifest)?;
        std::fs::write(work.join(EXTENSION_MANIFEST_FILE), &manifest_text)?;
        let mut extras = Vec::new();
        if !report.has_readme && options.generate_readme {
            let readme = generate_readme(&manifest, &repo);
            std::fs::write(work.join("README.md"), &readme)?;
            extras.push("README.md");
        }
        if let Some(key) = license {
            let mut body = String::new();
            steps.run("取许可证文本", || {
                body = self.gh(&["api", &format!("licenses/{key}"), "--jq", ".body"])?;
                // 发布框里只显示许可证名，不刷整段正文。
                Ok(body.lines().next().unwrap_or(key).to_string())
            })?;
            let year = 1970 + std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|time| time.as_secs()).unwrap_or(0) / 31_557_600;
            let author = manifest.get("author").and_then(Value::as_str).filter(|author| !author.is_empty()).unwrap_or(&owner).to_string();
            let body = body.replace("[year]", &year.to_string()).replace("[fullname]", &author);
            std::fs::write(work.join("LICENSE"), &body)?;
            extras.push("LICENSE");
        }
        // 原快照已移入工作副本。把最终 ZIP 解回独立目录，走安装时的实际路径和校验。
        let archive = snapshot.candidate.join(&asset);
        let verified = snapshot.candidate.join("verified");
        steps.run("整理文件", || {
            build_archive(&work, &archive).context("打包失败")?;
            extract_package(&std::fs::read(&archive)?, id, &verified)?;
            let checked = check_package(&verified, &manifest, &self.config_dir, id);
            if !checked.errors.is_empty() {
                bail!("最终发布包校验失败：{}", checked.errors.join("；"));
            }
            Ok(format!("{} 个文件{}", checked.files, if extras.is_empty() { String::new() } else { format!("，生成 {}", extras.join("、")) }))
        })?;
        let archive_bytes = std::fs::read(&archive)?;
        let archive_sha256 = format!("{:x}", Sha256::digest(&archive_bytes));
        let package_hash = package_digest(&verified, false)?;
        let ensure_ready = || -> anyhow::Result<()> {
            ensure_unchanged()?;
            anyhow::ensure!(package_digest(&work, false)? == package_hash, "工作副本与发布包内容不一致，请重新检查后发布");
            anyhow::ensure!(std::fs::read(&archive)? == archive_bytes, "归档已变更，请重新检查后发布");
            Ok(())
        };

        let tag_ref = format!("refs/tags/{tag}");
        let mut released = false;
        let mut topic_added = false;
        if exists && self.git(&["tag", "--list", &tag], &work)? == tag {
            steps.run("核对未完成的发布", || {
                // 推送与创建 Release 是两个独立操作。只续发当前提交的同一份包，不移动标签。
                let releases = self.gh(&["api", &format!("repos/{repo}/releases"), "--paginate", "--jq", ".[].tag_name"])?;
                let tagged = self.git(&["rev-parse", &format!("{tag_ref}^{{commit}}")], &work)?;
                // 按 Git 实际提交的文件树比较，避免 Windows 的 LF/CRLF 转换导致误判。
                self.git(&["add", "-A", "--force"], &work)?;
                let same_commit = tagged == self.git(&["rev-parse", "HEAD"], &work)?
                    && self.git(&["write-tree"], &work)? == self.git(&["rev-parse", "HEAD^{tree}"], &work)?;
                if releases.lines().any(|name| name == tag) {
                    let Some(record) = pending.as_ref().filter(|record| {
                        same_commit && record.commit == tagged && record.archive_sha256 == archive_sha256
                    }) else {
                        return Err(VersionTaken { repo: repo.clone(), tag: tag.clone() }.into());
                    };
                    let remote_dir = snapshot.candidate.join("remote");
                    std::fs::create_dir(&remote_dir)?;
                    self.gh(&["release", "download", &tag, "--repo", &repo, "--pattern", &asset, "--dir", &remote_dir.to_string_lossy()])?;
                    if std::fs::read(remote_dir.join(&asset))? != archive_bytes {
                        bail!("远端 {tag} 的归档与待发布内容不一致，无法续发");
                    }
                    ensure_ready()?;
                    released = true;
                    topic_added = record.topic_added;
                    return Ok(format!("{tag} 的提交和 Release 归档已核对，继续完成发布"));
                }
                if !same_commit || pending.as_ref().is_some_and(|record| {
                    record.commit != tagged || record.archive_sha256 != archive_sha256
                }) {
                    anyhow::bail!("{repo} 已有标签 {tag}，但没有对应的 Release。标签与默认分支或待发布文件不一致，无法续发。");
                }
                ensure_ready()?;
                Ok(format!("{tag} 与待发布内容一致，继续创建 release"))
            })?;
        } else {
            anyhow::ensure!(pending.is_none(), "{repo} 的标签 {tag} 已不存在，无法核对上次发布的提交");
            let message = format!("release {tag}");
            steps.run("提交", || {
                ensure_ready()?;
                self.git(&["add", "-A", "--force"], &work)?;
                self.git(&["commit", "--allow-empty", "-m", &message], &work)
            })?;
            steps.run("打标签", || self.git(&["tag", "-a", &tag, "-m", &tag], &work))?;
            let helper = format!("credential.helper=!'{}' auth git-credential", self.gh.display());
            steps.run("推送", || {
                ensure_ready()?;
                self.git(&["-c", "credential.helper=", "-c", &helper, "push", "origin", "HEAD", &tag_ref], &work)
            })?;
        }

        let mut receipt = PendingRelease {
            repo: repo.clone(), id: id.into(), version: version.clone(),
            commit: self.git(&["rev-parse", "HEAD"], &work)?, archive_sha256, topic_added,
        };
        if !released {
            steps.run("创建 release", || {
                ensure_ready()?;
                receipt.save(&pending_path)?;
                self.gh(&["release", "create", &tag, &archive.to_string_lossy(), "--repo", &repo, "--title", &tag, "--verify-tag", "--generate-notes"])
            })?;
        }
        if !receipt.topic_added {
            steps.run("添加 topic", || {
                let output = self.gh(&["repo", "edit", &repo, "--add-topic", crate::extension_discovery::TOPIC])?;
                receipt.topic_added = true;
                receipt.save(&pending_path)?;
                Ok(output)
            })?;
        }

        steps.run("同步本地拓展", || {
            let _scripts = manager.lock_for_update()?;
            ensure_unchanged()?;
            let mut state = read_publish_state(&self.config_dir)?;
            let resolve = |path: &str| resolve_github_asset_url(path, "https://raw.githubusercontent.com", &repo, &tag);
            let screenshots = report.screenshots.iter().map(|path| resolve(path)).collect::<Vec<_>>();
            state.insert(id.to_string(), json!({
                "repo": repo, "name": report.name, "version": version, "publishedAt": now_secs(),
                "preview": resolve(&report.preview), "screenshots": screenshots,
                "packageDigest": package_hash,
            }));
            crate::settings::atomic_write(&work_root.join(&asset), &archive_bytes)?;
            PackageTransaction::run(|transaction| {
                for file in extras {
                    transaction.rename(&verified.join(file), &dir.join(file))?;
                }
                transaction.write_json(&self.config_dir.join(PUBLISH_STATE), &state)?;
                transaction.write_json(&dir.join(EXTENSION_MANIFEST_FILE), &manifest)?;
                transaction.rename(&pending_path, &snapshot.candidate.join("completed.json"))?;
                CommunityStore::new(&self.config_dir).forget_install(id)
            })?;
            Ok(format!("{repo} {tag}"))
        }).with_context(|| format!("{repo} {tag} 已发布，但本地同步未完成"))?;
        Ok((repo, version))
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|time| time.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 「我发布的」：列出、下架、重新上架、删除仓库
// ---------------------------------------------------------------------------

impl Publisher {
    /// 当前 gh 账号名下的拓展仓库：带 `codexpp-extension` topic 的（社区栏里能看到），
    /// 加上本机发布记录里有、但已经下架的（仓库还在，可以重新上架或删除）。
    pub fn list_published(&self, manager: &UserScriptManager) -> anyhow::Result<Value> {
        let account = self.account()?;
        let raw = self.gh(&[
            "repo", "list", &account, "--limit", "1000", "--json",
            "nameWithOwner,description,url,pushedAt,stargazerCount,isArchived,visibility,repositoryTopics",
        ])?;
        let repos: Vec<Value> = serde_json::from_str(&raw).context("gh repo list 返回的不是 JSON")?;
        let state = load_publish_state(&self.config_dir);
        let community: BTreeMap<_, _> = CommunityStore::new(&self.config_dir).cached_entries()
            .into_iter().map(|entry| (entry.repo.to_ascii_lowercase(), entry)).collect();
        let topic = crate::extension_discovery::TOPIC;
        let mut entries = Vec::new();
        for item in &repos {
            let Some(repo) = item["nameWithOwner"].as_str() else {
                continue;
            };
            let listed = item["repositoryTopics"]
                .as_array()
                .is_some_and(|topics| topics.iter().any(|t| t["name"].as_str() == Some(topic)));
            let record = state.iter().find(|(_, record)| {
                record["repo"].as_str().is_some_and(|r| r.eq_ignore_ascii_case(repo))
            });
            if !listed && record.is_none() {
                continue;
            }
            // 旧记录只补同仓库的缓存或本地清单，不逐项请求 GitHub，也不把本地版本当成发布版本。
            let cached = community.get(&repo.to_ascii_lowercase())
                .filter(|entry| record.is_none_or(|(id, _)| id == &entry.id));
            let name = record.and_then(|(_, record)| record["name"].as_str());
            let local = record.filter(|_| name.is_none() && cached.is_none())
                .and_then(|(id, _)| package_dir(manager, id).ok())
                .map(|(_, manifest)| manifest)
                .filter(|manifest| manifest["repository"].as_str().is_none_or(|value| {
                    manifest_repository(value).is_some_and(|r| r.eq_ignore_ascii_case(repo))
                }));
            let text = |key: &str| item[key].as_str().unwrap_or("");
            entries.push(json!({
                "repo": repo,
                "name": name.or_else(|| cached.map(|entry| entry.name.as_str())).or_else(|| local.as_ref()?.get("name")?.as_str()),
                "preview": record.and_then(|(_, r)| r["preview"].as_str())
                    .or_else(|| cached.map(|entry| entry.preview.as_str())).unwrap_or_default(),
                "screenshots": record.and_then(|(_, r)| r["screenshots"].as_array()).map(|images| json!(images))
                    .unwrap_or_else(|| json!(cached.map(|entry| &entry.screenshots).cloned().unwrap_or_default())),
                "url": text("url"),
                "description": text("description"),
                "stars": item["stargazerCount"].as_u64().unwrap_or(0),
                "pushedAt": text("pushedAt"),
                "visibility": text("visibility"),
                "archived": item["isArchived"].as_bool().unwrap_or(false),
                "listed": listed,
                "id": record.map(|(id, _)| id).or_else(|| cached.map(|entry| &entry.id)),
                "version": record.and_then(|(_, r)| r["version"].as_str()).or_else(|| cached.map(|entry| entry.version.as_str())),
                "publishedAt": record.and_then(|(_, r)| r.get("publishedAt")),
            }));
        }
        entries.sort_by(|a, b| b["pushedAt"].as_str().cmp(&a["pushedAt"].as_str()));
        Ok(json!({ "account": account, "entries": entries }))
    }

    /// 下架：去掉 topic，社区栏不再列出；仓库、release 都保留，可以重新上架。
    pub fn unlist(&self, repo: &str) -> anyhow::Result<()> {
        let _lock = self.lock_publication()?;
        self.own_repo(repo)?;
        self.gh(&["repo", "edit", repo, "--remove-topic", crate::extension_discovery::TOPIC])?;
        Ok(())
    }

    /// 重新上架：加回 topic。
    pub fn relist(&self, repo: &str) -> anyhow::Result<()> {
        let _lock = self.lock_publication()?;
        self.own_repo(repo)?;
        self.gh(&["repo", "edit", repo, "--add-topic", crate::extension_discovery::TOPIC])?;
        Ok(())
    }

    /// 删除 GitHub 仓库（不可恢复），并清掉本机的发布记录。本地拓展包不动。
    pub fn delete_repo(&self, repo: &str) -> anyhow::Result<()> {
        let _lock = self.lock_publication()?;
        self.own_repo(repo)?;
        if let Err(error) = self.gh(&["repo", "delete", repo, "--yes"]) {
            let message = format!("{error:#}");
            if message.contains("delete_repo") {
                bail!("gh 的令牌没有删除仓库的权限：在终端运行 gh auth refresh -h github.com -s delete_repo 授权后再试");
            }
            return Err(error);
        }
        let mut state = load_publish_state(&self.config_dir);
        let before = state.len();
        state.retain(|_, record| !record.get("repo").and_then(Value::as_str).is_some_and(|r| r.eq_ignore_ascii_case(repo)));
        if state.len() != before {
            crate::settings::atomic_write(&self.config_dir.join(PUBLISH_STATE), serde_json::to_string_pretty(&state)?.as_bytes())?;
        }
        Ok(())
    }

    /// 只能动当前 gh 账号自己名下的仓库。
    fn own_repo(&self, repo: &str) -> anyhow::Result<()> {
        let parts = repo.split('/').collect::<Vec<_>>();
        let valid = parts.len() == 2
            && parts.iter().all(|part| {
                !part.is_empty() && *part != "." && *part != ".." && part.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            });
        if !valid {
            bail!("仓库必须写成 owner/repo");
        }
        let account = self.account()?;
        if !parts[0].eq_ignore_ascii_case(&account) {
            bail!("{repo} 不属于当前 gh 账号 {account}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_lock_releases_even_while_an_inherited_handle_remains_open() {
        let temp = tempfile::tempdir().unwrap();
        let publisher = Publisher {
            gh: temp.path().join("unused-gh"),
            git: temp.path().join("unused-git"),
            config_dir: temp.path().to_owned(),
            remote_template: String::new(),
            git_env: Vec::new(),
        };
        let guard = publisher.lock_publication().unwrap();
        let inherited = guard.0.try_clone().unwrap();
        assert!(publisher.lock_publication().is_err());
        drop(guard);
        let _next = publisher.lock_publication().unwrap();
        drop(inherited);
    }

    #[cfg(windows)]
    #[test]
    fn publisher_git_uses_user_profile_only_when_home_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let explicit_home = temp.path().join("explicit-home");
        for (home, name) in [(&profile, "Profile Name"), (&explicit_home, "Explicit Name")] {
            std::fs::create_dir(home).unwrap();
            std::fs::write(home.join(".gitconfig"), format!("[user]\n\tname = {name}\n")).unwrap();
        }
        let mut publisher = Publisher {
            gh: temp.path().join("unused-gh.exe"),
            git: locate_tool("git").expect("Git for Windows"),
            config_dir: temp.path().to_path_buf(),
            remote_template: String::new(),
            git_env: vec![
                ("USERPROFILE".into(), profile.to_str().unwrap().into()),
                ("HOMEDRIVE".into(), String::new()),
                ("HOMEPATH".into(), String::new()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("HOME".into(), String::new()),
            ],
        };
        let args = ["config", "--global", "--get", "user.name"];
        assert_eq!(publisher.git(&args, temp.path()).unwrap(), "Profile Name");
        publisher.git_env.last_mut().unwrap().1 = explicit_home.to_str().unwrap().into();
        assert_eq!(publisher.git(&args, temp.path()).unwrap(), "Explicit Name");
    }

    /// #2995：Windows 上 `gh` 实际是 `gh.exe`，按 PATHEXT 扩展名候选能找到。
    #[test]
    fn locate_tool_finds_extension_candidates_in_dir_order() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("gh.EXE"), "").unwrap();
        let extensions = vec![".EXE".to_string(), ".CMD".to_string()];
        assert_eq!(
            locate_tool_in("gh", vec![first.clone(), second.clone()], &extensions),
            Some(second.join("gh.EXE")),
            "目录顺序优先，命中靠前目录里没有扩展名候选时继续往后找"
        );
        std::fs::write(first.join("gh.EXE"), "").unwrap();
        assert_eq!(
            locate_tool_in("gh", vec![first.clone(), second], &extensions),
            Some(first.join("gh.EXE"))
        );
    }

    /// 同一目录里扩展名候选排在裸名之前（Windows 创建进程需要带扩展名的路径更稳）。
    #[test]
    fn locate_tool_prefers_extension_candidate_over_bare_name() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        std::fs::write(dir.join("gh"), "").unwrap();
        std::fs::write(dir.join("gh.EXE"), "").unwrap();
        let extensions = vec![".EXE".to_string()];
        assert_eq!(
            locate_tool_in("gh", vec![dir.clone()], &extensions),
            Some(dir.join("gh.EXE"))
        );
    }

    /// 扩展名列表为空（非 Windows）时只找裸名，行为与原来一致。
    #[test]
    fn locate_tool_without_extensions_only_matches_bare_name() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        std::fs::write(dir.join("gh.exe"), "").unwrap();
        assert_eq!(locate_tool_in("gh", vec![dir.clone()], &[]), None);
        std::fs::write(dir.join("gh"), "").unwrap();
        assert_eq!(locate_tool_in("gh", vec![dir.clone()], &[]), Some(dir.join("gh")));
    }

    /// `name` 自带扩展名时不再追加：找 `gh.exe` 不会变成 `gh.exe.exe`。
    #[test]
    fn locate_tool_name_with_extension_is_not_extended() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        std::fs::write(dir.join("gh.exe"), "").unwrap();
        let extensions = vec![".EXE".to_string()];
        assert_eq!(
            locate_tool_in("gh.exe", vec![dir.clone()], &extensions),
            Some(dir.join("gh.exe"))
        );
    }

    /// 什么都找不到时返回 None。
    #[test]
    fn locate_tool_returns_none_when_absent() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(
            locate_tool_in("gh", vec![temp.path().to_path_buf()], &[".EXE".to_string()]),
            None
        );
    }
}
