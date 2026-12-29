//! 「工作位置：WSL」时把 Codex++ 写在 Windows 侧 CODEX_HOME 的配置同步一份到 WSL 侧（#3235）。
//!
//! Codex 桌面版选了 WSL 工作位置后，会在 WSL 里另起一个 app-server，它的 `CODEX_HOME` 是
//! WSL 里的 `~/.codex`，和 Windows 侧那份是两个目录。Codex++ 写的模型目录（`model_catalog_json`）、
//! 供应商（`model_providers`）、插件启用列表（`[plugins]`）和 hooks 信任记录（`[hooks.state]`）
//! 都只在 Windows 侧，于是 WSL 下模型、插件、hooks 一起消失。
//!
//! 这里做的事（默认关闭，用户在管理器里开启后才生效）：
//! - 把 Windows 侧 `config.toml` 里与模型 / 供应商 / 插件 / hooks / features 相关的键合并进 WSL 侧
//!   `config.toml`，WSL 侧其余设置（MCP、项目信任、桌面偏好等）原样保留；
//! - 路径换成 WSL 里能读的：CODEX_HOME 内的文件换成 WSL home 下同一相对路径并复制过去，
//!   其它盘符路径换成 `/mnt/<盘符>/…`；
//! - 指向 Windows 本机回环的网关地址换成 WSL 虚拟网卡地址（网关在那上面额外监听，见
//!   [`crate::wsl_network`]）；`.wslconfig` 开了 mirrored 网络时两边共用回环，不用换；
//! - 复制用户层 `hooks.json`、模型目录文件、非系统插件市场的插件包与本地市场目录。
//!
//! 只写 WSL 侧，不改 Windows 侧任何文件；首次覆盖 WSL 侧 `config.toml` / `hooks.json` 前各留一份备份。
//! 写入经 `\\wsl.localhost\<发行版>\…`（旧系统 `\\wsl$\…`），WSL 里的 home 由 `wsl.exe` 查询。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item};

use crate::extension_codex::{read_optional_text, write_if_unchanged};
use crate::relay_config::read_optional_bytes;

/// 由 Codex 自己提供、两边各有一份的插件市场：只同步启用开关，不复制插件包和市场配置。
const SYSTEM_MARKETS: &[&str] = &["openai-bundled", "openai-primary-runtime"];

/// 原样镜像的根级键（Windows 侧有就写、没有就从 WSL 侧删掉）。
const MIRRORED_ROOT_KEYS: &[&str] = &[
    "model",
    "model_provider",
    "model_reasoning_effort",
    "model_context_window",
    "model_auto_compact_token_limit",
    "model_catalog_json",
    "base_url",
    "openai_base_url",
    "chatgpt_base_url",
    "codex_plus_chat_base_url",
];

/// 根级里值是地址的键：回环地址要换成 WSL 连得到的主机。
const URL_ROOT_KEYS: &[&str] = &[
    "base_url",
    "openai_base_url",
    "chatgpt_base_url",
    "codex_plus_chat_base_url",
];

/// 首次覆盖 WSL 侧文件前留的备份后缀。
const BACKUP_SUFFIX: &str = ".codex-plus-before-wsl-sync";

/// 同步目标：一个 WSL 发行版里的 CODEX_HOME。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WslCodexTarget {
    pub distro: String,
    /// WSL 里的路径，如 `/home/me/.codex`；写进配置的路径以它为准。
    pub linux_home: String,
    /// Windows 这边能写的位置，如 `\\wsl.localhost\Ubuntu\home\me\.codex`。
    pub write_root: PathBuf,
}

/// WSL 里连 Windows 侧本地服务的方式。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WslNetwork {
    /// `.wslconfig` 开了 mirrored 网络：WSL 的 127.0.0.1 就是 Windows，回环地址不用换。
    pub loopback_shared: bool,
    /// 网关在 WSL 虚拟网卡上的监听地址；回环的网关地址换成它。
    pub gateway_host: Option<String>,
}

