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
          CREATE INDEX IF NOT EXISTS by_job ON files(job);")?;
        let store = Self(db);
        store.expire()?;
        Ok(store)
    }
    pub fn expire(&self) -> Result<()> {
        self.0.execute_batch("DELETE FROM files WHERE (job IS NULL AND created<unixepoch()-3600) OR job IN
             (SELECT k FROM jobs WHERE temporary=1 AND created<unixepoch()-3600);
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
