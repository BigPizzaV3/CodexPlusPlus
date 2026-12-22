use super::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

/// `main` 是资料库：只放正式对话生成的图片和收藏、文件夹，可以存在磁盘上。
/// `scratch` 始终在内存里：上传的附件、临时对话的任务和图片，关掉就没了。
pub(super) struct Store(Connection);
/// 资料库最大 4 GB（按 SQLite 默认 4 KB 一页）。
const MAX_PAGES: u32 = 1_048_576;
const ROOM_PER_JOB: u64 = 4 * 20 * 1024 * 1024 + 1024 * 1024;
/// 回收站里的图片保留 30 天，和 Codex 界面上写的一致。
const TRASH_SECONDS: u32 = 30 * 24 * 60 * 60;
pub(super) enum Claim {
    Fresh,
    Existing(Value),
    Pending,
    /// 资料库满了，没有发送。
    Full,
}

/// 同一层已经有同名文件夹。Codex 靠状态码 409 和这句原文认出来，再显示成「名称已被使用」。
#[derive(Debug)]
pub(super) struct NameInUse;
impl std::fmt::Display for NameInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("An item with this name already exists in the destination folder")
    }
}
impl std::error::Error for NameInUse {}

/// 用户起的图片名、文件夹名：去掉首尾空格，不许为空、过长或带控制字符。
fn library_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(!name.is_empty() && name.chars().count() <= 255 && !name.chars().any(char::is_control), "library name");
    Ok(name)
}

fn schema_of(j: &Job) -> &'static str {
    if j.temporary { "scratch" } else { "main" }
}

pub(super) fn inspect(bytes: &[u8]) -> Result<(&'static str, u32, u32)> {
    ensure!(!bytes.is_empty() && bytes.len() <= 20 * 1024 * 1024, "size");
    let mime = match image::guess_format(bytes)? {
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Png => "image/png",
        _ => anyhow::bail!("format"),
    };
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()?;
    ensure!(
        w > 0 && h > 0 && w <= 8192 && h <= 8192 && w as u64 * h as u64 <= 32_000_000,
        "dimensions"
    );
    // 只读取文件头无法确认像素完整性，截断图片不得计作已成功交付。
    image::load_from_memory(bytes)?;
    Ok((mime, w, h))
}

pub(super) fn timestamp_string(timestamp: u64) -> String {
    let days = (timestamp / 86_400) as i64;
    let day_seconds = timestamp % 86_400;
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        day_seconds / 3_600,
        day_seconds % 3_600 / 60,
        day_seconds % 60
    )
}

