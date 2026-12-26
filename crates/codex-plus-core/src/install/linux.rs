use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use super::application_source;
use super::{APP_NAME, InstallOptions, default_install_root};

fn escape_desktop_exec_path(raw: &str) -> anyhow::Result<String> {
    if raw.contains('\r') || raw.contains('\n') || raw.contains('\0') {
        anyhow::bail!("桌面入口 Exec 路径不能包含换行符或空字符");
    }
    // 按 Freedesktop Desktop Entry 规范：整体用双引号包裹，对 \、"、`、$ 进行转义
    // （同时遵循字符串级反斜杠转义规则），并将字面 % 转义为 %%。
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str(r"\\\\"),
            '"' => escaped.push_str(r#"\\""#),
            '`' => escaped.push_str(r"\\`"),
            '$' => escaped.push_str(r"\\$"),
            '%' => escaped.push_str("%%"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    Ok(escaped)
}

fn try_build_desktop_entry_content(exec_path: &Path) -> anyhow::Result<String> {
    let exec_str = escape_desktop_exec_path(&exec_path.to_string_lossy())?;
    Ok(format!(
        "[Desktop Entry]\n\
         Name={name}\n\
         Comment=Configure and launch the official Codex desktop app\n\
         Exec={exec_str} %u\n\
         Icon=codex-plus-plus\n\
         Type=Application\n\
         Categories=Development;Utility;\n\
         Terminal=false\n\
         StartupNotify=true\n\
         StartupWMClass=codex-plus-plus\n\
         MimeType=x-scheme-handler/codexplusplus;x-scheme-handler/dreamskin;\n",
        name = APP_NAME,
        exec_str = exec_str
    ))
}

pub fn build_desktop_entry_content(exec_path: &Path) -> String {
    let raw = exec_path.to_string_lossy();
    let sanitized: String = raw
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    let exec_str = escape_desktop_exec_path(&sanitized).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "[Desktop Entry]\n\
         Name={name}\n\
         Comment=Configure and launch the official Codex desktop app\n\
         Exec={exec_str} %u\n\
         Icon=codex-plus-plus\n\
         Type=Application\n\
         Categories=Development;Utility;\n\
         Terminal=false\n\
         StartupNotify=true\n\
         StartupWMClass=codex-plus-plus\n\
         MimeType=x-scheme-handler/codexplusplus;x-scheme-handler/dreamskin;\n",
        name = APP_NAME,
        exec_str = exec_str
    )
}

fn desktop_root(options: &InstallOptions) -> anyhow::Result<Option<PathBuf>> {
    let root = options.install_root.clone().or_else(default_install_root);
    if root.as_ref().is_some_and(|path| !path.is_absolute()) {
        anyhow::bail!("桌面入口目录必须是绝对路径");
    }
    Ok(root)
}

#[cfg(target_os = "linux")]
fn menu_dir() -> anyhow::Result<PathBuf> {
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("applications"))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| anyhow::anyhow!("无法确定用户应用菜单目录"))
}

