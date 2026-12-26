//! 复用 claude-local 的清单、导入校验和配置规则。共享状态只在持锁且完整读到旧值后写回，
//! 目录替换、首次启用和卸载清理使用同一个可回滚事务。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use claude_local::extensions::{
    CODEXPP_MANIFEST_FILE, config, parse_codexpp_manifest, parse_manifest,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::{CodexPlusHost, EXTENSION_STAGING, Host, PageExtensionImported, PageExtensionInfo};
use crate::user_scripts::package::{PackageTransaction, entry_exists, lock_file};

#[derive(Default, Deserialize, Serialize)]
struct Switches {
    enabled: BTreeSet<String>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

struct StateFile<T> {
    path: PathBuf,
    before: Option<Vec<u8>>,
    data: T,
}

fn read_state(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => ensure!(meta.is_file(), "扩展状态文件异常：{}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("无法检查 {}", path.display())),
    }
    Ok(Some(
        fs::read(path).with_context(|| format!("无法读取 {}", path.display()))?,
    ))
}

impl<T: Default + DeserializeOwned + Serialize> StateFile<T> {
    fn load(path: PathBuf) -> Result<Self> {
        let before = read_state(&path)?;
        let data = match &before {
            Some(bytes) => serde_json::from_slice(bytes).map_err(|_| {
                anyhow::anyhow!("扩展状态文件损坏，请检查并恢复 {}", path.display())
            })?,
            None => T::default(),
        };
        Ok(Self { path, before, data })
    }

    fn save(&self, transaction: &mut PackageTransaction) -> Result<()> {
        ensure!(
            read_state(&self.path)? == self.before,
            "扩展状态在操作期间已变化，请刷新后重试"
        );
        transaction.write_json(&self.path, &self.data)
    }
}

fn extension_root() -> Result<PathBuf> {
    super::ensure_host();
    let root = CodexPlusHost.state_dir().join("claude-local");
    for dir in [&root, &root.join("extensions")] {
        if !entry_exists(dir)? {
            claude_local::private_dir(dir)?;
        }
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "扩展目录异常：{}",
            dir.display()
        );
    }
    Ok(root)
}

/// 写入前直接核对当前目录的身份。入口等其他字段损坏时仍能从市场修复，
/// 但不能把读取失败或版本未知当作未安装。
fn installed_version(dir: &Path, id: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Identity {
        id: String,
        version: String,
    }
    let raw = match read_state(&dir.join(CODEXPP_MANIFEST_FILE))? {
        Some(raw) => raw,
        None => read_state(&dir.join("manifest.json"))?.context("缺少扩展清单")?,
    };
    let current: Identity = serde_json::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("无法确认当前扩展版本，请核对本地清单后重试"))?;
    ensure!(current.id == id, "已安装扩展的 ID 与目录名不一致");
    Ok(current.version)
}

/// 在最终位置复核清单和入口文件，失败时旧目录仍在事务中。
fn verify_package(target: &Path, imported: &PageExtensionImported) -> Result<()> {
    let expected = &imported.manifest;
    let id = Some(expected.id.as_str());
    let backend = if imported.format == "codexpp" {
        let manifest = parse_codexpp_manifest(&fs::read(target.join(CODEXPP_MANIFEST_FILE))?, id)?;
        let page = manifest.page.context("拓展包缺少 Claude 页面部分")?;
        ensure!(
            manifest.version == expected.version
                && page.scripts == expected.scripts
                && page.styles == expected.styles
                && manifest.backend.is_some() == imported.backend,
            "安装期间拓展包清单已变化"
        );
        manifest.backend
    } else {
        let manifest = parse_manifest(&fs::read(target.join("manifest.json"))?, id)?;
        ensure!(
            manifest == *expected && !entry_exists(&target.join(CODEXPP_MANIFEST_FILE))?,
            "安装期间扩展清单已变化"
        );
        None
    };
    for file in expected
        .scripts
        .iter()
        .chain(&expected.styles)
        .chain(&backend)
    {
        ensure!(
            fs::symlink_metadata(target.join(file))?.is_file(),
            "扩展入口 {file} 无效"
        );
    }
    Ok(())
}

