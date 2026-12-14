//! 手机端的会话列表增量协议。游标和版本是两回事：游标向后翻页，版本标识手机已持有的窗口。
//! 每次对账仍按桌面的真实分页核对成员关系（归档、删除、跨页移动）；网络只传变化的行。
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{Context, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{devices::Principal, service::RemoteService};

// 不保存会话正文。限制缓存与单次桌面查询数量，超出时保留原客户端的游标分页行为。
const MAX_WINDOWS: usize = 32;
const MAX_PAGES: usize = 12;

type DigestMap = HashMap<String, [u8; 32]>;

struct Snapshot {
    version: String,
    scope: [u8; 32],
    hashes: DigestMap,
    pages: usize,
    next: Option<String>,
}

#[derive(Default)]
pub(super) struct MobileIndex(Mutex<VecDeque<Arc<Snapshot>>>);

impl MobileIndex {
    fn lookup(&self, version: Option<&str>, scope: &[u8; 32], cursor: Option<&str>) -> Option<Arc<Snapshot>> {
        let version = version?;
        let cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        cache.iter().find(|s| {
            s.version == version && &s.scope == scope && (cursor.is_none() || cursor == s.next.as_deref())
        }).cloned()
    }

    fn encode(&self, previous: Option<&Snapshot>, scope: [u8; 32], append: bool, pages: usize, rows: Vec<Value>, next: Option<String>) -> Value {
        let mut hashes = if append { previous.map(|s| s.hashes.clone()).unwrap_or_default() } else { DigestMap::new() };
        let mut changed = Vec::new();
        for row in rows {
            let Some(id) = row["id"].as_str() else { continue };
            let hash: [u8; 32] = Sha256::digest(row.to_string().as_bytes()).into();
            hashes.insert(id.to_owned(), hash);
            if previous.and_then(|s| s.hashes.get(id)) != Some(&hash) { changed.push(row); }
        }
        let removed: Vec<&String> = previous.into_iter().flat_map(|s| s.hashes.keys()).filter(|id| !hashes.contains_key(*id)).collect();
        let snapshot = Arc::new(Snapshot { version: uuid::Uuid::new_v4().to_string(), scope, hashes, pages, next });
        let result = json!({"threads":changed, "removed":removed, "base":previous.map(|s| &s.version),
            "version":snapshot.version, "pages":pages, "nextCursor":snapshot.next});
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        cache.push_back(snapshot);
        if cache.len() > MAX_WINDOWS { cache.pop_front(); }
        result
    }
}

impl RemoteService {
    pub(super) async fn mobile_threads(&self, principal: &Principal, cursor: Option<&str>, query: &str, archived: bool, version: Option<&str>) -> anyhow::Result<Value> {
        let scope = Sha256::digest(json!([principal.describe(),query,archived]).to_string().as_bytes()).into();
        let previous = self.mobile_index.lookup(version, &scope, cursor);
        let append = cursor.is_some();
        // 翻页时原版本已过期，只补当前页，不把孤立的一页当作新的完整基线。
        if append && previous.as_ref().is_none_or(|s| s.pages >= MAX_PAGES) {
            return self.find_threads(cursor,query,archived).await;
        }
        let mut pages = if append { previous.as_ref().map_or(0, |s| s.pages) } else { 0 };
        let target = if append { pages + 1 } else { previous.as_ref().map_or(1, |s| s.pages) };
        let mut rows = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut next = cursor.map(str::to_owned);
        while pages < target {
            let page = self.find_threads(next.as_deref(),query,archived).await?;
            for row in page["threads"].as_array().context("会话列表格式错误")? {
                if let Some(id) = row["id"].as_str() {
                    if ids.insert(id.to_owned()) { rows.push(row.clone()); }
                }
            }
            pages += 1;
            let after = page["nextCursor"].as_str().filter(|s| !s.is_empty());
            ensure!(after.is_none() || after != next.as_deref(), "会话分页游标异常");
            next = after.map(str::to_owned);
            if next.is_none() { break; }
        }
        let mut result = self.mobile_index.encode(previous.as_deref(),scope,append,pages,rows,next);
        let mut me = principal.describe();
        me["host"] = json!(super::host_display_name());
        result["viewer"] = me;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_cover_append_update_remove_and_isolation() {
        let cache = MobileIndex::default();
        let row = |id: &str, n: i32| json!({"id":id,"updatedAt":n});
        let a = cache.encode(None,[1;32],false,1,vec![row("a",1)],Some("page2".into()));
        let token = a["version"].as_str();
        assert!(cache.lookup(token,&[2;32],None).is_none());
        assert!(cache.lookup(token,&[1;32],Some("wrong")).is_none());
        let first = cache.lookup(token,&[1;32],Some("page2")).unwrap();
        let b = cache.encode(Some(&first),[1;32],true,2,vec![row("b",2),row("c",3)],None);
        assert_eq!(b["removed"],json!([]));
        let both = cache.lookup(b["version"].as_str(),&[1;32],None).unwrap();
        let c = cache.encode(Some(&both),[1;32],false,2,vec![row("a",1),row("c",4),row("d",5)],None);
        assert_eq!(c["threads"],json!([row("c",4),row("d",5)]));
        assert_eq!(c["removed"],json!(["b"]));
        let last = cache.lookup(c["version"].as_str(),&[1;32],None).unwrap();
        let same = cache.encode(Some(&last),[1;32],false,2,vec![row("a",1),row("c",4),row("d",5)],None);
        assert_eq!(same["threads"],json!([]));
        assert_eq!(same["removed"],json!([]));
        for _ in 0..MAX_WINDOWS { cache.encode(None,[1;32],false,1,vec![],None); }
        assert!(cache.lookup(token,&[1;32],None).is_none());
    }
}
