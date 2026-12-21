use super::*;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub(super) struct Store(Connection);
pub(super) enum Claim {
    Fresh,
    Existing(Value),
    Pending,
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
        db.execute_batch("PRAGMA synchronous=FULL;
          PRAGMA temp_store=MEMORY;
          PRAGMA max_page_count=65536;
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
          INSERT OR IGNORE INTO library_directories(id,name,parent_directory_id)
          VALUES('libdir_local_generated_images','本机资料库',NULL);")?;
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
        let store = Self(db);
        store.expire()?;
        Ok(store)
    }
    pub fn expire(&self) -> Result<()> {
        self.0.execute_batch("DELETE FROM files WHERE (job IS NULL AND created<unixepoch()-3600) OR job IN
             (SELECT k FROM jobs WHERE temporary=1 AND created<unixepoch()-3600);
          DELETE FROM library_favorites WHERE file_id NOT IN (SELECT id FROM files);
          DELETE FROM library_locations WHERE file_id NOT IN (SELECT id FROM files);
          UPDATE jobs SET result=NULL,state='expired' WHERE temporary=1 AND result IS NOT NULL AND created<unixepoch()-3600;")?;
        Ok(())
    }
    pub fn claim(&self, j: &Job) -> Result<Claim> {
        let n=self.0.execute("INSERT OR IGNORE INTO jobs(k,fingerprint,cid,state,temporary) VALUES(?,?,?,'pending',?)",params![j.key,j.fingerprint,j.conversation,j.temporary])?;
        if n == 1 {
            return Ok(Claim::Fresh);
        }
        let (hash, state, answer): (String, String, Option<String>) = self.0.query_row(
            "SELECT fingerprint,state,result FROM jobs WHERE k=?",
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
        self.0.execute(
            "UPDATE jobs SET state='failed' WHERE k=? AND state IN ('pending','sent')",
            [key],
        )?;
        Ok(())
    }
    pub fn mark_sent(&self, key: &str) -> Result<bool> {
        Ok(self.0.execute(
            "UPDATE jobs SET state='sent' WHERE k=? AND state='pending'",
            [key],
        )? == 1)
    }
    pub fn stop(&self, cid: &str) -> Result<bool> {
        Ok(self.0.execute(
            "UPDATE jobs SET state='cancelled' WHERE cid=? AND state='pending'",
            [cid],
        )? > 0)
    }
    pub fn cancel_pending(&self, key: &str) -> Result<()> {
        self.0.execute(
            "UPDATE jobs SET state='cancelled' WHERE k=? AND state='pending'",
            [key],
        )?;
        Ok(())
    }
    pub fn state(&self, cid: &str) -> Result<Option<(String, String, Option<Value>)>> {
        let row = self
            .0
            .query_row(
                "SELECT k,state,result FROM jobs WHERE cid=? ORDER BY rowid DESC LIMIT 1",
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
        let n=self.0.execute("INSERT INTO files(id,kind,expected) SELECT ?,?,? WHERE (SELECT count(*) FROM files WHERE job IS NULL)<64",params![file,kind,size])?;
        ensure!(n == 1, "too many uploads");
        Ok(file)
    }
    pub fn upload(&self, file: &str, bytes: &[u8]) -> Result<()> {
        let (mime, _, _) = inspect(bytes)?;
        let n=self.0.execute("UPDATE files SET bytes=? WHERE id=? AND bytes IS NULL AND expected=? AND (kind='input' OR (kind='mask' AND ?='image/png'))",params![bytes,file,bytes.len(),mime])?;
        ensure!(n == 1, "upload");
        Ok(())
    }
    pub fn file(&self, file: &str) -> Result<(String, Vec<u8>)> {
        ensure!(request::owned(file), "file");
        Ok(self.0.query_row(
            "SELECT kind,bytes FROM files WHERE id=? AND bytes IS NOT NULL",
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
                "INSERT INTO files(id,kind,bytes,job) VALUES(?,'output',?,?)",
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
                "UPDATE jobs SET result=?,state='done' WHERE k=? AND state='sent'",
                params![value.to_string(), j.key]
            )? == 1,
            "state"
        );
        for id in j.images.iter().chain(j.mask.iter()) {
            tx.execute("DELETE FROM files WHERE id=? AND job IS NULL AND kind IN ('input','mask')", [id])?;
        }
        tx.commit()?;
        Ok(value)
    }
    pub fn history(&self, cid: Option<&str>, offset: u32, limit: u32) -> Result<Vec<Value>> {
        let mut stmt=self.0.prepare("SELECT result FROM jobs WHERE state='done' AND ((?1 IS NULL AND temporary=0) OR cid=?1) ORDER BY created DESC,rowid DESC LIMIT ?2 OFFSET ?3")?;
        let rows = stmt.query_map(params![cid, limit, offset], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn library(&self, offset: u32, limit: u32) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "all", None)
    }
    pub fn favorite_library(&self, offset: u32, limit: u32) -> Result<(Vec<Value>, u32)> {
        self.library_page(offset, limit, "favorites", None)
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
        let favorites_only = filter == "favorites";
        let total = self.0.query_row(
            "SELECT count(*) FROM files f JOIN jobs j ON j.k=f.job \
             LEFT JOIN library_favorites fav ON fav.file_id=f.id \
             LEFT JOIN library_locations loc ON loc.file_id=f.id \
             WHERE f.kind='output' AND j.state='done' AND j.temporary=0 \
               AND (?1=0 OR fav.file_id IS NOT NULL) \
               AND (?2 IS NULL OR coalesce(loc.directory_id,'libdir_local_generated_images')=?2)",
            params![favorites_only, directory],
            |row| row.get::<_, u32>(0),
        )?;
        let mut stmt = self.0.prepare(
            "SELECT f.id,f.bytes,j.result,f.created FROM files f JOIN jobs j ON j.k=f.job \
             LEFT JOIN library_favorites fav ON fav.file_id=f.id \
             LEFT JOIN library_locations loc ON loc.file_id=f.id \
             WHERE f.kind='output' AND j.state='done' AND j.temporary=0 \
               AND (?1=0 OR fav.file_id IS NOT NULL) \
               AND (?2 IS NULL OR coalesce(loc.directory_id,'libdir_local_generated_images')=?2) \
             ORDER BY CASE WHEN ?1=1 THEN fav.created ELSE f.created END DESC,f.rowid DESC \
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_map(params![favorites_only, directory, limit, offset], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, u64>(3)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (file, bytes, result, created) = row?;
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
            let (mime, width, height) = inspect(&bytes)?;
            let filename = library_filename(result["prompt"].as_str().unwrap_or_default(), mime);
            let title = if result["model"] == "offline-test" {
                "TEST"
            } else {
                "API 生图"
            };
            let favorite_id: Option<String> = self
                .0
                .query_row(
                    "SELECT favorite_id FROM library_favorites WHERE file_id=?",
                    [&file],
                    |row| row.get(0),
                )
                .optional()?;
            let directory_id: String = self.0.query_row(
                "SELECT coalesce((SELECT directory_id FROM library_locations WHERE file_id=?), 'libdir_local_generated_images')",
                [&file],
                |row| row.get(0),
            )?;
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
                "title":title,
                "is_archived":false,
                "is_favorite":favorite_id.is_some(),
                "is_starred":favorite_id.is_some(),
                "favorite_id":favorite_id,
                "parent_directory_id":directory_id
            }));
        }
        Ok((items, total))
    }
    pub fn library_file(&self, file: &str) -> Result<Value> {
        let internal_file = request::to_internal_file(file).context("library file")?;
        let (bytes, result, created): (Vec<u8>, String, u64) = self.0.query_row(
            "SELECT f.bytes,j.result,f.created FROM files f JOIN jobs j ON j.k=f.job \
             WHERE f.id=? AND f.kind='output' AND j.state='done' AND j.temporary=0",
            [&internal_file],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let result: Value = serde_json::from_str(&result)?;
        let (mime, width, height) = inspect(&bytes)?;
        let filename = library_filename(result["prompt"].as_str().unwrap_or_default(), mime);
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
        let directory_id: String = self.0.query_row(
            "SELECT coalesce((SELECT directory_id FROM library_locations WHERE file_id=?), 'libdir_local_generated_images')",
            [&internal_file],
            |row| row.get(0),
        )?;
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
            "parent_directory_id":directory_id
        }))
    }
    pub fn local_library_node(&self) -> Value {
        let updated = timestamp_string(now());
        let total = self
            .0
            .query_row(
                "SELECT count(*) FROM files f JOIN jobs j ON j.k=f.job \
                 LEFT JOIN library_locations loc ON loc.file_id=f.id \
                 WHERE f.kind='output' AND j.state='done' AND j.temporary=0 \
                   AND coalesce(loc.directory_id,'libdir_local_generated_images')='libdir_local_generated_images'",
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
            "SELECT EXISTS(SELECT 1 FROM files f JOIN jobs j ON j.k=f.job \
             WHERE f.id=? AND f.kind='output' AND j.state='done' AND j.temporary=0)",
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
                "SELECT fav.favorite_id FROM files f JOIN jobs j ON j.k=f.job \
                 LEFT JOIN library_favorites fav ON fav.file_id=f.id \
                 WHERE f.id=? AND f.kind='output' AND j.state='done' AND j.temporary=0",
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
        let name = name.trim();
        ensure!(
            !name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control),
            "directory name"
        );
        let parent = parent.unwrap_or("libdir_local_generated_images");
        let parent_exists: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_directories WHERE id=?)",
            [parent],
            |row| row.get(0),
        )?;
        ensure!(parent_exists, "directory parent");
        let id = format!("libdir_local_{}", uuid::Uuid::new_v4().simple());
        self.0.execute(
            "INSERT INTO library_directories(id,name,parent_directory_id) VALUES(?,?,?)",
            params![id, name, parent],
        )?;
        Ok(id)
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
                "SELECT count(*) FROM files f JOIN jobs j ON j.k=f.job \
                 LEFT JOIN library_locations loc ON loc.file_id=f.id \
                 WHERE f.kind='output' AND j.state='done' AND j.temporary=0 \
                 AND coalesce(loc.directory_id,'libdir_local_generated_images')=?",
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
            "SELECT EXISTS(SELECT 1 FROM files f JOIN jobs j ON j.k=f.job \
             WHERE f.id=? AND f.kind='output' AND j.state='done' AND j.temporary=0)",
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
    pub fn latest(&self, cid: &str) -> Result<Option<Value>> {
        let result: Option<String> = self
            .0
            .query_row(
                "SELECT result FROM jobs WHERE state='done' AND cid=? ORDER BY rowid DESC LIMIT 1",
                [cid],
                |r| r.get(0),
            )
            .optional()?;
        Ok(result.map(|s| serde_json::from_str(&s)).transpose()?)
    }
}