struct Installed {
    _lock: fs::File,
    user: PathBuf,
    switches: StateFile<Switches>,
    configs: StateFile<BTreeMap<String, Map<String, Value>>>,
    list: Vec<PageExtensionInfo>,
}

impl Installed {
    fn open() -> Result<Self> {
        let root = extension_root()?;
        let user = root.join("extensions");
        let lock = lock_file(&user.join(".codex-plus.lock"))?;
        let switches = StateFile::load(root.join("extensions.json"))?;
        let configs = StateFile::load(root.join("extension-configs.json"))?;
        // 上游列表会跳过读取失败的目录。管理器需要区分“确实未安装”和“清单未知”。
        let list = super::page_extensions();
        for entry in fs::read_dir(&user)? {
            let entry = entry?;
            let name = entry.file_name();
            let id = name.to_string_lossy();
            if !id.starts_with('.') && entry.file_type()?.is_dir() {
                ensure!(
                    list.iter().any(|item| item.id == id),
                    "无法核对扩展「{id}」的安装状态"
                );
            }
        }
        Ok(Self {
            _lock: lock,
            user,
            switches,
            configs,
            list,
        })
    }

    fn find(&self, id: &str) -> Result<&PageExtensionInfo> {
        // 损坏的包可能有不合规的目录名，也允许通过清单中的单个目录名卸载。
        ensure!(
            Path::new(id).file_name() == Some(std::ffi::OsStr::new(id)),
            "扩展标识无效"
        );
        self.list
            .iter()
            .find(|item| item.id == id)
            .context("找不到这个扩展")
    }

    fn remove(mut self, id: &str) -> Result<String> {
        let item = self.find(id)?;
        ensure!(!item.builtin, "内置扩展不能删除，不用的话关掉即可");
        let name = item.name.clone();
        let target = self.user.join(id);
        let previous = self.user.join(format!(".remove-{}", uuid::Uuid::new_v4()));
        PackageTransaction::run(|tx| {
            tx.rename(&target, &previous)?;
            if self.switches.data.enabled.remove(id) {
                self.switches.save(tx)?;
            }
            if self.configs.data.remove(id).is_some() {
                self.configs.save(tx)?;
            }
            Ok(())
        })?;
        let _ = fs::remove_dir_all(previous);
        super::refresh_page_plan();
        Ok(name)
    }

    fn publish(
        mut self,
        candidate: &Path,
        mut imported: PageExtensionImported,
        market: Option<&crate::claude_page_market::MarketEntry>,
        confirmed: Option<&PageExtensionDowngrade>,
    ) -> Result<PageExtensionImported> {
        let manifest = &imported.manifest;
        let target = self.user.join(&manifest.id);
        if let Some(entry) = market {
            ensure!(
                manifest.id == entry.id
                    && manifest.version == entry.version
                    && imported.format == "manifest",
                "待安装的扩展与市场条目不一致"
            );
        }
        // 用持锁后的实际安装目录判定是否更新，忽略暂存导入器的目录状态。
        imported.replaced = if entry_exists(&target)? {
            let current = self.find(&manifest.id)?;
            ensure!(
                !current.builtin && fs::symlink_metadata(&target)?.is_dir(),
                "无法替换这个扩展目录"
            );
            let previous_version = if market.is_some() {
                let version = installed_version(&target, &manifest.id)?;
                let ordering = crate::update::compare_version_tags(&manifest.version, &version)
                    .context("无法确认当前扩展版本，请核对本地清单后重试")?;
                if ordering.is_lt() {
                    let downgrade = PageExtensionDowngrade {
                        id: manifest.id.clone(),
                        from: version.clone(),
                        to: manifest.version.clone(),
                    };
                    if confirmed != Some(&downgrade) {
                        return Err(downgrade.into());
                    }
                }
                version
            } else {
                current.version.clone()
            };
            Some(previous_version)
        } else {
            None
        };
        // 旧包放在候选目录外；即使回滚也遇到文件系统错误，清理候选时仍保留原包。
        let previous = self
            .user
            .join(format!(".previous-{}", uuid::Uuid::new_v4()));
        PackageTransaction::run(|tx| {
            if imported.replaced.is_some() {
                tx.rename(&target, &previous)?;
            } else {
                // 首装先提交默认开关。没有可运行的包时此开关不生效，
                // 开关写失败就不会留下“下次被当成更新”的半成品。
                self.switches.data.enabled.insert(manifest.id.clone());
                self.switches.save(tx)?;
            }
            tx.rename(candidate, &target)?;
            verify_package(&target, &imported)
        })?;
        if imported.replaced.is_some() {
            let _ = fs::remove_dir_all(previous);
        }
        super::refresh_page_plan();
        Ok(imported)
    }
}

