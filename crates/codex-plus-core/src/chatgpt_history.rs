//! 只读取用户选择的 ChatGPT 导出包或主动导入的桌面侧栏条目。正文和附件不进入索引或 IPC。
mod sidebar;
pub use sidebar::read_desktop_sidebar;
use anyhow::{Result, ensure};
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::io::{BufReader, Read, Seek};

const MAX_JSON: u64 = 128 * 1024 * 1024;
const MAX_ROWS: usize = 50_000;
const MAX_INDEX: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct ExportRow {
    conversation_id: Option<String>,
    id: Option<String>,
    mapping: Option<IgnoredAny>,
    title: Option<String>,
    update_time: Option<f64>,
    create_time: Option<f64>,
    is_archived: Option<bool>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexRow {
    conversation_id: String,
    title: Option<String>,
    update_time: Option<f64>,
    is_archived: Option<bool>,
}

fn valid_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

// 逐条反序列化，未知字段由 serde 跳过，不为 mapping 建立消息树。
#[derive(Default)]
struct Index {
    rows: Vec<IndexRow>,
    bytes: usize,
}

impl<'de> Visitor<'de> for &mut Index {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatGPT conversations")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(row) = seq.next_element::<ExportRow>()? {
            let id = row.conversation_id.or_else(|| row.mapping.and(row.id));
            let Some(id) = id.filter(|id| valid_id(id)) else {
                return Err(serde::de::Error::custom("invalid conversation id"));
            };
            let title = row.title.map(|s| s.trim().chars().take(1024).collect::<String>());
            self.bytes += id.len() + title.as_ref().map_or(0, String::len) + 96;
            if self.rows.len() >= MAX_ROWS || self.bytes > MAX_INDEX {
                return Err(serde::de::Error::custom("index too large"));
            }
            self.rows.push(IndexRow {
                conversation_id: id,
                title,
                update_time: [row.update_time, row.create_time].into_iter().flatten().find(|v| *v > 0.0 && *v < 8.64e12),
                is_archived: row.is_archived,
            });
        }
        Ok(())
    }
}

impl Index {
    fn read_part(&mut self, reader: impl Read, size: u64, remaining: &mut u64) -> Result<()> {
        ensure!(size <= *remaining, "export too large");
        // 既要限制实际字节数，也要读至 EOF 触发 ZIP 的 CRC 校验。
        let mut limited = reader.take(size + 1);
        let mut de = serde_json::Deserializer::from_reader(BufReader::new(&mut limited));
        de.deserialize_seq(&mut *self)?;
        de.end()?;
        ensure!(limited.limit() == 1, "incorrect export size");
        *remaining -= size;
        Ok(())
    }
}

/// 与 ZIP 使用同一份流式读取和总量限制，避免 WebView 载入完整消息树。
pub fn read_export_json(paths: &[std::path::PathBuf]) -> Result<Vec<IndexRow>> {
    ensure!((1..=256).contains(&paths.len()), "invalid export parts");
    let mut index = Index::default();
    let mut remaining = MAX_JSON;
    for path in paths {
        ensure!(path.symlink_metadata()?.is_file(), "invalid file");
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "invalid file");
        index.read_part(file, meta.len(), &mut remaining)?;
    }
    Ok(index.rows)
}

