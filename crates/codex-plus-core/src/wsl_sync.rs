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
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use anyhow::Context;
use serde::Serialize;
use serde_json::{Value, json};
use toml_edit::{DocumentMut, Item};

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
    if let Some(unc) = normalized.strip_prefix("//") {
        let mut parts = unc.splitn(3, '/');
        let server = parts.next().unwrap_or_default();
        let _distro = parts.next()?;
        if server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$") {
            let rel = safe_relative(parts.next().unwrap_or_default())?;
            let mapped = join_linux("", &rel);
            return Some((if mapped.is_empty() { "/".to_string() } else { mapped }, None));
        }
        return None;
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
        && (bytes.starts_with(&[0xff, 0xfe]) || bytes.iter().skip(1).step_by(2).take(8).all(|b| *b == 0));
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

/// 内容不同才写；返回是否写过。
fn write_if_changed(path: &Path, bytes: &[u8]) -> anyhow::Result<bool> {
    if std::fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok(false);
    }
    crate::settings::atomic_write(path, bytes)
        .with_context(|| format!("写入 {} 失败", path.display()))?;
    Ok(true)
}

/// 首次覆盖前留一份备份（已有备份就不再动，保留的是同步前的原样）。
fn backup_once(path: &Path) -> anyhow::Result<()> {
    let Some(name) = path.file_name() else {
        return Ok(());
    };
    let backup = path.with_file_name(format!("{}{BACKUP_SUFFIX}", name.to_string_lossy()));
    if backup.exists() || !path.is_file() {
        return Ok(());
    }
    std::fs::copy(path, &backup).with_context(|| format!("备份 {} 失败", path.display()))?;
    Ok(())
}

fn copy_tree(source: &Path, target: &Path, rel: &Path, written: &mut Vec<String>) -> anyhow::Result<()> {
    let meta = std::fs::symlink_metadata(source)?;
    if meta.is_file() {
        let bytes = std::fs::read(source).with_context(|| format!("读取 {} 失败", source.display()))?;
        if write_if_changed(target, &bytes)? {
            written.push(rel_display(rel));
        }
    } else if meta.is_dir() {
        std::fs::create_dir_all(target).with_context(|| format!("创建 {} 失败", target.display()))?;
        let mut entries: Vec<_> = std::fs::read_dir(source)?.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            copy_tree(&entry.path(), &target.join(&name), &rel.join(&name), written)?;
        }
    }
    // 符号链接不跟随：插件包里不该有，跟随了可能把 CODEX_HOME 外的东西带过去。
    Ok(())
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
    let windows_config = std::fs::read_to_string(windows_home.join("config.toml"))
        .context("读取 Windows 侧 config.toml 失败")?;
    let parent_ok = target
        .write_root
        .parent()
        .is_some_and(|parent| parent.is_dir());
    if !parent_ok && !target.write_root.is_dir() {
        anyhow::bail!(
            "访问不到 WSL 发行版 {} 里的 {}（{}），请确认发行版已启动",
            target.distro,
            target.linux_home,
            target.write_root.display()
        );
    }
    std::fs::create_dir_all(&target.write_root)
        .with_context(|| format!("创建 {} 失败", target.write_root.display()))?;
    let wsl_config_path = target.write_root.join("config.toml");
    let wsl_config = match std::fs::read_to_string(&wsl_config_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("读取 WSL 侧 config.toml 失败"),
    };
    let windows_home_text = std::path::absolute(windows_home)
        .unwrap_or_else(|_| windows_home.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let plan = merge_codex_config_for_wsl(
        &windows_config,
        &wsl_config,
        &windows_home_text,
        &target.linux_home,
        network,
    )?;

    let mut report = WslSyncReport {
        distro: target.distro.clone(),
        linux_home: target.linux_home.clone(),
        warnings: plan.warnings.clone(),
        ..WslSyncReport::default()
    };

    // 先复制文件，再写指向它们的配置：配置先到时 WSL 侧会读到不存在的目录文件。
    if let Some(WslCatalog::AlreadyMounted(path)) = &plan.required_catalog {
        check_mounted_catalog(target, path)?;
    }
    if let Some(WslCatalog::CopyFromHome(rel)) = &plan.required_catalog {
        let source = windows_home.join(rel);
        let metadata = std::fs::symlink_metadata(&source)
            .with_context(|| format!("无法读取 Windows 模型目录 {}", rel_display(rel)))?;
        anyhow::ensure!(metadata.is_file(), "模型目录不是普通文件：{}", rel_display(rel));
        let bytes = std::fs::read(&source).context("读取 Windows 模型目录失败")?;
        if write_if_changed(&target.write_root.join(rel), &bytes)? {
            report.files_written.push(rel_display(rel));
        }
    }
    for rel in &plan.copy_paths {
        if matches!(&plan.required_catalog, Some(WslCatalog::CopyFromHome(catalog)) if catalog == rel) {
            continue;
        }
        let source = windows_home.join(rel);
        if std::fs::symlink_metadata(&source).is_err() {
            report
                .warnings
                .push(format!("Windows 侧缺少 {}，未复制", rel_display(rel)));
            continue;
        }
        copy_tree(&source, &target.write_root.join(rel), rel, &mut report.files_written)?;
    }

    let hooks = windows_home.join("hooks.json");
    if hooks.is_file() {
        let bytes = std::fs::read(&hooks).context("读取 Windows 侧 hooks.json 失败")?;
        let wsl_hooks = target.write_root.join("hooks.json");
        if std::fs::read(&wsl_hooks).ok().as_deref() != Some(bytes.as_slice()) {
            backup_once(&wsl_hooks)?;
            write_if_changed(&wsl_hooks, &bytes)?;
            report.files_written.push("hooks.json".to_string());
        }
    }

    if plan.config != wsl_config {
        backup_once(&wsl_config_path)?;
        write_if_changed(&wsl_config_path, plan.config.as_bytes())?;
        report.config_changed = true;
        report.files_written.push("config.toml".to_string());
    }
    Ok(report)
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
        let _ = stdout.read_to_end(&mut bytes);
        bytes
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
    let bytes = reader.join().ok()?;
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
    let name = if name.is_empty() { distro.trim().to_string() } else { name };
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
    /// 按设置里的发行版缓存探测结果，避免每次同步都起 wsl.exe。
    target: Option<(String, WslCodexTarget)>,
    /// 上次成功同步时源文件的指纹：没变化就不再写 WSL。
    fingerprint: Option<String>,
    last: Option<Value>,
}