pub fn try_page_extensions() -> Result<Vec<PageExtensionInfo>> {
    Ok(Installed::open()?.list)
}

pub fn set_page_extension_enabled(id: &str, enabled: bool) -> Result<Vec<PageExtensionInfo>> {
    let mut installed = Installed::open()?;
    let item = installed.find(id)?;
    if enabled {
        if let Some(error) = &item.error {
            anyhow::bail!("「{}」的清单有问题，不能启用：{error}", item.name);
        }
        installed.switches.data.enabled.insert(id.to_string());
    } else {
        installed.switches.data.enabled.remove(id);
    }
    PackageTransaction::run(|tx| installed.switches.save(tx))?;
    Ok(super::page_extensions())
}

pub fn set_page_extension_config(
    id: &str,
    values: &Map<String, Value>,
) -> Result<Vec<PageExtensionInfo>> {
    let mut installed = Installed::open()?;
    let item = installed.find(id)?;
    ensure!(
        item.format == "codexpp" && item.error.is_none(),
        "这个扩展没有可用的配置清单"
    );
    let schema = &item.config_schema;
    let merged = config::merge_config_values(schema, installed.configs.data.get(id), values);
    config::validate_config_values(schema, &merged)?;
    installed.configs.data.insert(id.to_string(), merged);
    PackageTransaction::run(|tx| installed.configs.save(tx))?;
    Ok(super::page_extensions())
}