pub(super) fn library_filename(prompt: &str, mime: &str) -> String {
    let mut stem = String::new();
    for character in prompt.chars() {
        if character.is_control()
            || matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            )
        {
            stem.push(' ');
        } else {
            stem.push(character);
        }
    }
    stem = stem.split_whitespace().collect::<Vec<_>>().join(" ");
    stem = stem.trim_matches([' ', '.']).chars().take(80).collect();
    if stem.is_empty() {
        stem = "本机生成图片".to_string();
    }
    format!(
        "{stem}.{}",
        if mime == "image/jpeg" { "jpg" } else { "png" }
    )
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        // 彻底删除后要把空间还给磁盘。这个设置只对空库直接生效，已有的库要整理一次；整理失败不影响使用。
        if db.query_row("PRAGMA main.auto_vacuum", [], |row| row.get::<_, u32>(0))? != 2 {
            let _ = db.execute_batch("PRAGMA main.auto_vacuum=INCREMENTAL; VACUUM main;");
        }
        db.execute_batch("PRAGMA synchronous=FULL;
          PRAGMA temp_store=MEMORY;
          ATTACH ':memory:' AS scratch;
          PRAGMA scratch.max_page_count=65536;
          CREATE TABLE scratch.jobs(k TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, cid TEXT NOT NULL, state TEXT NOT NULL,
          result TEXT, temporary INTEGER NOT NULL, created INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE TABLE scratch.files(id TEXT PRIMARY KEY, kind TEXT NOT NULL, expected INTEGER, bytes BLOB,
          job TEXT, created INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE TABLE IF NOT EXISTS jobs(k TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, cid TEXT NOT NULL, state TEXT NOT NULL,
          result TEXT, temporary INTEGER NOT NULL, created INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE INDEX IF NOT EXISTS by_conversation ON jobs(cid,created);
          CREATE TABLE IF NOT EXISTS files(id TEXT PRIMARY KEY, kind TEXT NOT NULL, expected INTEGER, bytes BLOB,
          job TEXT, created INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE INDEX IF NOT EXISTS by_job ON files(job);
          CREATE TABLE IF NOT EXISTS library_favorites(file_id TEXT PRIMARY KEY,
          favorite_id TEXT UNIQUE,created INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE TABLE IF NOT EXISTS library_directories(id TEXT PRIMARY KEY,name TEXT NOT NULL,
          parent_directory_id TEXT,created INTEGER NOT NULL DEFAULT(unixepoch()),
          updated INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE INDEX IF NOT EXISTS by_library_directory_parent ON library_directories(parent_directory_id);
          CREATE TABLE IF NOT EXISTS library_locations(file_id TEXT PRIMARY KEY,directory_id TEXT NOT NULL,
          updated INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE TABLE IF NOT EXISTS library_trash(file_id TEXT PRIMARY KEY,trashed INTEGER NOT NULL DEFAULT(unixepoch()));
          CREATE TABLE IF NOT EXISTS library_names(file_id TEXT PRIMARY KEY,name TEXT NOT NULL);
          INSERT OR IGNORE INTO library_directories(id,name,parent_directory_id)
          VALUES('libdir_local_generated_images','本机资料库',NULL);
          CREATE TEMP VIEW all_jobs AS SELECT rowid AS seq,* FROM main.jobs UNION ALL SELECT rowid AS seq,* FROM scratch.jobs;
          CREATE TEMP VIEW all_files AS SELECT id,kind,bytes FROM main.files UNION ALL SELECT id,kind,bytes FROM scratch.files;
          CREATE TEMP VIEW library_images AS SELECT f.rowid AS seq,f.id,f.job,f.bytes,f.created,j.result,trash.trashed,names.name,
            coalesce(loc.directory_id,'libdir_local_generated_images') AS directory_id
            FROM main.files f JOIN main.jobs j ON j.k=f.job
            LEFT JOIN main.library_trash trash ON trash.file_id=f.id
            LEFT JOIN main.library_locations loc ON loc.file_id=f.id
            LEFT JOIN main.library_names names ON names.file_id=f.id
            WHERE f.kind='output' AND j.state='done' AND j.temporary=0;")?;
        db.execute_batch(&format!("PRAGMA main.max_page_count={MAX_PAGES};"))?;
        let has_favorite_id: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('library_favorites') WHERE name='favorite_id')",
            [],
            |row| row.get(0),
        )?;
        if !has_favorite_id {
            db.execute(
                "ALTER TABLE library_favorites ADD COLUMN favorite_id TEXT",
                [],
            )?;
        }
        db.execute_batch(
            "UPDATE library_favorites SET favorite_id='libfav_'||lower(hex(randomblob(16))) \
             WHERE favorite_id IS NULL;
             CREATE UNIQUE INDEX IF NOT EXISTS by_library_favorite_id ON library_favorites(favorite_id);",
        )?;
        Ok(Self(db))
    }
    /// 上传的附件和临时对话的图片只保留一小时，且从不写进磁盘上的库；回收站里的图片满 30 天彻底删除。
    pub fn expire(&self) -> Result<()> {
        self.0.execute_batch("DELETE FROM scratch.files WHERE (job IS NULL AND created<unixepoch()-3600) OR job IN
             (SELECT k FROM scratch.jobs WHERE created<unixepoch()-3600);
          UPDATE scratch.jobs SET result=NULL,state='expired' WHERE result IS NOT NULL AND created<unixepoch()-3600;")?;
        let expired = self.trashed_before(TRASH_SECONDS)?;
        if !expired.is_empty() {
            self.purge(&expired)?;
        }
        Ok(())
    }
    /// 库里还放不放得下一次生图（最多 4 张、每张 20 MB）。先查再发，免得花了钱却存不下。
    fn has_room(&self) -> Result<bool> {
        let pragma = |name: &str| self.0.query_row(&format!("PRAGMA main.{name}"), [], |row| row.get::<_, u64>(0));
        let used = pragma("page_count")?.saturating_sub(pragma("freelist_count")?);
        Ok((used * pragma("page_size")?).saturating_add(ROOM_PER_JOB) <= pragma("max_page_count")? * pragma("page_size")?)
    }
    #[cfg(test)]
    pub fn limit_pages(&self, pages: u32) {
        self.0.execute_batch(&format!("PRAGMA main.max_page_count={pages};")).unwrap();
    }
    /// 任务可能在磁盘库，也可能（临时对话）在内存库，两边都改，返回改了几条。
    fn update_jobs(&self, change: &str, key: &str) -> Result<usize> {
        let mut changed = 0;
        for schema in ["main", "scratch"] {
            changed += self.0.execute(&format!("UPDATE {schema}.jobs SET {change}"), [key])?;
        }
        Ok(changed)
    }
    pub fn claim(&self, j: &Job) -> Result<Claim> {
        let schema = schema_of(j);
        let n=self.0.execute(&format!("INSERT OR IGNORE INTO {schema}.jobs(k,fingerprint,cid,state,temporary) SELECT ?1,?2,?3,'pending',?4 \
            WHERE NOT EXISTS(SELECT 1 FROM all_jobs WHERE k=?1)"),params![j.key,j.fingerprint,j.conversation,j.temporary])?;
        if n == 1 {
            if !j.temporary && !self.has_room()? {
                self.fail(&j.key)?;
                return Ok(Claim::Full);
            }
            return Ok(Claim::Fresh);
        }
        let (hash, state, answer): (String, String, Option<String>) = self.0.query_row(
            "SELECT fingerprint,state,result FROM all_jobs WHERE k=?",
            [&j.key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        ensure!(hash == j.fingerprint, "conflict");
        match (state.as_str(), answer) {
            ("done", Some(answer)) => Ok(Claim::Existing(serde_json::from_str(&answer)?)),
            _ => Ok(Claim::Pending),
        }
    }
    pub fn fail(&self, key: &str) -> Result<()> {
        self.update_jobs("state='failed' WHERE k=? AND state IN ('pending','sent')", key)?;
        Ok(())
    }
    pub fn mark_sent(&self, key: &str) -> Result<bool> {
        Ok(self.update_jobs("state='sent' WHERE k=? AND state='pending'", key)? == 1)
    }
    pub fn stop(&self, cid: &str) -> Result<bool> {
        Ok(self.update_jobs("state='cancelled' WHERE cid=? AND state='pending'", cid)? > 0)
    }
    pub fn cancel_pending(&self, key: &str) -> Result<()> {
        self.update_jobs("state='cancelled' WHERE k=? AND state='pending'", key)?;
        Ok(())
    }
    pub fn state(&self, cid: &str) -> Result<Option<(String, String, Option<Value>)>> {
        let row = self
            .0
            .query_row(
                "SELECT k,state,result FROM all_jobs WHERE cid=? ORDER BY created DESC,seq DESC LIMIT 1",
                [cid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(k, state, json)| {
            Ok((
                k,
                state,
                json.map(|v| serde_json::from_str(&v)).transpose()?,
            ))
        })
        .transpose()
    }
    pub fn reserve(&self, kind: &str, size: u64) -> Result<String> {
        ensure!(
            (1..=20 * 1024 * 1024).contains(&size) && matches!(kind, "mask" | "input"),
            "upload"
        );
        let file = request::file_id();
        let n=self.0.execute("INSERT INTO scratch.files(id,kind,expected) SELECT ?,?,? WHERE (SELECT count(*) FROM scratch.files WHERE job IS NULL)<64",params![file,kind,size])?;
        ensure!(n == 1, "too many uploads");
        Ok(file)
    }
    pub fn upload(&self, file: &str, bytes: &[u8]) -> Result<()> {
        let (mime, _, _) = inspect(bytes)?;
        let n=self.0.execute("UPDATE scratch.files SET bytes=? WHERE id=? AND bytes IS NULL AND expected=? AND (kind='input' OR (kind='mask' AND ?='image/png'))",params![bytes,file,bytes.len(),mime])?;
        ensure!(n == 1, "upload");
        Ok(())
    }
    pub fn file(&self, file: &str) -> Result<(String, Vec<u8>)> {
        ensure!(request::owned(file), "file");
        Ok(self.0.query_row(
            "SELECT kind,bytes FROM all_files WHERE id=? AND bytes IS NOT NULL",
            [file],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
    pub fn inputs(&self, j: &Job) -> Result<Vec<gateway::Upload>> {
        let mut result = Vec::new();
        let mut total = 0;
        let mut first = None;
        for file in j.images.iter().chain(j.mask.iter()) {
            let mask = j.mask.as_ref() == Some(file);
            let (kind, bytes) = self.file(file)?;
            ensure!((kind == "mask") == mask, "kind");
            total += bytes.len();
            ensure!(total <= 40 * 1024 * 1024, "size");
            let (mime, w, h) = inspect(&bytes)?;
            if mask {
                ensure!(
                    first == Some((w, h)) && mime == "image/png",
                    "mask dimensions"
                );
            }
            first.get_or_insert((w, h));
            // 只传像素，避免将 EXIF、地点等元信息发送至第三方。
            let image = image::load_from_memory(&bytes)?;
            let mut sanitized = std::io::Cursor::new(Vec::new());
            let format = if mime == "image/png" { image::ImageFormat::Png } else { image::ImageFormat::Jpeg };
            image.write_to(&mut sanitized, format)?;
            let bytes = sanitized.into_inner();
            ensure!(bytes.len() <= 20 * 1024 * 1024, "size");
            result.push(gateway::Upload { bytes, mime, mask });
        }
        ensure!(result.iter().map(|file| file.bytes.len()).sum::<usize>() <= 40 * 1024 * 1024, "size");
        Ok(result)
    }
    pub fn finish(
        &mut self,
        j: &Job,
        model: &str,
        answer: Value,
        n: u64,
        mid: &str,
        turn: &str,
    ) -> Result<Value> {
        use base64::Engine;
        let rows = answer["data"].as_array().context("images")?;
        ensure!(
            (1..=4).contains(&n) && rows.len() == n as usize,
            "count"
        );
        let schema = schema_of(j);
        let tx = self.0.transaction()?;
        let mut parts = Vec::new();
        for row in rows {
            let b64 = row["b64_json"].as_str().context("base64")?;
            ensure!(b64.len() <= 28 * 1024 * 1024, "image size");
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
            let (mime, w, h) = inspect(&bytes)?;
            let file = request::file_id();
            let generation = request::id();
            tx.execute(
                &format!("INSERT INTO {schema}.files(id,kind,bytes,job) VALUES(?,'output',?,?)"),
                params![file, bytes, j.key],
            )?;
            parts.push(json!({"content_type":"image_asset_pointer","asset_pointer":format!("sediment://{file}"),
                "width":w,"height":h,"size_bytes":bytes.len(),"mime_type":mime,
                "metadata":{"generation":{"width":w,"height":h,"gen_id":generation},"dalle":{"gen_id":generation}}}));
        }
        let value = json!({"cid":j.conversation,"user":j.message,"id":mid,"turn":turn,"parts":parts,"model":model,"time":now(),
            "prompt":if j.temporary {""} else {&j.prompt}});
        ensure!(
            tx.execute(
                &format!("UPDATE {schema}.jobs SET result=?,state='done' WHERE k=? AND state='sent'"),
                params![value.to_string(), j.key]
            )? == 1,
            "state"
        );
        for id in j.images.iter().chain(j.mask.iter()) {
            tx.execute("DELETE FROM scratch.files WHERE id=? AND job IS NULL AND kind IN ('input','mask')", [id])?;
        }
        tx.commit()?;
        Ok(value)
    }
    pub fn history(&self, cid: Option<&str>, offset: u32, limit: u32) -> Result<Vec<Value>> {
        let mut stmt=self.0.prepare("SELECT result FROM all_jobs WHERE state='done' AND ((?1 IS NULL AND temporary=0 AND EXISTS( \
            SELECT 1 FROM main.files f WHERE f.job=k AND f.id NOT IN (SELECT file_id FROM library_trash))) OR cid=?1) ORDER BY created DESC,seq DESC LIMIT ?2 OFFSET ?3")?;
        let rows = stmt.query_map(params![cid, limit, offset], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn library(&self, offset: u32, limit: u32) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "all", None)
    }
    pub fn favorite_library(&self, offset: u32, limit: u32) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "favorites", None)
    }
    pub fn trashed_library(&self, offset: u32, limit: u32) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "trash", None)
    }
    pub fn library_in_directory(
        &self,
        directory: &str,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "all", Some(directory))
    }
    fn library_page(
        &self,
        offset: u32,
        limit: u32,
        filter: &str,
        directory: Option<&str>,
    ) -> Result<(Vec<Value>, u32)> {
        let total = self.0.query_row(
            "SELECT count(*) FROM library_images f LEFT JOIN library_favorites fav ON fav.file_id=f.id \
             WHERE (f.trashed IS NOT NULL)=(?1='trash') AND (?1<>'favorites' OR fav.file_id IS NOT NULL) \
               AND (?2 IS NULL OR f.directory_id=?2)",
            params![filter, directory],
            |row| row.get::<_, u32>(0),
        )?;
        let mut stmt = self.0.prepare(
            "SELECT f.id,f.result,f.created,fav.favorite_id,f.directory_id,f.trashed,f.name \
             FROM library_images f LEFT JOIN library_favorites fav ON fav.file_id=f.id \
             WHERE (f.trashed IS NOT NULL)=(?1='trash') AND (?1<>'favorites' OR fav.file_id IS NOT NULL) \
               AND (?2 IS NULL OR f.directory_id=?2) \
             ORDER BY CASE ?1 WHEN 'favorites' THEN fav.created WHEN 'trash' THEN f.trashed ELSE f.created END DESC,f.seq DESC \
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_map(params![filter, directory, limit, offset], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<u64>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (file, result, created, favorite_id, directory_id, trashed, name) = row?;
            let library_id = request::library_id(&file).context("library file id")?;
            let result: Value = serde_json::from_str(&result)?;
            let part = result["parts"]
                .as_array()
                .and_then(|parts| {
                    parts.iter().find(|part| {
                        part["asset_pointer"].as_str()
                            == Some(format!("sediment://{file}").as_str())
                    })
                })
                .cloned()
                .unwrap_or_default();
            let mime = part["mime_type"].as_str().context("image MIME type")?;
            let width = part["width"].as_u64().context("image width")?;
            let height = part["height"].as_u64().context("image height")?;
            let size = part["size_bytes"].as_u64().context("image size")?;
            let filename = name.unwrap_or_else(|| library_filename(result["prompt"].as_str().unwrap_or_default(), mime));
            let title = if result["model"] == "offline-test" {
                "TEST"
            } else {
                "API 生图"
            };
            items.push(json!({
                "id":library_id,
                "library_file_id":library_id,
                "file_id":library_id,
                "asset_pointer":format!("sediment://{file}"),
                "name":filename,
                "file_name":filename,
                "mime_type":mime,
                "library_artifact_type":"image",
                "library_file_category":"image",
                "state":"ready",
                "access_kind":"owned",
                "library_provider":"native",
                "source":"generated_image",
                "type":"image",
                "file_size":size,
                "file_size_bytes":size,
                "size_bytes":size,
                "width":width,
                "height":height,
                "create_time":created,
                "created_at":created,
                "file_upload_time":timestamp_string(created),
                "record_creation_time":timestamp_string(created),
                "updated_at":timestamp_string(created),
                "conversation_id":result["cid"],
                "message_id":result["id"],
                "transformation_id":part["metadata"]["generation"]["gen_id"],
                "title":title,
                "is_archived":false,
                "is_favorite":favorite_id.is_some(),
                "is_starred":favorite_id.is_some(),
                "favorite_id":favorite_id,
                "trashed_at":trashed.map(timestamp_string),
                "parent_directory_id":directory_id
            }));
        }
        Ok((items, total))
    }
    pub fn library_file(&self, file: &str) -> Result<Value> {
        let internal_file = request::to_internal_file(file).context("library file")?;
        let (bytes, result, created, directory_id, trashed, name): (Vec<u8>, String, u64, String, Option<u64>, Option<String>) = self.0.query_row(
            "SELECT bytes,result,created,directory_id,trashed,name FROM library_images WHERE id=?",
            [&internal_file],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )?;
        let result: Value = serde_json::from_str(&result)?;
        let (mime, width, height) = inspect(&bytes)?;
        let filename = name.unwrap_or_else(|| library_filename(result["prompt"].as_str().unwrap_or_default(), mime));
        let part = result["parts"]
            .as_array()
            .and_then(|parts| {
                parts.iter().find(|part| {
                    part["asset_pointer"].as_str()
                        == Some(format!("sediment://{internal_file}").as_str())
                })
            })
            .cloned()
            .unwrap_or_default();
        let favorite_id: Option<String> = self
            .0
            .query_row(
                "SELECT favorite_id FROM library_favorites WHERE file_id=?",
                [&internal_file],
                |row| row.get(0),
            )
            .optional()?;
        Ok(json!({
            "id":file,
            "file_id":file,
            "library_file_id":file,
            "asset_pointer":format!("sediment://{internal_file}"),
            "name":filename,
            "file_name":filename,
            "mime_type":mime,
            "library_artifact_type":"image",
            "library_file_category":"image",
            "library_provider":"native",
            "state":"ready",
            "access_kind":"owned",
            "type":"image",
            "file_size":bytes.len(),
            "file_size_bytes":bytes.len(),
            "size_bytes":bytes.len(),
            "width":width,
            "height":height,
            "create_time":created,
            "created_at":created,
            "file_upload_time":timestamp_string(created),
            "record_creation_time":timestamp_string(created),
            "updated_at":timestamp_string(created),
            "conversation_id":result["cid"],
            "message_id":result["id"],
            "transformation_id":part["metadata"]["generation"]["gen_id"],
            "source":"generated_image",
            "title":if result["model"]=="offline-test" {"TEST"}else{"API 生图"},
            "is_archived":false,
            "is_favorite":favorite_id.is_some(),
            "is_starred":favorite_id.is_some(),
            "favorite_id":favorite_id,
            "trashed_at":trashed.map(timestamp_string),
            "directory_id":directory_id,
            "parent_directory_id":directory_id
        }))
    }
    pub fn local_library_node(&self) -> Value {
        let updated = timestamp_string(now());
        let total = self
            .0
            .query_row(
                "SELECT count(*) FROM library_images WHERE trashed IS NULL AND directory_id='libdir_local_generated_images'",
                [],
                |row| row.get::<_, u32>(0),
            )
            .unwrap_or(0);
        let folder_count = self
            .0
            .query_row(
                "SELECT count(*) FROM library_directories \
                 WHERE parent_directory_id='libdir_local_generated_images'",
                [],
                |row| row.get::<_, u32>(0),
            )
            .unwrap_or(0);
        json!({
            "id":"libdir_local_generated_images",
            "kind":"directory",
            "name":"本机资料库",
            "parent_directory_id":Value::Null,
            "is_root":true,
            "is_local_generated_images":true,
            "updated_at":updated,
            "record_creation_time":updated,
            "file_count":total,
            "item_count":total,
            "folder_count":folder_count,
            "access_kind":"owned",
            "is_shared":false
        })
    }
    pub fn add_library_favorite(&self, file: &str) -> Result<String> {
        let internal = request::to_internal_file(file).context("library file id")?;
        let exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_images WHERE id=? AND trashed IS NULL)",
            [&internal],
            |row| row.get(0),
        )?;
        ensure!(exists, "library file");
        self.0.execute(
            "INSERT OR IGNORE INTO library_favorites(file_id,favorite_id) VALUES(?,?)",
            params![
                internal,
                format!("libfav_{}", uuid::Uuid::new_v4().simple())
            ],
        )?;
        Ok(self.0.query_row(
            "SELECT favorite_id FROM library_favorites WHERE file_id=?",
            [&internal],
            |row| row.get::<_, String>(0),
        )?)
    }
    pub fn library_favorite_status(&self, file: &str) -> Result<Option<Option<String>>> {
        let internal = request::to_internal_file(file).context("library file id")?;
        Ok(self
            .0
            .query_row(
                "SELECT fav.favorite_id FROM library_images f LEFT JOIN library_favorites fav ON fav.file_id=f.id \
                 WHERE f.id=? AND f.trashed IS NULL",
                [&internal],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?)
    }
    pub fn remove_library_favorite(&self, favorite_id: &str) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM library_favorites WHERE favorite_id=?",
            [favorite_id],
        )? == 1)
    }
    pub fn create_library_directory(&self, name: &str, parent: Option<&str>) -> Result<String> {
        let name = library_name(name)?;
        let parent = parent.unwrap_or(LIBRARY_COLLECTION);
        ensure!(self.library_directory_exists(parent)?, "directory parent");
        let id = format!("libdir_local_{}", uuid::Uuid::new_v4().simple());
        self.ensure_directory_name_free(&id, name, parent)?;
        self.0.execute(
            "INSERT INTO library_directories(id,name,parent_directory_id) VALUES(?,?,?)",
            params![id, name, parent],
        )?;
        Ok(id)
    }
    fn library_directory_exists(&self, directory: &str) -> Result<bool> {
        Ok(self.0.query_row("SELECT EXISTS(SELECT 1 FROM library_directories WHERE id=?)", [directory], |row| row.get(0))?)
    }
    /// 同一层里不能有两个同名文件夹；`directory` 是自己，不算。
    fn ensure_directory_name_free(&self, directory: &str, name: &str, parent: &str) -> Result<()> {
        let taken: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_directories WHERE parent_directory_id=? AND name=? AND id<>?)",
            [parent, name, directory],
            |row| row.get(0),
        )?;
        ensure!(!taken, NameInUse);
        Ok(())
    }
    /// 给文件夹改名、移到别的文件夹下，或者两样一起；`parent` 为 `Some(None)` 表示移到资料库根目录。
    pub fn update_library_directory(&self, directory: &str, name: Option<&str>, parent: Option<Option<&str>>) -> Result<()> {
        ensure!(directory != LIBRARY_COLLECTION, "library root");
        ensure!(name.is_some() || parent.is_some(), "directory change");
        let (old_name, old_parent): (String, String) = self.0.query_row(
            "SELECT name,parent_directory_id FROM library_directories WHERE id=?",
            [directory],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let name = name.map(library_name).transpose()?.unwrap_or(&old_name);
        let parent = parent.map_or(old_parent.as_str(), |parent| parent.unwrap_or(LIBRARY_COLLECTION));
        // 目标的上级里有自己，就是要把文件夹移进它自己里面，移完整棵都会从界面上消失。
        ensure!(self.library_directory_path(parent)?.iter().all(|node| node["id"] != directory), "directory cycle");
        self.ensure_directory_name_free(directory, name, parent)?;
        self.0.execute(
            "UPDATE library_directories SET name=?,parent_directory_id=?,updated=unixepoch() WHERE id=?",
            [name, parent, directory],
        )?;
        Ok(())
    }
    /// 给图片改名。扩展名跟着图片格式走，不能改。
    pub fn rename_library_file(&self, file: &str, name: &str) -> Result<()> {
        let internal = request::to_internal_file(file).context("library file id")?;
        let name = library_name(name)?;
        let current = self.library_file(file)?;
        ensure!(current["trashed_at"].is_null(), "library file");
        let extension = |name: &str| name.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase());
        ensure!(extension(name) == current["file_name"].as_str().and_then(extension), "file extension");
        self.0.execute(
            "INSERT INTO library_names(file_id,name) VALUES(?,?) ON CONFLICT(file_id) DO UPDATE SET name=excluded.name",
            [internal.as_str(), name],
        )?;
        Ok(())
    }
    pub fn library_directories(&self) -> Result<Vec<Value>> {
        let mut stmt = self.0.prepare(
            "SELECT id,name,parent_directory_id,created,updated FROM library_directories ORDER BY created,id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, u64>(3)?,
                row.get::<_, u64>(4)?,
            ))
        })?;
        rows.map(|row| {
            let (id, name, parent, created, updated) = row?;
            let count: u32 = self.0.query_row(
                "SELECT count(*) FROM library_images WHERE trashed IS NULL AND directory_id=?",
                [&id],
                |row| row.get(0),
            )?;
            let folder_count: u32 = self.0.query_row(
                "SELECT count(*) FROM library_directories WHERE parent_directory_id=?",
                [&id],
                |row| row.get(0),
            )?;
            Ok(json!({
                "id":id,
                "kind":"directory",
                "name":name,
                "parent_directory_id":parent,
                "is_root":parent.is_none(),
                "file_count":count,
                "item_count":count,
                "folder_count":folder_count,
                "record_creation_time":timestamp_string(created),
                "updated_at":timestamp_string(updated),
                "access_kind":"owned",
                "is_shared":false
            }))
        })
        .collect()
    }
    pub fn library_directory_path(&self, directory: &str) -> Result<Vec<Value>> {
        let directories = self.library_directories()?;
        let mut path = Vec::new();
        let mut current = directories
            .iter()
            .find(|node| node["id"] == directory)
            .cloned()
            .context("directory")?;
        loop {
            let parent = current["parent_directory_id"].as_str().map(str::to_owned);
            path.push(current);
            let Some(parent) = parent else {
                break;
            };
            current = directories
                .iter()
                .find(|node| node["id"] == parent)
                .cloned()
                .context("directory parent")?;
            ensure!(path.len() <= directories.len(), "directory cycle");
        }
        path.reverse();
        Ok(path)
    }
    pub fn move_library_file(&self, file: &str, directory: Option<&str>) -> Result<()> {
        let internal = request::to_internal_file(file).context("library file id")?;
        let exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_images WHERE id=? AND trashed IS NULL)",
            [&internal],
            |row| row.get(0),
        )?;
        ensure!(exists, "library file");
        let directory = directory.unwrap_or("libdir_local_generated_images");
        let directory_exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_directories WHERE id=?)",
            [directory],
            |row| row.get(0),
        )?;
        ensure!(directory_exists, "directory");
        if directory == "libdir_local_generated_images" {
            self.0
                .execute("DELETE FROM library_locations WHERE file_id=?", [&internal])?;
        } else {
            self.0.execute(
                "INSERT INTO library_locations(file_id,directory_id,updated) VALUES(?,?,unixepoch()) \
                 ON CONFLICT(file_id) DO UPDATE SET directory_id=excluded.directory_id,updated=excluded.updated",
                params![internal, directory],
            )?;
        }
        Ok(())
    }
    /// 移到回收站，能恢复；收藏和所在文件夹都留着。已经在回收站里的保持原来的删除时间。
    pub fn trash_library_file(&self, file: &str) -> Result<()> {
        let internal = request::to_internal_file(file).context("library file id")?;
        let exists: bool = self.0.query_row("SELECT EXISTS(SELECT 1 FROM library_images WHERE id=?)", [&internal], |row| row.get(0))?;
        ensure!(exists, "library file");
        self.0.execute("INSERT OR IGNORE INTO library_trash(file_id) VALUES(?)", [&internal])?;
        Ok(())
    }
    pub fn restore_library_file(&self, file: &str) -> Result<()> {
        let internal = request::to_internal_file(file).context("library file id")?;
        ensure!(self.0.execute("DELETE FROM library_trash WHERE file_id=?", [&internal])? == 1, "not in trash");
        Ok(())
    }
    pub fn delete_library_file(&self, file: &str) -> Result<()> {
        let internal = request::to_internal_file(file).context("library file id")?;
        ensure!(self.purge(&[internal])? == 1, "library file");
        Ok(())
    }
    /// 清空回收站，返回彻底删掉了几张。
    pub fn empty_library_trash(&self) -> Result<usize> {
        self.purge(&self.trashed_before(0)?)
    }
    /// 删除文件夹和里面的子文件夹；里面的图片进回收站，恢复后回到资料库根目录。
    pub fn delete_library_directory(&self, directory: &str) -> Result<()> {
        ensure!(directory != LIBRARY_COLLECTION, "library root");
        let tx = self.0.unchecked_transaction()?;
        // UNION 会去重，万一目录成环也能停下来。
        const TREE: &str = "WITH RECURSIVE tree(id) AS (SELECT id FROM library_directories WHERE id=?1 \
            UNION SELECT d.id FROM library_directories d JOIN tree ON d.parent_directory_id=tree.id)";
        tx.execute(&format!("{TREE} INSERT OR IGNORE INTO library_trash(file_id) SELECT id FROM library_images WHERE directory_id IN tree"), [directory])?;
        tx.execute(&format!("{TREE} DELETE FROM library_locations WHERE directory_id IN tree"), [directory])?;
        ensure!(tx.execute(&format!("{TREE} DELETE FROM library_directories WHERE id IN tree"), [directory])? > 0, "directory");
        tx.commit()?;
        Ok(())
    }
    fn trashed_before(&self, seconds: u32) -> Result<Vec<String>> {
        let mut stmt = self.0.prepare("SELECT file_id FROM library_trash WHERE trashed<=unixepoch()-?")?;
        let files = stmt.query_map([seconds], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(files)
    }
    pub fn trashed_files(&self) -> Result<std::collections::HashSet<String>> {
        Ok(self.trashed_before(0)?.into_iter().collect())
    }
    /// 彻底删除图片，空间还给磁盘。一次生成的图全删掉后，提示词也一起删；任务记录留着，防止同一请求重发扣费。
    fn purge(&self, files: &[String]) -> Result<usize> {
        let tx = self.0.unchecked_transaction()?;
        let mut deleted = 0;
        for file in files {
            for table in ["library_trash", "library_favorites", "library_locations", "library_names"] {
                tx.execute(&format!("DELETE FROM {table} WHERE file_id=?"), [file])?;
            }
            let Some((job, result)) = tx.query_row("SELECT job,result FROM library_images WHERE id=?", [file],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).optional()? else { continue };
            deleted += tx.execute("DELETE FROM main.files WHERE id=?", [file])?;
            let mut result: Value = serde_json::from_str(&result)?;
            let asset = format!("sediment://{file}");
            let parts = result["parts"].as_array_mut().context("image parts")?;
            parts.retain(|part| part["asset_pointer"] != asset);
            if parts.is_empty() {
                tx.execute("UPDATE main.jobs SET result=NULL,state='deleted' WHERE k=?", [&job])?;
            } else {
                tx.execute("UPDATE main.jobs SET result=? WHERE k=?", [&result.to_string(), &job])?;
            }
        }
        tx.commit()?;
        // 每取一行才还一批页面，要取完。这一步失败只是空间晚点还，图片已经删了。
        if let Ok(mut stmt) = self.0.prepare("PRAGMA main.incremental_vacuum") && let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(_)) = rows.next() {}
        }
        Ok(deleted)
    }
    #[cfg(test)]
    pub fn age_trash(&self, seconds: u32) {
        self.0.execute("UPDATE library_trash SET trashed=trashed-?", [seconds]).unwrap();
    }
    pub fn latest(&self, cid: &str) -> Result<Option<Value>> {
        let result: Option<String> = self
            .0
            .query_row(
                "SELECT result FROM all_jobs WHERE state='done' AND cid=? ORDER BY created DESC,seq DESC LIMIT 1",
                [cid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(result.map(|s| serde_json::from_str(&s)).transpose()?)
    }
}