/// 合并结果：WSL 侧新的 `config.toml` 与需要从 Windows 侧复制过去的路径（相对 CODEX_HOME）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WslMergePlan {
    pub config: String,
    pub copy_paths: Vec<PathBuf>,
    /// 配置直接引用的目录文件必须可用，插件缓存等可选目录仍允许缺失。
    pub required_catalog: Option<WslCatalog>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WslCatalog {
    CopyFromHome(PathBuf),
    AlreadyMounted(String),
    InDistro { distro: String, path: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WslSyncReport {
    pub distro: String,
    pub linux_home: String,
    pub config_changed: bool,
    /// 内容有变化、实际写过去的文件（相对 CODEX_HOME，`/` 分隔）。
    pub files_written: Vec<String>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// 纯函数：路径与地址换算
// ---------------------------------------------------------------------------

fn normalize_slashes(path: &str) -> String {
    let path = path.trim();
    let path = path
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .unwrap_or_else(|| path.strip_prefix(r"\\?\").unwrap_or(path).to_string());
    path.replace('\\', "/")
}

/// 相对路径的各段：拒绝 `..`、空段之外的 `.` 直接跳过。
fn safe_relative(rest: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in rest.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            part if part.contains(':') || part.contains('\\') => return None,
            part => out.push(part),
        }
    }
    Some(out)
}

fn join_linux(base: &str, rel: &Path) -> String {
    let mut out = base.trim_end_matches('/').to_string();
    for part in rel.components() {
        out.push('/');
        out.push_str(&part.as_os_str().to_string_lossy());
    }
    out
}

fn wsl_unc_parts(normalized: &str) -> Option<(&str, &str)> {
    let mut parts = normalized.strip_prefix("//")?.splitn(3, '/');
    let server = parts.next()?;
    let distro = parts.next()?;
    if !(server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$"))
        || matches!(distro, "" | "." | "..")
    {
        return None;
    }
    Some((distro, parts.next().unwrap_or_default()))
}

/// Windows 侧路径在 WSL 里怎么写（纯函数）。
///
/// - 在 Windows 侧 CODEX_HOME 里：换成 WSL CODEX_HOME 下同一相对路径，并返回该相对路径（调用方复制过去）；
/// - 相对路径：按 CODEX_HOME 相对处理，同上；
/// - `C:\…`：换成 `/mnt/c/…`（WSL 默认把盘符挂在 /mnt 下）；
/// - `\\wsl.localhost\<发行版>\…` / `\\wsl$\<发行版>\…`：本来就在 WSL 里，取发行版内路径；
/// - 已经是 `/…` 的 POSIX 路径原样返回；其余（其它主机的 UNC 等）换不了，返回 `None`。
pub fn map_windows_path_to_wsl(
    path: &str,
    windows_home: &str,
    linux_home: &str,
) -> Option<(String, Option<PathBuf>)> {
    let normalized = normalize_slashes(path);
    if normalized.is_empty() {
        return None;
    }
    let home = normalize_slashes(windows_home);
    let home = home.trim_end_matches('/');
    if !home.is_empty() {
        let lower = normalized.to_ascii_lowercase();
        let home_lower = home.to_ascii_lowercase();
        if lower == home_lower {
            return Some((linux_home.trim_end_matches('/').to_string(), Some(PathBuf::new())));
        }
        if lower.starts_with(&format!("{home_lower}/")) {
            let rel = safe_relative(&normalized[home.len() + 1..])?;
            return Some((join_linux(linux_home, &rel), Some(rel)));
        }
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &normalized[2..];
        if !rest.is_empty() && !rest.starts_with('/') {
            return None;
        }
        let rel = safe_relative(rest)?;
        let drive = (bytes[0] as char).to_ascii_lowercase();
        return Some((join_linux(&format!("/mnt/{drive}"), &rel), None));
    }
    if normalized.starts_with("//") {
        let (_, path) = wsl_unc_parts(&normalized)?;
        let mapped = join_linux("", &safe_relative(path)?);
        return Some((if mapped.is_empty() { "/".to_string() } else { mapped }, None));
    }
    if normalized.starts_with('/') {
        return Some((normalized, None));
    }
    let rel = safe_relative(&normalized)?;
    Some((join_linux(linux_home, &rel), Some(rel)))
}

/// WSL 里的路径在 Windows 上的写入位置（纯函数）：`\\wsl.localhost\Ubuntu\home\me\.codex`。
pub fn wsl_unc_path(server: &str, distro: &str, linux_path: &str) -> String {
    let mut out = format!(r"\\{server}\{distro}");
    for part in linux_path.split('/').filter(|part| !part.is_empty()) {
        out.push('\\');
        out.push_str(part);
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|addr| addr.is_loopback())
}

/// 把地址里的回环主机换成 `host`，端口与路径不变（纯函数）；不是回环地址返回 `None`。
pub fn replace_loopback_host(url: &str, host: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return None;
    }
    let (current, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (current, after) = stripped.split_once(']')?;
        (current, after)
    } else {
        match authority.rsplit_once(':') {
            Some((current, _)) => (current, &authority[current.len()..]),
            None => (authority, ""),
        }
    };
    is_loopback_host(current).then(|| format!("{scheme}://{host}{port}{tail}"))
}

fn url_path(url: &str) -> &str {
    let rest = url.trim().split_once("://").map_or(url, |(_, rest)| rest);
    let start = rest.find('/').unwrap_or(rest.len());
    let path = &rest[start..];
    path.split(['?', '#']).next().unwrap_or_default()
}

/// WSL 里该用的地址（纯函数）：只换回环的网关地址；换不了时带一条提示。
pub fn wsl_reachable_url(url: &str, network: &WslNetwork) -> (String, Option<String>) {
    let Some(host) = crate::wsl_network::url_host(url) else {
        return (url.to_string(), None);
    };
    if !is_loopback_host(host) || network.loopback_shared {
        return (url.to_string(), None);
    }
    if crate::gateway::is_gateway_path(url_path(url)) {
        if let Some(gateway_host) = network.gateway_host.as_deref()
            && let Some(rewritten) = replace_loopback_host(url, gateway_host)
        {
            return (rewritten, None);
        }
        return (
            url.to_string(),
            Some(format!(
                "{url} 是 Windows 本机地址，WSL 里连不到：本地服务的 WSL 监听还没就绪（Codex 选了 WSL 工作位置、WSL 启动后会自动就绪），就绪后会再同步一次"
            )),
        );
    }
    (
        url.to_string(),
        Some(format!(
            "{url} 是 Windows 本机地址，WSL 里连不到；可在 .wslconfig 开启 mirrored 网络，或改用本地服务（网关）接入"
        )),
    )
}

/// `[hooks.state]` 的 key 在 WSL 里的写法（纯函数）。
///
/// key 是 `<规范化文件路径>:<事件>:<分组序号>:<handler 序号>`；插件 hook 的路径是
/// `plugin@market:hooks/hooks.json` 这种相对写法，两边一样，原样返回。用户层 / 项目层 hook 的路径
/// 是 Windows 绝对路径，换成 WSL 里同一个文件的路径。换不了时返回 `None`（这条信任记录不同步）。
pub fn map_hook_state_key(key: &str, windows_home: &str, linux_home: &str) -> Option<String> {
    let mut parts = key.rsplitn(4, ':');
    let handler = parts.next()?;
    let group = parts.next()?;
    let event = parts.next()?;
    let path = parts.next()?;
    let windows_like = {
        let normalized = normalize_slashes(path);
        let bytes = normalized.as_bytes();
        (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || normalized.starts_with("//")
    };
    if !windows_like && !path.starts_with('/') {
        return Some(key.to_string());
    }
    let (mapped, _) = map_windows_path_to_wsl(path, windows_home, linux_home)?;
    Some(format!("{mapped}:{event}:{group}:{handler}"))
}

/// 解析 `wsl.exe -l -q` 的输出（纯函数）：wsl.exe 输出 UTF-16LE（可能带 BOM），也兼容 UTF-8。
/// 去掉 Docker Desktop 自带的内部发行版。
pub fn parse_wsl_distro_list(bytes: &[u8]) -> Vec<String> {
    let text = decode_wsl_output(bytes);
    text.lines()
        .map(|line| line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0'))
        .filter(|name| !name.is_empty())
        .filter(|name| !name.to_ascii_lowercase().starts_with("docker-desktop"))
        .map(str::to_string)
        .fold(Vec::new(), |mut names, name| {
            if !names.contains(&name) {
                names.push(name);
            }
            names
        })
}

fn decode_wsl_output(bytes: &[u8]) -> String {
    let utf16 = bytes.len() >= 2
        && (bytes.starts_with(&[0xff, 0xfe])
            || bytes.ends_with(b"\n\0")
            || bytes.iter().skip(1).step_by(2).take(8).all(|b| *b == 0));
    if utf16 {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// 解析 WSL 里探测脚本的输出（纯函数）：第一行发行版名（`$WSL_DISTRO_NAME`），第二行 CODEX_HOME。
pub fn parse_wsl_home_probe(output: &str) -> Option<(String, String)> {
    let mut lines = output.lines().map(str::trim).filter(|line| !line.is_empty());
    let distro = lines.next()?.to_string();
    let home = lines.next()?.trim_end_matches('/').to_string();
    (home.starts_with('/') && home.len() > 1).then_some((distro, home))
}

// ---------------------------------------------------------------------------
// 纯函数：config.toml 合并
// ---------------------------------------------------------------------------

fn parse_doc(text: &str, label: &str) -> anyhow::Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("{label} 的 config.toml 语法无效，未同步"))
}

fn split_plugin_id(id: &str) -> Option<(&str, &str)> {
    let (name, market) = id.rsplit_once('@')?;
    (!name.is_empty() && !market.is_empty()).then_some((name, market))
}

fn plugin_enabled(item: &Item) -> bool {
    item.as_table_like()
        .and_then(|table| table.get("enabled"))
        .and_then(Item::as_bool)
        .unwrap_or(false)
}

fn table_like_mut<'a>(doc: &'a mut DocumentMut, key: &str) -> Option<&'a mut dyn toml_edit::TableLike> {
    if !doc.contains_key(key) || doc.get(key).and_then(Item::as_table_like).is_none() {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        doc.insert(key, Item::Table(table));
    }
    doc.get_mut(key).and_then(Item::as_table_like_mut)
}

fn sub_table_like_mut<'a>(
    parent: &'a mut dyn toml_edit::TableLike,
    key: &str,
) -> Option<&'a mut dyn toml_edit::TableLike> {
    if parent.get(key).and_then(Item::as_table_like).is_none() {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        parent.insert(key, Item::Table(table));
    }
    parent.get_mut(key).and_then(Item::as_table_like_mut)
}

fn set_position_deep(item: &mut Item, position: usize) {
    if let Some(table) = item.as_table_mut() {
        table.set_position(position);
        for (_, child) in table.iter_mut() {
            set_position_deep(child, position);
        }
    }
}

/// 克隆出来的表带着它在 Windows 侧文档里的位置，插进 WSL 侧文档后会和原有的表交错。
/// 先统一排到最后（位置相同的按插入顺序输出）；替换已有条目时由 [`put`] 沿用原位置。
fn detached(item: &Item) -> Item {
    let mut item = item.clone();
    set_position_deep(&mut item, 1 << 30);
    item
}

/// 写入一个条目：WSL 侧已有同名表时沿用它的位置，反复同步时输出字节稳定，不会每次重排。
fn put(table: &mut dyn toml_edit::TableLike, key: &str, mut item: Item) {
    if let Some(position) = table
        .get(key)
        .and_then(Item::as_table)
        .and_then(toml_edit::Table::position)
    {
        set_position_deep(&mut item, position);
    }
    table.insert(key, item);
}

fn rewrite_url_item(item: &mut Item, network: &WslNetwork, warnings: &mut Vec<String>) {
    let Some(url) = item.as_str() else {
        return;
    };
    let (rewritten, warning) = wsl_reachable_url(url, network);
    warnings.extend(warning);
    if rewritten != url {
        let decor = item.as_value().map(|value| value.decor().clone());
        *item = toml_edit::value(rewritten);
        if let (Some(decor), Some(value)) = (decor, item.as_value_mut()) {
            *value.decor_mut() = decor;
        }
    }
}

/// 把 Windows 侧 `config.toml` 里需要同步的部分合并进 WSL 侧（纯函数，不读写文件）。
///
/// `windows_home` / `linux_home` 用来换算路径；返回的 `copy_paths` 是需要从 Windows 侧
/// CODEX_HOME 复制到 WSL 侧 CODEX_HOME 的相对路径（模型目录、插件包、本地插件市场）。
pub fn merge_codex_config_for_wsl(
    windows_config: &str,
    wsl_config: &str,
    windows_home: &str,
    linux_home: &str,
    network: &WslNetwork,
) -> anyhow::Result<WslMergePlan> {
    let source = parse_doc(windows_config, "Windows 侧")?;
    let mut target = parse_doc(wsl_config, "WSL 侧")?;
    let mut copy_paths = BTreeSet::<PathBuf>::new();
    let mut required_catalog = None;
    let mut warnings = Vec::new();

    // 根级：Windows 侧有就写，没有就删，WSL 侧和 Windows 侧保持一致。
    for key in MIRRORED_ROOT_KEYS {
        let Some(item) = source.get(key).filter(|item| item.is_value()) else {
            target.remove(key);
            continue;
        };
        let mut item = detached(item);
        if URL_ROOT_KEYS.contains(key) {
            rewrite_url_item(&mut item, network, &mut warnings);
        }
        if *key == "model_catalog_json" {
            let path = item.as_str().context("model_catalog_json 必须是文件路径")?;
            match map_windows_path_to_wsl(path, windows_home, linux_home) {
                Some((mapped, rel)) => {
                    if let Some(rel) = rel {
                        anyhow::ensure!(!rel.as_os_str().is_empty(), "模型目录必须指向文件");
                        copy_paths.insert(rel.clone());
                        required_catalog = Some(WslCatalog::CopyFromHome(rel));
                    } else if let Some((distro, _)) = wsl_unc_parts(&normalize_slashes(path)) {
                        required_catalog = Some(WslCatalog::InDistro {
                            distro: distro.to_owned(),
                            path: mapped.clone(),
                        });
                    } else {
                        required_catalog = Some(WslCatalog::AlreadyMounted(mapped.clone()));
                    }
                    item = toml_edit::value(mapped);
                }
                None => {
                    warnings.push(format!("模型目录路径 {path} 在 WSL 里无法访问，未同步该项"));
                    continue;
                }
            }
        }
        target.insert(key, item);
    }

    // 供应商：按 id 合并，Windows 侧的同名条目覆盖；WSL 侧独有的保留。
    if let Some(providers) = source.get("model_providers").and_then(Item::as_table_like) {
        let entries: Vec<(String, Item)> = providers
            .iter()
            .map(|(id, item)| (id.to_string(), detached(item)))
            .collect();
        if let Some(target_providers) = table_like_mut(&mut target, "model_providers") {
            for (id, mut item) in entries {
                if let Some(table) = item.as_table_like_mut()
                    && let Some(base_url) = table.get_mut("base_url")
                {
                    rewrite_url_item(base_url, network, &mut warnings);
                }
                put(target_providers, &id, item);
            }
        }
    }

    // features：按键合并。
    if let Some(features) = source.get("features").and_then(Item::as_table_like) {
        let entries: Vec<(String, Item)> = features
            .iter()
            .filter(|(_, item)| item.is_value())
            .map(|(key, item)| (key.to_string(), detached(item)))
            .collect();
        if !entries.is_empty()
            && let Some(target_features) = table_like_mut(&mut target, "features")
        {
            for (key, item) in entries {
                put(target_features, &key, item);
            }
        }
    }

    // 插件启用列表：按插件 id 合并；非系统市场的已启用插件把包和市场一起带过去。
    let mut synced_markets = BTreeSet::<String>::new();
    if let Some(plugins) = source.get("plugins").and_then(Item::as_table_like) {
        let entries: Vec<(String, Item)> = plugins
            .iter()
            .filter(|(_, item)| item.is_table_like())
            .map(|(id, item)| (id.to_string(), detached(item)))
            .collect();
        for (id, item) in &entries {
            if !plugin_enabled(item) {
                continue;
            }
            let Some((name, market)) = split_plugin_id(id) else {
                continue;
            };
            if SYSTEM_MARKETS.contains(&market) {
                continue;
            }
            match (safe_relative(market), safe_relative(name)) {
                (Some(market_rel), Some(name_rel))
                    if market_rel.components().count() == 1 && name_rel.components().count() == 1 =>
                {
                    copy_paths.insert(Path::new("plugins/cache").join(market_rel).join(name_rel));
                    synced_markets.insert(market.to_string());
                }
                _ => warnings.push(format!("插件 {id} 的名字不是合法目录名，未复制插件包")),
            }
        }
        if !entries.is_empty()
            && let Some(target_plugins) = table_like_mut(&mut target, "plugins")
        {
            for (id, item) in entries {
                put(target_plugins, &id, item);
            }
        }
    }

    // 插件市场：只带已启用插件用到的非系统市场；本地市场的目录路径换成 WSL 里的。
    if let Some(markets) = source.get("marketplaces").and_then(Item::as_table_like) {
        let mut entries = Vec::new();
        for market in &synced_markets {
            let Some(item) = markets.get(market) else {
                continue;
            };
            let mut item = detached(item);
            let Some(table) = item.as_table_like_mut() else {
                continue;
            };
            let local = table
                .get("source_type")
                .and_then(Item::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("local"));
            if local && let Some(source_path) = table.get("source").and_then(Item::as_str).map(str::to_string) {
                match map_windows_path_to_wsl(&source_path, windows_home, linux_home) {
                    Some((mapped, rel)) => {
                        if let Some(rel) = rel.filter(|rel| !rel.as_os_str().is_empty()) {
                            copy_paths.insert(rel);
                        }
                        table.insert("source", toml_edit::value(mapped));
                    }
                    None => {
                        warnings.push(format!("插件市场 {market} 的目录 {source_path} 在 WSL 里无法访问，未同步该市场"));
                        continue;
                    }
                }
            }
            entries.push((market.clone(), item));
        }
        if !entries.is_empty()
            && let Some(target_markets) = table_like_mut(&mut target, "marketplaces")
        {
            for (market, item) in entries {
                put(target_markets, &market, item);
            }
        }
    }

    // hooks 开关与信任记录：按 key 合并，key 里的 Windows 路径换成 WSL 路径。
    // `[[hooks.<事件>]]` 里直接写的 hook 命令是 Windows 命令，不同步。
    if let Some(states) = source
        .get("hooks")
        .and_then(Item::as_table_like)
        .and_then(|hooks| hooks.get("state"))
        .and_then(Item::as_table_like)
    {
        let mut entries = Vec::new();
        for (key, item) in states.iter() {
            match map_hook_state_key(key, windows_home, linux_home) {
                Some(mapped) => entries.push((mapped, detached(item))),
                None => warnings.push(format!("hook 记录 {key} 的路径在 WSL 里无法访问，未同步")),
            }
        }
        if !entries.is_empty()
            && let Some(hooks) = table_like_mut(&mut target, "hooks")
            && let Some(target_states) = sub_table_like_mut(hooks, "state")
        {
            for (key, item) in entries {
                put(target_states, &key, item);
            }
        }
    }

    let mut config = target.to_string();
    if !config.is_empty() && !config.ends_with('\n') {
        config.push('\n');
    }
    // 自检：合并结果必须还是合法 TOML。
    parse_doc(&config, "合并后")?;
    warnings.dedup();
    Ok(WslMergePlan {
        config,
        copy_paths: copy_paths.into_iter().collect(),
        required_catalog,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// 文件同步
// ---------------------------------------------------------------------------

fn rel_display(rel: &Path) -> String {
    rel.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// 首次覆盖前留一份备份（已有备份就不再动，保留的是同步前的原样）。
fn backup_once(path: &Path, before: Option<&[u8]>) -> anyhow::Result<()> {
    let (Some(name), Some(bytes)) = (path.file_name(), before) else {
        return Ok(());
    };
    let backup = path.with_file_name(format!("{}{BACKUP_SUFFIX}", name.to_string_lossy()));
    if crate::user_scripts::package::entry_exists(&backup)? {
        return Ok(());
    }
    crate::settings::atomic_write_secret(&backup, bytes)
        .with_context(|| format!("备份 {} 失败", path.display()))
}

enum SourceEntry<'a> {
    Missing,
    Directory,
    File(&'a [u8]),
}

/// 指纹和复制共用同一棵有序文件树。插件目录内不跟随链接，也不吞掉枚举错误。
fn visit_tree(
    home: &Path,
    rel: &Path,
    visit: &mut impl FnMut(&Path, SourceEntry<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let source = home.join(rel);
    let meta = match fs::symlink_metadata(&source) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return visit(rel, SourceEntry::Missing);
        }
        Err(error) => return Err(error).with_context(|| format!("无法访问 {}", source.display())),
    };
    if meta.is_file() {
        let bytes = fs::read(&source).with_context(|| format!("读取 {} 失败", source.display()))?;
        visit(rel, SourceEntry::File(&bytes))?;
    } else if meta.is_dir() {
        visit(rel, SourceEntry::Directory)?;
        let mut entries = fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            visit_tree(home, &rel.join(entry.file_name()), visit)?;
        }
    }
    Ok(())
}

fn visit_sources(
    home: &Path,
    plan: &WslMergePlan,
    mut visit: impl FnMut(&Path, SourceEntry<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for rel in &plan.copy_paths {
        let name = rel_display(rel);
        let lower = name.to_ascii_lowercase();
        let base = lower.strip_suffix(BACKUP_SUFFIX).unwrap_or(&lower);
        anyhow::ensure!(
            !matches!(base, "config.toml" | "hooks.json"),
            "复制路径与 WSL 配置或备份重叠：{name}"
        );
        if matches!(&plan.required_catalog, Some(WslCatalog::CopyFromHome(catalog)) if catalog == rel) {
            let source = home.join(rel);
            let metadata =
                fs::symlink_metadata(&source).with_context(|| format!("无法读取 Windows 模型目录 {name}"))?;
            anyhow::ensure!(metadata.is_file(), "模型目录不是普通文件：{name}");
            let bytes = fs::read(source).context("读取 Windows 模型目录失败")?;
            visit(rel, SourceEntry::File(&bytes))?;
        } else {
            visit_tree(home, rel, &mut visit)?;
        }
    }
    let hooks = Path::new("hooks.json");
    if let Some(bytes) = read_optional_bytes(&home.join(hooks)).context("读取 Windows 侧 hooks.json 失败")?
    {
        visit(hooks, SourceEntry::File(&bytes))?;
    }
    Ok(())
}

/// 只暂存有变更的文件，避免整棵插件树同时驻留内存。首次备份独立保留。
struct WslWrites<'a> {
    root: &'a Path,
    staging: Option<PathBuf>,
    changes: Vec<WslChange>,
    published: usize,
    created_dirs: Vec<PathBuf>,
}

struct WslChange {
    path: PathBuf,
    previous: Option<PathBuf>,
    staged: PathBuf,
}

impl WslChange {
    fn publish(&self) -> anyhow::Result<()> {
        let before = self.previous.as_ref().map(fs::read).transpose()?;
        let bytes = fs::read(&self.staged)?;
        anyhow::ensure!(
            read_optional_bytes(&self.path)? == before,
            "{} 在同步期间被修改，未覆盖",
            self.path.display()
        );
        crate::settings::atomic_write(&self.path, &bytes)
            .with_context(|| format!("写入 {} 失败", self.path.display()))
    }

    fn restore(&self) -> anyhow::Result<()> {
        let current = read_optional_bytes(&self.path)?;
        let before = self.previous.as_ref().map(fs::read).transpose()?;
        if current == before {
            return Ok(());
        }
        anyhow::ensure!(
            current.as_deref() == Some(fs::read(&self.staged)?.as_slice()),
            "文件又被其他程序修改，已保留当前内容"
        );
        match before {
            Some(bytes) => crate::settings::atomic_write(&self.path, &bytes),
            None => Ok(fs::remove_file(&self.path)?),
        }
    }
}

impl<'a> WslWrites<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            staging: None,
            changes: Vec::new(),
            published: 0,
            created_dirs: Vec::new(),
        }
    }

    fn ensure_dir(&mut self, rel: &Path) -> anyhow::Result<()> {
        let dir = self.root.join(rel);
        let missing: Vec<_> = dir
            .ancestors()
            .take_while(|path| *path != self.root && !path.is_dir())
            .collect();
        for path in missing.into_iter().rev() {
            fs::create_dir(path).with_context(|| format!("创建 {} 失败", path.display()))?;
            self.created_dirs.push(path.to_owned());
        }
        Ok(())
    }

    fn stage(&mut self, rel: &Path, bytes: &[u8]) -> anyhow::Result<bool> {
        let path = self.root.join(rel);
        let before = read_optional_bytes(&path).with_context(|| format!("读取 {} 失败", path.display()))?;
        if before.as_deref() == Some(bytes) {
            return Ok(false);
        }
        if let Some(parent) = rel.parent() {
            self.ensure_dir(parent)?;
        }
        let staging = match &self.staging {
            Some(dir) => dir,
            None => {
                let dir = self
                    .root
                    .join(format!(".codex-plus-wsl-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&dir)?;
                self.staging.insert(dir)
            }
        };
        let staged = staging.join("new").join(rel);
        // 市场目录和插件包可能重叠，同一路径只提交一次。
        if let Some(existing) = read_optional_bytes(&staged)? {
            anyhow::ensure!(
                existing == bytes,
                "Windows 文件 {} 在同步期间被修改",
                rel.display()
            );
            return Ok(false);
        }
        crate::settings::atomic_write_secret(&staged, bytes)?;
        let previous = if let Some(old) = before.as_deref() {
            let backup = staging.join("old").join(rel);
            crate::settings::atomic_write_secret(&backup, old)?;
            Some(backup)
        } else {
            None
        };
        if rel == Path::new("hooks.json") {
            backup_once(&path, before.as_deref())?;
        }
        self.changes.push(WslChange {
            path,
            previous,
            staged,
        });
        Ok(true)
    }

    fn publish(&mut self) -> anyhow::Result<()> {
        for change in &self.changes {
            change.publish()?;
            self.published += 1;
        }
        Ok(())
    }

    fn finish<T>(self, mut result: anyhow::Result<T>) -> anyhow::Result<T> {
        let mut keep_backup = false;
        if result.is_err() {
            for change in self.changes[..self.published].iter().rev() {
                if let Err(restore) = change.restore() {
                    keep_backup = true;
                    result = result.context(format!("回滚 {} 失败：{restore:#}", change.path.display()));
                }
            }
            // 只撤销本次新建且仍为空的目录，保留并发写入的其他文件。
            for path in self.created_dirs.iter().rev() {
                let _ = fs::remove_dir(path);
            }
        }
        if let Some(dir) = self.staging {
            if keep_backup {
                return result.with_context(|| format!("同步回滚未完成，原文件保留在 {}", dir.display()));
            }
            let _ = fs::remove_dir_all(dir);
        }
        result
    }
}

/// 按目标发行版的实际挂载位置校验引用，包括 /mnt 下的盘符路径和原生 Linux 路径。
fn check_mounted_catalog(target: &WslCodexTarget, path: &str) -> anyhow::Result<()> {
    let home = safe_relative(&target.linux_home).context("WSL 配置目录无效")?;
    let file = safe_relative(path).context("WSL 模型目录路径无效")?;
    let mounted = if let Ok(relative) = file.strip_prefix(&home) {
        target.write_root.join(relative)
    } else {
        anyhow::ensure!(target.write_root.ends_with(&home), "无法定位 WSL 发行版根目录");
        let root = target.write_root.ancestors().nth(home.components().count())
            .context("无法定位 WSL 发行版根目录")?;
        root.join(file)
    };
    let metadata = std::fs::metadata(mounted).with_context(|| format!("无法读取 WSL 模型目录 {path}"))?;
    anyhow::ensure!(metadata.is_file(), "模型目录不是普通文件：{path}");
    Ok(())
}

/// 把 Windows 侧 CODEX_HOME 的配置同步到 WSL 侧（见模块说明）。只写 `target.write_root` 下的文件。
pub fn sync_codex_home_to_wsl(
    windows_home: &Path,
    target: &WslCodexTarget,
    network: &WslNetwork,
) -> anyhow::Result<WslSyncReport> {
    sync_with_fingerprint(windows_home, target, network).map(|(report, _)| report)
}

fn sync_with_fingerprint(
    windows_home: &Path,
    target: &WslCodexTarget,
    network: &WslNetwork,
) -> anyhow::Result<(WslSyncReport, String)> {
    // 手动同步、写配置后的同步和轮询可能并发触发，回滚必须和发布串行。
    static SYNC_LOCK: Mutex<()> = Mutex::new(());
    let _guard = SYNC_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let windows_config =
        fs::read_to_string(windows_home.join("config.toml")).context("读取 Windows 侧 config.toml 失败")?;
    let parent_ok = target.write_root.parent().is_some_and(|parent| parent.is_dir());
    if !parent_ok && !target.write_root.is_dir() {
        anyhow::bail!(
            "访问不到 WSL 发行版 {} 里的 {}（{}），请确认发行版已启动",
            target.distro,
            target.linux_home,
            target.write_root.display()
        );
    }
    fs::create_dir_all(&target.write_root)
        .with_context(|| format!("创建 {} 失败", target.write_root.display()))?;
    let before =
        read_optional_text(&target.write_root.join("config.toml")).context("读取 WSL 侧 config.toml 失败")?;
    publish_plan(windows_home, target, network, &windows_config, before.as_deref())
}

fn plan_for_target(
    windows_home: &Path,
    target: &WslCodexTarget,
    network: &WslNetwork,
    windows_config: &str,
    before: Option<&str>,
) -> anyhow::Result<WslMergePlan> {
    let windows_home_text = std::path::absolute(windows_home)
        .unwrap_or_else(|_| windows_home.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let plan = merge_codex_config_for_wsl(
        windows_config,
        before.unwrap_or_default(),
        &windows_home_text,
        &target.linux_home,
        network,
    )?;
    if let Some(WslCatalog::InDistro { distro, .. }) = &plan.required_catalog {
        anyhow::ensure!(
            distro.eq_ignore_ascii_case(&target.distro),
            "模型目录位于 WSL 发行版 {distro}，无法在目标发行版 {} 中引用，未同步",
            target.distro
        );
    }
    Ok(plan)
}

/// 只允许重新合并后仍完整保留的并发编辑。表按键比较，数组等整体判断。
fn preserves_edits(
    before: Option<&toml::Value>,
    live: Option<&toml::Value>,
    merged: Option<&toml::Value>,
) -> bool {
    if before == live || live == merged {
        return true;
    }
    let (Some(live), Some(merged)) = (
        live.and_then(toml::Value::as_table),
        merged.and_then(toml::Value::as_table),
    ) else {
        return false;
    };
    if before.is_some_and(|value| !value.is_table()) {
        return false;
    }
    let before = before.and_then(toml::Value::as_table);
    let removed = before
        .into_iter()
        .flat_map(|table| table.keys())
        .filter(|key| !live.contains_key(*key));
    live.keys().chain(removed).all(|key| {
        preserves_edits(
            before.and_then(|table| table.get(key)),
            live.get(key),
            merged.get(key),
        )
    })
}

fn publish_plan(
    windows_home: &Path,
    target: &WslCodexTarget,
    network: &WslNetwork,
    windows_config: &str,
    before: Option<&str>,
) -> anyhow::Result<(WslSyncReport, String)> {
    let plan = plan_for_target(windows_home, target, network, windows_config, before)?;
    let mut report = WslSyncReport {
        distro: target.distro.clone(),
        linux_home: target.linux_home.clone(),
        warnings: plan.warnings.clone(),
        ..WslSyncReport::default()
    };

    // 先复制文件，再写指向它们的配置：配置先到时 WSL 侧会读到不存在的目录文件。
    if let Some(WslCatalog::AlreadyMounted(path) | WslCatalog::InDistro { path, .. }) = &plan.required_catalog
    {
        check_mounted_catalog(target, path)?;
    }
    let mut writes = WslWrites::new(&target.write_root);
    let result = (|| {
        let fingerprint = scan_sources(
            windows_home,
            target,
            network,
            windows_config,
            &plan,
            |rel, entry| {
                match entry {
                    SourceEntry::Missing => report
                        .warnings
                        .push(format!("Windows 侧缺少 {}，未复制", rel_display(rel))),
                    SourceEntry::Directory => writes.ensure_dir(rel)?,
                    SourceEntry::File(bytes) => {
                        if writes.stage(rel, bytes)? {
                            report.files_written.push(rel_display(rel));
                        }
                    }
                }
                Ok(())
            },
        )?;
        writes.publish()?;
        // 同步期间 WSL 侧可能新增了独有的 MCP 等设置。用原 Windows 快照再合并一次，
        // 冲突、原文件消失或从无到有时中止并回滚；最后一次写入仍需核对新基线。
        let config = target.write_root.join("config.toml");
        let live = read_optional_text(&config)?;
        let current = live.as_deref();
        let merged = if current == before {
            plan.config
        } else {
            let conflict = "WSL 侧 config.toml 在同步期间被修改，请重试";
            let (old, now) = before.zip(current).context(conflict)?;
            let refreshed = plan_for_target(windows_home, target, network, windows_config, current)?;
            let parse =
                |text: &str| toml::from_str::<toml::Value>(text).map_err(|_| anyhow::anyhow!(conflict));
            anyhow::ensure!(
                preserves_edits(
                    Some(&parse(old)?),
                    Some(&parse(now)?),
                    Some(&parse(&refreshed.config)?)
                ),
                "{conflict}"
            );
            refreshed.config
        };
        if merged != current.unwrap_or_default() {
            backup_once(&config, current.map(str::as_bytes))?;
            write_if_unchanged(&config, current, &merged)?;
            report.config_changed = true;
            report.files_written.push("config.toml".to_string());
        }
        Ok((report, fingerprint))
    })();
    writes.finish(result)
}

// ---------------------------------------------------------------------------
// 探测与运行时（只有 Windows 上真正起作用）
// ---------------------------------------------------------------------------

/// WSL 里查发行版名与 CODEX_HOME 的脚本：登录 shell 读得到用户在 profile 里设的 CODEX_HOME。
pub const WSL_HOME_PROBE_SCRIPT: &str = r#"printf '%s\n%s\n' "$WSL_DISTRO_NAME" "${CODEX_HOME:-$HOME/.codex}""#;

#[cfg(windows)]
fn run_wsl(args: &[&str]) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const TIMEOUT: Duration = Duration::from_secs(15);
    const MAX_OUTPUT_BYTES: usize = 64 * 1024;
    let wsl = std::env::var_os("SystemRoot")
        .filter(|root| !root.is_empty())
        .map(|root| PathBuf::from(root).join("System32").join("wsl.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("wsl.exe"));
    let mut child = Command::new(wsl)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(crate::windows_create_no_window())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut oversized = false;
        loop {
            let count = match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => count,
                Err(_) => return (bytes, true),
            };
            let remaining = MAX_OUTPUT_BYTES.saturating_sub(bytes.len());
            if count > remaining {
                bytes.extend_from_slice(&chunk[..remaining]);
                oversized = true;
            } else if !oversized {
                bytes.extend_from_slice(&chunk[..count]);
            }
        }
        (bytes, oversized)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let (bytes, oversized) = reader.join().ok()?;
    if oversized {
        return None;
    }
    status.success().then_some(bytes)
}

#[cfg(not(windows))]
fn run_wsl(_args: &[&str]) -> Option<Vec<u8>> {
    None
}

/// 已安装的 WSL 发行版（非 Windows 恒为空）。
pub fn list_wsl_distros() -> Vec<String> {
    run_wsl(&["-l", "-q"])
        .map(|bytes| parse_wsl_distro_list(&bytes))
        .unwrap_or_default()
}

/// 正在运行的 WSL 发行版：后台同步只在发行版已经起来时写，不替用户把 WSL 拉起来。
pub fn running_wsl_distros() -> Vec<String> {
    run_wsl(&["-l", "--running", "-q"])
        .map(|bytes| parse_wsl_distro_list(&bytes))
        .unwrap_or_default()
}

/// 只用列表查询默认项。状态列会本地化，实际运行状态以 --running 的完整名称为准。
fn running_target_name(
    configured: &str,
    running: &[String],
    verbose_list: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<String> {
    if running.is_empty() {
        return None;
    }
    let configured = configured.trim();
    let verbose;
    let selected = if configured.is_empty() {
        verbose = decode_wsl_output(&verbose_list()?);
        let row = verbose
            .lines()
            .find_map(|line| line.trim_start_matches(['\u{feff}', ' ', '\t']).strip_prefix('*'))?;
        // 从右边拆出版本和状态，保留名字里的空格，避免把 "Ubuntu Dev" 当作 "Ubuntu"。
        let (name_state, version) = row.trim().rsplit_once(char::is_whitespace)?;
        version.parse::<u32>().ok()?;
        name_state.trim_end().rsplit_once(char::is_whitespace)?.0.trim()
    } else {
        configured
    };
    running
        .iter()
        .find(|name| name.eq_ignore_ascii_case(selected))
        .cloned()
}

/// Windows 这边访问 WSL 文件系统的前缀：新系统 `\\wsl.localhost`，旧系统只有 `\\wsl$`。
fn wsl_unc_server(distro: &str) -> &'static str {
    if Path::new(&wsl_unc_path("wsl.localhost", distro, "/")).is_dir() {
        "wsl.localhost"
    } else {
        "wsl$"
    }
}

/// 查询发行版里的 CODEX_HOME；`distro` 为空时用 WSL 默认发行版。会启动该发行版。
pub fn probe_wsl_codex_target(distro: &str) -> anyhow::Result<WslCodexTarget> {
    if !cfg!(windows) {
        anyhow::bail!("WSL 同步只在 Windows 上可用");
    }
    let mut args = Vec::new();
    if !distro.trim().is_empty() {
        args.extend(["-d", distro.trim()]);
    }
    args.extend(["-e", "sh", "-lc", WSL_HOME_PROBE_SCRIPT]);
    let output = run_wsl(&args).context("调用 wsl.exe 查询 CODEX_HOME 失败（WSL 未安装或发行版无法启动）")?;
    let (name, linux_home) = parse_wsl_home_probe(&decode_wsl_output(&output))
        .context("没能从 WSL 里读到 CODEX_HOME")?;
    anyhow::ensure!(
        distro.trim().is_empty() || name.eq_ignore_ascii_case(distro.trim()),
        "WSL 返回的发行版与选择不一致，未同步"
    );
    let server = wsl_unc_server(&name);
    Ok(WslCodexTarget {
        write_root: PathBuf::from(wsl_unc_path(server, &name, &linux_home)),
        distro: name,
        linux_home,
    })
}

/// 当前网络下 WSL 连 Windows 侧本地服务的方式。
pub fn current_wsl_network() -> WslNetwork {
    WslNetwork {
        loopback_shared: crate::wsl_network::wslconfig_mirrored(),
        gateway_host: crate::wsl_network::wsl_listener_address().map(|(addr, _)| addr.to_string()),
    }
}

#[derive(Default)]
struct RuntimeState {
    /// 最近的探测结果只供状态页展示，默认发行版和 CODEX_HOME 随时可能变化。
    target: Option<WslCodexTarget>,
    /// 上次成功同步时源文件的指纹：没变化就不再写 WSL。
    fingerprint: Option<String>,
    last: Option<Value>,
}

fn runtime() -> &'static Mutex<RuntimeState> {
    static STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RuntimeState::default()))
}

