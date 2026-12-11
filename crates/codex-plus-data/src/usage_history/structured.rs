//! 共享后台索引：正文留在后台，只向拓展提供用量和已完成工具回执。
use super::{Aggregate, CacheAccounting, Query, Record, Tokens, file_identity};
use chrono::{DateTime, Duration as Days, Local, NaiveDate};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub(super) mod execution_detail;
mod executions;
mod index_budget;
mod live_receipts;
mod native_endpoints;
mod oversized;
mod provider_cache;
mod provider_capture;
mod segments;
mod supplier_evidence;
mod terminal_receipts;
mod token_checkpoint;
mod tool_receipts;

const RETENTION_DAYS: i64 = 365;
const MAX_ACTIVITY: usize = 12_000;
const MAX_EVENTS: usize = 100_000;
const MAX_TERMINAL_RECEIPTS: usize = 2 * MAX_EVENTS;
// 单行保护与文件大小无关；所有文件均可增量读取。巨大正文不传入渲染进程。
const MAX_LINE: usize = 16 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_MATCH_WINDOW_MS: i64 = 30_000;
const DELAYED_REQUEST_MATCH_WINDOW_MS: i64 = 120_000;
const REQUEST_SUPPLIER_PROOF: &str = "request-log-recovered-supplier-only";
const SESSION_PROVIDER_INFERENCE: &str = "session-context-inferred";
const MODEL_NAMESPACE_INFERENCE: &str = "model-namespace";

fn provider_inference(source: Option<&str>) -> Option<&'static str> {
    match source {
        Some(SESSION_PROVIDER_INFERENCE) => Some(SESSION_PROVIDER_INFERENCE),
        Some(MODEL_NAMESPACE_INFERENCE) => Some(MODEL_NAMESPACE_INFERENCE),
        _ => None,
    }
}

fn observed_file_identity(path: &Path, metadata: &fs::Metadata) -> io::Result<Option<(u64, u64)>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let _ = metadata;
        let file = fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)?;
        codex_plus_core::codex_sqlite::opened_file_identity(&file).map(Some)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(file_identity(metadata))
    }
}

fn read_evidence_document<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    let stamp = |metadata: &fs::Metadata, identity| {
        (metadata.len(), metadata.modified().ok(), identity)
    };
    let path_stamp = |metadata: &fs::Metadata| -> anyhow::Result<_> {
        anyhow::ensure!(metadata.is_file(), "evidence type");
        let identity = observed_file_identity(path, metadata)?
            .ok_or_else(|| anyhow::anyhow!("evidence file identity unavailable"))?;
        Ok(stamp(metadata, identity))
    };
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let before = path_stamp(&metadata)?;
    let file = File::open(path)?;
    let opened_stamp = || -> io::Result<_> {
        Ok(stamp(
            &file.metadata()?,
            codex_plus_core::codex_sqlite::opened_file_identity(&file)?,
        ))
    };
    anyhow::ensure!(opened_stamp()? == before, "evidence replaced");
    let mut input = BufReader::new(&file).take(before.0);
    let document = serde_json::from_reader(&mut input)?;
    anyhow::ensure!(
        input.limit() == 0
            && opened_stamp()? == before
            && path_stamp(&fs::symlink_metadata(path)?)? == before,
        "evidence changed"
    );
    Ok(Some(document))
}

#[derive(Clone, Default, serde::Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct RequestEvidence {
    id: String,
    thread_id: String,
    model: String,
    upstream_model: String,
    relay_id: String,
    relay_name: String,
    success: bool,
    state: String,
    status_code: u16,
    timestamp_ms: i64,
    started_at_ms: i64,
    attempts: Option<u32>,
    auto_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_response_evidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    final_response_id: Option<String>,
    usage: Option<RequestEvidenceUsage>,
    #[serde(
        default,
        deserialize_with = "request_agent",
        skip_serializing_if = "String::is_empty"
    )]
    agent: String,
}

fn request_agent<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let agent = Option::<String>::deserialize(deserializer)?.unwrap_or_default();
    let agent = agent.trim();
    Ok(if agent.eq_ignore_ascii_case("codex") {
        String::new()
    } else {
        agent.to_owned()
    })
}

#[derive(Clone, Copy, Default, serde::Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct RequestEvidenceUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached_tokens_known: Option<bool>,
    #[serde(deserialize_with = "observed_reasoning", skip_serializing_if = "Option::is_none")]
    reasoning_tokens: Option<u64>,
}

fn observed_reasoning<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    // 网关也用 0 表示上游未提供推理计数。
    Ok(Option::<u64>::deserialize(deserializer)?.filter(|&count| count > 0))
}

#[derive(Clone, Hash, serde::Serialize, Deserialize, PartialEq, Eq)]
struct RequestMatchKey {
    session: String,
    model: String,
    input: u64,
    output: u64,
    cached: u64,
}

impl RequestMatchKey {
    fn counts_key(&self) -> Self {
        Self {
            model: String::new(),
            ..self.clone()
        }
    }
}

struct RequestSessionAliases {
    canonical: HashMap<String, Option<String>>,
}

impl RequestSessionAliases {
    fn identity(session: &str) -> String {
        super::normalize_session_id(session).unwrap_or_else(|| session.to_owned())
    }

    fn new(aliases: &BTreeMap<String, String>) -> Self {
        Self::from_pairs(aliases.iter())
    }

    fn from_pairs<'a>(aliases: impl Iterator<Item = (&'a String, &'a String)>) -> Self {
        let mut edges: HashMap<String, String> = HashMap::new();
        let mut neighbors: HashMap<String, Vec<String>> = HashMap::new();
        let mut conflicts = HashSet::new();
        for (alias, target) in aliases {
            let alias = Self::identity(alias);
            let target = Self::identity(target);
            if alias.is_empty() || target.is_empty() {
                conflicts.insert(alias.clone());
                conflicts.insert(target.clone());
            }
            if edges
                .insert(alias.clone(), target.clone())
                .is_some_and(|old| old != target)
            {
                conflicts.insert(alias.clone());
            }
            neighbors
                .entry(alias.clone())
                .or_default()
                .push(target.clone());
            neighbors.entry(target).or_default().push(alias);
        }
        let mut canonical = HashMap::new();
        for start in neighbors.keys() {
            if canonical.contains_key(start) {
                continue;
            }
            let mut pending = vec![start.clone()];
            let mut component = HashSet::new();
            let mut terminal = None;
            let mut invalid = false;
            while let Some(session) = pending.pop() {
                if !component.insert(session.clone()) {
                    continue;
                }
                invalid |= conflicts.contains(&session);
                // 自指是正常文件名与会话头一致的声明；多节点循环没有终点。
                if edges.get(&session).is_none_or(|target| target == &session) {
                    invalid |= terminal.replace(session.clone()).is_some();
                }
                pending.extend(neighbors[&session].iter().cloned());
            }
            let resolved = terminal.filter(|_| !invalid);
            for session in component {
                canonical.insert(session, resolved.clone());
            }
        }
        Self { canonical }
    }

    fn resolve(&self, session: &str) -> Option<String> {
        let session = Self::identity(session);
        if session.is_empty() {
            return None;
        }
        self.canonical
            .get(&session)
            .cloned()
            .unwrap_or(Some(session))
    }
}

fn request_base_model(model: &str) -> &str {
    if codex_plus_core::aggregate_catalog::is_aggregate_model(model) {
        model.split_once('/').map_or(model, |(_, model)| model)
    } else {
        model
    }
}

fn unknown_provider(provider: &str) -> bool {
    let provider = provider.trim();
    provider.is_empty()
        || [
            "custom",
            "codex_plus_managed",
            "codex-plus-gateway",
            "unknown",
            "null",
            "undefined",
        ]
        .iter()
        .any(|generic| provider.eq_ignore_ascii_case(generic))
}

fn unknown_model(model: &str) -> bool {
    let model = model.trim();
    if codex_plus_core::aggregate_catalog::is_aggregate_model(model) {
        return false;
    }
    model.is_empty()
        || ["unknown", "default", "null", "undefined", "auto"]
            .iter()
            .any(|placeholder| model.eq_ignore_ascii_case(placeholder))
        || model
            .split_once('/')
            .is_some_and(|(namespace, _)| namespace.eq_ignore_ascii_case("group"))
}

impl RequestEvidence {
    fn legacy_projection(&self) -> Self {
        let mut projection = self.clone();
        projection.final_response_id = None;
        if let Some(usage) = &mut projection.usage {
            usage.cached_tokens_known = None;
            usage.reasoning_tokens = None;
        }
        projection
    }

    fn known_cached(&self) -> Option<u64> {
        let usage = self.usage?;
        let cached = usage.cached_tokens?;
        usage
            .cached_tokens_known
            .unwrap_or(
                cached > 0 || self.final_response_evidence.as_deref() == Some("final-response-v1"),
            )
            .then_some(cached)
    }

    // 同一次完成请求跨格式重读：只补缺失的回执和附加计数，不覆盖已知证据。
    fn merge_observation<'a>(&'a self, other: &Self) -> Option<std::borrow::Cow<'a, Self>> {
        use std::borrow::Cow;
        if !self.valid_observation()
            || !other.valid_observation()
            || self.id != other.id
            || self.thread_id != other.thread_id
            || self.model != other.model
            || self.upstream_model != other.upstream_model
            || self.relay_id != other.relay_id
            || self.agent != other.agent
            || self.success != other.success
            || self.state != other.state
            || self.status_code != other.status_code
            || self.timestamp_ms != other.timestamp_ms
            || self.started_at_ms != other.started_at_ms
            || self.attempts != other.attempts
            || self.auto_retries != other.auto_retries
            || self.final_response_evidence != other.final_response_evidence
            || self
                .final_response_id
                .as_ref()
                .zip(other.final_response_id.as_ref())
                .is_some_and(|(a, b)| a != b)
            || self.usage.map(|u| (u.input_tokens, u.output_tokens))
                != other.usage.map(|u| (u.input_tokens, u.output_tokens))
        {
            return None;
        }
        let mut merged = Cow::Borrowed(self);
        if let (Some(saved), Some(incoming)) = (self.usage, other.usage) {
            let (left, right) = (self.known_cached(), other.known_cached());
            if left.zip(right).is_some_and(|(a, b)| a != b)
                || saved
                    .reasoning_tokens
                    .zip(incoming.reasoning_tokens)
                    .is_some_and(|(a, b)| a != b)
            {
                return None;
            }
            let usage = RequestEvidenceUsage {
                reasoning_tokens: saved.reasoning_tokens.or(incoming.reasoning_tokens),
                ..if left.is_none() && right.is_some() {
                    incoming
                } else {
                    saved
                }
            };
            if usage != saved {
                merged.to_mut().usage = Some(usage);
            }
        }
        if self.final_response_id.is_none() && other.final_response_id.is_some() {
            merged
                .to_mut()
                .final_response_id
                .clone_from(&other.final_response_id);
        }
        Some(merged)
    }

    fn provider_name(&self) -> &str {
        if self.relay_name.trim().is_empty() {
            &self.relay_id
        } else {
            &self.relay_name
        }
    }

    fn could_be_success(&self) -> bool {
        !self.thread_id.is_empty()
            && self.agent.is_empty()
            && self.success
            && self.state == "success"
            && (200..300).contains(&self.status_code)
            && self.timestamp_ms > 0
    }

    fn could_fit_counts(&self, input: u64, output: u64, cached: u64) -> bool {
        self.usage.is_none_or(|usage| {
            usage.input_tokens.is_none_or(|count| count <= input)
                && usage.output_tokens.is_none_or(|count| count <= output)
                && self.known_cached().is_none_or(|count| count <= cached)
        })
    }

    fn valid_request(&self) -> bool {
        self.success
            && self.state == "success"
            && (200..300).contains(&self.status_code)
            && self.valid_proxy_identity()
    }

    fn valid_proxy_identity(&self) -> bool {
        !self.id.is_empty()
            && !self.thread_id.is_empty()
            && self.agent.is_empty()
            && self
                .attempts
                .zip(self.auto_retries)
                .is_some_and(|(attempts, retries)| retries < attempts)
            && self.started_at_ms > 0
            && self.timestamp_ms >= self.started_at_ms
    }

    fn valid_capture(&self) -> bool {
        self.success && self.valid_observation()
    }

    fn valid_observation(&self) -> bool {
        // 中断请求可能已有上游计量；留存原始事实，但不得用作成功回执。
        let metered_failure = !self.success
            && self.state == "failed"
            && self.usage.is_some()
            && self.final_response_evidence.is_none()
            && self.final_response_id.is_none();
        if !(self.valid_request() || metered_failure && self.valid_proxy_identity())
            || self.actual_model().is_none()
            || self
                .final_response_id
                .as_ref()
                .is_some_and(String::is_empty)
        {
            return false;
        }
        // 成功但未返回用量的请求仍参与竞争，只有完整计数能产生匹配键。
        let Some(usage) = self.usage else { return true };
        let RequestEvidenceUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_tokens,
            cached_tokens_known,
            ..
        } = usage
        else {
            return false;
        };
        cached_tokens.is_none_or(|cached| cached <= input)
            && !(cached_tokens_known == Some(true) && cached_tokens.is_none())
            && !(cached_tokens_known == Some(false) && cached_tokens.is_some_and(|n| n > 0))
            && input.saturating_add(output) > 0
    }

    fn valid_request_counts(&self) -> bool {
        self.valid_capture() && self.known_cached().is_some()
    }

    fn keys(&self) -> Vec<RequestMatchKey> {
        self.keys_with_cached(self.known_cached())
    }

    fn keys_with_cached(&self, cached: Option<u64>) -> Vec<RequestMatchKey> {
        let Some(cached) = cached.filter(|_| self.valid_capture()) else {
            return Vec::new();
        };
        let Some(RequestEvidenceUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..
        }) = self.usage
        else {
            return Vec::new();
        };
        let mut models: Vec<_> = [&self.model, &self.upstream_model]
            .into_iter()
            .filter(|model| !unknown_model(model))
            .map(String::as_str)
            .collect();
        models.dedup();
        models.push("");
        models
            .into_iter()
            .map(|model| RequestMatchKey {
                session: self.thread_id.clone(),
                model: model.to_owned(),
                input,
                output,
                cached,
            })
            .collect()
    }

    fn actual_model(&self) -> Option<&str> {
        let model = self.upstream_model.as_str();
        (!unknown_model(model) && !unknown_provider(&self.relay_id)).then_some(model)
    }
}

#[derive(Clone, serde::Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct VerifiedAttribution {
    key: RequestMatchKey,
    at: i64,
    request: RequestEvidence,
    rejected: bool,
    // 旧缓存只保存 rejected，缺少原因时不能推断为计数歧义。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ambiguity_rejected: bool,
    #[serde(default, skip_serializing_if = "is_legacy_request_proof")]
    version: u8,
}

fn is_legacy_request_proof(version: &u8) -> bool {
    *version == 0
}

#[derive(Default)]
struct RequestEvidenceCache {
    collision_families: HashSet<[u8; 32]>,
    deferred_rollout_events: HashSet<[u8; 32]>,
    path: PathBuf,
    stamp: Option<(u64, Option<SystemTime>, Option<(u64, u64)>)>,
    records: Vec<RequestEvidence>,
    context_records: Vec<RequestEvidence>,
    replay_window: Option<(i64, i64)>,
    capture_snapshot: Option<codex_plus_core::request_log::RequestLogSnapshot>,
    captured_start: Option<usize>,
    captured_complete: Option<HashSet<[u8; 32]>>,
    legacy_uncovered: HashSet<[u8; 32]>,
    captured_rejected: HashSet<String>,
    captured_coverage_error: Option<String>,
    captured_id_check_error: Option<String>,
    verified: HashMap<[u8; 32], VerifiedAttribution>,
    reads: u64,
    bytes_read: u64,
}

impl RequestEvidenceCache {
    pub(super) fn restore_verified(
        &mut self,
        retained: impl IntoIterator<Item = ([u8; 32], VerifiedAttribution)>,
    ) {
        self.verified.retain(|_, saved| saved.rejected);
        for (id, saved) in retained {
            if let Some(previous) = self.verified.get_mut(&id) {
                if *previous != saved {
                    previous.rejected = true;
                    previous.ambiguity_rejected &= (!saved.rejected || saved.ambiguity_rejected)
                        && previous.key == saved.key
                        && previous.at == saved.at
                        && previous.request.merge_observation(&saved.request).is_some();
                }
            } else {
                self.verified.insert(id, saved);
            }
        }
    }

    fn reject_conflicting_event(&mut self, event: &UsageEvent) {
        if let Some(saved) = self.verified.get_mut(&event.id) {
            saved.rejected = true;
            saved.ambiguity_rejected = false;
        } else if let Ok(at) = DateTime::parse_from_rfc3339(&event.timestamp) {
            self.verified.insert(
                event.id,
                VerifiedAttribution {
                    key: RequestMatchKey {
                        session: String::new(),
                        model: String::new(),
                        input: 0,
                        output: 0,
                        cached: 0,
                    },
                    at: at.timestamp_millis(),
                    request: RequestEvidence::default(),
                    rejected: true,
                    ambiguity_rejected: false,
                    version: 1,
                },
            );
        }
    }

    fn supplement_missing_session_models(
        &self,
        sessions: &mut BTreeMap<String, Value>,
        unavailable: &HashSet<String>,
        aliases: &RequestSessionAliases,
        now: i64,
    ) {
        let mut models: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        let mut valid = BTreeMap::new();
        let mut ids = HashSet::new();
        let mut blocked = HashSet::new();
        for record in &self.records {
            if !ids.insert(record.id.as_str()) || record.keys().is_empty() {
                blocked.insert(record.id.as_str());
            }
        }
        for record in &self.records {
            if super::normalize_session_id(&record.thread_id).is_none()
                || aliases
                    .resolve(&record.thread_id)
                    .is_none_or(|session| unavailable.contains(&session))
                || sessions
                    .get(&record.thread_id)
                    .and_then(|info| info["model"].as_str())
                    .is_some_and(|model| !unknown_model(model))
            {
                continue;
            }
            let model = record.model.as_str();
            let entry = models.entry(&record.thread_id).or_insert(Some(model));
            if unknown_model(model) || *entry != Some(model) {
                *entry = None;
            }
            if !blocked.contains(record.id.as_str())
                && record.timestamp_ms <= now
                && now.saturating_sub(record.timestamp_ms) <= 10 * 60 * 1000
            {
                let latest = valid.entry(record.thread_id.as_str()).or_insert(0);
                *latest = (*latest).max(record.timestamp_ms);
            }
        }
        let mut recent: Vec<_> = valid
            .into_iter()
            .filter(|(session, _)| models.get(session).copied().flatten().is_some())
            .collect();
        recent.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        for (session, _) in recent.into_iter().take(16) {
            let Some(model) = models.get(session).copied().flatten() else {
                continue;
            };
            let model = request_base_model(model);
            if unknown_model(model) {
                continue;
            }
            // 仅补缺失模型，保留已落盘的角色/供应商；不产生用量或供应商推断。
            let info = sessions
                .entry(session.to_owned())
                .or_insert_with(|| json!({}));
            info["model"] = json!(model);
            info["modelSource"] = json!("request-log-single-model");
        }
    }

    fn refresh(&mut self, path: &Path) {
        self.refresh_log(path, false);
    }

    fn refresh_log(&mut self, path: &Path, capturing: bool) {
        if let Some(start) = self.captured_start.take() {
            self.records.truncate(start);
        }
        self.context_records.clear();
        if self.path != path {
            // 首次绑定日志路径时保留刚恢复的事务快照；切换日志来源仍清空旧缓存。
            let verified = if self.path.as_os_str().is_empty() {
                std::mem::take(&mut self.verified)
            } else {
                HashMap::new()
            };
            *self = Self {
                path: path.to_owned(),
                verified,
                ..Self::default()
            };
        }
        self.bytes_read = 0;
        let Ok(guard) = codex_plus_core::request_log::lock_request_log() else {
            self.records.clear();
            self.replay_window = None;
            self.capture_snapshot = None;
            self.stamp = None;
            return;
        };
        let metadata = fs::symlink_metadata(path).ok().filter(|m| m.is_file());
        let stamp = metadata
            .as_ref()
            .map(|m| (m.len(), m.modified().ok(), file_identity(m)));
        if self.stamp == stamp {
            return;
        }
        self.stamp = stamp;
        self.records.clear();
        self.replay_window = None;
        self.capture_snapshot = None;
        let Some(metadata) = metadata else {
            return;
        };
        let Ok(mut file) = File::open(path) else {
            self.stamp = None;
            return;
        };
        if file
            .metadata()
            .ok()
            .is_none_or(|m| file_identity(&m) != file_identity(&metadata))
        {
            self.stamp = None;
            return;
        }
        self.reads += 1;
        // 活跃采集期间写入方只追加，固定长度快照无需锁住整个读取过程。
        let guard = (!capturing).then_some(guard);
        let mut contents = Vec::new();
        let read_result = (&mut file).take(metadata.len()).read_to_end(&mut contents);
        drop(guard);
        if read_result.is_err() || contents.len() as u64 != metadata.len() {
            self.stamp = None;
            return;
        }
        self.bytes_read = contents.len() as u64;
        let (records, replay) = Self::parse_log(&contents);
        // 采集器保留固定长度快照；之后的追加留给下一轮采集。
        if !capturing && fs::symlink_metadata(path)
            .ok()
            .map(|m| (m.len(), m.modified().ok(), file_identity(&m))) != stamp
        {
            self.stamp = None;
            return;
        }
        self.records = records;
        self.replay_window = replay;
        if capturing {
            self.capture_snapshot =
                codex_plus_core::request_log::RequestLogSnapshot::new(file, &contents);
        }
    }

