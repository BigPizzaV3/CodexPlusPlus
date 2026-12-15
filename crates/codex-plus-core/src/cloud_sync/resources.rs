//! 云端只携带经校验重新生成的导入链接，不复制资源目录，也不执行导入。
use anyhow::{bail, ensure};

use super::SyncResource;
use crate::resource_import_link::{
    ResourceImportRequest, build_mcp_import_url, build_skill_import_url, parse_resource_import_url,
};
use crate::skills::{SkillEntry, SkillRepo};

fn simple_name(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && !value.contains("..")
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

// 仅允许程序名或常见包启动器的单个包名，避免把任意命令行、私有路径或参数密钥带入快照。
fn portable_command(command: &str, args: &[String]) -> bool {
    let package = match (command, args) {
        (_, []) => return simple_name(command),
        ("npx" | "uvx", [package]) => package,
        ("npx", [flag, package]) if flag == "-y" => package,
        _ => return false,
    };
    if let Some(scoped) = package.strip_prefix('@') {
        return command == "npx" && scoped.split_once('/')
            .is_some_and(|(scope, name)| simple_name(scope) && simple_name(name));
    }
    simple_name(package)
}

fn portable_url(raw: &str) -> bool {
    reqwest::Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
            && url.query().is_none() && url.fragment().is_none()
            && matches!(url.path(), "/" | "/mcp" | "/sse")
            && (raw == url.as_str() || raw == url.as_str().trim_end_matches('/'))
    })
}

/// 错误信息不拼接链接或解析错误，避免回显输入中的凭据。
pub fn checked_resource(link: &str) -> anyhow::Result<SyncResource> {
    ensure!(link.len() <= 128 * 1024, "单条资源链接不能超过 128 KiB");
    if let Some(id) = link.strip_prefix("https://chatgpt.com/c/") {
        ensure!((8..=128).contains(&id.len()) && id.as_bytes()[0].is_ascii_alphanumeric()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "ChatGPT 会话地址无效");
        return Ok(SyncResource { label: format!("ChatGPT · {id}"), link: link.to_owned() });
    }
    match parse_resource_import_url(link) {
        Ok(ResourceImportRequest::Skill(skill)) => {
            let canonical = build_skill_import_url(&skill.owner, &skill.name, &skill.branch,
                skill.subdir.as_deref(), skill.skill_id.as_deref());
            let label = match skill.skill_id {
                Some(id) => format!("Skill · {id} · {}@{}", skill.repo, skill.branch),
                None => format!("Skill · {}@{}", skill.repo, skill.branch),
            };
            Ok(SyncResource { label, link: canonical })
        }
        Ok(ResourceImportRequest::Mcp(mcp)) => {
            let [item] = mcp.items.as_slice() else { bail!("请逐个添加 MCP 服务") };
            let form = crate::mcp_config::parse_mcp_toml_body(&item.toml_body)
                .map_err(|_| anyhow::anyhow!("MCP 配置无效"))?;
            let portable = if form.url.is_empty() {
                portable_command(&form.command, &form.args)
            } else {
                portable_url(&form.url)
            };
            ensure!(simple_name(&item.id) && item.warnings.is_empty() && form.env.is_empty()
                && form.http_headers.is_empty() && form.bearer_token.is_empty()
                && form.extra_toml.is_empty() && form.cwd.is_empty()
                && portable,
                "仅支持无凭据的 MCP 服务。请移除环境变量、请求头、本机路径和自定义参数，或使用标准 HTTPS 端点。");
            // 不把原始查询串、片段、未识别的 JSON 字段或无效参数带到另一台设备。
            let agents: &[String] = if mcp.target_agents == ["codex"] { &[] } else { &mcp.target_agents };
            let canonical = build_mcp_import_url(&item.id, &item.toml_body, agents)
                .map_err(|_| anyhow::anyhow!("无法生成 MCP 同步链接"))?;
            Ok(SyncResource { label: format!("MCP · {}", item.id), link: canonical })
        }
        _ => bail!("请添加 Skill、MCP 导入链接或 ChatGPT 会话地址"),
    }
}

/// 只发布完整的待确认请求。硬链接创建不会替换同时到达的请求，也不会跟随目标软链。
pub fn stage_resource_preview_at(path: &std::path::Path, link: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let resource = checked_resource(link)?;
    let request = parse_resource_import_url(&resource.link)
        .map_err(|_| anyhow::anyhow!("仅支持预览 Skill 和 MCP 导入链接"))?;
    let mut bytes = serde_json::to_vec_pretty(&request)?;
    bytes.push(b'\n');
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_file_name(format!(".resource-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    let result = (|| -> anyhow::Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        match std::fs::hard_link(&temp, path) {
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("请先处理待确认的导入请求。")
            }
            other => other?,
        }
        Ok(())
    })();
    // 只清理由本次 create_new 创建的临时目录项，保留已发布请求。
    let _ = std::fs::remove_file(temp);
    result
}

pub fn resource_label(link: &str) -> anyhow::Result<String> {
    Ok(checked_resource(link)?.label)
}

pub(super) fn resources_from_links(links: &[String]) -> anyhow::Result<Vec<SyncResource>> {
    ensure!(links.len() <= 100 && links.iter().map(String::len).sum::<usize>() <= 2 * 1024 * 1024,
        "每次最多同步 100 个资源链接，合计不能超过 2 MiB");
    let resources = links.iter().map(|link| checked_resource(link)).collect::<anyhow::Result<Vec<_>>>()?;
    ensure!(resources.iter().map(|item| item.link.len()).sum::<usize>() <= 2 * 1024 * 1024,
        "规范化后的资源链接合计不能超过 2 MiB");
    Ok(resources)
}

// 旧快照可含带凭据的 MCP，隔离不支持的链接，仍允许用户恢复其他配置。
// 超过上限的快照整体拒绝，避免对任意数量的链接逐个解析。
pub(super) fn incoming_resources(links: &[String]) -> anyhow::Result<Vec<SyncResource>> {
    ensure!(links.len() <= 100 && links.iter().map(String::len).sum::<usize>() <= 2 * 1024 * 1024,
        "云端资源链接超过数量或大小限制");
    let resources: Vec<_> = links.iter().filter_map(|link| checked_resource(link).ok()).collect();
    ensure!(resources.iter().map(|item| item.link.len()).sum::<usize>() <= 2 * 1024 * 1024,
        "规范化后的资源链接合计不能超过 2 MiB");
    Ok(resources)
}

/// 只把来源明确的已安装仓库 Skill 转为候选项。不传递路径、清单正文或本地修改。
pub fn skill_candidates(entries: &[SkillEntry], repos: &[SkillRepo]) -> Vec<SyncResource> {
    let mut counts = std::collections::HashMap::new();
    for entry in entries {
        *counts.entry(entry.id.to_ascii_lowercase()).or_insert(0usize) += 1;
    }
    entries.iter().filter(|entry| {
        entry.installed && !entry.bundled && entry.conflict.is_none() && entry.conflict_kind.is_none()
            && counts[&entry.id.to_ascii_lowercase()] == 1 && simple_name(&entry.id)
    }).filter_map(|entry| {
        let repo = repos.iter().find(|repo| repo.enabled && repo.key() == entry.repo_key)?;
        let link = build_skill_import_url(&repo.owner, &repo.name, &repo.branch,
            Some(&repo.subdir), Some(&entry.id));
        let resource = checked_resource(&link).ok()?;
        (resource.link == link).then_some(resource)
    }).collect()
}