pub fn remove_page_extension(id: &str) -> Result<String> {
    Installed::open()?.remove(id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("「{id}」已安装 {from}，确认降级到 {to}？")]
pub struct PageExtensionDowngrade {
    id: String,
    from: String,
    to: String,
}

pub fn import_page_extension(source: &Path) -> Result<PageExtensionImported> {
    install_package(source, None, None)
}

pub(crate) fn install_market_package(
    source: &Path,
    entry: &crate::claude_page_market::MarketEntry,
    confirmed: Option<&PageExtensionDowngrade>,
) -> Result<PageExtensionImported> {
    install_package(source, Some(entry), confirmed)
}

fn install_package(
    source: &Path,
    market: Option<&crate::claude_page_market::MarketEntry>,
    confirmed: Option<&PageExtensionDowngrade>,
) -> Result<PageExtensionImported> {
    let staging = extension_root()?
        .join("extensions")
        .join(format!(".install-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&staging)?;
    let result = (|| {
        // 在独立目录调用原导入器，继续使用上游的 ZIP、清单、内置 ID、文件路径和大小校验。
        let imported = EXTENSION_STAGING
            .sync_scope(staging.clone(), || claude_local::extensions::import(source))?;
        let candidate = staging
            .join("claude-local/extensions")
            .join(&imported.manifest.id);
        Installed::open()?.publish(&candidate, imported, market, confirmed)
    })();
    let _ = fs::remove_dir_all(&staging);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_page_market::MarketEntry;
    use serde_json::json;

    fn isolated(test: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        super::super::ensure_host();
        let dir = tempfile::tempdir()?;
        EXTENSION_STAGING.sync_scope(dir.path().to_owned(), || {
            test(&dir.path().join("claude-local"))
        })
    }

    fn package(root: &Path, id: &str, version: &str, configurable: bool) -> Result<PathBuf> {
        let path = root.join("input").join(id);
        fs::create_dir_all(&path)?;
        let mut manifest = json!({ "id": id, "name": id, "version": version });
        let file = if configurable {
            manifest["config"] = json!({ "word": { "type": "string", "default": "none" } });
            manifest["claudeDesktop"] = json!({ "renderer": "main.js" });
            "codexpp.json"
        } else {
            manifest["scripts"] = json!(["main.js"]);
            "manifest.json"
        };
        fs::write(path.join(file), manifest.to_string())?;
        fs::write(path.join("main.js"), format!("// {version}"))?;
        Ok(path)
    }

    fn configure(root: &Path, id: &str) -> Result<()> {
        let source = package(root, id, "1.0.0", true)?;
        import_page_extension(&source.join("codexpp.json"))?;
        set_page_extension_config(id, json!({ "word": "kept" }).as_object().unwrap())?;
        Ok(())
    }

    #[test]
    fn state_read_errors_and_malformed_json_do_not_erase_other_extensions() -> Result<()> {
        isolated(|root| {
            configure(root, "sample")?;
            configure(root, "other")?;
            let configs = root.join("extension-configs.json");
            let switches = root.join("extensions.json");
            for file in [&configs, &switches] {
                let original = fs::read(file)?;
                for invalid in [b"{".as_slice(), b"null", br#"{"enabled":false}"#] {
                    fs::write(file, invalid)?;
                    assert!(try_page_extensions().is_err());
                    assert!(set_page_extension_enabled("sample", false).is_err());
                    assert!(set_page_extension_config("sample", &Map::new()).is_err());
                    assert_eq!(fs::read(file)?, invalid);
                }
                fs::remove_file(file)?;
                fs::create_dir(file)?;
                assert!(set_page_extension_enabled("sample", false).is_err());
                assert!(set_page_extension_config("sample", &Map::new()).is_err());
                fs::remove_dir(file)?;
                fs::write(file, original)?;
            }
            set_page_extension_enabled("sample", false)?;
            set_page_extension_config("sample", json!({ "word": "changed" }).as_object().unwrap())?;
            let values: Value = serde_json::from_slice(&fs::read(configs)?)?;
            assert_eq!(values["sample"]["word"], "changed");
            assert_eq!(values["other"]["word"], "kept");
            let flags: Value = serde_json::from_slice(&fs::read(switches)?)?;
            assert_eq!(flags["enabled"], json!(["other"]));
            Ok(())
        })
    }

    #[test]
    fn update_rename_failure_restores_the_old_package_and_retry_keeps_a_disabled_switch()
    -> Result<()> {
        isolated(|root| {
            let source = package(root, "sample", "1.0.0", false)?;
            import_page_extension(&source)?;
            set_page_extension_enabled("sample", false)?;
            let update = package(root, "sample", "2.0.0", false)?;
            let candidate = root.join("candidate");
            let imported = EXTENSION_STAGING.sync_scope(candidate.clone(), || {
                claude_local::extensions::import(&update)
            })?;
            // 已校验的候选目录在最终改名时不可用。
            assert!(
                Installed::open()?
                    .publish(&candidate.join("missing"), imported, None, None)
                    .is_err()
            );
            let script = root.join("extensions/sample/main.js");
            assert_eq!(fs::read_to_string(&script)?, "// 1.0.0");
            let imported = EXTENSION_STAGING.sync_scope(candidate.clone(), || {
                claude_local::extensions::import(&update)
            })?;
            let path = candidate.join("claude-local/extensions/sample");
            fs::remove_file(path.join("main.js"))?;
            assert!(
                Installed::open()?
                    .publish(&path, imported, None, None)
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&script)?, "// 1.0.0");
            assert_eq!(
                import_page_extension(&update)?.replaced.as_deref(),
                Some("1.0.0")
            );
            assert_eq!(fs::read_to_string(script)?, "// 2.0.0");
            assert!(!Installed::open()?.find("sample")?.enabled);
            Ok(())
        })
    }

    #[test]
    fn zip_import_uses_the_upstream_package_rules_and_enables_once() -> Result<()> {
        use std::io::Write;
        isolated(|root| {
            fs::create_dir_all(root)?;
            let path = root.join("sample.zip");
            let mut archive = zip::ZipWriter::new(fs::File::create(&path)?);
            let options = zip::write::SimpleFileOptions::default();
            archive.start_file("sample/manifest.json", options)?;
            archive.write_all(
                br#"{"id":"sample","version":"1.0.0","name":"Sample","scripts":["page.js"]}"#,
            )?;
            archive.start_file("sample/page.js", options)?;
            archive.write_all(b"// test")?;
            archive.finish()?;
            let imported = import_page_extension(&path)?;
            assert!(imported.replaced.is_none());
            assert!(Installed::open()?.find("sample")?.enabled);
            set_page_extension_enabled("sample", false)?;
            assert_eq!(
                import_page_extension(&path)?.replaced.as_deref(),
                Some("1.0.0")
            );
            assert!(!Installed::open()?.find("sample")?.enabled);
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn read_only_state_directory_keeps_the_uninstall_entry_and_the_next_import_is_new() -> Result<()>
    {
        use std::os::unix::fs::PermissionsExt;
        isolated(|root| {
            configure(root, "other")?;
            let source = package(root, "sample", "1.0.0", false)?;
            let flags = fs::read(root.join("extensions.json"))?;
            let configs = fs::read(root.join("extension-configs.json"))?;
            let permissions = fs::metadata(root)?.permissions();
            fs::set_permissions(root, fs::Permissions::from_mode(0o500))?;
            // 只有承载状态文件的父目录只读，包目录自身仍可以改名和删除。
            let probe = root.join(".permission-probe");
            if fs::write(&probe, []).is_ok() {
                fs::set_permissions(root, permissions)?;
                fs::remove_file(probe)?;
                return Ok(());
            }
            let install = import_page_extension(&source);
            let remove = remove_page_extension("other");
            fs::set_permissions(root, permissions)?;
            assert!(install.is_err());
            assert!(remove.is_err());
            assert!(!root.join("extensions/sample").exists());
            assert!(root.join("extensions/other/main.js").is_file());
            assert_eq!(fs::read(root.join("extensions.json"))?, flags);
            assert_eq!(fs::read(root.join("extension-configs.json"))?, configs);
            assert!(import_page_extension(&source)?.replaced.is_none());
            assert!(Installed::open()?.find("sample")?.enabled);
            remove_page_extension("other")?;
            assert!(!root.join("extensions/other").exists());
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_shared_state_is_never_treated_as_an_empty_map() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        isolated(|root| {
            configure(root, "sample")?;
            configure(root, "other")?;
            for file in ["extension-configs.json", "extensions.json"] {
                let path = root.join(file);
                let original = fs::read(&path)?;
                let permissions = fs::metadata(&path)?.permissions();
                fs::set_permissions(&path, fs::Permissions::from_mode(0))?;
                if fs::read(&path).is_err() {
                    assert!(set_page_extension_enabled("sample", false).is_err());
                    assert!(set_page_extension_config("sample", &Map::new()).is_err());
                    assert!(remove_page_extension("sample").is_err());
                }
                fs::set_permissions(&path, permissions)?;
                assert_eq!(fs::read(path)?, original);
            }
            Ok(())
        })
    }

    #[test]
    fn failed_removal_restores_package_and_switch_before_retry() -> Result<()> {
        isolated(|root| {
            configure(root, "sample")?;
            configure(root, "other")?;
            let configs = root.join("extension-configs.json");
            let original = fs::read(&configs)?;
            let switches = root.join("extensions.json");
            let flags = fs::read(&switches)?;
            let installed = Installed::open()?;
            // 在停用已写入、清理配置时发生冲突。
            fs::write(&configs, "{}")?;
            assert!(installed.remove("sample").is_err());
            assert!(root.join("extensions/sample/main.js").is_file());
            assert_eq!(fs::read(switches)?, flags);
            assert_eq!(fs::read(&configs)?, b"{}");
            fs::write(&configs, original)?;
            assert!(Installed::open()?.find("sample")?.enabled);
            remove_page_extension("sample")?;
            assert!(!root.join("extensions/sample").exists());
            let saved: Value = serde_json::from_slice(&fs::read(configs)?)?;
            assert!(saved.get("sample").is_none());
            assert_eq!(saved["other"]["word"], "kept");
            Ok(())
        })
    }

    #[test]
    fn failed_first_activation_rolls_back_the_import_and_retry_enables_it() -> Result<()> {
        isolated(|root| {
            let source = package(root, "sample", "1.0.0", false)?;
            let candidate = root.join("candidate");
            let imported = EXTENSION_STAGING.sync_scope(candidate.clone(), || {
                claude_local::extensions::import(&source)
            })?;
            let installed = Installed::open()?;
            let switches = root.join("extensions.json");
            fs::create_dir(&switches)?;
            let path = candidate.join("claude-local/extensions/sample");
            assert!(installed.publish(&path, imported, None, None).is_err());
            assert!(!root.join("extensions/sample").exists());
            fs::remove_dir(&switches)?;
            // 开关成功落盘后候选包发布失败，也必须一起撤回开关。
            let imported = EXTENSION_STAGING.sync_scope(candidate.clone(), || {
                claude_local::extensions::import(&source)
            })?;
            fs::remove_file(path.join("main.js"))?;
            assert!(
                Installed::open()?
                    .publish(&path, imported, None, None)
                    .is_err()
            );
            assert!(!switches.exists());
            assert!(!root.join("extensions/sample").exists());
            assert!(import_page_extension(&source)?.replaced.is_none());
            assert!(Installed::open()?.find("sample")?.enabled);
            Ok(())
        })
    }

    #[test]
    fn market_rechecks_versions_and_only_accepts_a_matching_downgrade_confirmation() -> Result<()> {
        isolated(|root| {
            let source = package(root, "sample", "1.0.0-beta.9", false)?;
            import_page_extension(&source)?;
            let mut entry: MarketEntry = serde_json::from_value(json!({
                "id": "sample", "name": "sample", "version": "1.0.0-beta.10",
                "source": "official", "repo": "sample/example", "commit": "a".repeat(40), "url": ""
            }))?;
            package(root, "sample", &entry.version, false)?;
            install_market_package(&source, &entry, None)?;
            entry.version = "1.0.0-beta.9".into();
            package(root, "sample", &entry.version, false)?;
            let error = install_market_package(&source, &entry, None).err().unwrap();
            let confirm = error.downcast_ref::<PageExtensionDowngrade>().unwrap();
            assert_eq!(confirm.from, "1.0.0-beta.10");
            assert_eq!(Installed::open()?.find("sample")?.version, confirm.from);
            let stale = PageExtensionDowngrade {
                from: "2.0.0".into(),
                ..confirm.clone()
            };
            assert!(install_market_package(&source, &entry, Some(&stale)).is_err());
            let installed = root.join("extensions/sample/manifest.json");
            fs::write(&installed, b"{")?;
            assert!(install_market_package(&source, &entry, Some(confirm)).is_err());
            assert_eq!(fs::read(&installed)?, b"{");
            // 旧清单有其他字段损坏时仍然可以重装，但必须按实际版本重新确认。
            fs::write(&installed, br#"{"id":"sample","version":"3.0.0"}"#)?;
            let error = install_market_package(&source, &entry, Some(confirm))
                .err()
                .unwrap();
            let confirm = error.downcast_ref::<PageExtensionDowngrade>().unwrap();
            assert_eq!(confirm.from, "3.0.0");
            install_market_package(&source, &entry, Some(confirm))?;
            assert_eq!(Installed::open()?.find("sample")?.version, entry.version);
            Ok(())
        })
    }

    #[test]
    fn removal_accepts_a_listed_broken_directory_but_not_an_arbitrary_path() -> Result<()> {
        isolated(|root| {
            fs::create_dir_all(root.join("extensions/Broken_Name"))?;
            assert!(remove_page_extension("../extensions/Broken_Name").is_err());
            remove_page_extension("Broken_Name")?;
            assert!(!root.join("extensions/Broken_Name").exists());
            Ok(())
        })
    }
}