    fn parse_log(contents: &[u8]) -> (Vec<RequestEvidence>, Option<(i64, i64)>) {
        #[derive(Deserialize)]
        struct Identity {
            id: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PhysicalEntry {
            #[serde(flatten)]
            request: RequestEvidence,
            appended_at_ms: Option<i64>,
        }
        let mut timed_rows = contents.ends_with(b"\n");
        let mut first_append = None;
        let mut last_append = None;
        let mut records = Vec::new();
        for line in contents.split_inclusive(|&byte| byte == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            let record = serde_json::from_slice::<PhysicalEntry>(line)
                .ok()
                .map(|entry| {
                    if let Some(at) = entry.appended_at_ms {
                        timed_rows &= at >= entry.request.timestamp_ms
                            && last_append.is_none_or(|prior| prior <= at);
                        first_append.get_or_insert(at);
                        last_append = Some(at);
                    } else if first_append.is_some() {
                        timed_rows = false;
                    }
                    entry.request
                })
                .or_else(|| {
                    // 字段损坏但身份明确时，撤销该 ID 的旧证明。
                    serde_json::from_slice::<Identity>(line)
                        .ok()
                        .map(|identity| RequestEvidence {
                            id: identity.id,
                            ..Default::default()
                        })
                });
            timed_rows &= record
                .as_ref()
                .is_some_and(|r| !r.id.is_empty() && r.timestamp_ms > 0);
            if let Some(record) = record {
                records.push(record);
            }
        }
        let replay = if timed_rows && let (Some(first), Some(last)) = (first_append, last_append) {
            // 首尾毫秒允许同刻追加；旧格式单份尾部无法证明何时裁去了前缀。
            let first = first.saturating_add(1);
            let last = last.saturating_sub(1);
            (first <= last).then_some((first, last))
        } else {
            None
        };
        (records, replay)
    }

    fn supplement_captured(
        &mut self,
        events: &[UsageEvent],
        aliases: &BTreeMap<String, String>,
        cache: &provider_cache::ProviderCache,
    ) -> (usize, bool) {
        if let Some(start) = self.captured_start.take() {
            self.records.truncate(start);
        }
        self.context_records.clear();
        self.captured_complete = Some(HashSet::new());
        self.legacy_uncovered.clear();
        self.captured_coverage_error = None;
        let aliases = RequestSessionAliases::new(aliases);
        let mut source_aliases: HashMap<String, Vec<String>> = HashMap::new();
        for alias in aliases.canonical.keys() {
            if let Some(target) = aliases.resolve(alias) {
                if &target != alias {
                    source_aliases
                        .entry(target)
                        .or_default()
                        .push(alias.clone());
                }
            }
        }
        let mut targets: BTreeMap<String, Vec<(i64, [u8; 32])>> = BTreeMap::new();
        for event in events.iter().filter(|e| {
            !e.context_conflicts.any()
                && !e.count_uncertain
                && !e.count_incomplete
                && (e.delta.cached_known
                    || e.native_response_id.is_some()
                    || unknown_provider(&e.provider))
        }) {
            let Some(session) = aliases.resolve(&event.session) else {
                continue;
            };
            let Ok(at) = DateTime::parse_from_rfc3339(&event.timestamp) else {
                continue;
            };
            let at = at.timestamp_millis();
            targets.entry(session).or_default().push((at, event.id));
        }
        if targets.is_empty() {
            return (0, false);
        }
        let mut coverage = match cache.proxy_coverage() {
            Ok(coverage) => coverage,
            Err(error) => {
                self.captured_coverage_error = Some(format!("read proxy coverage: {error:#}"));
                self.legacy_uncovered
                    .extend(events.iter().map(|event| event.id));
                return (0, true);
            }
        };
        coverage.extend(self.replay_window);
        // refresh 每轮丢弃旧补充；文件 stamp 不承担完成缓存的更新通知。
        self.captured_start = Some(self.records.len());
        let mut observed: HashMap<_, _> = self
            .records
            .iter()
            .enumerate()
            .map(|(index, r)| (r.id.clone(), index))
            .collect();
        let mut recovered = 0;
        let mut limited = false;
        for (session, events) in targets {
            let since = events
                .iter()
                .map(|(at, _)| *at)
                .min()
                .unwrap()
                .saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS);
            let until = events
                .iter()
                .map(|(at, _)| *at)
                .max()
                .unwrap()
                .saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS);
            let mut sources = source_aliases.remove(&session).unwrap_or_default();
            sources.push(session);
            sources.sort();
            let mut rows = Vec::new();
            let mut complete = true;
            let mut floor = 0;
            for source in sources {
                // 窗口外最近的请求供后续上下文推断，精确归属仍使用原匹配窗口。
                match cache.captured_proxy_context(&source, since, until, true) {
                    Ok(batch) => {
                        complete &= batch.complete;
                        floor = floor.max(batch.floor);
                        rows.extend(batch.rows);
                    }
                    Err(error) => {
                        self.captured_coverage_error =
                            Some(format!("read captured requests: {error:#}"));
                        complete = false;
                        break;
                    }
                }
            }
            // 整组别名都要覆盖匹配窗口，才能确认请求唯一。
            rows.retain(|row| row.timestamp_ms >= floor);
            for row in rows {
                let context_only = !(since..=until).contains(&row.timestamp_ms);
                if let Some(&index) = observed.get(&row.id)
                    && let Some(merged) = self.records[index].merge_observation(&row)
                {
                    if !context_only
                        && let std::borrow::Cow::Owned(merged) = merged
                    {
                        self.records[index] = merged;
                    }
                    continue;
                }
                if context_only {
                    self.context_records.push(row);
                } else {
                    observed.insert(row.id.clone(), self.records.len());
                    self.records.push(row);
                }
                recovered += 1;
            }
            for (at, id) in events {
                if !coverage.iter().any(|&(first, last)| {
                    first <= at.saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS)
                        && last >= at.saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS)
                }) {
                    self.legacy_uncovered.insert(id);
                    limited = true;
                }
                if complete && at.saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS) >= floor {
                    self.captured_complete.as_mut().unwrap().insert(id);
                } else {
                    limited = true;
                }
            }
        }
        (recovered, limited)
    }

    fn attribute_with_cache(
        &mut self,
        events: &mut [UsageEvent],
        names: &mut BTreeMap<String, String>,
        aliases: &BTreeMap<String, String>,
        cache: &provider_cache::ProviderCache,
    ) -> Value {
        let checked = cache.rejected_proxy_ids(
            self.records
                .iter()
                .chain(&self.context_records)
                .chain(self.verified.values().map(|saved| &saved.request)),
        );
        self.captured_id_check_error = self.captured_coverage_error.clone();
        match checked {
            Ok(rejected) => self.captured_rejected = rejected,
            Err(error) => {
                self.captured_id_check_error =
                    Some(format!("validate rejected request IDs: {error:#}"));
                self.captured_rejected.clear();
            }
        }
        self.attribute_inner(events, names, aliases, Some(cache))
    }

    #[cfg(test)]
    fn attribute(
        &mut self,
        events: &mut [UsageEvent],
        names: &mut BTreeMap<String, String>,
        aliases: &BTreeMap<String, String>,
    ) -> Value {
        self.attribute_inner(events, names, aliases, None)
    }

    fn attribute_inner(
        &mut self,
        events: &mut [UsageEvent],
        names: &mut BTreeMap<String, String>,
        aliases: &BTreeMap<String, String>,
        cache: Option<&provider_cache::ProviderCache>,
    ) -> Value {
        use codex_plus_core::request_log::{
            FINAL_RESPONSE_EVIDENCE_V1, FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1,
        };
        let aliases = RequestSessionAliases::new(aliases);
        let cutoff = provider_cache::ProviderCache::since(
            Local::now().date_naive() - Days::days(RETENTION_DAYS - 1),
        );
        // 暂时不可读的原文件恢复后仍需补证；不会用这些证据生成任何消费记录。
        self.verified.retain(|_, saved| saved.at >= cutoff);
        let mut requests = BTreeMap::new();
        let mut blocked = self.captured_rejected.clone();
        for record in &self.records {
            if record.id.is_empty() {
                continue;
            }
            if !record.valid_capture()
                || requests.insert(record.id.clone(), record.clone()).is_some()
            {
                blocked.insert(record.id.clone());
            }
        }
        let current: HashMap<_, _> = self.records.iter().enumerate()
            .map(|(i, record)| (record.id.clone(), i))
            .collect();
        let mut legacy_zero_proofs = HashMap::new();
        for (event_id, saved) in &self.verified {
            // 旧版已验过的零只用于原事件；未知零不能为其他事件建立证明。
            if !saved.rejected
                && saved.key.cached == 0
                && saved.request.usage.is_some_and(|usage| {
                    usage.cached_tokens == Some(0) && usage.cached_tokens_known.is_none()
                })
                && saved.request.known_cached().is_none()
            {
                legacy_zero_proofs.insert(saved.request.id.clone(), *event_id);
            }
            if let Some(record) = requests.get_mut(&saved.request.id) {
                match record.merge_observation(&saved.request) {
                    None => {
                        blocked.insert(saved.request.id.clone());
                    }
                    Some(std::borrow::Cow::Owned(merged)) => *record = merged,
                    Some(std::borrow::Cow::Borrowed(_)) => {}
                }
            } else {
                requests.insert(saved.request.id.clone(), saved.request.clone());
            }
        }
        let cached_for_matching = |record: &RequestEvidence| {
            record
                .known_cached()
                .or_else(|| legacy_zero_proofs.contains_key(&record.id).then_some(0))
        };
        let mut uncertain_requests: HashMap<String, Vec<RequestEvidence>> = HashMap::new();
        for record in &self.records {
            if record.could_be_success()
                && (blocked.contains(&record.id)
                    || requests
                        .get(&record.id)
                        .is_none_or(|r| cached_for_matching(r).is_none()))
            {
                if let Some(session) = aliases.resolve(&record.thread_id) {
                    uncertain_requests
                        .entry(session)
                        .or_default()
                        .push(record.clone());
                }
            }
        }
        for records in uncertain_requests.values_mut() {
            records.sort_unstable_by_key(|record| record.timestamp_ms);
        }
        requests.retain(|id, _| !blocked.contains(id));
        let requests: Vec<_> = requests.into_values().collect();
        let request_keys: Vec<Vec<_>> = requests
            .iter()
            .map(|request| {
                request
                    .keys_with_cached(cached_for_matching(request))
                    .into_iter()
                    .filter_map(|mut key| {
                        key.session = aliases.resolve(&key.session)?;
                        Some(key)
                    })
                    .collect()
            })
            .collect();
        let mut request_index: HashMap<RequestMatchKey, Vec<(i64, usize)>> = HashMap::new();
        for (i, request) in requests.iter().enumerate() {
            if let Some(key) = request_keys[i].first() {
                request_index
                    .entry(key.counts_key())
                    .or_default()
                    .push((request.timestamp_ms, i));
            }
        }
        for entries in request_index.values_mut() {
            entries.sort_unstable();
        }
        let event_keys: Vec<_> = events
            .iter()
            .map(|event| {
                let at = DateTime::parse_from_rfc3339(&event.timestamp)
                    .ok()?
                    .timestamp_millis();
                if event.session.is_empty() || event.count_incomplete || !event.delta.cached_known {
                    return None;
                }
                Some((
                    RequestMatchKey {
                        session: aliases.resolve(&event.session)?,
                        model: if unknown_model(&event.model) {
                            String::new()
                        } else if self
                            .verified
                            .get(&event.id)
                            .is_some_and(|saved| saved.version == 0)
                        {
                            request_base_model(&event.model).to_owned()
                        } else {
                            event.model.clone()
                        },
                        input: event.delta.input_tokens,
                        output: event.delta.output_tokens,
                        cached: event.delta.cached_input_tokens,
                    },
                    at,
                ))
            })
            .collect();
        // 型号尚未确认、已知归属及子会话都参与竞争；一个请求只计一次。
        let mut event_index: HashMap<RequestMatchKey, Vec<i64>> = HashMap::new();
        for (key, at) in event_keys.iter().flatten() {
            event_index.entry(key.counts_key()).or_default().push(*at);
        }
        for times in event_index.values_mut() {
            times.sort_unstable();
        }
        let reverse_counts = |window: i64| {
            requests
                .iter()
                .zip(&request_keys)
                .map(|(request, keys)| {
                    keys.first()
                        .and_then(|key| event_index.get(&key.counts_key()))
                        .map(|times| {
                            times.partition_point(|at| {
                                *at <= request.timestamp_ms.saturating_add(window)
                            }) - times.partition_point(|at| {
                                *at < request.timestamp_ms.saturating_sub(window)
                            })
                        })
                        .unwrap_or(0)
                })
                .collect::<Vec<usize>>()
        };
        let delayed_reverse = reverse_counts(DELAYED_REQUEST_MATCH_WINDOW_MS);
        // 终态 ID 只能绑定一条原生用量与一条网关请求；拒绝的候选也参与查重。
        let mut repeated_response_ids = HashSet::new();
        let mut supplier_requests = HashMap::new();
        if events
            .iter()
            .any(|event| event.native_response_id.is_some())
        {
            let mut seen = HashSet::new();
            for id in events
                .iter()
                .filter_map(|event| event.native_response_id.as_ref().map(|proof| &*proof.id))
            {
                if !seen.insert(id) {
                    repeated_response_ids.insert(id.to_owned());
                }
            }
            let mut owners = HashMap::new();
            for request in self
                .records
                .iter()
                .chain(&requests)
                .chain(self.verified.values().map(|saved| &saved.request))
            {
                if let Some(id) = request.final_response_id.as_deref()
                    && seen.contains(id)
                    && owners
                        .insert(id, request.id.as_str())
                        .is_some_and(|old| old != request.id)
                {
                    repeated_response_ids.insert(id.to_owned());
                }
            }
            for request in &requests {
                if matches!(
                    request.final_response_evidence.as_deref(),
                    Some(FINAL_RESPONSE_EVIDENCE_V1 | FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1)
                )
                    && let Some(id) = request.final_response_id.as_deref()
                    && seen.contains(id)
                    && !repeated_response_ids.contains(id)
                {
                    supplier_requests.insert(id, request);
                }
            }
        }
        // 来源计数缺口可能藏有未知时间的事件；可定位的不确定事件只参与附近请求的竞争。
        let mut incomplete_sessions = HashSet::new();
        let mut uncertain_times: HashMap<String, Vec<i64>> = HashMap::new();
        for event in events.iter().filter(|event| {
            event.count_uncertain
                || event.count_incomplete
                || !event.delta.cached_known
                || event.context_conflicts.any()
        }) {
            let Some(session) = aliases.resolve(&event.session) else {
                continue;
            };
            let at = DateTime::parse_from_rfc3339(&event.timestamp)
                .ok()
                .map(|time| time.timestamp_millis());
            if event.count_incomplete || at.is_none() {
                incomplete_sessions.insert(session);
            } else if let Some(at) = at {
                uncertain_times.entry(session).or_default().push(at);
            }
        }
        for times in uncertain_times.values_mut() {
            times.sort_unstable();
        }
        let (mut recovered, mut tokens, mut retained) = (0usize, 0u64, 0usize);
        let (mut delayed_events, mut delayed_tokens) = (0usize, 0u64);
        let (mut model_events, mut direct_conflicts) = (0usize, 0usize);
        let mut supplier_only = 0usize;
        let mut delayed_supplier_lookup_failed = false;
        let mut missing_names = HashSet::new();
        let mut supplier_fallbacks = Vec::new();
        for (index, (event, evidence)) in events.iter_mut().zip(&event_keys).enumerate() {
            // 请求日志没有轮次身份，不能把旧证明复用于拆分后的碰撞事件。
            if self.collision_families.contains(&event.original_id) {
                continue;
            }
            if event.context_conflicts.any() {
                self.reject_conflicting_event(event);
                continue;
            }
            if let Some(saved) = self.verified.get_mut(&event.id) {
                if !unknown_provider(&event.provider) && event.provider != saved.request.relay_id {
                    saved.rejected = true;
                    saved.ambiguity_rejected = false;
                    event.provider.clear();
                    event.context_conflicts.provider = true;
                    direct_conflicts += 1;
                    continue;
                }
            }
            if self.deferred_rollout_events.contains(&event.id) {
                continue;
            }
            let mut delayed_pair = None;
            if self.captured_id_check_error.is_none()
                && unknown_provider(&event.provider)
                && !event.inherited
                && !event.count_uncertain
                && !event.count_incomplete
                && !self
                    .verified
                    .get(&event.id)
                    .is_some_and(|saved| saved.rejected && !saved.ambiguity_rejected)
                && let Some(cache) = cache
                && let Some(native) = event.native_response_id.as_ref()
                && let Some(at) = native.delayed_at
                && !repeated_response_ids.contains(&*native.id)
            {
                // 回执已按同一文件和轮次配对，只在终态时间附近查这个响应 ID。
                // 不把较早的请求加入常规计数匹配，也不重新记账。
                let since = at.saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS);
                let until = at.saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS);
                let proof = (|| -> anyhow::Result<Option<RequestEvidence>> {
                    let captured = cache.captured_proxy(&event.session, since, until)?;
                    if !captured.complete || captured.floor > since {
                        return Ok(None);
                    }
                    // 请求日志可能先于采集器看到历史回执，两边按同一终态身份合并。
                    let live = supplier_requests
                        .get(&*native.id)
                        .and_then(|request| current.get(&request.id))
                        .map(|&index| &self.records[index])
                        .filter(|row| {
                            RequestSessionAliases::identity(&row.thread_id) == event.session
                                && (since..=until).contains(&row.timestamp_ms)
                        });
                    let mut claims = captured
                        .rows
                        .iter()
                        .chain(live)
                        .filter(|row| row.final_response_id.as_deref() == Some(&*native.id));
                    let Some(request) = claims.next() else {
                        return Ok(None);
                    };
                    let mut request = std::borrow::Cow::Borrowed(request);
                    for claim in claims {
                        match request.merge_observation(claim) {
                            None => return Ok(None),
                            Some(std::borrow::Cow::Owned(merged)) => {
                                request = std::borrow::Cow::Owned(merged);
                            }
                            Some(std::borrow::Cow::Borrowed(_)) => {}
                        }
                    }
                    if !request.valid_capture()
                        || !matches!(
                            request.final_response_evidence.as_deref(),
                            Some(FINAL_RESPONSE_EVIDENCE_V1 | FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1)
                        )
                        || !request.usage.is_some_and(|usage| {
                            usage.input_tokens == Some(event.delta.input_tokens)
                                && usage.output_tokens == Some(event.delta.output_tokens)
                                && (!event.delta.cached_known
                                    || request.known_cached().is_none_or(|cached| {
                                        cached == event.delta.cached_input_tokens
                                    }))
                        })
                        || blocked.contains(&request.id)
                        || self
                            .records
                            .iter()
                            .chain(&requests)
                            .filter(|row| {
                                row.id == request.id
                                    || row.final_response_id.as_deref() == Some(&*native.id)
                            })
                            .any(|row| request.merge_observation(row).is_none())
                        || !cache
                            .rejected_proxy_ids_read_only([request.as_ref()])?
                            .is_empty()
                    {
                        return Ok(None);
                    }
                    Ok(Some(request.into_owned()))
                })();
                match proof {
                    // 只有此前保存的同一请求可以按完整回执重新核对原计量。
                    Ok(Some(request)) if self.verified.get(&event.id)
                        .is_some_and(|saved| saved.request.id == request.id)
                        && native.full_counts
                        && request.valid_request_counts()
                        && request.final_response_evidence.as_deref() == Some(FINAL_RESPONSE_EVIDENCE_V1)
                        && request.timestamp_ms.abs_diff(at) <= REQUEST_MATCH_WINDOW_MS as u64
                        && evidence.as_ref().is_some_and(|(_, event_at)| {
                            request.timestamp_ms.abs_diff(*event_at) <= DELAYED_REQUEST_MATCH_WINDOW_MS as u64
                        }) => {
                        delayed_pair = Some(request.id);
                    }
                    Ok(Some(request)) => {
                        if self.verified.get(&event.id).is_some_and(|saved| saved.rejected) {
                            continue;
                        }
                        let name = names.entry(request.relay_id.clone()).or_default();
                        if name.trim().is_empty() {
                            *name = request.provider_name().to_owned();
                        }
                        event.provider = request.relay_id;
                        event.provider_source = Some(REQUEST_SUPPLIER_PROOF.to_owned());
                        supplier_only += 1;
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => delayed_supplier_lookup_failed = true,
                }
            }
            let mut terminal_request = None;
            if self.captured_id_check_error.is_none()
                && !event.count_uncertain
                && !event.count_incomplete
                && !self
                    .verified
                    .get(&event.id)
                    .is_some_and(|saved| saved.rejected)
                && self
                    .captured_complete
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&event.id))
                && let Some(native) = event
                    .native_response_id
                    .as_ref()
                    .filter(|native| native.delayed_at.is_none())
                && let Some(request) = supplier_requests.get(&*native.id)
                && request.thread_id == event.session
                && request.usage.is_some_and(|usage| {
                    usage.input_tokens == Some(event.delta.input_tokens)
                        && usage.output_tokens == Some(event.delta.output_tokens)
                        && (!event.delta.cached_known
                            || request
                                .known_cached()
                                .is_none_or(|cached| cached == event.delta.cached_input_tokens))
                })
                && DateTime::parse_from_rfc3339(&event.timestamp).is_ok_and(|at| {
                    let at = at.timestamp_millis();
                    let supplier_only = request.final_response_evidence.as_deref()
                        == Some(FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1)
                        && request.known_cached().is_none();
                    request.started_at_ms <= at
                        && (supplier_only
                            || !native.full_counts
                                && request.valid_request_counts()
                                && request.timestamp_ms.abs_diff(at) <= REQUEST_MATCH_WINDOW_MS as u64)
                })
            {
                // 双端终态身份只确认实际供应商，不补造缓存计数或改写原生模型。
                if !unknown_provider(&event.provider) && event.provider != request.relay_id {
                    event.provider.clear();
                    event.context_conflicts.provider = true;
                    self.reject_conflicting_event(event);
                    direct_conflicts += 1;
                    continue;
                }
                let no_cached = request.known_cached().is_none();
                if no_cached || unknown_provider(&event.provider) {
                    supplier_fallbacks.push((index, *request));
                }
                if no_cached {
                    continue;
                }
                terminal_request = Some(request.id.as_str());
            }
            if self.captured_id_check_error.is_some()
                || event.count_uncertain
                || event.count_incomplete
                || !event.delta.cached_known
                || evidence
                    .as_ref()
                    .is_some_and(|(key, _)| incomplete_sessions.contains(&key.session))
            {
                continue;
            }
            let mut uncertain_competition = false;
            let mut paired_receipt = false;
            let mut count_ambiguity = false;
            let saved_request = self
                .verified
                .get(&event.id)
                .map(|saved| saved.request.id.as_str());
            let candidate = evidence.as_ref().and_then(|(key, at)| {
                let entries = request_index.get(&key.counts_key())?;
                let start = entries.partition_point(|(time, _)| {
                    *time < at.saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS)
                });
                let end = entries.partition_point(|(time, _)| {
                    *time <= at.saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS)
                });
                let paired_index = event
                    .native_response_id
                    .as_ref()
                    .filter(|native| native.full_counts && (native.delayed_at.is_none() || delayed_pair.is_some()))
                    .and_then(|native| {
                        if event.inherited
                            || repeated_response_ids.contains(&*native.id)
                            || !event.last.is_some_and(|last| {
                                last.cached_known && last.same_counts(event.delta)
                            })
                        {
                            return None;
                        }
                        entries[start..end].iter().find_map(|&(_, i)| {
                            let request = &requests[i];
                            (request.thread_id == event.session
                                && delayed_pair.as_ref().is_none_or(|id| id == &request.id)
                                && request.final_response_id.as_deref() == Some(&*native.id)
                                && request.final_response_evidence.as_deref()
                                    == Some("final-response-v1")
                                && request.valid_request_counts()
                                && request.started_at_ms <= *at
                                && request.timestamp_ms <= at.saturating_add(REQUEST_MATCH_WINDOW_MS))
                                .then_some(i)
                        })
                    });
                let i = match paired_index {
                    Some(i) => i,
                    None if end - start == 1 => entries[start].1,
                    None => {
                        count_ambiguity = entries[start..end]
                            .iter()
                            .any(|&(_, i)| saved_request == Some(requests[i].id.as_str()));
                        return None;
                    }
                };
                let request = &requests[i];
                let native_id = event
                    .native_response_id
                    .as_ref()
                    .map(|proof| &*proof.id);
                let final_id = request.final_response_id.as_deref();
                let terminal =
                    request.final_response_evidence.as_deref() == Some("final-response-v1");
                if terminal
                    && native_id.zip(final_id).is_some_and(|(native, final_id)| {
                        native != final_id || repeated_response_ids.contains(native)
                    })
                {
                    return None;
                }
                let paired = paired_index.is_some();
                if let Some(records) = uncertain_requests.get(&key.session) {
                    let start = records.partition_point(|record| {
                        record.timestamp_ms < at.saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS)
                    });
                    let end = records.partition_point(|record| {
                        record.timestamp_ms <= at.saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS)
                    });
                    if records[start..end].iter().any(|record| {
                        record.could_fit_counts(key.input, key.output, key.cached)
                            && !(paired
                                && !blocked.contains(&record.id)
                                && record.usage.is_none()
                                && record.final_response_id.is_none()
                                && record.valid_request()
                                && record.relay_id == request.relay_id
                                && record.actual_model() == request.actual_model()
                                && record.model == request.model)
                    }) {
                        return None;
                    }
                }
                if request.known_cached().is_none()
                    && legacy_zero_proofs.get(&request.id) != Some(&event.id)
                {
                    return None;
                }
                // 以请求时间为中心，与反向唯一性使用同一窗口。
                if let Some(times) = uncertain_times.get(&key.session) {
                    let first = times.partition_point(|at| {
                        *at < request
                            .timestamp_ms
                            .saturating_sub(DELAYED_REQUEST_MATCH_WINDOW_MS)
                    });
                    if times.get(first).is_some_and(|at| {
                        *at <= request
                            .timestamp_ms
                            .saturating_add(DELAYED_REQUEST_MATCH_WINDOW_MS)
                    }) {
                        uncertain_competition = true;
                        return None;
                    }
                }
                if delayed_reverse[i] != 1 && !paired {
                    count_ambiguity = delayed_reverse[i] > 1
                        && saved_request == Some(request.id.as_str());
                    return None;
                }
                if paired || request.timestamp_ms.abs_diff(*at) <= REQUEST_MATCH_WINDOW_MS as u64 {
                    paired_receipt = paired;
                    return Some((i, false));
                }
                // 延迟补认只接受请求结束之后且没有重试的记录。
                (request.timestamp_ms < *at
                    && request.attempts == Some(1)
                    && request.auto_retries == Some(0))
                .then_some((i, true))
            }).filter(|&(i, _)| terminal_request.is_none_or(|id| requests[i].id == id));
            if let Some(saved) = self.verified.get_mut(&event.id) {
                let mut saved_key = saved.key.clone();
                if unknown_model(&saved_key.model) {
                    saved_key.model.clear();
                } else if saved.version == 0 {
                    saved_key.model = request_base_model(&saved_key.model).to_owned();
                }
                let saved_session = aliases.resolve(&saved_key.session);
                if let Some(session) = &saved_session {
                    saved_key.session.clone_from(session);
                }
                let contradicted = saved_session.is_none()
                    || evidence
                        .as_ref()
                        .is_none_or(|(key, at)| *key != saved_key || *at != saved.at)
                    || blocked.contains(&saved.request.id)
                    || saved.request.final_response_id.as_deref().is_some_and(|id| {
                        repeated_response_ids.contains(id)
                            || event
                                .native_response_id
                                .as_ref()
                                .is_some_and(|native| native.id.as_ref() != id)
                    });
                if contradicted || !uncertain_competition
                        && terminal_request != Some(saved.request.id.as_str())
                        && candidate.is_none_or(|(i, _)| {
                            requests[i].merge_observation(&saved.request).is_none()
                        })
                {
                    saved.ambiguity_rejected = !contradicted && candidate.is_none()
                        && (saved.ambiguity_rejected || !saved.rejected && count_ambiguity);
                    saved.rejected = true;
                } else if let Some((i, _)) = candidate {
                    let request = &requests[i];
                    if saved.rejected && saved.ambiguity_rejected && paired_receipt
                        && current.get(&request.id).is_some_and(|&n| {
                            let observed = &self.records[n];
                            observed.valid_request_counts() && observed.final_response_id == request.final_response_id
                        })
                    {
                        saved.rejected = false;
                        saved.ambiguity_rejected = false;
                    }
                    if let Some(std::borrow::Cow::Owned(merged)) = saved.request.merge_observation(request) {
                        saved.request = merged;
                    }
                }
            }
            if uncertain_competition {
                continue;
            }
            let Some((i, delayed)) = candidate else {
                continue;
            };
            let request = &requests[i];
            // 旧日志覆盖缺口不能否定已验过的、身份仍匹配的证明。
            if self.legacy_uncovered.contains(&event.id)
                && !paired_receipt
                && !self.verified.contains_key(&event.id)
            {
                continue;
            }
            let legacy = self
                .verified
                .get(&event.id)
                .is_some_and(|saved| saved.version == 0);
            if !legacy
                && !paired_receipt
                && !unknown_model(&event.model)
                && (codex_plus_core::aggregate_catalog::is_aggregate_model(&request.model)
                    || codex_plus_core::aggregate_catalog::is_aggregate_model(&event.model))
                && event.model != request.model
            {
                if let Some(saved) = self.verified.get_mut(&event.id) {
                    saved.rejected = true;
                    saved.ambiguity_rejected = false;
                }
                continue;
            }
            let Some(actual_model) = request
                .actual_model()
                .map(|model| {
                    if legacy {
                        request_base_model(model)
                    } else {
                        model
                    }
                })
                .filter(|model| !unknown_model(model))
            else {
                continue;
            };
            let routed_model = unknown_model(&event.model)
                || (codex_plus_core::aggregate_catalog::is_aggregate_model(&event.model)
                    && (legacy || request.model == event.model && event.model != actual_model));
            if !routed_model
                && !paired_receipt
                && !request_keys[i].iter().any(|key| {
                    if legacy {
                        request_base_model(&key.model) == request_base_model(&event.model)
                    } else {
                        key.model == event.model
                    }
                })
            {
                continue;
            }
            // 明确的直连身份冲突只撤销分类，不能静默改派另一家。
            if !unknown_provider(&event.provider) && event.provider != request.relay_id {
                event.provider.clear();
                event.context_conflicts.provider = true;
                self.reject_conflicting_event(event);
                direct_conflicts += 1;
                continue;
            }
            if self
                .verified
                .get(&event.id)
                .is_some_and(|saved| saved.rejected)
            {
                continue;
            }
            if !paired_receipt
                && !self.verified.contains_key(&event.id)
                && self
                    .captured_complete
                    .as_ref()
                    .is_some_and(|complete| !complete.contains(&event.id))
            {
                continue;
            }
            if !unknown_provider(&event.provider) && !routed_model && !paired_receipt {
                continue;
            }
            if !self.verified.contains_key(&event.id) {
                let (key, at) = evidence.as_ref().unwrap();
                self.verified.insert(
                    event.id,
                    VerifiedAttribution {
                        key: key.clone(),
                        at: *at,
                        request: request.clone(),
                        rejected: false,
                        ambiguity_rejected: false,
                        version: 1,
                    },
                );
            }
            event.provider = request.relay_id.clone();
            event.provider_source = Some("request-log-exact".to_owned());
            if (routed_model || paired_receipt) && event.model != actual_model {
                event.model = actual_model.to_owned();
                model_events += 1;
            }
            if request.relay_name.trim().is_empty() {
                missing_names.insert(request.relay_id.clone());
            } else {
                let name = names.entry(request.relay_id.clone()).or_default();
                if name.trim().is_empty() {
                    name.clone_from(&request.relay_name);
                }
            }
            recovered += 1;
            tokens = tokens.saturating_add(event.delta.total_tokens);
            if delayed {
                delayed_events += 1;
                delayed_tokens = delayed_tokens.saturating_add(event.delta.total_tokens);
            }
            retained += usize::from(!current.contains_key(&request.id));
        }
        // 先保留能够独立复核的精确计量，剩余回执仅补供应商。
        for (i, request) in supplier_fallbacks {
            let event = &mut events[i];
            if event.context_conflicts.any()
                || event.provider_source.as_deref() == Some("request-log-exact")
                || self.verified.get(&event.id).is_some_and(|saved| saved.rejected)
            {
                continue;
            }
            event.provider.clone_from(&request.relay_id);
            event.provider_source = Some(REQUEST_SUPPLIER_PROOF.to_owned());
            let name = names.entry(event.provider.clone()).or_default();
            if name.trim().is_empty() {
                *name = request.provider_name().to_owned();
            }
            supplier_only += 1;
        }
        for id in missing_names {
            let name = names.entry(id.clone()).or_default();
            if name.trim().is_empty() {
                *name = id;
            }
        }
        json!({"source":"request-log-exact","scope":"index","recoveredEvents":recovered,"recoveredTokens":tokens,
            "recoveredModelEvents":model_events,"directProviderConflicts":direct_conflicts,
            "supplierOnlyEvents":supplier_only,"delayedSupplierLookupFailed":delayed_supplier_lookup_failed,
            "delayedEvents":delayed_events,"delayedTokens":delayed_tokens,
            "strictWindowMs":REQUEST_MATCH_WINDOW_MS,"delayedWindowMs":DELAYED_REQUEST_MATCH_WINDOW_MS,
            "retainedEvents":retained,"conflictedEvents":self.verified.values().filter(|saved| saved.rejected).count(),
            "logReads":self.reads,"logBytesRead":self.bytes_read})
    }

    fn infer_providers(
        &self,
        events: &mut [UsageEvent],
        names: &mut BTreeMap<String, String>,
        aliases: &BTreeMap<String, String>,
    ) -> usize {
        if self.captured_id_check_error.is_some() {
            return 0;
        }
        let aliases = RequestSessionAliases::new(aliases);
        let mut sessions: HashMap<_, Vec<_>> = HashMap::new();
        let mut seen = HashSet::new();
        let mut rejected = self.captured_rejected.clone();
        let gateway_response_ids: HashSet<_> = self
            .records
            .iter()
            .chain(&self.context_records)
            .chain(self.verified.values().map(|saved| &saved.request))
            .filter_map(|request| request.final_response_id.as_deref())
            .collect();
        let repeated_native_ids = {
            let mut seen = HashSet::new();
            events
                .iter()
                .filter_map(|event| event.native_response_id.as_ref().map(|proof| &*proof.id))
                .filter(|id| !seen.insert(*id))
                .map(str::to_owned)
                .collect::<HashSet<_>>()
        };
        for request in self.records.iter().chain(&self.context_records) {
            if !seen.insert(&request.id) {
                rejected.insert(request.id.clone());
            }
            if request.usage.is_some()
                && request.valid_capture()
                && let Some(session) = aliases.resolve(&request.thread_id)
            {
                sessions.entry(session).or_default().push(request);
            }
        }
        for requests in sessions.values_mut() {
            requests.sort_unstable_by_key(|request| request.timestamp_ms);
        }
        let mut inferred = 0;
        for event in events {
            let terminal = event.native_response_id.as_ref().map(|proof| &*proof.id);
            if !unknown_provider(&event.provider)
                || terminal.is_some_and(|id| {
                    gateway_response_ids.contains(id) || repeated_native_ids.contains(id)
                })
                || event.context_conflicts.any()
                || event.count_uncertain
                || event.count_incomplete
                || event.count_pending
                || self.deferred_rollout_events.contains(&event.id)
                || self.collision_families.contains(&event.original_id)
                || self
                    .verified
                    .get(&event.id)
                    .is_some_and(|saved| saved.rejected)
            {
                continue;
            }
            let Some(requests) = aliases
                .resolve(&event.session)
                .and_then(|id| sessions.get(&id))
            else {
                continue;
            };
            let Ok(at) = DateTime::parse_from_rfc3339(&event.timestamp) else {
                continue;
            };
            let at = at.timestamp_millis();
            let pivot = requests.partition_point(|request| request.timestamp_ms < at);
            // 优先比较邻近请求。没有邻近证据时仍可参考同一会话最接近的路由。
            let radius = requests[pivot.saturating_sub(1)..(pivot + 1).min(requests.len())]
                .iter()
                .map(|request| request.timestamp_ms.abs_diff(at))
                .min()
                .unwrap()
                .max(DELAYED_REQUEST_MATCH_WINDOW_MS as u64);
            let lower = requests[..pivot]
                .partition_point(|request| request.timestamp_ms.abs_diff(at) > radius);
            let upper = pivot
                + requests[pivot..]
                    .partition_point(|request| request.timestamp_ms.abs_diff(at) <= radius);
            let mut best = None;
            let mut conflict = false;
            for &request in &requests[lower..upper] {
                let distance = request.timestamp_ms.abs_diff(at);
                let model_matches = (!unknown_model(&event.model)
                    || event.model.split_once('/').is_some_and(|(scope, name)| {
                        scope.eq_ignore_ascii_case("group") && !name.is_empty()
                    }))
                    && (event.model == request.model || event.model == request.upstream_model);
                let counts_match = request.usage.is_some_and(|usage| {
                    usage.input_tokens == Some(event.delta.input_tokens)
                        && usage.output_tokens == Some(event.delta.output_tokens)
                        && (!event.delta.cached_known
                            || request
                                .known_cached()
                                .is_none_or(|cached| cached == event.delta.cached_input_tokens))
                });
                // 旧网关没有终态 ID 时，只用同会话中相符的邻近路由作推断。
                if terminal.is_some()
                    && (request.final_response_id.is_some()
                        || distance > DELAYED_REQUEST_MATCH_WINDOW_MS as u64
                        || !model_matches
                        || !counts_match)
                {
                    continue;
                }
                let rank = (
                    model_matches && counts_match,
                    model_matches,
                    counts_match,
                    std::cmp::Reverse(distance),
                );
                let blocked = rejected.contains(&request.id);
                match best {
                    None => {
                        best = Some((rank, request));
                        conflict = blocked;
                    }
                    Some((previous, _)) if rank > previous => {
                        best = Some((rank, request));
                        conflict = blocked;
                    }
                    Some((previous, supplier)) if rank == previous => {
                        conflict |= blocked || supplier.relay_id != request.relay_id;
                    }
                    _ => {}
                }
            }
            if let Some((_, request)) = best.filter(|_| !conflict) {
                event.provider.clone_from(&request.relay_id);
                event.provider_source = Some(SESSION_PROVIDER_INFERENCE.to_owned());
                let name = names.entry(event.provider.clone()).or_default();
                if name.trim().is_empty() {
                    *name = request.provider_name().to_owned();
                }
                inferred += 1;
            }
        }
        inferred
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
struct ContextConflicts {
    model: bool,
    provider: bool,
    role: bool,
    turn: bool,
}

impl ContextConflicts {
    fn any(self) -> bool {
        self.model || self.provider || self.role || self.turn
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
struct LegacyIdentity {
    id: [u8; 32],
    session: String,
    role: String,
}

#[derive(Clone, PartialEq, Eq)]
struct NativeResponseIdentity {
    id: Box<str>,
    full_counts: bool,
    delayed_at: Option<i64>,
}

#[derive(Clone, PartialEq, Eq)]
struct UsageEvent {
    source_end: u64,
    native_response_id: Option<NativeResponseIdentity>,
    terminal_response: Option<Box<str>>,
    id: [u8; 32],
    original_id: [u8; 32],
    session: String,
    turn: String,
    model: String,
    timestamp: String,
    date: NaiveDate,
    total: Tokens,
    delta: Tokens,
    has_file_baseline: bool,
    last: Option<Tokens>,
    count_uncertain: bool,
    count_incomplete: bool,
    count_pending: bool,
    rollout_position: Option<(u64, u64, u64)>,
    provider: String,
    provider_source: Option<String>,
    role: String,
    inherited: bool,
    legacy_identity: Option<Box<LegacyIdentity>>,
    context_conflicts: ContextConflicts,
}

fn context_fields(raw: &str) -> serde_json::Result<[(&'static str, Option<&RawValue>); 14]> {
    #[derive(Deserialize)]
    struct Fields<'a> {
        #[serde(borrow)]
        id: Option<&'a RawValue>,
        #[serde(borrow)]
        session_id: Option<&'a RawValue>,
        #[serde(borrow)]
        history_base: Option<&'a RawValue>,
        #[serde(borrow)]
        source: Option<&'a RawValue>,
        #[serde(borrow)]
        model_provider: Option<&'a RawValue>,
        #[serde(borrow, rename = "modelProvider")]
        model_provider_camel: Option<&'a RawValue>,
        #[serde(borrow)]
        model: Option<&'a RawValue>,
        #[serde(borrow)]
        turn_id: Option<&'a RawValue>,
        #[serde(borrow)]
        forked_from_id: Option<&'a RawValue>,
        #[serde(borrow)]
        parent_thread_id: Option<&'a RawValue>,
        #[serde(borrow)]
        subagent_history_start_ordinal: Option<&'a RawValue>,
        #[serde(borrow)]
        thread_settings: Option<&'a RawValue>,
        #[serde(borrow, rename = "type")]
        kind: Option<&'a RawValue>,
        #[serde(borrow)]
        info: Option<&'a RawValue>,
    }
    let fields: Fields<'_> = serde_json::from_str(raw)?;
    Ok([
        ("id", fields.id),
        ("session_id", fields.session_id),
        ("history_base", fields.history_base),
        ("source", fields.source),
        ("model_provider", fields.model_provider),
        ("modelProvider", fields.model_provider_camel),
        ("model", fields.model),
        ("turn_id", fields.turn_id),
        ("forked_from_id", fields.forked_from_id),
        ("parent_thread_id", fields.parent_thread_id),
        (
            "subagent_history_start_ordinal",
            fields.subagent_history_start_ordinal,
        ),
        ("thread_settings", fields.thread_settings),
        ("type", fields.kind),
        ("info", fields.info),
    ])
}

#[derive(Deserialize)]
struct MeterPayload<'a> {
    // 仅显式 info:null 的速率通知不消耗上一条终态回执。
    #[serde(borrow, default, deserialize_with = "present_raw")]
    info: Option<&'a RawValue>,
    #[serde(borrow)]
    rate_limits: Option<&'a RawValue>,
}

fn present_raw<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct MeterCounts<'a> {
    #[serde(borrow)]
    total_token_usage: Option<&'a RawValue>,
    #[serde(borrow)]
    last_token_usage: Option<&'a RawValue>,
}

fn merge_context_value(
    current: &mut String,
    incoming: &str,
    unknown: impl Fn(&str) -> bool,
    conflicted: &mut bool,
) {
    if *conflicted {
        return;
    }
    match (unknown(current), unknown(incoming)) {
        (true, true) => current.clear(),
        (true, false) => *current = incoming.to_owned(),
        (false, false) if current != incoming => {
            current.clear();
            *conflicted = true;
        }
        _ => {}
    }
}

impl UsageEvent {
    fn update_membership_digest(&self, digest: &mut Sha256) {
        digest.update(self.id);
        for count in [
            self.delta.input_tokens,
            self.delta.cached_input_tokens,
            self.delta.output_tokens,
            self.delta.total_tokens,
        ] {
            digest.update(count.to_le_bytes());
        }
        digest.update([u8::from(self.delta.cached_known)]);
        digest.update([u8::from(self.delta.reasoning_output_tokens.is_some())]);
        digest.update(
            self.delta
                .reasoning_output_tokens
                .unwrap_or_default()
                .to_le_bytes(),
        );
    }

    fn session_delta(&self, previous: Option<Tokens>) -> Tokens {
        match previous {
            Some(previous)
                if self.total.input_tokens == previous.input_tokens
                    && self.total.output_tokens == previous.output_tokens =>
            {
                Tokens::default()
            }
            Some(previous) if self.total.is_monotonic_after(previous) => {
                let merged = self.total.usage_delta(Some(previous), self.last);
                if !self.has_file_baseline || merged.total_tokens <= self.delta.total_tokens {
                    merged
                } else {
                    self.delta
                }
            }
            _ => self.delta,
        }
    }

    fn merge_duplicate_context(&mut self, other: &Self, names: &BTreeMap<String, String>) {
        if self.native_response_id != other.native_response_id {
            self.native_response_id = None;
        }
        // 先按各自模型解析供应商，避免合并模型后丢失原始候选的归属。
        if self.context_conflicts.provider {
            self.provider.clear();
        } else {
            let provider = usage_provider(&self.model, &self.provider, names).to_owned();
            let other_provider = usage_provider(&other.model, &other.provider, names).to_owned();
            self.provider = provider;
            merge_context_value(
                &mut self.provider,
                &other_provider,
                unknown_provider,
                &mut self.context_conflicts.provider,
            );
        }
        if self.context_conflicts.model || other.context_conflicts.model {
            self.model.clear();
            self.context_conflicts.model = true;
        } else {
            merge_context_value(
                &mut self.model,
                &other.model,
                unknown_model,
                &mut self.context_conflicts.model,
            );
        }
        merge_context_value(
            &mut self.role,
            &other.role,
            str::is_empty,
            &mut self.context_conflicts.role,
        );
        merge_context_value(
            &mut self.turn,
            &other.turn,
            str::is_empty,
            &mut self.context_conflicts.turn,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassificationEvidence {
    None,
    UpstreamExact,
    RequestExact,
    SupplierOnly,
}

impl ClassificationEvidence {
    fn of(event: &UsageEvent) -> Self {
        if event.context_conflicts.any() {
            return Self::None;
        }
        match event.provider_source.as_deref() {
            Some("upstream-exact-bidirectional") => Self::UpstreamExact,
            Some("request-log-exact") => Self::RequestExact,
            Some("upstream-counter-bidirectional-supplier-only") => Self::SupplierOnly,
            _ => Self::None,
        }
    }

    fn intersect(self, next: Self) -> Self {
        match (self, next) {
            (Self::UpstreamExact, Self::RequestExact)
            | (Self::RequestExact, Self::UpstreamExact) => Self::RequestExact,
            (left, right) if left == right => left,
            _ => Self::None,
        }
    }

    fn write_to(self, row: &mut Value) {
        match self {
            Self::None => {}
            Self::UpstreamExact => {
                row["classificationEvidence"] = json!("upstream-exact-bidirectional");
            }
            Self::RequestExact => {
                row["classificationEvidence"] = json!("request-log-exact");
            }
            Self::SupplierOnly => {
                row["supplierClassificationEvidence"] =
                    json!("upstream-counter-bidirectional-supplier-only");
            }
        }
    }
}

#[derive(serde::Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyProviderEvidence {
    event_id: String,
    session: String,
    timestamp: String,
    model: String,
    role: String,
    input: u64,
    output: u64,
    cached: u64,
    provider: String,
    provider_name: String,
    source: String,
}

impl LegacyProviderEvidence {
    fn is_direct(&self) -> bool {
        matches!(
            self.source.as_str(),
            "upstream-exact-bidirectional" | REQUEST_SUPPLIER_PROOF
        )
    }

    fn matches(&self, event: &UsageEvent, legacy: Option<&LegacyIdentity>) -> bool {
        self.session == legacy.map_or(event.session.as_str(), |id| id.session.as_str())
            && self.role == legacy.map_or(event.role.as_str(), |id| id.role.as_str())
            && DateTime::parse_from_rfc3339(&self.timestamp).ok()
                == DateTime::parse_from_rfc3339(&event.timestamp).ok()
            && self.input == event.delta.input_tokens
            && self.output == event.delta.output_tokens
            && self.cached == event.delta.cached_input_tokens
            && (self.model == event.model
                || (unknown_model(&event.model) && self.source == "upstream-exact-bidirectional"))
    }
}

#[derive(Clone)]
struct Call {
    timestamp: String,
    session: String,
    payload: Value,
}

#[derive(Clone)]
struct ToolRecord {
    id: String,
    call: Call,
    output: Value,
    date: NaiveDate,
}

struct ExecSkill {
    call: Call,
    evidence: String,
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct SessionModelObservation {
    at: i64,
    model: String,
    provider: String,
    role: String,
    unavailable: bool,
    had_unavailable: bool,
    unordered: bool,
}

#[derive(Clone, Default, serde::Serialize, Deserialize)]
struct InheritedUsageContext {
    session: String,
    model: String,
    model_unavailable: bool,
    turn: String,
    provider: String,
    role: String,
    end: u64,
    prefix: Option<(String, u64)>,
    ambiguous: bool,
}

enum PendingUsageReceipt {
    Unusable,
    One {
        id: Box<str>,
        at: i64,
        usage: Tokens,
        total: Tokens,
    },
}

#[derive(Default)]
struct FileState {
    source_generation: u64,
    pending_response: Option<PendingUsageReceipt>,
    stamp: Option<(u64, Option<SystemTime>, Option<(u64, u64)>)>,
    offset: u64,
    resume_pending: bool,
    replay_remaining: u64,
    reader: Option<index_budget::ReadCursor>,
    retained_charge: usize,
    pending: index_budget::PendingLine,
    oversized: Option<oversized::Spool>,
    skipping: bool,
    skip_activity: bool,
    activity_truncated: bool,
    session: String,
    model: String,
    model_unavailable: bool,
    turn: String,
    previous: Option<Tokens>,
    previous_cache_accounting: Option<CacheAccounting>,
    invalid_counts: bool,
    identity_conflict: bool,
    continuation: bool,
    history_base: Option<segments::HistoryBase>,
    rollout_extent: Option<(u64, u64, u64)>,
    rollout_out_of_order: bool,
    expired_count: Option<((u64, u64, u64), Tokens)>,
    events: Vec<UsageEvent>,
    terminal_receipt_count: usize,
    calls: HashMap<String, Call>,
    exec_skills: HashMap<String, ExecSkill>,
    exec_polls: HashMap<String, String>,
    tools: Vec<ToolRecord>,
    execution_calls: Vec<executions::Observation>,
    execution_by_id: HashMap<String, usize>,
    execution_running: BTreeSet<(u64, usize)>,
    execution_polls: HashMap<String, (String, i64, u64)>,
    execution_poll_bytes: usize,
    execution_detail_bytes: usize,
    execution_header: Option<execution_detail::Position>,
    execution_charge: usize,
    skip_executions: bool,
    execution_truncated: bool,
    issues: usize,
    bytes_read: u64,
    provider: String,
    role: String,
    history_boundary: super::UsageHistoryBoundary,
    inherited_contexts: Vec<InheritedUsageContext>,
    model_observations: HashMap<String, SessionModelObservation>,
    legacy_header: Option<(String, String)>,
    scope_parent_candidates: BTreeMap<String, HashSet<Option<String>>>,
}

#[derive(Default)]
struct Index {
    use_token_snapshot: bool,
    historical_days: Option<(NaiveDate, NaiveDate)>,
    token_runtime: Option<token_checkpoint::Runtime>,
    supplier_evidence: supplier_evidence::Cache,
    collision_families: HashSet<[u8; 32]>,
    settings_path: Option<PathBuf>,
    storage_dir: Option<PathBuf>,
    files: BTreeMap<PathBuf, FileState>,
    provider_stamp: Option<native_endpoints::ConfigStamp>,
    provider_names: BTreeMap<String, String>,
    provider_endpoints: BTreeMap<String, Option<String>>,
    provider_endpoint_since: i64,
    request_evidence: RequestEvidenceCache,
    native_evidence: native_endpoints::Cache,
    native_cache_loaded: bool,
    native_cache_version: Option<i64>,
    provider_cache: provider_cache::ProviderCache,
    legacy_signatures: HashMap<String, Option<([u8; 32], bool)>>,
}

#[derive(Default)]
struct Snapshot {
    token_reader: bool,
    token_snapshot_error: Option<String>,
    supplier_evidence: Value,
    live_requests: Vec<RequestEvidence>,
    events: Vec<UsageEvent>,
    tools: Vec<ToolRecord>,
    execution_calls: Vec<executions::Observation>,
    execution_sources: Vec<execution_detail::Source>,
    execution_truncated: bool,
    sessions: HashSet<String>,
    aliases: BTreeMap<String, String>,
    cursors: BTreeMap<String, (String, Tokens)>,
    files: usize,
    ignored: usize,
    compressed: usize,
    indexed: usize,
    errors: usize,
    issues: usize,
    bytes_read: u64,
    elapsed_ms: u128,
    ready: bool,
    activity_truncated: bool,
    count_cache_available: bool,
    unobserved_count_conflicts: usize,
    updated_at: i64,
    provider_names: BTreeMap<String, String>,
    session_info: BTreeMap<String, Value>,
    scope_parents: BTreeMap<String, String>,
    provider_recovery: Value,
    provider_evidence: Value,
}

struct Cache {
    settings_path: PathBuf,
    historical_days: Option<(NaiveDate, NaiveDate)>,
    index: Option<Index>,
    snapshot: Arc<Snapshot>,
    active: bool,
    refreshed: Option<Instant>,
    touched: Instant,
    worker: Option<std::thread::JoinHandle<()>>,
}

type CacheKey = (PathBuf, bool);
type HistoryCaches = Mutex<HashMap<CacheKey, Arc<Mutex<Cache>>>>;

fn homes() -> &'static HistoryCaches {
    static HOMES: OnceLock<HistoryCaches> = OnceLock::new();
    HOMES.get_or_init(Default::default)
}

type ProviderCollectors = Mutex<HashMap<PathBuf, (PathBuf, provider_capture::ProviderCollector)>>;

fn collectors() -> &'static ProviderCollectors {
    static COLLECTORS: OnceLock<ProviderCollectors> = OnceLock::new();
    COLLECTORS.get_or_init(Default::default)
}

fn ensure_provider_capture(home: &Path, settings: &Path) -> io::Result<()> {
    let mut collectors = collectors()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if collectors
        .get(home)
        .is_some_and(|(path, _)| path == settings)
    {
        return Ok(());
    }
    // 采集独立于查询缓存；设置路径变化时先等待旧写者退出。
    collectors.remove(home);
    let sqlite_home = std::env::var_os("CODEX_SQLITE_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.to_owned());
    let collector = provider_capture::start_provider_collector(
        home.to_owned(),
        sqlite_home,
        settings.to_owned(),
    )?;
    collectors.insert(home.to_owned(), (settings.to_owned(), collector));
    Ok(())
}

pub(super) fn sync_provider_capture(home: &Path, settings: &Path) -> anyhow::Result<()> {
    let _homes = homes()
        .lock()
        .map_err(|_| anyhow::anyhow!("usage cache lock poisoned"))?;
    if read_history_enabled(settings)? {
        ensure_provider_capture(home, settings)?;
        return Ok(());
    }
    drop(_homes);
    clear(home);
    Ok(())
}

fn stop_cache(cache: Arc<Mutex<Cache>>) {
    let worker = {
        let mut state = cache.lock().unwrap_or_else(|error| error.into_inner());
        state.worker.take()
    };
    // 不持有索引锁等待退出；其他强引用不能延迟后台任务的收尾。
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

pub(super) fn clear(home: &Path) {
    let Ok(mut homes) = homes().lock() else {
        return;
    };
    for mode in [false, true] {
        if let Some(cache) = homes.remove(&(home.to_owned(), mode)) {
            stop_cache(cache);
        }
    }
    collectors()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(home);
    // 并发 clear 也须等待已移除缓存的后台任务退出。
    drop(homes);
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct UsagePermissions {
    usage_history_enabled: bool,
    usage_execution_detail_enabled: bool,
}

fn read_usage_permissions(settings: &Path) -> anyhow::Result<UsagePermissions> {
    let file = match File::open(settings) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(UsagePermissions::default());
        }
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "usage settings path is not a file"
    );
    Ok(serde_json::from_reader(BufReader::new(file))?)
}

fn read_history_enabled(settings: &Path) -> anyhow::Result<bool> {
    let grants = read_usage_permissions(settings)?;
    Ok(grants.usage_history_enabled && grants.usage_execution_detail_enabled)
}

fn require_history_enabled(settings: &Path) -> Result<(), Value> {
    match read_history_enabled(settings) {
        Ok(true) => Ok(()),
        Ok(false) => Err(json!({"status":"unavailable","enabled":false,"complete":false})),
        Err(error) => {
            Err(json!({"status":"unavailable","complete":false,"message":error.to_string()}))
        }
    }
}

fn evict_idle(key: &CacheKey, cache: &Arc<Mutex<Cache>>) -> bool {
    let Ok(mut homes) = homes().lock() else {
        return true;
    };
    if !homes
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, cache))
    {
        return true;
    }
    if !cache
        .lock()
        .is_ok_and(|state| !state.active && state.touched.elapsed() >= IDLE_TIMEOUT)
    {
        return false;
    }
    if let Some(removed) = homes.remove(key) {
        // 注册表锁覆盖退出过程，并发 clear 不能漏等已移除的任务。
        stop_cache(removed);
    }
    true
}

fn expire_idle(key: CacheKey, cache: std::sync::Weak<Mutex<Cache>>) {
    loop {
        let Some(shared) = cache.upgrade() else {
            return;
        };
        if evict_idle(&key, &shared) {
            return;
        }
        let delay = shared
            .lock()
            .map(|state| {
                IDLE_TIMEOUT
                    .saturating_sub(state.touched.elapsed())
                    .max(Duration::from_secs(1))
            })
            .unwrap_or(IDLE_TIMEOUT);
        // 等待期间只保留弱引用，关闭功能可立即释放最后一个强引用。
        drop(shared);
        std::thread::sleep(delay);
    }
}

pub(super) fn query(home: &Path, options: &Query, request: &Value) -> Value {
    query_with_settings(
        home,
        options,
        request,
        codex_plus_core::paths::default_settings_path(),
    )
}

fn query_with_settings(home: &Path, options: &Query, request: &Value, settings: PathBuf) -> Value {
    let scope_session = match request.get("scopeSessionId") {
        None => None,
        Some(value) => {
            let Some(id) = value.as_str().and_then(super::normalize_session_id) else {
                return json!({"status":"unavailable","complete":false,"message":"会话范围 ID 无效"});
            };
            Some(id)
        }
    };
    let bounds = request["startAt"].as_i64().zip(request["endAt"].as_i64());
    let mut from = options.from;
    let mut to = options.to;
    if !request["startAt"].is_null() || !request["endAt"].is_null() {
        let Some((start, end)) = bounds.filter(|(start, end)| start < end) else {
            return json!({"status":"unavailable","complete":false,"message":"用量时间范围无效"});
        };
        let Some((first, last)) =
            DateTime::from_timestamp_millis(start).zip(DateTime::from_timestamp_millis(end - 1))
        else {
            return json!({"status":"unavailable","complete":false,"message":"用量时间范围无效"});
        };
        let first = first.with_timezone(&Local).date_naive();
        let last = last.with_timezone(&Local).date_naive();
        from = Some(from.map_or(first, |day| day.max(first)));
        to = Some(to.map_or(last, |day| day.min(last)));
    }
    let storage = provider_cache::storage_dir(home, &settings);
    let use_token_snapshot = request["tokenSnapshot"] == true && !options.include_activity;
    let today = Local::now().date_naive();
    let historical_days = from
        .filter(|day| use_token_snapshot && *day < today - Days::days(RETENTION_DAYS - 1))
        .map(|day| (day, to.unwrap_or(today)))
        .filter(|(from, to)| from <= to);
    let (snapshot, processing, live_attributions) = match cached_snapshot(
        home,
        settings,
        use_token_snapshot,
        historical_days,
        Some(&request["liveReceipts"]),
    ) {
        Ok(result) => result,
        Err(error) => return error,
    };
    let mut response = snapshot.response_page(
        options,
        processing,
        request["activityPage"].as_u64().unwrap_or(1).clamp(1, 24) as usize,
        request["activityRevision"].as_i64(),
        bounds,
    );
    if historical_days.is_some() && !snapshot.token_reader {
        response["status"] = json!("partial");
        response["complete"] = json!(false);
    }
    super::legacy_summary::attach(&mut response, &storage, options, request);
    response["tokenReader"] = json!(if snapshot.token_reader {
        "sqlite"
    } else {
        "legacy"
    });
    if let Some(error) = &snapshot.token_snapshot_error {
        response["tokenSnapshotError"] = json!(error);
    }
    if let Some(session) = scope_session {
        response["scopedUsage"] = snapshot.scoped_usage(&session, options, bounds);
    }
    response["liveAttributions"] = live_attributions;
    if request["includeActivity"] != true {
        if let Some(response) = response.as_object_mut() {
            for key in [
                "activityRecords",
                "activityPagination",
                "activityComplete",
                "activityTruncated",
            ] {
                response.remove(key);
            }
        }
    }
    response
}

pub(super) fn query_executions(home: &Path, request: &Value) -> Value {
    query_executions_with_settings(
        home,
        request,
        codex_plus_core::paths::default_settings_path(),
    )
}

fn query_executions_with_settings(home: &Path, request: &Value, settings: PathBuf) -> Value {
    let query = match executions::ExecutionQuery::parse(request) {
        Ok(query) => query,
        Err(error) => {
            return json!({"status":"unavailable","complete":false,"message":error.to_string()});
        }
    };
    match cached_snapshot(home, settings, false, None, None) {
        Ok((snapshot, processing, _)) => {
            let now = if snapshot.ready {
                snapshot.updated_at
            } else {
                Local::now().timestamp_millis()
            };
            query.read_page(&snapshot, processing, now)
        }
        Err(error) => error,
    }
}

// 两个元数据读取接口共用同一后台刷新、许可和快照生命周期。
fn cached_snapshot(
    home: &Path,
    settings: PathBuf,
    use_token_snapshot: bool,
    historical_days: Option<(NaiveDate, NaiveDate)>,
    live_receipts: Option<&Value>,
) -> Result<(Arc<Snapshot>, bool, Value), Value> {
    let Ok(mut homes) = homes().lock() else {
        return Err(json!({"status":"unavailable","complete":false}));
    };
    // 与缓存创建共用锁，拦住已通过上层开关检查、关闭后才抵达的请求。
    if let Err(error) = require_history_enabled(&settings) {
        return Err(error);
    }
    // 对账及工具活动查询不能反复销毁另一读取器的工作状态。
    let key = (home.to_owned(), use_token_snapshot);
    let cached_homes: HashSet<_> = homes.keys().map(|(path, _)| path.as_path()).collect();
    if !cached_homes.contains(home) && cached_homes.len() >= 2 {
        // 以 Home 为单位管理槽位；同一 Home 的两个读取器必须均空闲才可回收。
        let idle = cached_homes
            .into_iter()
            .find(|path| {
                homes
                    .iter()
                    .filter(|((cached_home, _), _)| cached_home.as_path() == *path)
                    .all(|(_, cache)| cache.lock().is_ok_and(|c| !c.active))
            })
            .map(Path::to_path_buf);
        if let Some(idle) = idle {
            for mode in [false, true] {
                if let Some(removed) = homes.remove(&(idle.clone(), mode)) {
                    stop_cache(removed);
                }
            }
        } else {
            return Err(json!({"status":"unavailable","complete":false}));
        }
    }
    let cache = if let Some(cache) = homes.get(&key) {
        cache.clone()
    } else {
        let storage_dir = provider_cache::storage_dir(home, &settings);
        let cache = Arc::new(Mutex::new(Cache {
            settings_path: settings.clone(),
            historical_days: None,
            index: Some(Index {
                use_token_snapshot,
                settings_path: Some(settings.clone()),
                storage_dir: Some(storage_dir),
                ..Index::default()
            }),
            snapshot: Arc::new(Snapshot::default()),
            active: false,
            refreshed: None,
            touched: Instant::now(),
            worker: None,
        }));
        let weak = Arc::downgrade(&cache);
        let identity = key.clone();
        if std::thread::Builder::new()
            .name("usage-history-expiry".into())
            .spawn(move || expire_idle(identity, weak))
            .is_err()
        {
            return Err(json!({"status":"unavailable","complete":false}));
        }
        homes.insert(key, cache.clone());
        cache
    };
    let Ok(mut state) = cache.lock() else {
        return Err(json!({"status":"unavailable","complete":false}));
    };
    if state.settings_path != settings {
        drop(state);
        drop(homes);
        clear(home);
        return cached_snapshot(
            home,
            settings,
            use_token_snapshot,
            historical_days,
            live_receipts,
        );
    }
    state.touched = Instant::now();
    if let Err(error) = ensure_provider_capture(home, &state.settings_path) {
        return Err(json!({"status":"unavailable","complete":false,"message":error.to_string()}));
    }
    let scope_changed = state.historical_days != historical_days;
    if scope_changed && state.active {
        return Ok((Arc::new(Snapshot::default()), true, Value::Null));
    }
    if !state.active
        && (scope_changed
            || state
                .refreshed
                .is_none_or(|at| at.elapsed() >= REFRESH_INTERVAL))
    {
        let shared = cache.clone();
        let home = home.to_owned();
        match std::thread::Builder::new()
            .name("rollout-history".into())
            .spawn(move || {
                let mut index = {
                    let Ok(mut state) = shared.lock() else {
                        return;
                    };
                    state.index.take().unwrap_or_else(|| Index {
                        use_token_snapshot,
                        settings_path: Some(state.settings_path.clone()),
                        storage_dir: Some(provider_cache::storage_dir(&home, &state.settings_path)),
                        ..Index::default()
                    })
                };
                index.historical_days = historical_days;
                let snapshot =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index.update(&home)));
                if let Ok(mut state) = shared.lock() {
                    if let Ok(snapshot) = snapshot {
                        state.snapshot = Arc::new(snapshot);
                    }
                    state.index = Some(index);
                    state.active = false;
                    state.refreshed = Some(Instant::now());
                }
            }) {
            Ok(worker) => {
                if scope_changed {
                    state.historical_days = historical_days;
                    state.snapshot = Arc::new(Snapshot::default());
                }
                state.active = true;
                state.worker = Some(worker);
            }
            Err(error) => {
                return Err(
                    json!({"status":"unavailable","complete":false,"message":error.to_string()}),
                );
            }
        }
    }
    let snapshot = state.snapshot.clone();
    let processing = state.active;
    // clear 取得 homes 锁后才能完成关闭；同步读缓存也必须留在这条边界内。
    let live_attributions = live_receipts.map_or(Value::Null, |receipts| {
        live_receipts::match_captured_receipts(
            &provider_cache::storage_dir(home, &state.settings_path),
            &snapshot.live_requests,
            &snapshot.aliases,
            receipts,
        )
    });
    drop(state);
    // clear 必须等本次启动登记完成，才能移除缓存并收齐后台任务。
    drop(homes);
    Ok((snapshot, processing, live_attributions))
}