fn runtime() -> &'static Mutex<RuntimeState> {
    static STATE: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RuntimeState::default()))
}

/// 源文件指纹：config.toml、hooks.json、模型目录文件和网络方式，任何一个变了都要重新同步。
fn source_fingerprint(windows_home: &Path, distro: &str, network: &WslNetwork) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(distro.as_bytes());
    hasher.update([network.loopback_shared as u8]);
    hasher.update(network.gateway_host.as_deref().unwrap_or_default().as_bytes());
    let config = std::fs::read(windows_home.join("config.toml")).unwrap_or_default();
    hasher.update(&config);
    hasher.update(std::fs::read(windows_home.join("hooks.json")).unwrap_or_default());
    if let Some(catalog) = std::str::from_utf8(&config)
        .ok()
        .and_then(|text| text.parse::<DocumentMut>().ok())
        .and_then(|doc| doc.get("model_catalog_json").and_then(Item::as_str).map(str::to_string))
    {
        let path = Path::new(&catalog);
        let path = if path.is_absolute() { path.to_path_buf() } else { windows_home.join(path) };
        hasher.update(std::fs::read(path).unwrap_or_default());
    }
    format!("{:x}", hasher.finalize())
}

fn resolve_target(distro: &str) -> anyhow::Result<WslCodexTarget> {
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    if let Some((cached_for, target)) = &state.target
        && cached_for == distro
    {
        return Ok(target.clone());
    }
    drop(state);
    let target = probe_wsl_codex_target(distro)?;
    state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    state.target = Some((distro.to_string(), target.clone()));
    Ok(target)
}

fn record(result: &anyhow::Result<WslSyncReport>, fingerprint: Option<String>) {
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default();
    let last = match result {
        Ok(report) => {
            state.fingerprint = fingerprint;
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
    let target = match resolve_target(&settings.distro) {
        Ok(target) => target,
        Err(error) => {
            let message = format!("{error:#}");
            record(&Err(error), None);
            anyhow::bail!(message);
        }
    };
    let network = current_wsl_network();
    let fingerprint = source_fingerprint(windows_home, &target.distro, &network);
    let result = sync_codex_home_to_wsl(windows_home, &target, &network);
    record(&result, Some(fingerprint));
    result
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
    let running = running_wsl_distros();
    if running.is_empty() {
        return;
    }
    // 指定了发行版就只等它；用默认发行版时，有任意发行版在跑就探测（探测本身不会多拉起别的）。
    if !settings.distro.is_empty() && !running.iter().any(|name| name == &settings.distro) {
        return;
    }
    let target = match resolve_target(&settings.distro) {
        Ok(target) => target,
        Err(error) => {
            record(&Err(error), None);
            return;
        }
    };
    if !running.iter().any(|name| name == &target.distro) {
        return;
    }
    let network = current_wsl_network();
    let fingerprint = source_fingerprint(windows_home, &target.distro, &network);
    let unchanged = runtime()
        .lock()
        .map(|state| state.fingerprint.as_deref() == Some(fingerprint.as_str()))
        .unwrap_or(false);
    if unchanged {
        return;
    }
    let result = sync_codex_home_to_wsl(windows_home, &target, &network);
    record(&result, Some(fingerprint));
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
        "target": state.target.as_ref().map(|(_, target)| target),
        "last": state.last,
    })
}