fn is_part(name: &str) -> bool {
    if name == "conversations.json" {
        return true;
    }
    name.strip_prefix("conversations-")
        .or_else(|| name.strip_prefix("conversations_"))
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

pub fn read_export_zip<R: Read + Seek>(reader: R) -> Result<Vec<IndexRow>> {
    let mut archive = zip::ZipArchive::new(reader)?;
    ensure!(archive.len() <= 32_768, "too many entries");
    // 只匹配根目录中的固定文件名，不提取路径，也不解压其他成员。
    let parts: Vec<_> = archive.file_names().filter(|s| is_part(s)).map(str::to_owned).collect();
    ensure!((1..=256).contains(&parts.len()), "invalid export parts");
    let mut index = Index::default();
    let mut remaining = MAX_JSON;
    for part in parts {
        let file = archive.by_name(&part)?;
        let size = file.size();
        ensure!(file.is_file() && !file.encrypted() && size <= remaining, "invalid export entry");
        index.read_part(file, size, &mut remaining)?;
    }
    Ok(index.rows)
}

pub fn encode_index(rows: &[IndexRow]) -> Result<Vec<u8>> {
    ensure!((1..=MAX_ROWS).contains(&rows.len()), "invalid index size");
    for row in rows {
        ensure!(valid_id(&row.conversation_id), "invalid conversation id");
        ensure!(row.title.as_ref().is_some_and(|s| s.chars().count() <= 1024)
            && row.update_time.is_some_and(|t| (0.0..8.64e12).contains(&t))
            && row.is_archived.is_some(), "invalid index");
    }
    let bytes = serde_json::to_vec(rows)?;
    ensure!(bytes.len() <= MAX_INDEX, "index too large");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    fn archive(parts: &[(&str, &str)]) -> Cursor<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for &(name, text) in parts {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        Cursor::new(zip.finish().unwrap().into_inner())
    }

    #[test]
    fn split_json_skips_message_content_and_is_all_or_nothing() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("conversations-001.json");
        let second = root.path().join("conversations-002.json");
        std::fs::write(&first, r#"[{"id":"chat-one-12","mapping":{"text":"private-message"},"title":"First","update_time":-1,"create_time":100,"is_archived":false}]"#).unwrap();
        std::fs::write(&second, r#"[{"conversation_id":"chat-two-34","title":"Second","update_time":200,"is_archived":true}]"#).unwrap();
        let paths = [first, second];
        let rows = read_export_json(&paths).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].update_time, Some(100.0));
        let saved = String::from_utf8(encode_index(&rows).unwrap()).unwrap();
        assert!(!saved.contains("private-message"));
        assert!(!saved.contains("mapping"));
        std::fs::write(&paths[1], "[bad").unwrap();
        assert!(read_export_json(&paths).is_err());
        let mut index = Index::default();
        let mut remaining = 3;
        index.read_part(&b"[]"[..], 2, &mut remaining).unwrap();
        assert!(index.read_part(&b"[]"[..], 2, &mut remaining).is_err());
    }

    #[test]
    fn zip_projects_only_index_fields_and_skips_attachments() {
        let rows = read_export_zip(archive(&[
            ("conversations-000.json", r#"[{"id":"test-1234","mapping":{"text":"private"},"title":" Title ","create_time":123,"is_archived":true}]"#),
            ("conversations_1.json", r#"[{"conversation_id":"test-5678","title":"other","update_time":456,"is_archived":false}]"#),
            ("user.json", "invalid"), ("files/conversations.json", "invalid"),
        ])).unwrap();
        let saved = encode_index(&rows).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&saved).unwrap(), serde_json::json!([
            {"conversation_id":"test-1234","title":"Title","update_time":123.0,"is_archived":true},
            {"conversation_id":"test-5678","title":"other","update_time":456.0,"is_archived":false}
        ]));
    }

    #[test]
    fn zip_rejects_forged_sizes_bad_checksums_and_links() {
        let original = archive(&[("conversations.json", "[] ")]).into_inner();
        let header = original.windows(4).position(|sig| sig == b"PK\x01\x02").unwrap();
        for declared in [2u32, 4, MAX_JSON as u32 + 1] {
            let mut bytes = original.clone();
            bytes[header + 24..header + 28].copy_from_slice(&declared.to_le_bytes());
            assert!(read_export_zip(Cursor::new(bytes)).is_err());
        }
        let mut corrupt = original;
        corrupt[header + 16] ^= 1;
        assert!(read_export_zip(Cursor::new(corrupt)).is_err());

        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.add_symlink("conversations.json", "[]", SimpleFileOptions::default()).unwrap();
        assert!(read_export_zip(Cursor::new(zip.finish().unwrap().into_inner())).is_err());
    }

    #[test]
    fn zip_rejects_unrelated_paths_invalid_parts_and_injected_fields() {
        for name in ["../conversations.json", "files/conversations.json", "conversations-secret.json"] {
            assert!(read_export_zip(archive(&[(name, "[]")])).is_err());
        }
        for invalid in ["[", "[] trailing", r#"[{"conversation_id":"../invalid"}]"#] {
            assert!(read_export_zip(archive(&[("conversations.json", "[]"), ("conversations-1.json", invalid)])).is_err());
        }
        assert!(serde_json::from_str::<IndexRow>(r#"{"conversation_id":"test-1234","mapping":{}}"#).is_err());
    }
}