fn log_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("rollout-")
                && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        })
}

fn discover(home: &Path, cold_start: bool, errors: &mut usize) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![home.join("sessions"), home.join("archived_sessions")];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                *errors += 1;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                *errors += 1;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                *errors += 1;
                continue;
            };
            if kind.is_dir() {
                // 不跟随符号链接；年份/月/日目录是预期的最深层级。
                if entry
                    .path()
                    .strip_prefix(home)
                    .is_ok_and(|p| p.components().count() <= 4)
                {
                    pending.push(entry.path());
                }
            } else if kind.is_file() && log_file(&entry.path()) {
                match fs::canonicalize(entry.path()) {
                    Ok(path) if path.starts_with(home) => {
                        // 修改时间只用于冷启动排序；读取时仍校验路径和文件身份。
                        let modified = if cold_start {
                            entry
                                .metadata()
                                .and_then(|metadata| metadata.modified())
                                .ok()
                        } else {
                            None
                        };
                        files.push((std::cmp::Reverse(modified), path));
                    }
                    _ => *errors += 1,
                }
            }
        }
    }
    files.sort_unstable();
    files.into_iter().map(|(_, path)| path).collect()
}

#[cfg(test)]
#[test]
fn discovery_preserves_sources_after_the_old_file_cap() {
    let root = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(root.path()).unwrap();
    for directory in ["sessions", "archived_sessions"] {
        let directory = home.join(directory);
        fs::create_dir(&directory).unwrap();
        for index in 0..2050 {
            File::create(directory.join(format!("rollout-{index}.jsonl"))).unwrap();
        }
    }
    let mut errors = 0;
    let sources = discover(&home, true, &mut errors);
    assert_eq!(sources.len(), 4100);
    assert_eq!(errors, 0);
}

