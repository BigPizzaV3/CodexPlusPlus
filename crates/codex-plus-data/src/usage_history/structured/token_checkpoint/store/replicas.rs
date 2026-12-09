use super::{Checkpoint, FileState, Store, decode_path, encode_path};
use anyhow::Result;
use rusqlite::{Transaction, TransactionBehavior, params};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

struct Owner {
    id: i64,
    revision: i64,
    offset: u64,
    checkpoint: Checkpoint,
}

impl Owner {
    fn read(row: &rusqlite::Row<'_>) -> Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            revision: row.get(1)?,
            offset: row.get(2)?,
            checkpoint: serde_json::from_slice(row.get_ref(3)?.as_blob()?)?,
        })
    }
}

impl Store {
    pub(super) fn remove_missing_copies(&self, present: &HashSet<&Path>) -> Result<()> {
        let mut list = self
            .db
            .prepare_cached("SELECT source FROM token_source_copies")?;
        let mut missing = Vec::new();
        let mut rows = list.query([])?;
        while let Some(row) = rows.next()? {
            let key: Vec<u8> = row.get(0)?;
            if !present.contains(decode_path(key.clone())?.as_path()) {
                missing.push(key);
            }
        }
        drop(rows);
        let mut remove = self
            .db
            .prepare_cached("DELETE FROM token_source_copies WHERE source = ?1")?;
        for key in missing {
            remove.execute([key])?;
        }
        Ok(())
    }

    pub(super) fn retire_indexed_copy(
        &mut self,
        missing: &Path,
        revision: i64,
        surviving: &Path,
    ) -> Result<bool> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (old, new) = {
            let mut source = tx.prepare_cached(
                "SELECT id, revision, offset, checkpoint FROM token_sources WHERE source=?1",
            )?;
            let mut rows = source.query([encode_path(missing)])?;
            let old = Owner::read(rows.next()?.unwrap())?;
            drop(rows);
            let mut rows = source.query([encode_path(surviving)])?;
            let Some(new) = rows.next()?.map(Owner::read).transpose()? else {
                return Ok(false);
            };
            (old, new)
        };
        let Some(stamp @ (_, Some(_), Some(_))) = new.checkpoint.stamp else {
            return Ok(false);
        };
        if old.revision != revision || old.offset != new.offset
            || (!surviving.extension().is_some_and(|ext| ext == "zst") && stamp.0 != new.offset)
        {
            return Ok(false);
        }
        let same_checkpoint = tx.prepare_cached(
            "SELECT json_remove(CAST(a.checkpoint AS TEXT),'$.stamp') =
                    json_remove(CAST(b.checkpoint AS TEXT),'$.stamp')
             FROM token_sources a, token_sources b WHERE a.id=?1 AND b.id=?2",
        )?.query_row(params![old.id, new.id], |row| row.get::<_, bool>(0))?;
        if !same_checkpoint || tx.prepare_cached(
            "SELECT 1 FROM token_source_copies WHERE owner_id=?1
             UNION ALL
             SELECT 1 FROM (SELECT link FROM token_source_links WHERE source_id=?1
                            EXCEPT SELECT link FROM token_source_links WHERE source_id=?2)",
        )?.exists(params![old.id, new.id])? {
            return Ok(false);
        }
        {
            let sql = "SELECT event_id, session_id, payload FROM token_observations
                       WHERE source_id=?1 ORDER BY revision, position";
            let mut left = tx.prepare_cached(sql)?;
            let mut right = tx.prepare(sql)?;
            let mut left = left.query([old.id])?;
            let mut right = right.query([new.id])?;
            loop {
                match (left.next()?, right.next()?) {
                    (None, None) => break,
                    (Some(a), Some(b)) => {
                        if a.get_ref(0)?.as_blob()? != b.get_ref(0)?.as_blob()?
                            || a.get::<_, i64>(1)? != b.get::<_, i64>(1)?
                        {
                            return Ok(false);
                        }
                        let left = a.get_ref(2)?.as_blob()?;
                        let right = b.get_ref(2)?.as_blob()?;
                        if left == right {
                            continue;
                        }
                        let mut prior: serde_json::Value = serde_json::from_slice(left)?;
                        let current: serde_json::Value = serde_json::from_slice(right)?;
                        // 压缩归档可能比旧解析器多保留响应身份。不能丢弃旧来源独有的证据。
                        if prior.get("native_response_id").is_none()
                            && let Some(id) = current.get("native_response_id")
                        {
                            prior["native_response_id"] = id.clone();
                        }
                        if prior != current {
                            return Ok(false);
                        }
                    }
                    _ => return Ok(false),
                }
            }
        }
        if has_unique_activity(&tx, new.id, old.id)? {
            return Ok(false);
        }
        match std::fs::symlink_metadata(missing) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match FileState::source_stamp(surviving) {
            Ok(current) if current == stamp => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        tx.execute("DELETE FROM token_linear_sources WHERE source_id=?1", [old.id])?;
        tx.execute("DELETE FROM token_source_links WHERE source_id=?1", [old.id])?;
        tx.execute("DELETE FROM token_observations WHERE source_id=?1", [old.id])?;
        tx.execute("DELETE FROM token_sources WHERE id=?1", [old.id])?;
        tx.execute(
            "UPDATE token_revision SET revision=revision+1, updated_at=max(updated_at+1,?1)",
            [chrono::Local::now().timestamp_millis()],
        )?;
        tx.commit()?;
        self.classification_rechecks.insert(new.checkpoint.session);
        Ok(true)
    }
}

fn has_unique_activity(tx: &Transaction, owner_id: i64, copy_id: i64) -> Result<bool> {
    Ok(tx.prepare_cached(
        "SELECT 1 WHERE EXISTS (
            SELECT 1 FROM token_activity copy
            WHERE copy.source_id = ?2 AND NOT EXISTS (
                SELECT 1 FROM token_activity own
                WHERE own.source_id = ?1 AND own.session_id = copy.session_id AND own.call_id = copy.call_id
                  AND (own.timestamp_ms, own.day, own.payload) = (copy.timestamp_ms, copy.day, copy.payload)
            )
         ) OR EXISTS (
            SELECT 1 FROM execution_observations copy
            WHERE copy.source_id = ?2 AND NOT EXISTS (
                SELECT 1 FROM execution_observations own WHERE own.source_id = ?1
                  AND own.position = copy.position AND own.session_id = copy.session_id
                  AND (own.timestamp_ms, own.call_id, own.end, own.is_output)
                      IS NOT DISTINCT FROM
                      (copy.timestamp_ms, copy.call_id, copy.end, copy.is_output)
                  AND ((own.name, own.namespace) IS NOT DISTINCT FROM (copy.name, copy.namespace)
                       OR (own.is_output = 0 AND own.timestamp_ms <= ?3
                           AND (own.name IS NULL OR copy.name IS NULL)))
            )
         ) OR EXISTS (
            SELECT 1 FROM execution_process copy
            WHERE copy.source_id = ?2 AND NOT EXISTS (
                SELECT 1 FROM execution_process own WHERE own.source_id = ?1
                  AND own.position = copy.position AND own.process = copy.process
            )
         )",
    )?.exists(params![
        owner_id,
        copy_id,
        chrono::Local::now().timestamp_millis()
            - crate::usage_history::structured::execution_observations::LIST_MS,
    ])?)
}