/// 目标、网络、配置及其选中的每个文件都参与比较。缺包和空包要能区分，读取失败不缓存。
fn source_fingerprint(windows_home: &Path, target: &WslCodexTarget, network: &WslNetwork) -> Option<String> {
    let config = fs::read_to_string(windows_home.join("config.toml")).ok()?;
    let plan = plan_for_target(windows_home, target, network, &config, None).ok()?;
    scan_sources(windows_home, target, network, &config, &plan, |_, _| Ok(())).ok()
}

/// 成功后只记下实际暂存的那份内容。轮询后、复制前源文件也可能再次变化。
fn scan_sources(
    windows_home: &Path,
    target: &WslCodexTarget,
    network: &WslNetwork,
    config: &str,
    plan: &WslMergePlan,
    mut visit: impl FnMut(&Path, SourceEntry<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update(bytes.len().to_le_bytes());
        hasher.update(bytes);
    };
    field(windows_home.as_os_str().as_encoded_bytes());
    field(target.distro.as_bytes());
    field(target.linux_home.as_bytes());
    field(target.write_root.as_os_str().as_encoded_bytes());
    field(&[network.loopback_shared as u8]);
    field(network.gateway_host.as_deref().unwrap_or_default().as_bytes());
    field(config.as_bytes());
    visit_sources(windows_home, plan, |rel, entry| {
        field(rel.as_os_str().as_encoded_bytes());
        match &entry {
            SourceEntry::Missing => field(b"missing"),
            SourceEntry::Directory => field(b"dir"),
            SourceEntry::File(bytes) => {
                field(b"file");
                field(bytes);
            }
        }
        visit(rel, entry)
    })?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn resolve_target(
    distro: &str,
    probe: impl FnOnce(&str) -> anyhow::Result<WslCodexTarget>,
) -> anyhow::Result<WslCodexTarget> {
    let target = probe(distro)?;
    runtime().lock().unwrap_or_else(|error| error.into_inner()).target = Some(target.clone());
    Ok(target)
}

fn record(result: &anyhow::Result<(WslSyncReport, String)>) {
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default();
    let last = match result {
        Ok((report, fingerprint)) => {
            state.fingerprint = Some(fingerprint.clone());
            json!({ "ok": true, "atMs": at, "report": report })
        }
        Err(error) => {
            state.fingerprint = None;
            // 探测失败可能是发行版换了或 home 改了：下次重新探测。
            state.target = None;
            json!({ "ok": false, "atMs": at, "error": format!("{error:#}") })
        }
    };
    state.last = Some(last.clone());
    drop(state);
    let _ = crate::diagnostic_log::append_diagnostic_log("codex.wsl_sync", last);
}

/// 立即同步一次（管理器里的「立即同步」）：不看指纹，发行版没启动时会被 wsl.exe 拉起来。
pub fn sync_now(windows_home: &Path) -> anyhow::Result<WslSyncReport> {
    let settings = crate::settings::SettingsStore::default().load()?.codex_wsl_sync;
    let target = match resolve_target(&settings.distro, probe_wsl_codex_target) {
        Ok(target) => target,
        Err(error) => {
            let message = format!("{error:#}");
            record(&Err(error));
            anyhow::bail!(message);
        }
    };
    let network = current_wsl_network();
    let result = sync_with_fingerprint(windows_home, &target, &network);
    record(&result);
    result.map(|(report, _)| report)
}

/// 后台同步：开关开着、目标发行版正在运行、源文件有变化时才写。
fn sync_if_changed(windows_home: &Path) {
    let Ok(settings) = crate::settings::SettingsStore::default().load() else {
        return;
    };
    let settings = settings.codex_wsl_sync;
    if !settings.enabled || !crate::native_auth::is_default_home(windows_home) {
        return;
    }
    let Some(distro) = running_target_name(&settings.distro, &running_wsl_distros(), || {
        run_wsl(&["-l", "-v"])
    }) else {
        return;
    };
    // 始终显式传入刚确认在运行的名字，避免默认项恰好变化时拉起另一个发行版。
    let target = match resolve_target(&distro, probe_wsl_codex_target) {
        Ok(target) => target,
        Err(error) => {
            record(&Err(error));
            return;
        }
    };
    let network = current_wsl_network();
    let fingerprint = source_fingerprint(windows_home, &target, &network);
    if fingerprint.is_some()
        && runtime()
            .lock()
            .is_ok_and(|state| state.fingerprint == fingerprint)
    {
        return;
    }
    record(&sync_with_fingerprint(windows_home, &target, &network));
}

/// Codex++ 写完 Windows 侧配置后顺手同步（不阻塞调用方；非 Windows 或开关关着时什么都不做）。
pub fn sync_after_codex_write(windows_home: &Path) {
    if !cfg!(windows) {
        return;
    }
    let home = windows_home.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("codex-plus-wsl-sync".to_string())
        .spawn(move || sync_if_changed(&home));
}

/// 管理器运行期间（仅 Windows）每半分钟核对一次：hooks 信任、插件启用这类记录由 Codex 自己写，
/// 不经 Codex++，只能靠定期比对指纹发现。开关关着时只读一次设置。
pub fn start_codex_wsl_sync_watch() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if !cfg!(windows) || STARTED.set(()).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("codex-plus-wsl-sync-watch".to_string())
        .spawn(|| {
            loop {
                sync_if_changed(&crate::codex_home::default_codex_home_dir());
                std::thread::sleep(Duration::from_secs(30));
            }
        });
}