impl Index {
    fn supplement_legacy_evidence(&mut self, settings: &Path, snapshot: &mut Snapshot) {
        // 每轮只读重建补证；不写入请求缓存，删除文件即可撤销，改写身份本轮索引内不再信任。
        let result = (|| -> anyhow::Result<Value> {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Document {
                version: u32,
                records: Vec<LegacyProviderEvidence>,
            }
            let path = settings.with_file_name("usage-provider-evidence.json");
            let Some(document) = read_evidence_document::<Document>(&path)? else {
                return Ok(json!({"status":"absent"}));
            };
            anyhow::ensure!(document.version == 1, "evidence version");
            let mut records = HashMap::new();
            let mut invalid = 0usize;
            for record in document.records {
                let id = record.event_id.to_ascii_lowercase();
                if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    invalid += 1;
                    continue;
                }
                let signature: [u8; 32] = Sha256::digest(serde_json::to_vec(&record)?).into();
                let inferred = provider_inference(Some(&record.source)).is_some();
                let valid = [
                    &record.session,
                    &record.timestamp,
                    &record.model,
                    &record.provider,
                ]
                .iter()
                .all(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
                    && !record.provider_name.chars().any(char::is_control)
                    && record.provider.trim() == record.provider
                    && record.model.trim() == record.model
                    && !unknown_provider(&record.provider)
                    && (matches!(
                        record.source.as_str(),
                        REQUEST_SUPPLIER_PROOF | SESSION_PROVIDER_INFERENCE
                    ) || !unknown_model(&record.model)
                        && !unknown_model(request_base_model(&record.model)))
                    && matches!(record.role.as_str(), "main" | "subagent")
                    && matches!(
                        record.source.as_str(),
                        "upstream-exact-bidirectional"
                            | "user-classified"
                            | "user-provider-classification"
                            | REQUEST_SUPPLIER_PROOF
                            | MODEL_NAMESPACE_INFERENCE
                            | SESSION_PROVIDER_INFERENCE
                    )
                    && (record.source != MODEL_NAMESPACE_INFERENCE
                        || record.model.split_once('/').is_some_and(|(namespace, _)| {
                            namespace == record.provider && !namespace.eq_ignore_ascii_case("group")
                        }))
                    && DateTime::parse_from_rfc3339(&record.timestamp).is_ok()
                    && record.cached <= record.input
                    && record
                        .input
                        .checked_add(record.output)
                        .is_some_and(|n| n > 0)
                    && !records.contains_key(&id)
                    && self.legacy_signatures.get(&id).is_none_or(|previous| {
                        previous.is_some_and(|(digest, inferred)| {
                            digest == signature || inferred && record.is_direct()
                        })
                    });
                self.legacy_signatures
                    .insert(id.clone(), valid.then_some((signature, inferred)));
                invalid += usize::from(!valid);
                records.insert(id, valid.then_some(record));
            }
            let mut unique = HashSet::new();
            let mut duplicates = HashSet::new();
            let mut legacy_counts = HashMap::new();
            for event in &snapshot.events {
                if !unique.insert(event.id) {
                    duplicates.insert(event.id);
                }
                if let Some(legacy) = &event.legacy_identity {
                    *legacy_counts.entry(legacy.id).or_insert(0usize) += 1;
                }
            }
            let (mut applied, mut conflicts, mut mismatches, mut migrated) =
                (0usize, 0usize, 0usize, 0usize);
            let mut sources = BTreeMap::<String, usize>::new();
            for event in &mut snapshot.events {
                if self
                    .request_evidence
                    .deferred_rollout_events
                    .contains(&event.id)
                {
                    continue;
                }
                let id: String = event.id.iter().map(|byte| format!("{byte:02x}")).collect();
                let direct = records.get(&id).and_then(Option::as_ref);
                // 只兼容明确复制头形成的旧身份，两端唯一且完整签名一致；不借父供应商推断。
                let legacy = event.legacy_identity.as_ref().and_then(|identity| {
                    if unique.contains(&identity.id) || legacy_counts.get(&identity.id) != Some(&1)
                    {
                        return None;
                    }
                    let id: String = identity
                        .id
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect();
                    records
                        .get(&id)
                        .and_then(Option::as_ref)
                        .filter(|record| record.matches(event, Some(identity)))
                });
                if records.get(&id).is_some_and(Option::is_none) {
                    continue;
                }
                if direct
                    .zip(legacy)
                    .is_some_and(|(a, b)| a.provider != b.provider)
                {
                    conflicts += 1;
                    continue;
                }
                let Some(record) = direct.or(legacy) else {
                    continue;
                };
                if event.context_conflicts.any()
                    || event.count_uncertain
                    || event.count_incomplete
                    || (!event.delta.cached_known
                        && !matches!(
                            record.source.as_str(),
                            REQUEST_SUPPLIER_PROOF
                                | SESSION_PROVIDER_INFERENCE
                                | MODEL_NAMESPACE_INFERENCE
                        ))
                {
                    conflicts += 1;
                    continue;
                }
                let missing_model = unknown_model(&event.model);
                if duplicates.contains(&event.id)
                    || direct.is_some_and(|record| !record.matches(event, None))
                {
                    mismatches += 1;
                    continue;
                }
                let upgrade_inference = provider_inference(event.provider_source.as_deref())
                    .is_some()
                    && record.is_direct();
                if !upgrade_inference
                    && !unknown_provider(&event.provider)
                    && event.provider != record.provider
                {
                    conflicts += 1;
                    continue;
                }
                if upgrade_inference || unknown_provider(&event.provider) {
                    event.provider.clone_from(&record.provider);
                    event.provider_source = Some(record.source.clone());
                    applied += 1;
                    migrated += usize::from(direct.is_none());
                    *sources.entry(record.source.clone()).or_default() += 1;
                }
                if missing_model {
                    event.model.clone_from(&record.model);
                }
                if !record.provider_name.trim().is_empty() {
                    let name = snapshot
                        .provider_names
                        .entry(record.provider.clone())
                        .or_default();
                    if name.trim().is_empty() {
                        name.clone_from(&record.provider_name);
                    }
                }
            }
            Ok(
                json!({"status":"ok","source":"legacy-provider-evidence","appliedEvents":applied,
                "sources":sources,"invalid":invalid,"conflictedEvents":conflicts,"signatureMismatches":mismatches,
                "migratedEvents":migrated}),
            )
        })();
        snapshot.provider_evidence = result.unwrap_or_else(|_| json!({"status":"rejected"}));
    }

