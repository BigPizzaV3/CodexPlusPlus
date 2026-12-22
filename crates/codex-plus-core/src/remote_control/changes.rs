//! 会话索引事件。桌面只订阅一次，浏览器、手机和加加共用唤醒信号；不把会话内容写入事件游标。
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use super::service::RemoteService;

pub(super) struct Changes {
    epoch: uuid::Uuid,
    serial: watch::Sender<u64>,
    started: OnceLock<()>,
    dirty: Mutex<HashSet<String>>,
}

impl Changes {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: uuid::Uuid::new_v4(), serial: watch::channel(0).0,
            started: OnceLock::new(), dirty: Mutex::new(HashSet::new()),
        })
    }

    pub(super) fn notify(&self, ids: impl IntoIterator<Item = String>) {
        let mut dirty = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
        for id in ids {
            if dirty.len() >= 256 { break; }
            dirty.insert(id);
        }
        drop(dirty);
        self.serial.send_modify(|counter| *counter = counter.wrapping_add(1));
    }

    pub fn take_dirty(&self) -> HashSet<String> {
        std::mem::take(&mut *self.dirty.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn sidecar(self: &Arc<Self>, mut events: broadcast::Receiver<Value>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let event = match events.recv().await {
                    Ok(v) => v,
                    Err(broadcast::error::RecvError::Lagged(_)) => Value::Null,
                    Err(broadcast::error::RecvError::Closed) => return,
                };
                if !event.is_null() && !matches!(event["method"].as_str(), Some("thread/started" | "thread/archived" | "thread/unarchived" | "thread/deleted" | "thread/name/updated" | "thread/status/changed" | "thread/readState/changed" | "thread/queue/changed" | "thread/reverted" | "turn/started" | "turn/completed" | "serverRequest/resolved")) && event.get("id").is_none() { continue; }
                let Some(changes) = weak.upgrade() else { break };
                let id = event.pointer("/params/threadId").or_else(|| event.pointer("/params/thread/id")).and_then(Value::as_str);
                changes.notify(id.map(str::to_owned));
            }
        });
    }

    pub fn subscribe(&self, service: &Arc<RemoteService>) -> watch::Receiver<u64> {
        let rx = self.serial.subscribe();
        self.started.get_or_init(|| { tokio::spawn(monitor(Arc::downgrade(service))); });
        rx
    }

    pub async fn wait(&self, service: &Arc<RemoteService>, since: Option<&str>, idle: bool) -> Value {
        let mut rx = self.subscribe(service);
        let cursor = |serial: u64| format!("{}:{serial}", self.epoch);
        let start = cursor(*rx.borrow_and_update());
        if since == Some(start.as_str()) {
            let _ = tokio::time::timeout(Duration::from_secs(if idle { 40 } else { 14 }), rx.changed()).await;
        }
        let latest = cursor(*rx.borrow());
        json!({"changed":since.is_some_and(|s| s != latest),"cursor":latest})
    }
}

async fn monitor(service: Weak<RemoteService>) {
    let mut last = tokio::time::Instant::now();
    let mut desktop_cursor = Value::Null;
    loop {
        let Some(host) = service.upgrade() else { break };
        if host.changes.serial.receiver_count() == 0 {
            drop(host);
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let desktop = host.desktop().await;
        drop(host);
        let response = match desktop {
            Some(bridge) => bridge.call("changes", json!({"since":desktop_cursor})).await.ok().flatten(),
            None => None,
        };
        let Some(host) = service.upgrade() else { break };
        if let Some(event) = response {
            let changed = event["cursor"] != desktop_cursor;
            desktop_cursor = event["cursor"].clone();
            if changed || last.elapsed() >= Duration::from_secs(45) {
                let ids = event["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
                host.changes.notify(ids);
                last = tokio::time::Instant::now();
            }
            drop(host);
            tokio::time::sleep(Duration::from_millis(180)).await;
        } else {
            // 旧版、重载或独立侧车：保留低频对账，不能让掉线后的界面永远停在旧数据。
            desktop_cursor = Value::Null;
            if last.elapsed() >= Duration::from_secs(10) {
                host.changes.notify([]);
                last = tokio::time::Instant::now();
            }
            drop(host);
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
}