fn write_verified_entry(path: &Path, content: &str) -> anyhow::Result<()> {
    // 原子替换只要求父目录可写，必须先尊重入口文件本身的只读设置。
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.permissions().readonly() => {
            anyhow::bail!("入口只读或不是普通文件，已保留原入口");
        }
        Ok(_) => {
            fs::OpenOptions::new().write(true).open(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    crate::settings::atomic_write(path, content.as_bytes())?;
    if fs::read(path)? != content.as_bytes() {
        anyhow::bail!("写入后校验入口内容失败");
    }
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn install_entries(
    desktop: Option<&Path>,
    app_dir: &Path,
    launcher: &Path,
    activate: impl FnOnce(&Path),
) -> anyhow::Result<()> {
    if !launcher.is_absolute() {
        anyhow::bail!("桌面入口的启动程序必须是绝对路径");
    }
    let content = try_build_desktop_entry_content(launcher)?;
    let shortcut = desktop.map(|root| root.join(format!("{APP_NAME}.desktop")));
    if let Some(path) = &shortcut {
        write_verified_entry(path, &content)
            .map_err(|error| anyhow::anyhow!("写入桌面入口 {} 失败：{error:#}", path.display()))?;
    }
    let entry = app_dir.join("codex-plus-plus.desktop");
    if let Err(error) = write_verified_entry(&entry, &content) {
        let saved = shortcut
            .map(|path| format!("桌面入口已写入 {}。", path.display()))
            .unwrap_or_default();
        anyhow::bail!(
            "{saved}写入应用菜单入口 {} 失败：{error:#}。未刷新协议关联。",
            entry.display()
        );
    }
    activate(app_dir);
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_shortcuts(options: &InstallOptions) -> anyhow::Result<()> {
    install_entries(
        desktop_root(options)?.as_deref(),
        &menu_dir()?,
        &application_source(options),
        |app_dir| {
            let _ = std::process::Command::new("update-desktop-database")
                .arg(app_dir)
                .status();
            for scheme in [
                "x-scheme-handler/codexplusplus",
                "x-scheme-handler/dreamskin",
            ] {
                let _ = std::process::Command::new("xdg-mime")
                    .args(["default", "codex-plus-plus.desktop", scheme])
                    .status();
            }
        },
    )
}

#[cfg(target_os = "linux")]
pub fn uninstall_shortcuts(options: &InstallOptions) -> anyhow::Result<()> {
    let app_dir = menu_dir()?;
    if let Some(root) = desktop_root(options)? {
        for name in [
            format!("{APP_NAME}.desktop"),
            "codex-plus-plus.desktop".to_string(),
        ] {
            let path = root.join(name);
            if path.is_file() {
                fs::remove_file(path)?;
            }
        }
    }

    let app_entry = app_dir.join("codex-plus-plus.desktop");
    if app_entry.is_file() {
        fs::remove_file(&app_entry)?;
        let _ = std::process::Command::new("update-desktop-database")
            .arg(app_dir)
            .status();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::{ShortcutState, xdg_desktop_root, xdg_entrypoint_candidates};

    #[test]
    fn disabled_desktop_still_detects_system_and_repairs_user_menu() {
        let temp = tempfile::tempdir().unwrap();
        let system = temp.path().join("usr/share");
        let data = temp.path().join("local/share");
        let package = system.join("applications/codex-plus-plus.desktop");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        fs::write(&package, b"installed").unwrap();
        let home = temp.path().join("home");
        let desktop = home.join("Desktop");
        assert_eq!(
            xdg_desktop_root(Some(desktop.clone()), Some(&home)),
            Some(desktop)
        );
        for disabled in [None, Some(home.clone()), Some(".".into())] {
            let desktop = xdg_desktop_root(disabled, Some(&home));
            assert!(desktop.is_none());
            let entries = xdg_entrypoint_candidates(desktop.as_deref(), None, &system);
            assert_eq!(entries, vec![package.clone()]);
        }
        let inspect = || {
            ShortcutState::from_candidates(xdg_entrypoint_candidates(None, Some(&data), &system))
        };
        assert_eq!(inspect().path.as_deref(), package.to_str());
        let app_dir = data.join("applications");
        let launcher = temp.path().join("new/codex-plus-plus");
        let menu = app_dir.join("codex-plus-plus.desktop");
        let mut activated = false;
        install_entries(None, &app_dir, &launcher, |dir| {
            assert_eq!(dir, app_dir);
            assert_eq!(
                fs::read_to_string(&menu).unwrap(),
                build_desktop_entry_content(&launcher)
            );
            activated = true;
        })
        .unwrap();
        assert!(activated);
        assert_eq!(inspect().path.as_deref(), menu.to_str());
        assert_eq!(fs::read(package).unwrap(), b"installed");
        assert!(
            desktop_root(&InstallOptions {
                install_root: Some(".".into()),
                ..InstallOptions::default()
            })
            .is_err()
        );
    }

    #[test]
    fn readonly_menu_keeps_old_exec_and_does_not_register_it() {
        let temp = tempfile::tempdir().unwrap();
        let desktop = temp.path().join("Desktop");
        let app_dir = temp.path().join("applications");
        let launcher = temp.path().join("new/codex-plus-plus");
        let menu = app_dir.join("codex-plus-plus.desktop");
        fs::create_dir(&app_dir).unwrap();
        fs::write(&menu, b"Exec=/old/codex-plus-plus %u").unwrap();
        fs::set_permissions(&menu, fs::Permissions::from_mode(0o444)).unwrap();
        let error = install_entries(Some(&desktop), &app_dir, &launcher, |_| {
            panic!("不能把写入失败的旧入口注册为默认入口");
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains(menu.to_str().unwrap()));
        assert!(error.contains(desktop.to_str().unwrap()));
        assert_eq!(fs::read(&menu).unwrap(), b"Exec=/old/codex-plus-plus %u");
        assert_eq!(
            fs::metadata(&menu).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            fs::read_to_string(desktop.join("Codex++.desktop")).unwrap(),
            build_desktop_entry_content(&launcher),
        );
    }
}