    fn sync_native_evidence(&mut self, cutoff: NaiveDate) -> anyhow::Result<()> {
        for _ in 0..2 {
            let before = self.provider_cache.data_version()?;
            if self.native_cache_loaded && self.native_cache_version == Some(before) {
                return Ok(());
            }
            let records = self.provider_cache.load_native(cutoff)?;
            let after = self.provider_cache.data_version()?;
            if before == after {
                self.native_evidence.restore_after_failed_load(records);
                self.native_cache_loaded = true;
                self.native_cache_version = Some(after);
                return Ok(());
            }
        }
        self.native_cache_loaded = false;
        self.native_cache_version = None;
        anyhow::bail!("native evidence changed during reload")
    }

    fn native_evidence_available(
        &mut self,
        home: &Path,
        cutoff: NaiveDate,
    ) -> anyhow::Result<bool> {
        self.sync_native_evidence(cutoff)?;
        let available = native_endpoints::count_evidence_available(
            self.storage_dir.as_deref().unwrap_or(home),
            cutoff,
        )?;
        // 容量和全局屏障必须与重载的事件屏障属于同一未变更版本。
        Ok(available && self.native_cache_version == Some(self.provider_cache.data_version()?))
    }

    fn update(&mut self, home: &Path) -> Snapshot {
        let request_log = codex_plus_core::request_log::request_log_path();
        self.update_with_request_log(home, &request_log)
    }

