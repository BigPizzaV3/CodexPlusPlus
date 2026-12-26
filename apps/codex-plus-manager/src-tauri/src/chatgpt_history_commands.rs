//! 仅管理器主窗口可用。路径由原生对话框取得，不接受前端传入的文件路径。
use codex_plus_core::chatgpt_history::{IndexRow, IndexTooLarge, encode_index, read_export_json, read_export_zip};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::Path;
use tauri_plugin_dialog::{DialogExt, FilePath};

fn extension(path: &Path, expected: &str) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn index_error(error: anyhow::Error, fallback: &str) -> String {
    if error.is::<IndexTooLarge>() { "index_too_large" } else { fallback }.into()
}

#[tauri::command]
pub async fn import_chatgpt_sidebar(window: tauri::WebviewWindow) -> Result<Vec<IndexRow>, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("forbidden".into());
    }
    codex_plus_core::chatgpt_history::read_desktop_sidebar().await.map_err(|_| "sidebar_unavailable".into())
}

#[tauri::command]
pub async fn import_chatgpt_export(window: tauri::WebviewWindow, zip: bool) -> Result<Option<Vec<IndexRow>>, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("forbidden".into());
    }
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<_> {
        if !zip {
            let Some(selected) = window.dialog().file().set_parent(&window)
                .add_filter("ChatGPT JSON", &["json"]).blocking_pick_files() else {
                return Ok(None);
            };
            let paths = selected.into_iter().map(|path| match path {
                FilePath::Path(path) if extension(&path, "json") => Ok(path),
                _ => anyhow::bail!("invalid path"),
            }).collect::<anyhow::Result<Vec<_>>>()?;
            return Ok(Some(read_export_json(&paths)?));
        }
        let selected = window.dialog().file().set_parent(&window)
            .add_filter("ChatGPT ZIP", &["zip"]).blocking_pick_file();
        let path = match selected {
            None => return Ok(None),
            Some(FilePath::Path(path)) => path,
            _ => anyhow::bail!("invalid path"),
        };
        anyhow::ensure!(extension(&path, "zip") && path.symlink_metadata()?.is_file(), "invalid file");
        let file = File::open(path)?;
        anyhow::ensure!(file.metadata()?.len() <= 512 * 1024 * 1024, "archive too large");
        Ok(Some(read_export_zip(BufReader::new(file))?))
    }).await.map_err(|_| "import_failed")?.map_err(|error| index_error(error, "import_failed"))
}

#[tauri::command]
pub async fn save_chatgpt_index(window: tauri::WebviewWindow, rows: Vec<IndexRow>) -> Result<bool, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("forbidden".into());
    }
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<_> {
        let bytes = encode_index(&rows)?;
        let selected = window.dialog().file().set_parent(&window)
            .add_filter("JSON", &["json"]).set_file_name("chatgpt-index.json").blocking_save_file();
        let path = match selected {
            None => return Ok(false),
            Some(FilePath::Path(path)) => path,
            _ => anyhow::bail!("invalid path"),
        };
        anyhow::ensure!(extension(&path, "json"), "invalid file type");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?.write_all(&bytes)?;
        Ok(true)
    }).await.map_err(|_| "save_failed")?.map_err(|error| index_error(error, "save_failed"))
}
