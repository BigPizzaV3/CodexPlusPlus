//! 只读项目浏览。根目录只能由原生会话给出，拒绝符号链接、隐藏文件及常见凭据。
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, ensure};
use base64::Engine;
use serde_json::{Value, json};

use super::{service::RemoteService, uploads};

const TEXT_LIMIT: u64 = 256 * 1024;

fn visible(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', ':']) && !name.chars().any(char::is_control)
        && !["auth.json", "config.toml", "credentials.json", "secrets.json", "id_rsa", "id_ed25519", "id_ecdsa", "key.properties", "local.properties"].contains(&lower.as_str())
        && ![".pem", ".p12", ".pfx", ".key", ".keystore", ".jks", ".env", ".mobileprovision"].iter().any(|suffix| lower.ends_with(suffix))
}

fn project_path(cwd: &Path, relative: &str) -> anyhow::Result<(PathBuf, PathBuf)> {
    ensure!(cwd.is_absolute() && relative.len() <= 2048, "项目路径无效");
    let root = cwd.canonicalize().context("找不到该会话的本地项目目录")?;
    ensure!(root.parent().is_some() && root != uploads::home_dir(), "不能浏览整个磁盘或用户主目录");
    // 会话 cwd 可由新建会话传入，不能把它本身当作任意系统目录的读取授权。
    ensure!(root.join(".git").exists(), "仅支持从已打开的 Git 项目根目录浏览文件");
    let mut path = root.clone();
    for part in Path::new(relative).components() {
        let Component::Normal(name) = part else { anyhow::bail!("仅允许项目相对路径") };
        ensure!(visible(name.to_str().context("文件名无效")?), "不支持预览此文件");
        path.push(name);
        ensure!(!std::fs::symlink_metadata(&path)?.is_symlink(), "不能浏览符号链接");
    }
    ensure!(path.canonicalize()?.starts_with(&root), "路径不在项目内");
    Ok((root, path))
}

impl RemoteService {
    pub(super) async fn folders(&self, requested: Option<&str>) -> anyhow::Result<Value> {
        let dir = uploads::folder_path(requested)?;
        let Some(page) = self.desktop_call("directories", json!({"path":dir})).await? else {
            return uploads::list_dirs(requested);
        };
        let entries = page["entries"].as_array().context("桌面未返回目录")?.iter().filter_map(|e| {
            let name = e["fileName"].as_str()?;
            if e["isDirectory"] != true || !visible(name) { return None; }
            let path = dir.join(name);
            Some(json!({"name":name,"path":path,"git":path.join(".git").exists()}))
        }).collect();
        Ok(uploads::folder_view(&dir, entries))
    }

    pub(super) async fn project_files(&self, id: &str, relative: &str, file: bool) -> anyhow::Result<Value> {
        let executor = self.executor(Some(id)).await?;
        let thread = executor.thread(id).await?;
        let cwd = Path::new(thread["cwd"].as_str().context("会话没有本地目录")?);
        let (root, path) = project_path(cwd, relative)?;
        if file {
            let meta = executor.call("fs/getMetadata", json!({"path":path})).await?;
            ensure!(meta["isFile"] == true && meta["isSymlink"] == false && meta["sizeBytes"].as_u64().is_some_and(|n| n <= TEXT_LIMIT),
                "只能预览不超过 256 KiB 的普通文本文件");
            let result = executor.call("fs/readFile", json!({"path":path})).await?;
            let raw = result["dataBase64"].as_str().context("文件读取失败")?;
            ensure!(raw.len() <= (TEXT_LIMIT as usize).div_ceil(3)*4, "预览内容过大");
            let content = base64::engine::general_purpose::STANDARD.decode(raw)?;
            ensure!(content.len() <= TEXT_LIMIT as usize && !content.contains(&0), "不支持预览二进制文件");
            let text = String::from_utf8(content).context("仅支持 UTF-8 文本")?;
            return Ok(json!({"path":relative,"text":text}));
        }
        let result = executor.call("fs/readDirectory", json!({"path":path})).await?;
        let mut entries: Vec<Value> = result["entries"].as_array().context("目录读取失败")?.iter().filter_map(|e| {
            let name = e["fileName"].as_str()?;
            if !visible(name) || !(e["isFile"] == true || e["isDirectory"] == true) { return None; }
            let child = path.join(name);
            if child.is_symlink() { return None; }
            let relative = child.strip_prefix(&root).ok()?.to_str()?.replace('\\', "/");
            Some(json!({"name":name,"path":relative,"isDirectory":e["isDirectory"]}))
        }).collect();
        entries.sort_by_key(|v| (v["isDirectory"] != true, v["name"].as_str().unwrap_or_default().to_lowercase()));
        let truncated = entries.len() > 1000;
        entries.truncate(1000);
        Ok(json!({"entries":entries,"truncated":truncated}))
    }
}