    fn update_with_request_log(&mut self, home: &Path, request_log: &Path) -> Snapshot {
        let started = Instant::now();
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        let (projection_start, projection_end) = self
            .historical_days
            .map_or((cutoff, None), |(from, to)| (from, Some(to)));
        let mut snapshot = Snapshot::default();
        let mut cache_available = true;
        let mut cache_opened = false;
        match self
            .provider_cache
            .open(self.storage_dir.as_deref().unwrap_or(home), cutoff)
        {
            Ok(true) => {
                cache_opened = true;
                self.native_cache_loaded = false;
                self.native_cache_version = None;
                // refresh 会在路径变化时清空请求缓存，必须先建立路径再恢复落盘证据。
                self.request_evidence.refresh(request_log);
                match self.provider_cache.load_verified(cutoff) {
                    Ok(records) => self.request_evidence.restore_verified(records),
                    Err(_) => cache_available = false,
                }
            }
            Ok(false) => cache_opened = true,
            Err(_) => cache_available = false,
        }
        if cache_opened && self.sync_native_evidence(cutoff).is_err() {
            self.native_cache_loaded = false;
            self.native_cache_version = None;
            cache_available = false;
        }
        // 未记录的冲突屏障仍须阻止发布不完整的计数。
        if cache_available {
            cache_available = native_endpoints::count_evidence_available(
                self.storage_dir.as_deref().unwrap_or(home),
                cutoff,
            )
            .unwrap_or(false);
        }
        snapshot.aliases = self.provider_cache.aliases.clone();
        let mut current_aliases = BTreeMap::new();
        let settings = self
            .settings_path
            .clone()
            .unwrap_or_else(codex_plus_core::paths::default_settings_path);
        let stamp = native_endpoints::config_stamp(&settings);
        if self.provider_stamp.as_ref() != Some(&stamp) {
            self.provider_endpoints.clear();
            self.provider_names.clear();
            self.provider_endpoint_since = 0;
            self.provider_stamp = None;
            if let Ok(profiles) = native_endpoints::profiles(&settings)
                && native_endpoints::config_stamp(&settings) == stamp
            {
                self.provider_endpoints = native_endpoints::endpoints(&profiles);
                self.provider_endpoint_since = self
                    .provider_cache
                    .endpoint_binding_since(&self.provider_endpoints)
                    .unwrap_or_else(|_| Local::now().timestamp_millis());
                self.provider_names = profiles
                    .into_iter()
                    .map(|name| (name.id, name.name))
                    .collect();
                self.provider_stamp = Some(stamp);
            }
        }
        snapshot.provider_names = self.provider_names.clone();
        let mut seen = HashMap::new();
        let mut tools = BTreeMap::new();
        let mut incomplete_rollout_sessions = HashSet::new();
        if self.use_token_snapshot && self.token_runtime.is_none() {
            match token_checkpoint::Runtime::open(home, self.storage_dir.as_deref().unwrap_or(home)) {
                Ok(runtime) => {
                    self.files.clear();
                    self.token_runtime = Some(runtime);
                }
                Err(error) => snapshot.token_snapshot_error = Some(error.to_string()),
            }
        }
        if let Some(runtime) = &mut self.token_runtime {
            let paths = discover(home, self.files.is_empty(), &mut snapshot.errors);
            match runtime.refresh(
                paths,
                (projection_start, projection_end),
                &mut self.files,
                &mut snapshot,
            ) {
                Ok(incomplete) => {
                    snapshot.token_reader = true;
                    incomplete_rollout_sessions = incomplete;
                }
                Err(error) => {
                    // SQLite 失败时明确回到原始文件，不混合两种来源的半成品。
                    self.token_runtime = None;
                    self.files.clear();
                    snapshot.token_snapshot_error = Some(error.to_string());
                    snapshot.files = 0;
                    snapshot.compressed = 0;
                    snapshot.indexed = 0;
                    snapshot.errors = 0;
                    snapshot.issues = 0;
                    snapshot.bytes_read = 0;
                    snapshot.activity_truncated = false;
                }
            }
        }
        if !snapshot.token_reader {
            let paths = discover(home, self.files.is_empty(), &mut snapshot.errors);
            let existing: HashSet<_> = paths.iter().cloned().collect();
            self.files.retain(|path, _| existing.contains(path));
            let mut budget = index_budget::Budget::new(self.files.values());
            for path in paths {
                snapshot.files += 1;
                snapshot.compressed +=
                    usize::from(path.extension().is_some_and(|ext| ext == "zst"));
                let state = self.files.entry(path.clone()).or_default();
                state.bytes_read = 0;
                let previous_usage = index_budget::Usage::of(state);
                budget.replace(previous_usage, index_budget::Usage::default());
                let read = state.read_with_budget(&path, cutoff, &mut budget);
                if !matches!(&read, Ok(true)) || state.issues != 0 {
                    state.mark_incomplete_scope(&path, &mut incomplete_rollout_sessions);
                }
                match read {
                    Err(_) => {
                        snapshot.errors += 1;
                        // 下次从有效文件头重试，不能让失败的解压流留下错误累计基线。
                        *state = FileState::default();
                    }
                    Ok(true) => snapshot.indexed += 1,
                    Ok(false) => snapshot.errors += 1,
                }
                budget.replace(
                    index_budget::Usage::default(),
                    index_budget::Usage::of(state),
                );
                snapshot.issues += state.issues;
                snapshot.activity_truncated |= state.activity_truncated;
                snapshot.execution_truncated |= state.execution_truncated;
                snapshot.bytes_read += state.bytes_read;
            }
        }
        // 原有事件 ID 保持不变；仅给有明确不同轮次的碰撞分配独立身份。
        let mut turns = HashMap::<[u8; 32], (bool, HashSet<String>, i64)>::new();
        for event in self
            .files
            .values()
            .filter(|state| !state.identity_conflict && !state.session.is_empty())
            .flat_map(|state| &state.events)
            .filter(|event| event.terminal_response.is_none())
        {
            let family = turns
                .entry(event.original_id)
                .or_insert_with(|| (event.inherited, HashSet::new(), 0));
            if !family.0 && event.inherited {
                continue;
            }
            if family.0 && !event.inherited {
                family.0 = false;
                family.1.clear();
            }
            if !event.turn.is_empty() {
                family.1.insert(event.turn.clone());
            }
            family.2 = family.2.max(
                DateTime::parse_from_rfc3339(&event.timestamp)
                    .map_or(0, |time| time.timestamp_millis()),
            );
        }
        let observed_collisions: HashMap<_, _> = turns
            .into_iter()
            .filter_map(|(id, (_, turns, at))| (turns.len() > 1).then_some((id, at)))
            .collect();
        let collision_identity_available = match self
            .provider_cache
            .event_collisions(&observed_collisions, cutoff)
        {
            Ok(collisions) => {
                self.collision_families = collisions;
                true
            }
            Err(_) => {
                cache_available = false;
                self.collision_families
                    .extend(observed_collisions.keys().copied());
                false
            }
        };
        for event in self
            .files
            .values_mut()
            .flat_map(|state| &mut state.events)
            .filter(|event| event.terminal_response.is_none())
        {
            let original = event.original_id;
            event.id = if self.collision_families.contains(&original) && !event.turn.is_empty() {
                let mut digest = Sha256::new();
                digest.update(b"usage-turn-collision-v1\0");
                digest.update(original);
                digest.update(event.turn.as_bytes());
                digest.finalize().into()
            } else {
                if self.collision_families.contains(&original) {
                    event.context_conflicts.turn = true;
                    event.count_uncertain = true;
                }
                original
            };
        }
        for (path, state) in &self.files {
            if state.identity_conflict || state.session.is_empty() && state.stamp.is_some() {
                snapshot.ignored += 1;
                continue;
            }
            if !state.session.is_empty() {
                snapshot.sessions.insert(state.session.clone());
                let info = snapshot
                    .session_info
                    .entry(state.session.clone())
                    .or_insert_with(|| {
                        json!({
                            "model":"","provider":"","role":state.role
                        })
                    });
                if !state.model.is_empty() || info["model"].as_str().unwrap_or("").is_empty() {
                    *info = json!({
                    "model":state.model,"provider":usage_provider(&state.model, &state.provider, &self.provider_names),
                    "role":state.role
                    });
                }
                if let Some(id) = segments::rollout_id(path) {
                    let id = id.to_string();
                    snapshot
                        .aliases
                        .entry(id.clone())
                        .and_modify(|previous| {
                            if *previous != state.session {
                                *previous = id.clone();
                            }
                        })
                        .or_insert_with(|| state.session.clone());
                    current_aliases.insert(id.clone(), snapshot.aliases[&id].clone());
                }
            }
            for event in &state.events {
                if event.terminal_response.is_some()
                    || event.date
                        < if snapshot.token_reader {
                            projection_start
                        } else {
                            cutoff
                        }
                {
                    continue;
                }
                if let Some(&position) = seen.get(&event.id) {
                    let previous: &mut UsageEvent = &mut snapshot.events[position];
                    if previous.inherited && !event.inherited {
                        *previous = event.clone();
                    } else if previous.inherited == event.inherited {
                        previous.count_uncertain |= event.count_uncertain;
                        previous.total.cached_known &= event.total.cached_known;
                        previous.delta.cached_known &= event.delta.cached_known;
                        if let (Some(last), Some(other)) = (&mut previous.last, event.last) {
                            last.cached_known &= other.cached_known;
                        }
                        previous.merge_duplicate_context(event, &self.provider_names);
                    }
                    continue;
                }
                if snapshot.events.len() == MAX_EVENTS {
                    snapshot.issues += 1;
                    break;
                }
                let cursor = snapshot
                    .cursors
                    .entry(event.session.clone())
                    .or_insert_with(|| (event.timestamp.clone(), event.total));
                if event.timestamp >= cursor.0 {
                    *cursor = (event.timestamp.clone(), event.total);
                }
                seen.insert(event.id, snapshot.events.len());
                snapshot.events.push(event.clone());
            }
            for tool in &state.tools {
                if tool.date >= cutoff {
                    // 同一调用在复制/迁移日志里只保留一个完成回执。
                    tools.insert((tool.call.session.clone(), tool.id.clone()), tool.clone());
                }
            }
            let start = snapshot.execution_calls.len();
            snapshot.execution_calls.extend_from_slice(&state.execution_calls);
            if state.execution_detail_bytes != 0
                && let Some(stamp) = state.stamp
                && let Some(header) = state.execution_header
            {
                snapshot.execution_sources.push(execution_detail::Source {
                    calls: start..snapshot.execution_calls.len(),
                    path: path.clone(),
                    stamp,
                    header,
                    committed_end: state.offset,
                });
            }
        }
        // 真正有独立头部的会话不是另一个会话的别名。
        for state in self
            .files
            .values()
            .filter(|state| !state.identity_conflict && !state.session.is_empty())
        {
            snapshot
                .aliases
                .insert(state.session.clone(), state.session.clone());
            current_aliases.insert(state.session.clone(), state.session.clone());
        }
        snapshot
            .collect_scope_parents(self.files.values().filter(|state| !state.identity_conflict));
        snapshot.tools = tools.into_values().collect();
        // 无法读取累计输入或输出时，整个会话的增量边界暂时不可核验。
        let incomplete_sessions: HashSet<_> = self
            .files
            .values()
            .filter(|state| state.invalid_counts)
            .flat_map(|state| {
                std::iter::once(&state.session)
                    .chain(state.events.iter().map(|event| &event.session))
                    .chain(
                        state
                            .inherited_contexts
                            .iter()
                            .map(|context| &context.session),
                    )
            })
            .cloned()
            .collect();
        for event in &mut snapshot.events {
            event.count_incomplete = incomplete_sessions.contains(&event.session);
        }
        let prefixes = segments::referenced_prefixes(&self.files);
        let (components, mut predecessors, contradictory_order) =
            segments::causal_order(&mut snapshot.events, &self.files, &prefixes);
        snapshot.issues += usize::from(contradictory_order);
        let unresolved =
            segments::prune_transitive_predecessors(&mut predecessors, &components, 1_000_000);
        let ordered_totals: Vec<_> = snapshot.events.iter().map(|event| event.total).collect();
        seen.clear();
        seen.extend(
            snapshot
                .events
                .iter()
                .enumerate()
                .map(|(position, event)| (event.id, position)),
        );
        let mut continuation_starts = vec![false; snapshot.events.len()];
        let mut independent_starts = vec![false; snapshot.events.len()];
        let mut external_baselines = HashMap::new();
        for (path, state) in self
            .files
            .iter()
            .filter(|(_, state)| !state.identity_conflict)
        {
            if state.session.is_empty() && state.stamp.is_some() {
                continue;
            }
            for event in &state.events {
                let Some(&position) = seen.get(&event.id) else {
                    continue;
                };
                if snapshot.events[position].inherited != event.inherited {
                    continue;
                }
                if !state.continuation || event.has_file_baseline {
                    independent_starts[position] = true;
                } else if let Some(prefix) = prefixes.get(path) {
                    if let segments::PrefixCount::Baseline(total) = prefix {
                        external_baselines.entry(position).or_insert(*total);
                    }
                } else {
                    continuation_starts[position] = true;
                }
            }
        }
        let mut count_evidence = HashMap::new();
        let mut conflicting_evidence = Vec::new();
        let mut alternate_totals = HashMap::<_, Vec<Tokens>>::new();
        for event in &snapshot.events {
            alternate_totals
                .entry((
                    event.session.clone(),
                    event.timestamp.clone(),
                    event.turn.clone(),
                    event.total.input_tokens,
                    event.total.output_tokens,
                ))
                .or_default()
                .push(event.total);
        }
        let mut preceding_totals = Vec::with_capacity(snapshot.events.len());
        let mut previous_baselines = Vec::with_capacity(snapshot.events.len());
        let merge_delta = |event: &mut UsageEvent, other: Tokens, temporary: bool| {
            if event.delta.same_counts(other) && event.delta.cached_known == other.cached_known {
                return;
            }
            if event.delta.input_tokens != other.input_tokens
                || event.delta.output_tokens != other.output_tokens
            {
                if !event.count_incomplete {
                    event.count_pending |= temporary;
                    event.count_uncertain = true;
                }
            }
            if !event.delta.cached_known
                || !other.cached_known
                || event.delta.cached_input_tokens != other.cached_input_tokens
            {
                event.delta.cached_input_tokens = 0;
                event.delta.cached_known = false;
            }
            if event.delta.reasoning_output_tokens != other.reasoning_output_tokens {
                event.delta.reasoning_output_tokens = None;
            }
        };
        seen.clear();
        // 模型仅取解析时已有的上下文或精确补证；会话摘要及其他事件不能证明连续性。
        for (position, event) in snapshot.events.iter_mut().enumerate() {
            event.provider =
                usage_provider(&event.model, &event.provider, &self.provider_names).to_owned();
            if event.context_conflicts.provider {
                event.provider.clear();
            }
            let previous_position = predecessors[position]
                .iter()
                .copied()
                .filter(|&before| before < position)
                .max();
            let previous = previous_position
                .map(|before| ordered_totals[before])
                .or(external_baselines.get(&position).copied());
            previous_baselines.push(previous);
            let unanchored = previous.is_none()
                && continuation_starts[position]
                && !independent_starts[position];
            event.count_pending |= unresolved[position]
                || unanchored
                || previous.is_none() && !event.has_file_baseline && event.last.is_none();
            event.count_uncertain |= event.count_pending;
            if unresolved[position] {
                event.delta = Tokens::default();
            } else {
                event.count_uncertain |= event.last.is_none()
                    && previous.is_some_and(|before| event.total.requires_last_after(before));
                event.delta = event.session_delta(previous);
            }
            // 竞争基线会影响本流下一次增量；其他分段插入不能解除这种不确定性。
            if !unresolved[position] {
                for &before in &predecessors[position] {
                    if let Some(Some(totals)) = preceding_totals.get(before) {
                        for &total in *totals {
                            merge_delta(
                                event,
                                event.session_delta(Some(total)),
                                predecessors[position].len() > 1,
                            );
                        }
                    }
                }
            }
            // 缓存/推理分量也可能被补全或修正，不能让它们掩盖相同累计输入输出的竞争记录。
            let evidence_key = (
                event.session.clone(),
                event.timestamp.clone(),
                event.turn.clone(),
                event.total.input_tokens,
                event.total.output_tokens,
            );
            preceding_totals.push(alternate_totals.get(&evidence_key));
            if let Some(first) = count_evidence.insert(evidence_key, position) {
                conflicting_evidence.push(first);
                conflicting_evidence.push(position);
            }
            seen.insert(event.id, position);
        }
        for position in conflicting_evidence {
            snapshot.events[position].count_uncertain = true;
        }
        // 使用同一个会话基线比较所有同优先级副本，不能用首次出现的文件决定计数。
        for (path, state) in self
            .files
            .iter()
            .filter(|(_, state)| !state.identity_conflict)
        {
            let mut source_previous = HashMap::new();
            for candidate in &state.events {
                let Some(&position) = seen.get(&candidate.id) else {
                    continue;
                };
                let selected = &mut snapshot.events[position];
                if candidate.inherited != selected.inherited {
                    continue;
                }
                let previous = source_previous
                    .insert(candidate.session.as_str(), position)
                    .filter(|&before| {
                        before != position && predecessors[position].binary_search(&before).is_ok()
                    })
                    .map(|before| ordered_totals[before])
                    .or_else(|| {
                        if !candidate.has_file_baseline {
                            match prefixes.get(path) {
                                Some(segments::PrefixCount::Baseline(total)) => Some(*total),
                                Some(segments::PrefixCount::Event(id, total))
                                    if seen.get(id).is_none_or(|before| {
                                        predecessors[position].binary_search(before).is_ok()
                                    }) =>
                                {
                                    Some(*total)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    })
                    .or(previous_baselines[position]);
                if !unresolved[position] {
                    merge_delta(
                        selected,
                        candidate.session_delta(previous),
                        predecessors[position].len() > 1
                            || external_baselines.contains_key(&position)
                                && prefixes.get(path).is_some_and(|prefix| {
                                    matches!(prefix, segments::PrefixCount::Baseline(_))
                                }),
                    );
                }
            }
        }
        let component_correction = |before: Tokens, after: Tokens| {
            if before.input_tokens != after.input_tokens
                || before.output_tokens != after.output_tokens
            {
                return (false, false);
            }
            (
                before.cached_known
                    && after.cached_known
                    && before.cached_input_tokens != after.cached_input_tokens,
                before.reasoning_output_tokens.is_some()
                    && after.reasoning_output_tokens.is_some()
                    && before.reasoning_output_tokens != after.reasoning_output_tokens,
            )
        };
        let mut corrections = Vec::new();
        for (after, before_positions) in predecessors.iter().enumerate() {
            if unresolved[after] {
                continue;
            }
            for &before in before_positions {
                if snapshot.events[before].session != snapshot.events[after].session {
                    continue;
                }
                let flags = component_correction(ordered_totals[before], ordered_totals[after]);
                if flags.0 || flags.1 {
                    corrections.push((before, flags));
                }
            }
        }
        if !corrections.is_empty() {
            // 修正只影响同一累计链中此前的事件，不传播到兄弟分支或修正后的增量。
            let mut affected = vec![(false, false); snapshot.events.len()];
            while let Some((position, (cached, reasoning))) = corrections.pop() {
                let flags = (
                    cached && !affected[position].0,
                    reasoning && !affected[position].1,
                );
                if !flags.0 && !flags.1 {
                    continue;
                }
                affected[position].0 |= flags.0;
                affected[position].1 |= flags.1;
                if unresolved[position] {
                    continue;
                }
                for &before in &predecessors[position] {
                    if snapshot.events[position].session == snapshot.events[before].session
                        && ordered_totals[position].is_monotonic_after(ordered_totals[before])
                    {
                        let boundary =
                            component_correction(ordered_totals[before], ordered_totals[position]);
                        corrections
                            .push((before, (flags.0 && !boundary.0, flags.1 && !boundary.1)));
                    }
                }
            }
            for (event, (cached, reasoning)) in snapshot.events.iter_mut().zip(affected) {
                if cached {
                    event.delta.cached_input_tokens = 0;
                    event.delta.cached_known = false;
                }
                if reasoning {
                    event.delta.reasoning_output_tokens = None;
                }
            }
        }
        let scan_complete = snapshot.errors == 0 && snapshot.issues == 0;
        let count_cache_has_room = self.native_evidence.observe_count_conflicts(
            &mut snapshot.events,
            scan_complete && collision_identity_available,
        );
        if !collision_identity_available {
            for event in &mut snapshot.events {
                event.count_incomplete = true;
            }
        }
        snapshot.count_cache_available = cache_available && count_cache_has_room;
        snapshot.unobserved_count_conflicts =
            self.native_evidence.unobserved_count_conflicts(&seen);
        terminal_receipts::reconcile(
            self.files
                .values()
                .filter(|state| !state.identity_conflict)
                .flat_map(|state| &state.events),
            &mut snapshot.events,
        );
        snapshot.events.retain(|event| {
            event.delta.total_tokens > 0
                || event.count_uncertain
                || event.count_incomplete
                || event.context_conflicts.any()
        });
        self.request_evidence.refresh(request_log);
        let aliases = RequestSessionAliases::new(&snapshot.aliases);
        self.request_evidence.deferred_rollout_events.clear();
        if snapshot.token_reader && !incomplete_rollout_sessions.is_empty() {
            // 关联源有缺口时暂停补证，不改变可读副本的计量，也不写拒绝。
            let gaps: HashSet<_> = incomplete_rollout_sessions
                .iter()
                .filter_map(|session| aliases.resolve(session))
                .collect();
            self.request_evidence
                .deferred_rollout_events
                .extend(snapshot.events.iter().filter_map(|event| {
                    aliases
                        .resolve(&event.session)
                        .is_some_and(|session| gaps.contains(&session))
                        .then_some(event.id)
                }));
        }
        let captured = self.request_evidence.supplement_captured(
            &snapshot.events,
            &snapshot.aliases,
            &self.provider_cache,
        );
        let mut observations =
            HashMap::<String, (&SessionModelObservation, bool, bool, bool)>::new();
        let mut unavailable_session_models = HashSet::new();
        for state in self
            .files
            .values()
            .filter(|state| !state.identity_conflict && !state.session.is_empty())
        {
            for (session, observation) in &state.model_observations {
                let Some(session) = aliases.resolve(session) else {
                    if observation.had_unavailable {
                        unavailable_session_models.insert(session.clone());
                    }
                    continue;
                };
                let entry =
                    observations
                        .entry(session)
                        .or_insert((observation, false, false, false));
                entry.1 |= observation.had_unavailable;
                entry.3 |= observation.unordered;
                if observation.at > entry.0.at {
                    entry.0 = observation;
                    entry.2 = false;
                } else if observation.at == entry.0.at
                    && (observation.model != entry.0.model
                        || observation.provider != entry.0.provider
                        || observation.role != entry.0.role
                        || observation.unavailable != entry.0.unavailable)
                {
                    entry.2 = true;
                }
            }
        }
        for (session, (latest, had_unavailable, tied, unordered)) in observations {
            if !had_unavailable && unknown_model(&latest.model) && !tied && !unordered {
                continue;
            }
            if latest.unavailable || unknown_model(&latest.model) || tied || unordered {
                if let Some(info) = snapshot.session_info.get_mut(&session) {
                    info["model"] = json!("");
                    if tied || unordered {
                        info["provider"] = json!("");
                        info["role"] = json!("unknown");
                    } else {
                        info["provider"] = json!(usage_provider(
                            &latest.model,
                            &latest.provider,
                            &self.provider_names
                        ));
                        info["role"] = json!(latest.role);
                    }
                }
                unavailable_session_models.insert(session);
            } else if let Some(info) = snapshot.session_info.get_mut(&session) {
                info["model"] = json!(latest.model);
                info["provider"] = json!(usage_provider(
                    &latest.model,
                    &latest.provider,
                    &self.provider_names
                ));
                info["role"] = json!(latest.role);
            }
        }
        self.request_evidence.supplement_missing_session_models(
            &mut snapshot.session_info,
            &unavailable_session_models,
            &aliases,
            Local::now().timestamp_millis(),
        );
        self.request_evidence
            .collision_families
            .clone_from(&self.collision_families);
        snapshot.provider_recovery = self.request_evidence.attribute_with_cache(
            &mut snapshot.events,
            &mut snapshot.provider_names,
            &snapshot.aliases,
            &self.provider_cache,
        );
        snapshot.live_requests = self.request_evidence.records.clone();
        for record in &mut snapshot.live_requests {
            if self.request_evidence.captured_id_check_error.is_some()
                || self.request_evidence.captured_rejected.contains(&record.id)
            {
                // 拒绝记录仍作为合并屏障和竞争证据，不能过滤后拼接两侧请求。
                record.success = false;
            }
        }
        snapshot.provider_recovery["capturedProxyRequestsRead"] = json!(captured.0);
        snapshot.provider_recovery["capturedProxyLimited"] =
            json!(captured.1 || snapshot.provider_recovery["delayedSupplierLookupFailed"] == true);
        snapshot.provider_recovery["nativeEndpoint"] = self.native_evidence.attribute(
            || native_endpoints::log_paths_for_home(home),
            &mut snapshot.events,
            &self.provider_endpoints,
            self.provider_endpoint_since,
            &snapshot.aliases,
            &self.provider_cache,
            if !snapshot.count_cache_available {
                native_endpoints::ScanCoverage::Unavailable
            } else if scan_complete {
                native_endpoints::ScanCoverage::Complete
            } else {
                native_endpoints::ScanCoverage::Partial(&incomplete_rollout_sessions)
            },
        );
        self.supplement_legacy_evidence(&settings, &mut snapshot);
        self.supplier_evidence.supplement(
            &settings,
            &mut snapshot,
            &self.request_evidence.deferred_rollout_events,
        );
        let writes = self
            .provider_cache
            .save(&self.request_evidence.verified, &current_aliases);
        cache_available &= writes.is_ok();
        let native_writes = if cache_opened && self.native_cache_loaded {
            self.native_evidence.save_bounded(
                self.storage_dir.as_deref().unwrap_or(home),
                cutoff,
                &snapshot.events,
            )
        } else {
            Err(anyhow::anyhow!("native evidence cache unavailable"))
        };
        cache_available &= native_writes.is_ok();
        if cache_opened && self.native_cache_loaded {
            match self.native_evidence_available(home, cutoff) {
                Ok(available) => cache_available &= available,
                Err(_) => {
                    self.native_cache_loaded = false;
                    self.native_cache_version = None;
                    cache_available = false;
                }
            }
        }
        self.native_evidence
            .apply_count_conflicts(&mut snapshot.events);
        let observed = snapshot
            .events
            .iter()
            .enumerate()
            .map(|(position, event)| (event.id, position))
            .collect();
        snapshot.unobserved_count_conflicts =
            self.native_evidence.unobserved_count_conflicts(&observed);
        snapshot.count_cache_available &= cache_available
            && native_writes
                .as_ref()
                .is_ok_and(|(_, available)| *available);
        // 精确事件证据供尚未合并的实时回执使用；不把最后供应商推广到整段会话。
        let now = Local::now().timestamp_millis();
        let mut recent: Vec<_> = snapshot
            .events
            .iter()
            .filter(|event| {
                !event.context_conflicts.any()
                    && !event.count_uncertain
                    && !event.count_incomplete
                    && event.total.cached_known
                    && event.delta.cached_known
                    && snapshot.count_cache_available
                    && !unknown_provider(&event.provider)
                    && event.provider_source.as_deref().is_none_or(|source| {
                        matches!(source, "upstream-exact-bidirectional" | "request-log-exact")
                    })
                    && DateTime::parse_from_rfc3339(&event.timestamp).is_ok_and(|at| {
                        (0..=600_000).contains(&now.saturating_sub(at.timestamp_millis()))
                    })
            })
            .collect();
        recent.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        let mut per_session = HashMap::new();
        for event in recent.into_iter().take(128) {
            let count = per_session.entry(&event.session).or_insert(0usize);
            if *count >= 16 {
                continue;
            }
            *count += 1;
            let info = snapshot
                .session_info
                .entry(event.session.clone())
                .or_insert_with(|| json!({}));
            if !info["verifiedUsage"].is_array() {
                info["verifiedUsage"] = json!([]);
            }
            info["verifiedUsage"].as_array_mut().unwrap().push(json!({
                "sourceEventId":event.id.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
                "timestamp":event.timestamp,"model":event.model,"provider":event.provider,
                "providerSource":event.provider_source,"role":event.role,"total":event.total.value(),"delta":event.delta.value()
            }));
        }
        snapshot.provider_recovery["nativeCacheWrittenRecords"] =
            json!(native_writes.as_ref().map_or(0, |(written, _)| *written));
        snapshot.provider_recovery["cacheAvailable"] = json!(cache_available);
        snapshot.provider_recovery["cacheWrittenRecords"] = json!(writes.unwrap_or(0));
        if let Some(error) = &self.request_evidence.captured_id_check_error {
            snapshot.provider_recovery["capturedValidationError"] = json!(error);
        }
        snapshot.provider_recovery["sessionInferredEvents"] =
            json!(self.request_evidence.infer_providers(
                &mut snapshot.events,
                &mut snapshot.provider_names,
                &snapshot.aliases,
            ));
        snapshot.tools.sort_by(|a, b| {
            a.call
                .timestamp
                .cmp(&b.call.timestamp)
                .then(a.id.cmp(&b.id))
        });
        if snapshot.tools.len() > MAX_ACTIVITY {
            snapshot.activity_truncated = true;
            snapshot.tools.drain(..snapshot.tools.len() - MAX_ACTIVITY);
        }
        snapshot.ready = true;
        snapshot.updated_at = Local::now().timestamp_millis();
        snapshot.elapsed_ms = started.elapsed().as_millis();
        snapshot
    }
}

impl FileState {
    fn metered_events(&self) -> usize {
        self.events.len() - self.terminal_receipt_count
    }

    fn mark_incomplete_scope(&self, path: &Path, sessions: &mut HashSet<String>) {
        // 只记录缺口关联到的会话或原始来源；无标识的文件不能撤下其他会话的旧证明。
        sessions.extend(segments::rollout_id(path).map(|rollout| rollout.to_string()));
        sessions.extend(self.history_base.iter().map(|base| base.rollout.to_string()));
        sessions.extend(
            std::iter::once(&self.session)
                .chain(self.scope_parent_candidates.keys())
                .chain(self.history_boundary.parent.iter())
                .chain(self.inherited_contexts.iter().map(|context| &context.session))
                .chain(self.inherited_contexts.iter().filter_map(|context| {
                    context.prefix.as_ref().map(|(parent, _)| parent)
                }))
                .filter(|session| !session.is_empty())
                .cloned(),
        );
    }

    fn inherited_context(&mut self, ordinal: u64) -> &mut InheritedUsageContext {
        if self.inherited_contexts.is_empty() {
            self.inherited_contexts.push(InheritedUsageContext {
                session: self.history_boundary.parent.clone().unwrap(),
                end: self.history_boundary.start.unwrap(),
                ..InheritedUsageContext::default()
            });
        }
        while self.inherited_contexts.len() > 1
            && ordinal >= self.inherited_contexts.last().unwrap().end
        {
            self.inherited_contexts.pop();
        }
        loop {
            let context = self.inherited_contexts.last().unwrap();
            let Some((parent, end)) = context.prefix.as_ref().filter(|(_, end)| ordinal < *end)
            else {
                break;
            };
            if context.ambiguous
                || self.inherited_contexts.len() >= 32
                || *end > context.end
                || parent == &self.session
                || self
                    .inherited_contexts
                    .iter()
                    .any(|context| &context.session == parent)
            {
                self.inherited_contexts.last_mut().unwrap().ambiguous = true;
                break;
            }
            self.inherited_contexts.push(InheritedUsageContext {
                session: parent.clone(),
                end: *end,
                ..InheritedUsageContext::default()
            });
        }
        self.inherited_contexts.last_mut().unwrap()
    }

    fn read_with_budget(
        &mut self,
        path: &Path,
        cutoff: NaiveDate,
        budget: &mut index_budget::Budget,
    ) -> io::Result<bool> {
        let before = fs::symlink_metadata(path)?;
        if !before.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rollout path changed",
            ));
        }
        let observed = (
            before.len(),
            before.modified().ok(),
            observed_file_identity(path, &before)?,
        );
        let unchanged =
            self.stamp == Some(observed) && self.reader.is_none() && !self.resume_pending;
        let mut file = if unchanged {
            None
        } else {
            if fs::canonicalize(path)? != path {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "rollout path changed",
                ));
            }
            Some(File::open(path)?)
        };
        let stamp = if let Some(file) = &file {
            let metadata = file.metadata()?;
            let identity = Some(codex_plus_core::codex_sqlite::opened_file_identity(file)?);
            if identity != observed.2 || fs::canonicalize(path)? != path {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "rollout identity changed",
                ));
            }
            (metadata.len(), metadata.modified().ok(), identity)
        } else {
            observed
        };
        let compressed = path.extension().is_some_and(|ext| ext == "zst");
        let events_before = self.events.len();
        self.terminal_receipt_count = 0;
        self.events.retain(|event| {
            if event.date >= cutoff
                || event.terminal_response.is_some()
                    && event.date.succ_opt().is_some_and(|day| day >= cutoff)
            {
                self.terminal_receipt_count += usize::from(event.terminal_response.is_some());
                return true;
            }
            if event.terminal_response.is_none()
                && let Some(position) = event.rollout_position
                && self
                    .expired_count
                    .is_none_or(|(previous, _)| position > previous)
            {
                self.expired_count = Some((position, event.total));
            }
            false
        });
        if self.events.len() < events_before
            && self.events.capacity() > self.events.len().saturating_mul(2).max(16)
        {
            self.events.shrink_to_fit();
        }
        let tools_before = self.tools.len();
        self.tools.retain(|tool| tool.date >= cutoff);
        if self.tools.len() < tools_before
            && self.tools.capacity() > self.tools.len().saturating_mul(2).max(16)
        {
            self.tools.shrink_to_fit();
        }
        let now = Local::now().timestamp_millis();
        executions::compact(self, now);
        self.calls.retain(|_, call| {
            DateTime::parse_from_rfc3339(&call.timestamp)
                .is_ok_and(|time| time.with_timezone(&Local).date_naive() >= cutoff)
        });
        if self.calls.capacity() > self.calls.len().saturating_mul(4).max(64) {
            self.calls.shrink_to_fit();
        }
        self.exec_skills.retain(|_, pending| {
            DateTime::parse_from_rfc3339(&pending.call.timestamp)
                .is_ok_and(|time| time.with_timezone(&Local).date_naive() >= cutoff)
        });
        self.exec_polls
            .retain(|_, session| self.exec_skills.contains_key(session));
        if self.exec_skills.capacity() > self.exec_skills.len().saturating_mul(4).max(64) {
            self.exec_skills.shrink_to_fit();
        }
        if self.exec_polls.capacity() > self.exec_polls.len().saturating_mul(4).max(64) {
            self.exec_polls.shrink_to_fit();
        }
        let mut meter = index_budget::Meter::new(self);
        let cursor_bytes = if self.reader.is_some() {
            index_budget::CURSOR_BYTES
        } else {
            0
        };
        meter.refresh(self, cursor_bytes);
        if self.stamp == Some(stamp) && self.reader.is_none() && !self.resume_pending {
            return Ok(self.committed_offset() == self.offset && !self.skipping);
        }
        if self.stamp.is_some_and(|old| {
            old != stamp
                && (compressed
                    || self.invalid_counts
                    || old.0 > stamp.0
                    || old.2 != stamp.2
                    || old.0 == stamp.0 && old.1 != stamp.1)
        }) {
            *self = Self {
                source_generation: self.source_generation + 1,
                ..Self::default()
            };
            meter = index_budget::Meter::new(self);
            meter.refresh(self, 0);
        }
        if self.reader.is_none() {
            if !budget.can_open(self) {
                return Ok(false);
            }
            let mut file = file
                .take()
                .ok_or_else(|| io::Error::other("missing rollout reader"))?;
            if !compressed {
                file.seek(SeekFrom::Start(self.offset))?;
            } else if self.resume_pending {
                // 重开压缩流须跳过已提交的解压字节，但不重放计数。
                self.replay_remaining = self.offset;
            }
            self.reader = Some(index_budget::ReadCursor::new(file, compressed)?);
            self.resume_pending = false;
            self.retained_charge += index_budget::CURSOR_BYTES;
        }
        self.stamp = Some(stamp);
        let mut cursor = self.reader.take().unwrap();
        cursor.set_allowance(budget.source_left);
        let mut waiting_for_append = false;
        let result = (|| -> io::Result<bool> {
            let input = &mut cursor.input;
            loop {
                if self.replay_remaining != 0 {
                    let limit = budget.read_limit(self);
                    if limit == 0 {
                        return Ok(false);
                    }
                    let bytes = input.fill_buf()?;
                    if bytes.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "compressed rollout ended before its committed cursor",
                        ));
                    }
                    let length = self.replay_remaining.min(bytes.len().min(limit) as u64);
                    input.consume(length as usize);
                    self.replay_remaining -= length;
                    self.bytes_read += length;
                    budget.charge_read(length as usize);
                    continue;
                }
                if self.pending.last() == Some(&b'\n')
                    || self.oversized.as_ref().is_some_and(|spool| spool.complete)
                {
                    if !self.accept_pending_line(path, compressed, cutoff, budget, &mut meter)? {
                        return Ok(false);
                    }
                }
                if !budget.can_read(self) {
                    return Ok(false);
                }
                let bytes = input.fill_buf()?;
                if bytes.is_empty() {
                    if compressed {
                        if let Some(spool) = &mut self.oversized {
                            spool.complete = true;
                            continue;
                        }
                        if !self.pending.is_empty()
                            && !self
                                .accept_pending_line(path, compressed, cutoff, budget, &mut meter)?
                        {
                            return Ok(false);
                        }
                        self.skipping = false;
                    }
                    let complete = self.committed_offset() == self.offset && !self.skipping;
                    waiting_for_append = !compressed && !complete;
                    return Ok(complete);
                }
                let length = bytes
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(bytes.len(), |pos| pos + 1)
                    .min(budget.read_limit(self));
                if length == 0 {
                    return Ok(false);
                }
                let part = &bytes[..length];
                let complete = part.last() == Some(&b'\n');
                if let Some(spool) = &mut self.oversized {
                    spool.extend(part)?;
                } else if !self.skipping
                    && (self.pending.len() + part.len() > MAX_LINE
                        || !self.pending.try_extend(part))
                {
                    if self
                        .pending
                        .iter()
                        .chain(part)
                        .find(|b| !b.is_ascii_whitespace())
                        .is_none_or(|b| *b == b'{')
                    {
                        let mut spool = oversized::Spool::new(&self.pending, compressed)?;
                        spool.extend(part)?;
                        self.oversized = Some(spool);
                    } else {
                        self.issues += 1;
                        self.pending_response = None;
                        self.skipping = true;
                    }
                    self.pending.clear();
                }
                self.offset += length as u64;
                self.bytes_read += length as u64;
                budget.charge_read(length);
                if complete && self.skipping {
                    self.skipping = false;
                }
                input.consume(length);
            }
        })();
        budget.source_left = cursor.allowance();
        match result {
            // WouldBlock 是输入预算耗尽，不是损坏流；保留解压器内部状态供下轮续读。
            Err(ref error) if error.kind() == io::ErrorKind::WouldBlock => {
                self.reader = Some(cursor);
                Ok(false)
            }
            Ok(false) => {
                if waiting_for_append {
                    meter.refresh(self, 0);
                } else {
                    self.reader = Some(cursor);
                }
                Ok(false)
            }
            other => {
                if self.pending.is_empty() {
                    self.pending.clear();
                }
                {
                    // 文件读完后释放扩容余量，给后续日期的计量记录留出配额。
                    self.events.shrink_to_fit();
                    self.tools.shrink_to_fit();
                    self.execution_calls.shrink_to_fit();
                    self.execution_by_id.shrink_to_fit();
                    self.execution_polls.shrink_to_fit();
                    self.calls.shrink_to_fit();
                    self.exec_skills.shrink_to_fit();
                    self.exec_polls.shrink_to_fit();
                    self.inherited_contexts.shrink_to_fit();
                }
                meter.refresh(self, 0);
                other
            }
        }
    }

    fn accept_pending_line(
        &mut self,
        path: &Path,
        compressed: bool,
        cutoff: NaiveDate,
        budget: &index_budget::Budget,
        meter: &mut index_budget::Meter,
    ) -> io::Result<bool> {
        if self.oversized.is_none() && !budget.accept_line(self, &self.pending) {
            if budget.event_blocked(self, &self.pending) {
                return Ok(false);
            }
            if self.pending.len() > index_budget::LINE_OVERHEAD
                || budget.line_exceeds_budget(self, &self.pending)
            {
                // 先去掉正文开销，再按保留元数据重新申请索引配额。
                self.oversized = Some(oversized::Spool::new(&self.pending, compressed)?);
                self.pending.clear();
            } else if !budget.can_skip_activity_line(self, &self.pending) {
                return Ok(false);
            }
        }
        if let Some(spool) = &mut self.oversized {
            let physical_bytes = spool.bytes;
            let skill_output = |id: &str| {
                self.exec_polls.contains_key(id)
                    || self.calls.get(id).is_some_and(|call| {
                        call.payload["arguments"]["skillNames"]
                            .as_array()
                            .is_some_and(|names| !names.is_empty())
                    })
            };
            let line = spool.finish(
                path,
                self.offset,
                self.stamp.unwrap().2,
                &self.session,
                skill_output,
            )?;
            // 缓存的投影已移出 Spool，重新计算保留内存后再申请解析空间。
            meter.refresh(self, index_budget::CURSOR_BYTES);
            let accepted = budget.accept_line(self, &line);
            let skip_for_memory = !accepted && budget.can_skip_activity_line(self, &line);
            if !accepted && !skip_for_memory {
                if !budget.line_exceeds_budget(self, &line) {
                    self.oversized.as_mut().unwrap().defer(line);
                    meter.refresh(self, index_budget::CURSOR_BYTES);
                    return Ok(false);
                }
                self.pending_response = None;
                self.issues += 1;
            } else {
                self.skip_activity = skip_for_memory || !budget.can_accept_activity(self);
                self.skip_executions = !budget.can_accept_execution(self);
                self.accept_record(&line, cutoff, physical_bytes, true);
            }
            self.oversized = None;
        } else {
            let accepted = budget.accept_line(self, &self.pending);
            let skip_for_memory = !accepted && budget.can_skip_activity_line(self, &self.pending);
            let line = std::mem::take(&mut self.pending);
            self.skip_activity = skip_for_memory || !budget.can_accept_activity(self);
            self.skip_executions = !budget.can_accept_execution(self);
            self.accept(&line, cutoff);
        }
        self.skipping = false;
        meter.refresh(self, index_budget::CURSOR_BYTES);
        Ok(true)
    }

    fn committed_offset(&self) -> u64 {
        self.offset
            - self
                .oversized
                .as_ref()
                .map_or(self.pending.len() as u64, |spool| spool.bytes)
    }

    fn accept(&mut self, line: &[u8], cutoff: NaiveDate) {
        self.accept_record(line, cutoff, line.len() as u64, false);
    }

    fn accept_record(&mut self, line: &[u8], cutoff: NaiveDate, line_bytes: u64, projected: bool) {
        if self.identity_conflict {
            return;
        }
        #[derive(Deserialize)]
        struct Envelope<'a> {
            #[serde(rename = "type")]
            kind: &'a str,
            timestamp: Option<&'a str>,
            ordinal: Option<i64>,
            #[serde(borrow)]
            payload: &'a RawValue,
        }
        let Ok(envelope) = serde_json::from_slice::<Envelope>(line) else {
            if !line.iter().all(u8::is_ascii_whitespace) {
                self.pending_response = None;
                self.issues += 1;
            }
            return;
        };
        let ordinal = envelope.ordinal.and_then(|n| u64::try_from(n).ok());
        if let Some(ordinal) = ordinal {
            let extent = self.rollout_extent.get_or_insert((ordinal, ordinal, 0));
            self.rollout_out_of_order |= extent.2 != 0 && ordinal != extent.1 + 1;
            extent.1 = ordinal;
            extent.2 = self.offset;
        } else if self.rollout_extent.is_some() {
            self.rollout_out_of_order = true;
        }
        let inherited = self.history_boundary.contains(ordinal);
        if envelope.kind == "token_usage_record" {
            if inherited {
                self.pending_response = Some(PendingUsageReceipt::Unusable);
                return;
            }
            let payload = terminal_receipts::fields(envelope.payload.get()).and_then(|fields| {
                fields
                    .into_iter()
                    .filter_map(|(key, value)| value.map(|value| (key, value)))
                    .map(|(key, value)| {
                        serde_json::from_str(value.get()).map(|value| (key.to_owned(), value))
                    })
                    .collect::<serde_json::Result<serde_json::Map<String, Value>>>()
                    .map(Value::Object)
            });
            let (Ok(payload), Some(time)) = (
                payload,
                envelope
                    .timestamp
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok()),
            ) else {
                self.pending_response = Some(PendingUsageReceipt::Unusable);
                return;
            };
            // 保留现有相邻回执的供应商证明，同时保存独立计量观察用于迟到补证。
            let parsed = (|| {
                if self.pending_response.is_some() {
                    return None;
                }
                if payload["thread_id"] != self.session
                    || self.turn.is_empty()
                    || payload["turn_id"] != self.turn
                {
                    return None;
                }
                let id = payload["response_id"]
                    .as_str()
                    .filter(|id| terminal_receipts::valid_response_id(id))?;
                let usage = Tokens::parse(&payload["usage"])?;
                let usage = usage.normalize_cache_input(
                    CacheAccounting::parse(&payload["usage"], usage),
                    None,
                    None,
                );
                let total = Tokens::parse(&payload["thread_token_usage"])?;
                Some(PendingUsageReceipt::One {
                    id: id.into(),
                    at: time.timestamp_millis(),
                    usage,
                    total,
                })
            })();
            self.pending_response = Some(parsed.unwrap_or(PendingUsageReceipt::Unusable));
            let date = time.with_timezone(&Local).date_naive();
            if (date >= cutoff || date.succ_opt().is_some_and(|day| day >= cutoff))
                && (self.history_boundary.parent.is_none() || ordinal.is_some())
                && let Some(mut receipt) = terminal_receipts::parse(
                    self,
                    &payload,
                    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    date,
                )
            {
                if self.terminal_receipt_count >= MAX_TERMINAL_RECEIPTS {
                    self.issues += 1;
                    return;
                }
                receipt.rollout_position =
                    ordinal.map(|ordinal| (ordinal, self.offset.saturating_sub(line_bytes), self.offset));
                self.events.push(receipt);
                self.terminal_receipt_count += 1;
            }
            return;
        }
        if matches!(envelope.kind, "session_meta" | "turn_context") {
            self.pending_response = None;
        }
        if !matches!(
            envelope.kind,
            "session_meta" | "turn_context" | "event_msg" | "response_item"
        ) {
            return;
        }
        // 忽略消息/推理正文，而不是把多 MB 的文本分配成 Value。
        let mut token_count = false;
        if envelope.kind == "response_item" {
            let Ok(item) = serde_json::from_str::<executions::Item>(envelope.payload.get()) else {
                #[derive(Deserialize)]
                struct Kind<'a> {
                    #[serde(rename = "type")]
                    kind: &'a str,
                }
                self.execution_truncated |= serde_json::from_str::<Kind>(envelope.payload.get())
                    .is_ok_and(|item| executions::Item::is_call_kind(item.kind));
                return;
            };
            if inherited || !item.is_call() && !item.is_output() {
                return;
            }
            let now = Local::now().timestamp_millis();
            if let Some(at) = envelope
                .timestamp
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            {
                let position = execution_detail::Position::at_end(self.offset, line_bytes);
                let recent =
                    at.with_timezone(&Local).date_naive() >= executions::retention_start(now);
                let at = at.timestamp_millis();
                if item.is_output() || item.is_poll() {
                    executions::accept_receipt(self, &item, at, now, position, projected);
                } else if recent {
                    if !self.skip_executions
                        && let Some(call) = executions::Observation::capture(
                            &item,
                            &self.session,
                            at,
                            now,
                        )
                    {
                        executions::push(self, call.with_position(position, now));
                    } else {
                        self.execution_truncated = true;
                    }
                }
            } else if item.is_call() && !item.is_poll() {
                self.execution_truncated = true;
            }
            // 工具元数据独立推进；旧的 Skill/MCP 正文证据仍用自己的截断状态。
            if self.skip_activity {
                self.activity_truncated = true;
                return;
            }
            if !item.needs_activity_payload(self) {
                return;
            }
        } else if envelope.kind == "event_msg" {
            #[derive(Deserialize)]
            struct Event<'a> {
                #[serde(rename = "type")]
                kind: &'a str,
            }
            let Ok(event) = serde_json::from_str::<Event>(envelope.payload.get()) else {
                self.pending_response = None;
                return;
            };
            if event.kind.starts_with("thread_settings")
                || matches!(
                    event.kind,
                    "task_started"
                        | "turn_started"
                        | "turn_aborted"
                        | "task_aborted"
                        | "task_complete"
                        | "turn_completed"
                        | "task_failed"
                )
            {
                self.pending_response = None;
            }
            if event.kind != "token_count"
                && !event.kind.starts_with("thread_settings")
                && !matches!(event.kind, "task_started" | "turn_started")
            {
                return;
            }
            token_count = event.kind == "token_count";
        }
        let parsed = if matches!(envelope.kind, "session_meta" | "turn_context") {
            context_fields(envelope.payload.get()).and_then(|fields| {
                fields
                    .into_iter()
                    .filter_map(|(key, value)| value.map(|value| (key, value)))
                    .map(|(key, value)| {
                        serde_json::from_str(value.get()).map(|value| (key.to_owned(), value))
                    })
                    .collect::<serde_json::Result<serde_json::Map<String, Value>>>()
                    .map(Value::Object)
            })
        } else if token_count {
            (|| {
                let fields: MeterPayload<'_> = serde_json::from_str(envelope.payload.get())?;
                if let Some(info) = fields.info.filter(|info| info.get().starts_with('{')) {
                    let counts: MeterCounts<'_> = serde_json::from_str(info.get())?;
                    let total: Value =
                        serde_json::from_str(counts.total_token_usage.unwrap_or(RawValue::NULL).get())?;
                    let last: Value =
                        serde_json::from_str(counts.last_token_usage.unwrap_or(RawValue::NULL).get())?;
                    return Ok(json!({"type":"token_count","info":{
                        "total_token_usage":total,"last_token_usage":last
                    }}));
                }
                if fields.info.is_some_and(|info| info.get() == "null")
                    && fields
                        .rate_limits
                        .is_some_and(|rates| rates.get().starts_with('{'))
                {
                    return Ok(json!({"type":"token_count","info":null,"rate_limits":{}}));
                }
                Ok(json!({"type":"token_count"}))
            })()
        } else {
            serde_json::from_str::<Value>(envelope.payload.get())
        };
        let Ok(payload) = parsed else {
            self.pending_response = None;
            self.issues += 1;
            return;
        };
        if envelope.kind == "session_meta" {
            let id = payload["id"]
                .as_str()
                .and_then(super::normalize_session_id)
                .or_else(|| {
                    payload["session_id"]
                        .as_str()
                        .and_then(super::normalize_session_id)
                });
            let role = if payload["source"].get("subagent").is_some()
                || payload["source"]
                    .as_str()
                    .is_some_and(|s| s.to_ascii_lowercase().contains("subagent"))
            {
                "subagent"
            } else {
                "main"
            };
            if inherited {
                self.legacy_header = None;
                let context = self.inherited_context(ordinal.unwrap());
                if id.as_ref() != Some(&context.session) {
                    context.ambiguous = true;
                    return;
                }
                context.provider = payload["model_provider"].as_str().unwrap_or("").to_owned();
                context.role = role.into();
                let boundary = super::UsageHistoryBoundary::from_meta(&payload, &context.session);
                // 复制头的原始 ordinal 为 0；其局部边界平移到当前文件的 ordinal。
                context.prefix = boundary
                    .parent
                    .zip(boundary.start)
                    .and_then(|(parent, start)| {
                        ordinal.unwrap().checked_add(start).map(|end| (parent, end))
                    });
                if context
                    .prefix
                    .as_ref()
                    .is_some_and(|(_, end)| *end <= ordinal.unwrap() || *end > context.end)
                    || ["forked_from_id", "parent_thread_id"]
                        .iter()
                        .any(|key| payload[*key].as_str().is_some_and(|id| !id.is_empty()))
                        && context.prefix.is_none()
                {
                    context.ambiguous = true;
                }
                if !context.ambiguous {
                    self.legacy_header = id.map(|session| (session, role.into()));
                }
                return;
            }
            if let Some(id) = id {
                let parent = (role == "subagent")
                    .then(|| {
                        payload["source"]["subagent"]["thread_spawn"]["parent_thread_id"]
                            .as_str()
                            .or_else(|| payload["parent_thread_id"].as_str())
                    })
                    .flatten()
                    .and_then(super::normalize_session_id);
                self.scope_parent_candidates
                    .entry(id.clone())
                    .or_default()
                    .insert(parent);
                if !self.session.is_empty() && self.session != id {
                    self.identity_conflict = true;
                    self.invalid_counts = true;
                    self.issues += 1;
                    return;
                }
                if self.execution_header.is_none() {
                    self.execution_header =
                        execution_detail::Position::at_end(self.offset, line_bytes);
                }
                self.session = id;
                self.role = role.into();
            }
            self.history_boundary = super::UsageHistoryBoundary::from_meta(&payload, &self.session);
            self.continuation = payload["history_base"]["end_ordinal_exclusive"]
                .as_u64()
                .is_some_and(|ordinal| ordinal > 0);
            self.history_base = segments::HistoryBase::parse(&payload["history_base"], ordinal);
            self.inherited_contexts.clear();
            self.legacy_header = None;
            self.provider = payload["model_provider"].as_str().unwrap_or("").to_owned();
            return;
        }
        let event_type = payload["type"].as_str().unwrap_or("");
        let receipt = if event_type == "token_count" {
            if payload.get("info") == Some(&Value::Null) && payload["rate_limits"].is_object() {
                return;
            }
            self.pending_response.take()
        } else {
            None
        };
        if self.session.is_empty() {
            if event_type == "token_count" {
                self.issues += 1;
                self.invalid_counts = true;
            }
            return;
        }
        let Some(time) = envelope
            .timestamp
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        else {
            if event_type == "token_count"
                || envelope.kind == "turn_context"
                || event_type.starts_with("thread_settings")
            {
                self.issues += 1;
                self.invalid_counts = true;
            }
            return;
        };
        let timestamp = time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let date = time.with_timezone(&Local).date_naive();
        if envelope.kind == "turn_context" || event_type.starts_with("thread_settings") {
            let observation = {
                let (session, role, provider, model, model_unavailable, turn, ambiguous) =
                    if inherited {
                        let context = self.inherited_context(ordinal.unwrap());
                        (
                            &context.session,
                            &context.role,
                            &mut context.provider,
                            &mut context.model,
                            &mut context.model_unavailable,
                            &mut context.turn,
                            context.ambiguous,
                        )
                    } else {
                        (
                            &self.session,
                            &self.role,
                            &mut self.provider,
                            &mut self.model,
                            &mut self.model_unavailable,
                            &mut self.turn,
                            false,
                        )
                    };
                let updated_provider = payload["model_provider"]
                    .as_str()
                    .or_else(|| payload["modelProvider"].as_str())
                    .or_else(|| payload["thread_settings"]["model_provider"].as_str())
                    .or_else(|| payload["thread_settings"]["modelProvider"].as_str())
                    .filter(|provider| !provider.is_empty());
                if let Some(value) = updated_provider {
                    *provider = value.to_owned();
                }
                let updated_model = payload["model"]
                    .as_str()
                    .or_else(|| payload["thread_settings"]["model"].as_str());
                if let Some(value) = updated_model {
                    *model = value.to_owned();
                    *model_unavailable = false;
                }
                if let Some(value) = payload["turn_id"].as_str() {
                    *turn = value.to_owned();
                }
                ((updated_model.is_some() || updated_provider.is_some()) && !ambiguous).then(|| {
                    (
                        session.clone(),
                        model.clone(),
                        provider.clone(),
                        role.clone(),
                        *model_unavailable,
                    )
                })
            };
            if let Some((session, model, provider, role, model_unavailable)) = observation {
                let at = time.timestamp_millis();
                let observation = self.model_observations.entry(session).or_insert_with(|| {
                    SessionModelObservation {
                        at,
                        model: String::new(),
                        provider: String::new(),
                        role: String::new(),
                        unavailable: false,
                        had_unavailable: false,
                        unordered: false,
                    }
                });
                observation.unordered |= at < observation.at;
                observation.at = at;
                observation.model = model;
                observation.provider = provider;
                observation.role = role;
                observation.unavailable = model_unavailable;
                observation.had_unavailable |= model_unavailable;
            }
        }
        if matches!(event_type, "task_started" | "turn_started") {
            if let Some(turn) = payload["turn_id"].as_str() {
                if inherited {
                    self.inherited_context(ordinal.unwrap()).turn = turn.to_owned();
                } else {
                    self.turn = turn.to_owned();
                }
            }
        }
        if envelope.kind == "response_item" && date >= cutoff {
            if !inherited {
                self.accept_tool(payload, timestamp, date, projected);
            }
            return;
        }
        if event_type != "token_count" {
            return;
        }
        let info = &payload["info"];
        let raw_cumulative = &info["total_token_usage"];
        let raw_request = &info["last_token_usage"];
        let Some(raw_total) = Tokens::parse(raw_cumulative) else {
            if info.is_object()
                && (!info["total_token_usage"].is_null() || !info["last_token_usage"].is_null())
            {
                self.issues += 1;
                self.invalid_counts = true;
            }
            return;
        };
        let raw_last = Tokens::parse(raw_request);
        let cumulative = CacheAccounting::parse(raw_cumulative, raw_total);
        let last_usage = raw_last.and_then(|last| CacheAccounting::parse(raw_request, last));
        let total = raw_total.normalize_cache_input(
            cumulative,
            self.previous_cache_accounting.zip(self.previous),
            last_usage,
        );
        let last = raw_last.map(|last| last.normalize_cache_input(last_usage, None, None));
        let has_file_baseline = self.previous.is_some();
        let count_uncertain = last.is_none()
            && self
                .previous
                .is_some_and(|before| total.requires_last_after(before));
        let delta = total.usage_delta(self.previous, last);
        self.previous = Some(total);
        self.previous_cache_accounting = cumulative;
        let rollout_position =
            ordinal.map(|ordinal| (ordinal, self.offset.saturating_sub(line_bytes), self.offset));
        if date < cutoff {
            if let Some(position) = rollout_position {
                self.expired_count = Some((position, total));
            }
            return;
        }
        if self.metered_events() >= MAX_EVENTS {
            self.issues += 1;
            return;
        }
        let (owner, model, model_unavailable, turn, provider, role) = if inherited {
            let context = self.inherited_context(ordinal.unwrap());
            if context.ambiguous {
                self.issues += 1;
                return;
            }
            (
                context.session.clone(),
                context.model.clone(),
                context.model_unavailable,
                context.turn.clone(),
                context.provider.clone(),
                context.role.clone(),
            )
        } else {
            (
                self.session.clone(),
                self.model.clone(),
                self.model_unavailable,
                self.turn.clone(),
                self.provider.clone(),
                self.role.clone(),
            )
        };
        // 补证与冲突缓存用旧口径生成的 ID；归一后的数量只参与记账。
        let identity = serde_json::to_vec(&json!([raw_total, raw_last])).unwrap_or_default();
        let id_for = |session: &str| -> [u8; 32] {
            let mut digest = Sha256::new();
            digest.update(session.as_bytes());
            digest.update(timestamp.as_bytes());
            digest.update(&identity);
            digest.finalize().into()
        };
        let id = id_for(&owner);
        let legacy_identity =
            self.legacy_header
                .as_ref()
                .filter(|_| !inherited)
                .map(|(session, role)| {
                    Box::new(LegacyIdentity {
                        id: id_for(session),
                        session: session.clone(),
                        role: role.clone(),
                    })
                });
        self.events.push(UsageEvent {
            source_end: self.offset,
            native_response_id: receipt.and_then(|receipt| {
                let PendingUsageReceipt::One {
                    id,
                    at,
                    usage,
                    total: receipt_total,
                } = receipt
                else {
                    return None;
                };
                let compatible = |a: Tokens, b: Tokens| {
                    a.input_tokens == b.input_tokens
                        && a.output_tokens == b.output_tokens
                        && (!a.cached_known
                            || !b.cached_known
                            || a.cached_input_tokens == b.cached_input_tokens)
                        && a.reasoning_output_tokens
                            .zip(b.reasoning_output_tokens)
                            .is_none_or(|(a, b)| a == b)
                };
                let full_counts = total.cached_known
                    && receipt_total.cached_known
                    && total.same_counts(receipt_total)
                    && delta.cached_known
                    && usage.cached_known
                    && delta.same_counts(usage)
                    && last.is_some_and(|tokens| tokens.cached_known && tokens.same_counts(usage));
                (!inherited
                    && !count_uncertain
                    && time.timestamp_millis() >= at
                    && compatible(total, receipt_total)
                    && compatible(delta, usage)
                    && last.is_some_and(|tokens| compatible(tokens, usage)))
                .then_some(NativeResponseIdentity {
                    id,
                    full_counts,
                    delayed_at: (time.timestamp_millis().saturating_sub(at)
                        > REQUEST_MATCH_WINDOW_MS)
                        .then_some(at),
                })
            }),
            terminal_response: None,
            id,
            original_id: id,
            session: owner,
            turn,
            model,
            timestamp,
            date,
            total,
            delta,
            has_file_baseline,
            last,
            count_uncertain,
            count_incomplete: false,
            count_pending: false,
            rollout_position,
            provider,
            provider_source: None,
            role,
            inherited,
            legacy_identity,
            context_conflicts: ContextConflicts {
                model: model_unavailable,
                ..ContextConflicts::default()
            },
        });
    }

    fn accept_tool(&mut self, mut payload: Value, timestamp: String, date: NaiveDate, projected: bool) {
        let Some(id) = payload["call_id"]
            .as_str()
            .or_else(|| payload["id"].as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let kind = payload["type"].as_str().unwrap_or("").to_owned();
        if matches!(kind.as_str(), "function_call" | "custom_tool_call") {
            let name = payload["name"].as_str().unwrap_or("");
            let namespace = payload["namespace"].as_str().unwrap_or("");
            let arguments = payload["arguments"]
                .as_str()
                .or_else(|| payload["input"].as_str())
                .unwrap_or("");
            if name.rsplit('.').next() == Some("write_stdin") {
                #[derive(Deserialize)]
                struct PollArgs {
                    session_id: Option<u64>,
                }
                let session_id = payload["arguments"]
                    .get("session_id")
                    .and_then(Value::as_u64)
                    .or_else(|| serde_json::from_str::<PollArgs>(arguments).ok()?.session_id);
                if let Some(session) = session_id
                    .map(|id| id.to_string())
                    .filter(|id| self.exec_skills.contains_key(id))
                {
                    if self.exec_polls.len() >= 512 {
                        self.exec_polls.clear();
                    }
                    self.exec_polls.insert(id, session);
                }
                return;
            }
            let mcp = name.starts_with("mcp__") || namespace.starts_with("mcp__");
            if !mcp && !tool_receipts::may_read_skill(name) {
                return;
            }
            if !projected {
                payload = tool_receipts::call(&payload);
            }
            if let Some(observation) = self.execution_calls.last_mut() {
                observation.classify_skill(&id, &timestamp, &payload);
            }
            if !mcp
                && !payload["arguments"]["skillNames"]
                    .as_array()
                    .is_some_and(|names| !names.is_empty())
            {
                return;
            }
            if self.calls.len() >= 512 {
                if let Some(oldest) = self
                    .calls
                    .iter()
                    .min_by(|a, b| a.1.timestamp.cmp(&b.1.timestamp))
                    .map(|(id, _)| id.clone())
                {
                    self.calls.remove(&oldest);
                }
            }
            self.calls.insert(
                id,
                Call {
                    timestamp,
                    session: self.session.clone(),
                    payload,
                },
            );
        } else if matches!(
            kind.as_str(),
            "function_call_output" | "custom_tool_call_output"
        ) {
            let session = self.exec_polls.remove(&id);
            let asynchronous = session
                .as_ref()
                .and_then(|key| self.exec_skills.remove(key));
            let (call, evidence) = if let Some(pending) = asynchronous {
                (Some(pending.call), pending.evidence)
            } else {
                (self.calls.remove(&id), String::new())
            };
            let Some(call) = call else {
                return;
            };
            let skill_read = call.payload["arguments"]["skillNames"]
                .as_array()
                .is_some_and(|names| !names.is_empty());
            let shell_skill = skill_read
                && call.payload["name"].as_str().is_some_and(|name| {
                    name.contains("exec") || name.contains("shell") || name.contains("terminal")
                });
            let receipt = payload["output"].as_str().and_then(exec_receipt);
            let failed = payload["isError"] == true
                || payload["error"].is_object()
                || payload["error"].is_string()
                || payload["error"] == true
                || payload["output"]["success"] == false
                || payload["output"]["isError"] == true
                || payload["output"]["error"].is_object()
                || payload["output"]["error"].is_string()
                || payload["output"]["error"] == true
                || matches!(
                    payload["output"]["status"].as_str(),
                    Some("failed" | "error" | "cancelled" | "canceled" | "interrupted")
                )
                || ["exit_code", "exitCode"].iter().any(|key| {
                    payload["output"][key]
                        .as_i64()
                        .is_some_and(|code| code != 0)
                })
                || payload["output"].as_str().is_some_and(|text| {
                    text.trim_start().starts_with("Error")
                        || text.trim_start().starts_with("Tool call error:")
                });
            let exited = receipt.as_ref().is_some_and(|(running, _)| !running)
                || payload["output"]["exit_code"].is_number()
                || payload["output"]["exitCode"].is_number()
                || payload["output"]["success"] == true;
            if shell_skill
                && !failed
                && (receipt.as_ref().is_some_and(|r| r.0) || session.is_some() && !exited)
            {
                let session = session.or_else(|| receipt.map(|(_, id)| id)).unwrap();
                let evidence = compact_evidence(&evidence, &payload["output"]);
                if self.exec_skills.len() >= 256 {
                    if let Some(oldest) = self
                        .exec_skills
                        .iter()
                        .min_by(|a, b| a.1.call.timestamp.cmp(&b.1.call.timestamp))
                        .map(|(id, _)| id.clone())
                    {
                        self.exec_skills.remove(&oldest);
                    }
                }
                let mut call = call;
                // 后台完成时间包含轮询等待，不能作为同步技能读取耗时。
                call.payload["arguments"]["singleRead"] = json!(false);
                self.exec_skills
                    .insert(session, ExecSkill { call, evidence });
                return;
            }
            if !projected {
                payload["output"] = tool_receipts::compact(&payload["output"], 0, skill_read);
            }
            let id = call.payload["call_id"]
                .as_str()
                .or_else(|| call.payload["id"].as_str())
                .unwrap_or(&id)
                .to_owned();
            // 不返回完整工具输入/输出正文，保持调用身份与失败判定所需字段。
            let mut output = json!({"type":kind,"call_id":id,"timestamp":timestamp,"output":payload["output"],
                "isError":payload["isError"],"error":payload["error"].is_object() || payload["error"].is_string() || payload["error"] == true});
            if !evidence.is_empty() {
                output["skillReadEvidence"] = json!(evidence);
            }
            let date = DateTime::parse_from_rfc3339(&call.timestamp)
                .map(|time| time.with_timezone(&Local).date_naive())
                .unwrap_or(date);
            if self.tools.len() >= MAX_ACTIVITY {
                self.tools.remove(0);
                self.issues += 1;
            }
            self.tools.push(ToolRecord {
                id,
                call,
                output,
                date,
            });
        }
    }
}