/// 设置变化（开关、发行版）后丢掉缓存：下次同步重新探测并完整写一遍。
pub fn reset_runtime_cache() {
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    state.target = None;
    state.fingerprint = None;
}

/// 管理器显示用的状态。
pub fn status_view() -> Value {
    let settings = crate::settings::SettingsStore::default()
        .load()
        .map(|settings| settings.codex_wsl_sync)
        .unwrap_or_default();
    let state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    json!({
        "supported": cfg!(windows),
        "enabled": settings.enabled,
        "distro": settings.distro,
        "target": state.target,
        "last": state.last,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(root: &Path, distro: &str, home: &str) -> WslCodexTarget {
        WslCodexTarget {
            distro: distro.into(),
            linux_home: format!("/home/{home}"),
            write_root: root.join(distro).join(home),
        }
    }

    #[test]
    fn concurrent_config_changes_cancel_publication_and_restore_files() -> anyhow::Result<()> {
        let windows = tempfile::tempdir()?;
        let wsl = tempfile::tempdir()?;
        let target = target(wsl.path(), "A", "one");
        let network = WslNetwork::default();
        let source = "model = 'new'\nmodel_catalog_json = 'models.json'\n";
        let new_mcp = "[mcp_servers.only_linux]\ncommand = 'local'\n";
        fs::write(windows.path().join("config.toml"), source)?;
        fs::write(windows.path().join("models.json"), "new")?;
        fs::write(windows.path().join("hooks.json"), "new hooks")?;
        fs::create_dir_all(&target.write_root)?;
        let config = target.write_root.join("config.toml");
        let backup = target.write_root.join(format!("config.toml{BACKUP_SUFFIX}"));
        fs::write(&backup, "initial")?;
        let models = target.write_root.join("models.json");
        let hooks = target.write_root.join("hooks.json");
        fs::write(&models, "old")?;
        fs::write(&hooks, "old hooks")?;
        for (before, current) in [
            (Some("model = 'old'\n"), Some(new_mcp)),
            (Some("model = 'old'\n"), Some("model = 'edited'\n")),
            (Some(""), None),
            (None, Some("")),
            (None, Some(new_mcp)),
        ] {
            // 模拟另一进程在合并之后、最终发布之前改写、删除或新建配置。
            match current {
                Some(text) => fs::write(&config, text)?,
                None => fs::remove_file(&config)?,
            }
            let error = publish_plan(windows.path(), &target, &network, source, before).unwrap_err();
            assert!(error.to_string().contains("同步期间被修改"));
            assert_eq!(read_optional_text(&config)?.as_deref(), current);
            assert_eq!(fs::read_to_string(&backup)?, "initial");
            assert_eq!(fs::read_to_string(&models)?, "old");
            assert_eq!(fs::read_to_string(&hooks)?, "old hooks");
        }
        let old = "model = 'old'\n";
        fs::write(&config, format!("{old}{new_mcp}"))?;
        publish_plan(windows.path(), &target, &network, source, Some(old))?;
        let doc = parse_doc(&fs::read_to_string(config)?, "WSL")?;
        assert_eq!(
            doc["mcp_servers"]["only_linux"]["command"].as_str(),
            Some("local")
        );
        assert_eq!(doc["model"].as_str(), Some("new"));
        assert_eq!(fs::read_to_string(models)?, "new");
        Ok(())
    }

    #[test]
    fn interrupted_file_publication_reverts_only_our_own_changes() -> anyhow::Result<()> {
        let wsl = tempfile::tempdir()?;
        let root = wsl.path();
        let catalog = root.join("models.json");
        let hooks = root.join("hooks.json");
        fs::write(&catalog, "old")?;
        fs::write(&hooks, "old hooks")?;
        let mut writes = WslWrites::new(root);
        writes.stage(Path::new("models.json"), b"new")?;
        writes.stage(Path::new("plugins/new/main.js"), b"v1")?;
        writes.stage(Path::new("hooks.json"), b"new hooks")?;
        assert_eq!(fs::read_to_string(&catalog)?, "old");
        fs::write(&hooks, "user edit")?;
        let result = writes.publish().map(|_| WslSyncReport::default());
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&catalog)?, "new");
        assert!(writes.finish(result).is_err());
        assert_eq!(fs::read_to_string(catalog)?, "old");
        assert_eq!(fs::read_to_string(hooks)?, "user edit");
        assert!(!root.join("plugins").exists());
        Ok(())
    }

    #[test]
    fn rollback_keeps_an_external_edit_and_a_recoverable_original() -> anyhow::Result<()> {
        let wsl = tempfile::tempdir()?;
        let path = wsl.path().join("models.json");
        fs::write(&path, "old")?;
        let mut writes = WslWrites::new(wsl.path());
        writes.stage(Path::new("models.json"), b"new")?;
        writes.publish()?;
        let backup = writes.changes[0].previous.clone().unwrap();
        fs::write(&path, "external")?;
        let error = writes.finish::<()>(Err(anyhow::anyhow!("配置冲突"))).unwrap_err();
        assert!(error.to_string().contains("原文件保留在"));
        assert_eq!(fs::read_to_string(&path)?, "external");
        assert_eq!(fs::read_to_string(backup)?, "old");
        Ok(())
    }

    #[test]
    fn manual_resolution_reprobes_the_default_and_home_even_when_previous_target_exists() -> anyhow::Result<()>
    {
        let windows = tempfile::tempdir()?;
        let wsl = tempfile::tempdir()?;
        let network = WslNetwork::default();
        let targets = [
            target(wsl.path(), "A", "one"),
            target(wsl.path(), "B", "one"),
            target(wsl.path(), "B", "two"),
        ];
        let mut fingerprints = BTreeSet::new();
        fs::write(windows.path().join("config.toml"), "model = 'sample'\n")?;
        for next in &targets {
            fs::create_dir_all(&next.write_root)?;
            let actual = resolve_target("", |distro| {
                assert!(distro.is_empty());
                Ok(next.clone())
            })?;
            assert_eq!(actual, *next);
            let fingerprint = source_fingerprint(windows.path(), &actual, &network).unwrap();
            assert!(fingerprints.insert(fingerprint));
            sync_codex_home_to_wsl(windows.path(), &actual, &network)?;
            assert!(next.write_root.join("config.toml").is_file());
        }
        reset_runtime_cache();
        Ok(())
    }

    #[test]
    fn fingerprint_tracks_late_plugins_package_bytes_and_local_market_files() -> anyhow::Result<()> {
        let windows = tempfile::tempdir()?;
        let wsl = tempfile::tempdir()?;
        let target = target(wsl.path(), "A", "one");
        fs::create_dir_all(&target.write_root)?;
        let network = WslNetwork::default();
        let home = windows.path();
        fs::write(
            home.join("config.toml"),
            r#"
            [plugins."sample@extra"]
            enabled = true
            [plugins."other@extra"]
            enabled = false
            [plugins."browser@openai-bundled"]
            enabled = true
            [marketplaces.extra]
            source_type = "local"
            source = "markets/extra"
        "#,
        )?;
        let fingerprint = || source_fingerprint(home, &target, &network);
        let mut seen = BTreeSet::new();
        let mut sync_changed = || -> anyhow::Result<WslSyncReport> {
            let observed = fingerprint().unwrap();
            let (report, published) = sync_with_fingerprint(home, &target, &network)?;
            assert_eq!(published, observed);
            assert!(seen.insert(published));
            Ok(report)
        };
        assert_eq!(sync_changed()?.warnings.len(), 2);
        let plugin = "plugins/cache/extra/sample/1.0.0/plugin.js";
        let market = "markets/extra/marketplace.json";
        for (rel, contents) in [(plugin, "v1"), (plugin, "v2"), (market, "m1"), (market, "m2")] {
            fs::create_dir_all(home.join(rel).parent().unwrap())?;
            fs::write(home.join(rel), contents)?;
            assert_eq!(sync_changed()?.files_written, [rel]);
            assert_eq!(fs::read_to_string(target.write_root.join(rel))?, contents);
        }
        let stable = fingerprint().unwrap();
        for rel in [
            "plugins/cache/extra/other",
            "plugins/cache/openai-bundled/browser",
        ] {
            fs::create_dir_all(home.join(rel))?;
            fs::write(home.join(rel).join("plugin.js"), "ignored")?;
        }
        assert_eq!(fingerprint(), Some(stable));
        let polled = fingerprint().unwrap();
        fs::write(home.join(plugin), "v3")?;
        let (_, published) = sync_with_fingerprint(home, &target, &network)?;
        assert_ne!(published, polled);
        assert_eq!(Some(published), fingerprint());
        assert_eq!(fs::read_to_string(target.write_root.join(plugin))?, "v3");
        fs::create_dir(home.join("hooks.json"))?;
        assert_eq!(fingerprint(), None);
        Ok(())
    }

    #[test]
    fn background_waits_for_the_actual_default_instead_of_probing_a_stopped_distro() {
        let running = vec!["Ubuntu".to_string(), "B".to_string()];
        let verbose = "  NAME          STATE       VERSION\r\n* Ubuntu Dev    Stopped     2\r\n  B             Running     2\r\n";
        assert_eq!(
            running_target_name("", &running, || Some(verbose.as_bytes().to_vec())),
            None
        );
        assert_eq!(running_target_name("", &running, || None), None);
        assert_eq!(
            running_target_name("b", &running, || panic!()).as_deref(),
            Some("B")
        );
        assert_eq!(running_target_name("Ubuntu Dev", &running, || panic!()), None);
        assert_eq!(running_target_name("", &[], || panic!()), None);
        let running = vec!["Ubuntu Dev".to_string(), "B".to_string()];
        for header in [
            "\u{feff}  NAME   STATE   VERSION",
            "  名称        状态         版本",
        ] {
            let output = format!("{header}\r\n* Ubuntu Dev   正在运行   2\r\n  B  运行中  2\r\n");
            let bytes = output.encode_utf16().flat_map(u16::to_le_bytes).collect();
            assert_eq!(
                running_target_name("", &running, || Some(bytes)).as_deref(),
                Some("Ubuntu Dev")
            );
        }
    }
}