// 只识别执行器回执头，正文里的示例不能建立后台会话关联。
fn exec_receipt(text: &str) -> Option<(bool, String)> {
    let text = text.trim();
    for line in text.lines() {
        let line = line.trim_end();
        if ["Chunk ID:", "Wall time:", "Original token count:"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            continue;
        }
        if let Some(id) = line.strip_prefix("Process running with session ID ") {
            let id = id.split_whitespace().next()?;
            return (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| (true, id.to_owned()));
        }
        if line
            .strip_prefix("Process exited with code ")
            .and_then(|code| code.split_whitespace().next())
            .and_then(|code| code.parse::<i32>().ok())
            .is_some()
        {
            return Some((false, String::new()));
        }
        return None;
    }
    None
}

fn compact_evidence(previous: &str, output: &Value) -> String {
    let output = compact_output(output, 0);
    let text = format!("{previous}\n{}", output.as_str().unwrap_or(""));
    if text.chars().count() <= 6000 {
        return text;
    }
    let prefix: String = text.chars().take(4000).collect();
    let suffix: String = text
        .chars()
        .rev()
        .take(2000)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}\n{suffix}")
}

fn compact_output(value: &Value, depth: usize) -> Value {
    tool_receipts::compact(value, depth, true)
}

fn usage_provider<'a>(
    _model: &str,
    recorded: &'a str,
    providers: &BTreeMap<String, String>,
) -> &'a str {
    let recorded = recorded.trim();
    // 原始明确供应商优先；未配置的原生标签和内部标记不能充当供应商证据。
    let generic_openai =
        recorded.eq_ignore_ascii_case("openai") && !providers.contains_key(recorded);
    if !unknown_provider(recorded) && !generic_openai {
        return recorded;
    }
    // 聚合模型只代表路由意图，实际供应商可能因故障转移而不同。
    // 外部代理可沿用原生标签；未配置的标签不能阻止实际请求证据归属。
    if generic_openai {
        return "";
    }
    recorded
}

impl Snapshot {
    fn collect_scope_parents<'a>(&mut self, files: impl Iterator<Item = &'a FileState>) {
        let mut candidates: BTreeMap<String, HashSet<Option<String>>> = BTreeMap::new();
        for file in files {
            if let Some(parents) = file.scope_parent_candidates.get(&file.session) {
                let entries = candidates.entry(file.session.clone()).or_default();
                for parent in parents {
                    entries.insert(
                        parent
                            .as_ref()
                            .map(|id| self.aliases.get(id).unwrap_or(id).clone()),
                    );
                }
            }
        }
        let parents: BTreeMap<String, String> = candidates
            .into_iter()
            .filter_map(|(child, parents)| {
                if parents.len() != 1 {
                    return None;
                }
                parents
                    .into_iter()
                    .next()
                    .flatten()
                    .map(|parent| (child, parent))
            })
            .collect();
        // 只关闭不可信归属边；原有用量事件、继承历史去重与全局状态均不受影响。
        self.scope_parents = parents
            .iter()
            .filter(|(child, _)| {
                let mut seen = HashSet::new();
                let mut node = child.as_str();
                while let Some(parent) = parents.get(node) {
                    if !seen.insert(node) {
                        return false;
                    }
                    node = parent;
                }
                true
            })
            .map(|(child, parent)| (child.clone(), parent.clone()))
            .collect();
        for (child, parent) in &self.scope_parents {
            if let Some(info) = self.session_info.get_mut(child) {
                info["parentSessionId"] = json!(parent);
            }
        }
    }

    fn scope_members<'a>(&'a self, session: &'a str) -> (&'a str, HashSet<String>) {
        let session = self
            .aliases
            .get(session)
            .map(String::as_str)
            .unwrap_or(session);
        let mut sessions = HashSet::new();
        if self.sessions.contains(session) {
            sessions.insert(session.to_owned());
            let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for (child, parent) in &self.scope_parents {
                children.entry(parent).or_default().push(child);
            }
            let mut pending = vec![session];
            while let Some(parent) = pending.pop() {
                for &child in children.get(parent).into_iter().flatten() {
                    if sessions.insert(child.to_owned()) {
                        pending.push(child);
                    }
                }
            }
        }
        (session, sessions)
    }

    fn scoped_usage(&self, session: &str, query: &Query, bounds: Option<(i64, i64)>) -> Value {
        let (session, sessions) = self.scope_members(session);
        let ids = ordered_scope_ids(session, &sessions);
        json!({"sessionId":session,"sessionIds":ids,"days":self.usage_days(query, bounds, Some(&sessions))})
    }

    fn usage_days(
        &self,
        query: &Query,
        bounds: Option<(i64, i64)>,
        sessions: Option<&HashSet<String>>,
    ) -> Vec<Value> {
        if !self.count_cache_available {
            return Vec::new();
        }
        let mut days: BTreeMap<NaiveDate, Aggregate> = BTreeMap::new();
        let mut models: BTreeMap<(NaiveDate, String), Aggregate> = BTreeMap::new();
        let mut breakdowns: BTreeMap<
            (
                NaiveDate,
                String,
                String,
                String,
                bool,
                bool,
                Option<&'static str>,
            ),
            (Aggregate, Tokens),
        > = BTreeMap::new();
        let mut day_proofs = BTreeMap::<NaiveDate, Sha256>::new();
        let mut breakdown_proofs = BTreeMap::<
            (
                NaiveDate,
                String,
                String,
                String,
                bool,
                bool,
                Option<&'static str>,
            ),
            (Sha256, ClassificationEvidence),
        >::new();
        let mut ordered_events: Vec<_> = self.events.iter().collect();
        ordered_events.sort_unstable_by_key(|event| event.id);
        for event in ordered_events {
            if event.count_uncertain || event.count_incomplete || event.delta.total_tokens == 0 {
                continue;
            }
            if sessions.is_some_and(|ids| !ids.contains(&event.session)) {
                continue;
            }
            let at = DateTime::parse_from_rfc3339(&event.timestamp)
                .map(|time| time.timestamp_millis())
                .unwrap_or(0);
            if bounds.is_some_and(|(start, end)| start >= end || at < start || at >= end) {
                continue;
            }
            let record = Record {
                session_id: event.session.clone(),
                turn_id: event.turn.clone(),
                model: Some(event.model.clone()).filter(|m| !m.is_empty()),
                date: Some(event.date),
                usage: Some(event.delta),
            };
            if !query.accepts(&record) {
                continue;
            }
            days.entry(event.date).or_default().add(&record);
            models
                .entry((event.date, event.model.clone()))
                .or_default()
                .add(&record);
            let key = (
                event.date,
                event.model.clone(),
                event.provider.clone(),
                if event.context_conflicts.role {
                    "unknown".to_owned()
                } else {
                    event.role.clone()
                },
                event.context_conflicts.provider,
                event.provider_source.as_deref() == Some(REQUEST_SUPPLIER_PROOF),
                provider_inference(event.provider_source.as_deref()),
            );
            let (aggregate, priceable) = breakdowns.entry(key.clone()).or_default();
            aggregate.add(&record);
            if event.delta.cached_known {
                priceable.add(event.delta);
            }
            event.update_membership_digest(day_proofs.entry(event.date).or_default());
            let evidence = ClassificationEvidence::of(event);
            let (digest, _) = breakdown_proofs
                .entry(key)
                .and_modify(|(_, shared)| *shared = shared.intersect(evidence))
                .or_insert_with(|| (Sha256::new(), evidence));
            event.update_membership_digest(digest);
        }
        days.into_iter()
            .map(|(date, aggregate)| {
                let mut row = aggregate.value();
                row["date"] = json!(date.to_string());
                if let Some(digest) = day_proofs.get(&date) {
                    row["accountingFingerprint"] =
                        json!(format!("{:x}", digest.clone().finalize()));
                }
                row["models"] = json!(
                    models
                        .range((date, String::new())..=(date, char::MAX.to_string()))
                        .map(|((_, model), aggregate)| {
                            let mut row = aggregate.value();
                            row["model"] = json!(model);
                            row
                        })
                        .collect::<Vec<_>>()
                );
                row["breakdowns"] = json!(
                    breakdowns
                        .iter()
                        .filter(|((day, _, _, _, _, _, _), _)| day == &date)
                        .map(
                            |(
                                key @ (
                                    _,
                                    model,
                                    provider,
                                    role,
                                    provider_conflict,
                                    supplier_only,
                                    provider_inferred,
                                ),
                                (aggregate, priceable),
                            )| {
                                let mut row = aggregate.value();
                                row["model"] = json!(model);
                                row["provider"] = json!(provider);
                                row["providerName"] = json!(self.provider_names.get(provider));
                                row["role"] = json!(role);
                                if !aggregate.usage.cached_known && priceable.total_tokens != 0 {
                                    row["priceableUsage"] = json!({
                                        "inputTokens":priceable.input_tokens,
                                        "cachedInputTokens":priceable.cached_input_tokens,
                                        "outputTokens":priceable.output_tokens,
                                    });
                                }
                                if *provider_conflict {
                                    row["providerConflict"] = json!(true);
                                }
                                if let Some(source) = provider_inferred {
                                    row["providerInferred"] = json!(true);
                                    row["providerInferenceSource"] = json!(source);
                                }
                                if let Some((digest, evidence)) = breakdown_proofs.get(key) {
                                    row["membershipFingerprint"] =
                                        json!(format!("{:x}", digest.clone().finalize()));
                                    evidence.write_to(&mut row);
                                    if *supplier_only {
                                        row["supplierClassificationEvidence"] =
                                            json!(REQUEST_SUPPLIER_PROOF);
                                    }
                                }
                                row
                            }
                        )
                        .collect::<Vec<_>>()
                );
                row
            })
            .collect()
    }

    fn response_page(
        &self,
        query: &Query,
        processing: bool,
        activity_page: usize,
        revision: Option<i64>,
        bounds: Option<(i64, i64)>,
    ) -> Value {
        let day_rows = self.usage_days(query, bounds, None);
        let selected_tools: Vec<_> = self
            .tools
            .iter()
            .filter(|_| query.include_activity)
            .filter(|tool| {
                query
                    .session_id
                    .as_ref()
                    .is_none_or(|id| id == &tool.call.session)
                    && query.from.is_none_or(|from| tool.date >= from)
                    && query.to.is_none_or(|to| tool.date <= to)
                    && bounds.is_none_or(|(start, end)| {
                        DateTime::parse_from_rfc3339(&tool.call.timestamp).is_ok_and(|time| {
                            time.timestamp_millis() >= start && time.timestamp_millis() < end
                        })
                    })
            })
            .collect();
        let unchanged = revision == Some(self.updated_at);
        let page_size = 512;
        let tools: Vec<_> = selected_tools
            .iter()
            .skip((activity_page - 1) * page_size)
            .take(if unchanged { 0 } else { page_size })
            .map(|tool| {
                json!({"conversationKey":tool.call.session,"timestamp":tool.call.timestamp,
            "call":tool.call.payload,"output":tool.output})
            })
            .collect();
        let uncertain_count_events = self
            .events
            .iter()
            .filter(|event| event.count_uncertain || event.count_incomplete)
            .count()
            + self.unobserved_count_conflicts;
        let complete = self.ready
            && self.errors == 0
            && self.issues == 0
            && self.count_cache_available
            && uncertain_count_events == 0;
        let mut response = json!({"status":if complete {"ok"} else {"partial"},"complete":complete,
            "updatedAt":self.updated_at,"source":"structured-local-rollout","days":day_rows,
            "accountingVersion":2,"rangeApplied":bounds.is_some(),
            "sessionInfo":self.session_info,"providerNames":self.provider_names,
            "providerRecovery":self.provider_recovery,
            "providerEvidence":self.provider_evidence,
            "supplierEvidence":self.supplier_evidence,
            "sessionIds":self.sessions.iter().collect::<Vec<_>>(),"sessionAliases":self.aliases,
            "activityRecords":tools,"activityTruncated":self.activity_truncated,
            "activityPagination":{"page":activity_page,"pages":selected_tools.len().div_ceil(page_size).max(1),
                "total":selected_tools.len(),"unchanged":unchanged},
            "scan":{"discoveredFiles":self.files,"indexedFiles":self.indexed,
                "ready":self.ready,
                "compressedFiles":self.compressed,"pendingFiles":self.files.saturating_sub(self.indexed),
                "ignoredFiles":self.ignored,
                "errors":self.errors,"malformedRecords":self.issues,"processing":processing,
                "contextConflicts":self.events.iter().filter(|event| event.context_conflicts.any()).count(),
                 "uncertainCountEvents":uncertain_count_events,
                 "unobservedCountConflicts":self.unobserved_count_conflicts,
                 "countCacheAvailable":self.count_cache_available,
                "bytesRead":self.bytes_read,"elapsedMs":self.elapsed_ms,
                "sessions":self.sessions.len(),"retentionDays":RETENTION_DAYS},
            "activityComplete":complete && !self.activity_truncated});
        if query.include_session_cursors {
            response["sessionCursors"] = json!(
                self.cursors
                    .iter()
                    .filter(|(id, _)| query.session_id.as_ref().is_none_or(|filter| filter == *id))
                    .map(|(id, (timestamp, total))| json!({
                        "sessionId": id,
                        "timestamp": timestamp,
                        "total": total.value()
                    }))
                    .collect::<Vec<_>>()
            );
        }
        response
    }
}

fn ordered_scope_ids<'a>(session: &str, sessions: &'a HashSet<String>) -> Vec<&'a str> {
    let mut ids: Vec<_> = sessions.iter().map(String::as_str).collect();
    ids.sort_unstable_by(|a, b| (a != &session, a).cmp(&(b != &session, b)));
    ids
}

#[cfg(test)]
mod regression_tests;

#[cfg(test)]
mod provider_review_tests;

#[cfg(test)]
mod backend_recovery_tests;

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod segments_integration_tests;
