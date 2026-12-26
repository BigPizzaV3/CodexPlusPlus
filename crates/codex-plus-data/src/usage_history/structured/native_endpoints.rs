//! 原生直连没有经过协议代理时，使用实际 HTTP 完成日志补充归属。
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::BTreeSet;

pub(super) const WINDOW_MS: i64 = 600_000;
const MAX_NEGATIVE_LOOKUPS: usize = 100_000;

pub(super) struct ScanCoverage<'a> {
    available: bool,
    incomplete_sessions: Option<&'a HashSet<String>>,
}

impl<'a> ScanCoverage<'a> {
    pub(super) const COMPLETE: Self = Self { available: true, incomplete_sessions: None };

    #[cfg(test)]
    pub(super) const UNAVAILABLE: Self = Self { available: false, incomplete_sessions: None };

    #[cfg(test)]
    pub(super) fn partial(sessions: &'a HashSet<String>) -> Self {
        Self { available: true, incomplete_sessions: Some(sessions) }
    }
}

pub(super) fn timestamp_ms(seconds: i64, nanos: i64) -> Option<i64> {
    if !(0..1_000_000_000).contains(&nanos) {
        return None;
    }
    seconds.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

pub(super) fn gateway_config_path(settings: &Path) -> PathBuf {
    if settings == codex_plus_core::paths::default_settings_path() {
        codex_plus_core::gateway::store::GatewayStore::default_path()
    } else {
        settings.with_file_name("gateway.json")
    }
}

pub(super) type ConfigStamp = Vec<Option<(u64, Option<SystemTime>, Option<(u64, u64)>)>>;

pub(super) fn config_stamp(settings: &Path) -> ConfigStamp {
    [settings.to_owned(), gateway_config_path(settings)]
        .iter()
        .map(|path| {
            fs::metadata(path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .map(|metadata| {
                    (
                        metadata.len(),
                        metadata.modified().ok(),
                        file_identity(&metadata),
                    )
                })
        })
        .collect()
}

pub(super) fn profiles(
    path: &Path,
) -> anyhow::Result<Vec<codex_plus_core::settings::RelayProfile>> {
    #[derive(Deserialize)]
    struct Profiles {
        #[serde(rename = "relayProfiles", default)]
        profiles: Vec<codex_plus_core::settings::RelayProfile>,
    }
    fn read<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(file.metadata()?.is_file(), "supplier settings path is not a file");
        Ok(Some(serde_json::from_reader(BufReader::new(file))?))
    }
    let before = config_stamp(path);
    let mut profiles = read::<Profiles>(path)?.map_or_else(Vec::new, |value| value.profiles);
    if let Some(gateway) =
        read::<codex_plus_core::gateway::store::GatewaySettings>(&gateway_config_path(path))?
    {
        // 导入后两份配置可各自修改；source 和显示名不能证明它们仍是同一供应商。
        // 引用 Codex 直连供应商的记录在 gateway.json 里没有地址（连接资料只在 settings.json），上面已经读过直连那份。
        profiles.extend(
            gateway
                .providers
                .into_iter()
                .filter(|provider| provider.linked_codex_relay.is_none())
                .map(|provider| provider.relay),
        );
    }
    anyhow::ensure!(
        before == config_stamp(path),
        "supplier settings changed during read"
    );
    Ok(profiles)
}

pub(super) fn log_paths(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let is_log = entry.file_name().to_str()
            .and_then(|name| name.strip_prefix("logs_")?.strip_suffix(".sqlite"))
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()));
        if is_log && entry.file_type()?.is_file() {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

pub(super) fn log_paths_for_home(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    // 显式目录尚未创建也不能回退，避免读取另一实例的日志。
    let explicit = std::env::var_os("CODEX_SQLITE_HOME").map(PathBuf::from);
    log_paths(
        explicit
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(home),
    )
}

pub(super) fn open_log(path: &Path) -> anyhow::Result<Connection> {
    #[cfg(windows)]
    let path = fs::canonicalize(path)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(50))?;
    Ok(db)
}

fn open_count_cache(storage: &Path) -> anyhow::Result<Connection> {
    let db = Connection::open_with_flags(
        provider_cache::database_path(storage)?,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(100))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS structured_count_guard(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), at INTEGER NOT NULL
        )",
    )?;
    Ok(db)
}

pub(super) fn count_evidence_available(storage: &Path, cutoff: NaiveDate) -> anyhow::Result<bool> {
    let db = open_count_cache(storage)?;
    let guarded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM structured_count_guard WHERE singleton=1 AND at>=?1)",
        [provider_cache::ProviderCache::since(cutoff)],
        |row| row.get(0),
    )?;
    Ok(!guarded)
}

pub(super) fn source_identity(path: &Path) -> anyhow::Result<String> {
    let file = File::open(path)?;
    let (volume, index) = codex_plus_core::codex_sqlite::opened_file_identity(&file)?;
    Ok(format!(
        "{}:{volume}:{index}",
        fs::canonicalize(path)?.to_string_lossy()
    ))
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct Attribution {
    key: RequestMatchKey,
    pub(super) at: i64,
    turn: String,
    provider: String,
    #[serde(default)]
    version: u8,
    #[serde(default)]
    binding_since: i64,
    #[serde(default)]
    rejected: bool,
    // 0: 无计数冲突；1: 仅继承副本冲突；2: 原记录冲突。
    #[serde(default, skip_serializing_if = "no_count_conflict")]
    count_conflict: u8,
    #[serde(default, skip_serializing_if = "no_count_conflict")]
    count_basis: u8,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    original_model: String,
}

fn no_count_conflict(level: &u8) -> bool {
    *level == 0
}

fn fingerprint(proof: &Attribution) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(proof).expect("attribution serialization")).into()
}

fn merge_persisted(current: &Attribution, incoming: &Attribution, observed: bool) -> Attribution {
    if current.version == 3 {
        if incoming.version != 3 {
            if observed && current.count_conflict == 0 {
                return incoming.clone();
            }
            return current.clone();
        }
        if incoming.count_basis < current.count_basis {
            return current.clone();
        }
        if current.count_conflict > incoming.count_conflict
            && !(observed
                && (incoming.count_basis > current.count_basis
                    || current.count_conflict == 1 && incoming.count_conflict == 0))
        {
            return current.clone();
        }
    }
    if matches!(current.version, 2 | 4)
        && matches!(incoming.version, 2 | 4)
        && current.version != incoming.version
    {
        let mut retained = current.clone();
        if incoming.rejected
            || current.key != incoming.key
            || current.at != incoming.at
            || current.turn != incoming.turn
            || current.provider != incoming.provider
            || current.binding_since != incoming.binding_since
        {
            retained.rejected = true;
        }
        return retained;
    }
    if matches!(current.version, 2 | 4) && current.version == incoming.version {
        if current.rejected && !incoming.rejected {
            return current.clone();
        }
        if !observed {
            let mut previous = current.clone();
            let mut next = incoming.clone();
            previous.rejected = false;
            next.rejected = false;
            if previous != next {
                previous.rejected = true;
                return previous;
            }
        }
    }
    incoming.clone()
}

impl Attribution {
    pub(super) fn valid(&self) -> bool {
        if self.version == 3 {
            // 冲突屏障只保存事件摘要和时间，不落盘会话、模型、供应商或计数。
            return self.rejected
                && self.count_conflict <= 2
                && self.count_basis <= 1
                && self.at > 0
                && self.key.session.is_empty()
                && self.key.model.is_empty()
                && self.key.input == 0
                && self.key.output == 0
                && self.key.cached == 0
                && self.turn.is_empty()
                && self.provider.is_empty()
                && self.binding_since == 0
                && self.original_model.is_empty();
        }
        matches!(self.version, 2 | 4)
            && if self.version == 2 {
                self.original_model.is_empty()
            } else {
                !self.original_model.is_empty()
                    && request_base_model(&self.original_model)
                        .eq_ignore_ascii_case(&self.key.model)
            }
            && self.count_conflict == 0
            && self.count_basis == 0
            && self.binding_since > 0
            && self.at >= self.binding_since
            && !unknown_provider(&self.provider)
            && [
                &self.key.session,
                &self.key.model,
                &self.turn,
                &self.provider,
            ]
            .iter()
            .all(|s| !s.is_empty())
            && self.key.cached <= self.key.input
            && self
                .key
                .input
                .checked_add(self.key.output)
                .is_some_and(|n| n > 0)
    }
}

#[derive(Default)]
pub(super) struct Cache {
    pub(super) verified: HashMap<[u8; 32], Attribution>,
    persisted: HashMap<[u8; 32], [u8; 32]>,
    negative: HashMap<[u8; 32], Instant>,
    binding_since: i64,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) session: String,
    turn: String,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_model: Option<String>,
    pub(super) at: i64,
    provider: Option<String>,
    pub(super) binding_since: i64,
    identity: [u8; 32],
    #[serde(default)]
    source: String,
    #[serde(default)]
    row_id: i64,
}

impl Request {
    pub(super) fn valid(&self) -> bool {
        self.at > 0
            && self.binding_since > 0
            && [&self.session, &self.turn, &self.model]
                .iter()
                .all(|s| !s.is_empty())
            && self.original_model.as_ref().is_none_or(|model| {
                !model.is_empty() && request_base_model(model).eq_ignore_ascii_case(&self.model)
            })
            && self
                .provider
                .as_ref()
                .is_none_or(|p| !unknown_provider(p) && self.at >= self.binding_since)
    }
}

// 日志字段只解析独立键；正文、请求头和错误文本不作为身份来源。
fn field(text: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let mut found = None;
    for (start, _) in text.match_indices(&needle) {
        if start > 0 && !matches!(text.as_bytes()[start - 1], b' ' | b'{' | b'\n') {
            continue;
        }
        let value = &text[start + needle.len()..];
        let value = if value.starts_with('"') {
            let mut escaped = false;
            let end = value.char_indices().skip(1).find_map(|(i, ch)| {
                if escaped {
                    escaped = false;
                    return None;
                }
                if ch == '\\' {
                    escaped = true;
                    return None;
                }
                (ch == '"').then_some(i)
            })?;
            serde_json::from_str::<String>(&value[..=end]).ok()?
        } else {
            value
                .split(|c: char| c.is_whitespace() || matches!(c, '}' | ','))
                .next()?
                .to_owned()
        };
        if value.is_empty() {
            return None;
        }
        if found.as_ref().is_some_and(|previous| previous != &value) {
            return None;
        }
        found = Some(value);
    }
    found
}

fn public_endpoint(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    !authority.is_empty()
        && !authority.contains('@')
        && !value.contains(['?', '#', '\\'])
        && !value.chars().any(char::is_control)
        && !["localhost", "127.0.0.1", "[::1]"]
            .iter()
            .any(|host| authority == *host || authority.starts_with(&format!("{host}:")))
}

pub(super) fn endpoints(
    profiles: &[codex_plus_core::settings::RelayProfile],
) -> BTreeMap<String, Option<String>> {
    let mut identities = BTreeMap::<&str, BTreeSet<String>>::new();
    for profile in profiles {
        if profile.relay_mode != codex_plus_core::settings::RelayMode::Aggregate
            && !unknown_provider(&profile.id)
        {
            let base = codex_plus_core::relay_config::relay_profile_base_url(profile);
            identities
                .entry(&profile.id)
                .or_default()
                .insert(codex_plus_core::protocol_proxy::responses_url(&base));
        }
    }
    let mut result = BTreeMap::new();
    for profile in profiles {
        if profile.relay_mode == codex_plus_core::settings::RelayMode::Aggregate
            || unknown_provider(&profile.id)
        {
            continue;
        }
        let base = codex_plus_core::relay_config::relay_profile_base_url(profile);
        let endpoint = codex_plus_core::protocol_proxy::responses_url(&base);
        if !public_endpoint(&endpoint) {
            continue;
        }
        let provider = (identities[profile.id.as_str()].len() == 1).then(|| profile.id.clone());
        result
            .entry(endpoint)
            .and_modify(|previous: &mut Option<String>| {
                if previous != &provider {
                    *previous = None;
                }
            })
            .or_insert(provider);
    }
    result
}

pub(super) fn request(
    body: &str,
    session: &str,
    timestamp: (i64, i64),
    endpoints: &BTreeMap<String, Option<String>>,
    binding_since: i64,
    source: &str,
    id: i64,
) -> Option<Request> {
    let at = timestamp_ms(timestamp.0, timestamp.1)?;
    let (spans, message) = body.rsplit_once("}: Request completed ")?;
    // 只读取完成消息的固定字段；后续响应头中同名字段不能覆盖这些值。
    let message = message.split(" headers=").next()?;
    if field(message, "method")?.as_str() != "POST" {
        return None;
    }
    let status = field(message, "status")?.parse::<u16>().ok()?;
    if !(200..300).contains(&status) {
        return None;
    }
    let url = field(message, "url")?;
    if !url.ends_with("/responses") {
        return None;
    }
    let thread = field(spans, "thread.id").or_else(|| field(spans, "thread_id"))?;
    if thread != session {
        return None;
    }
    let turn = field(spans, "turn.id")?;
    let model = field(spans, "model")?;
    Some(Request {
        session: session.to_owned(),
        turn,
        model: request_base_model(&model).to_ascii_lowercase(),
        original_model: Some(model),
        at,
        provider: endpoints
            .get(&url)
            .cloned()
            .flatten()
            .filter(|_| at >= binding_since),
        binding_since,
        identity: Sha256::digest(body.as_bytes()).into(),
        source: source.to_owned(),
        row_id: id,
    })
}

fn event_key(
    event: &UsageEvent,
    aliases: &RequestSessionAliases,
) -> Option<(RequestMatchKey, i64)> {
    if event.count_incomplete || !event.delta.cached_known {
        return None;
    }
    Some((
        RequestMatchKey {
            session: aliases.resolve(&event.session)?,
            model: request_base_model(&event.model).to_ascii_lowercase(),
            input: event.delta.input_tokens,
            output: event.delta.output_tokens,
            cached: event.delta.cached_input_tokens,
        },
        DateTime::parse_from_rfc3339(&event.timestamp)
            .ok()?
            .timestamp_millis(),
    ))
}

impl Cache {
    pub(super) fn restore_after_failed_load(&mut self, records: HashMap<[u8; 32], Attribution>) {
        let previously_persisted = std::mem::take(&mut self.persisted);
        self.persisted = records
            .iter()
            .map(|(id, proof)| (*id, fingerprint(proof)))
            .collect();
        let pending = std::mem::replace(&mut self.verified, records);
        for (id, saved) in pending {
            if !saved.rejected {
                continue;
            }
            if saved.version == 3 {
                let locally_changed = previously_persisted.get(&id) != Some(&fingerprint(&saved));
                if self.verified.get(&id).is_some_and(|restored| {
                    saved.count_conflict == 0 && !locally_changed
                        || restored.version == 3
                            && (restored.count_basis > saved.count_basis
                                || saved.count_conflict == 1
                                    && !locally_changed
                                    && restored.count_conflict == 0)
                }) {
                    continue;
                }
                let stronger = self.verified.get(&id).is_some_and(|restored| {
                    restored.count_basis >= saved.count_basis
                        && restored.count_conflict > saved.count_conflict
                });
                if stronger {
                    continue;
                }
                self.verified.insert(id, saved);
            } else if let Some(restored) = self.verified.get_mut(&id) {
                restored.rejected = true;
            } else {
                self.verified.insert(id, saved);
            }
        }
    }

    pub(super) fn save_bounded(
        &mut self,
        storage: &Path,
        cutoff: NaiveDate,
        events: &[UsageEvent],
    ) -> anyhow::Result<(usize, bool)> {
        self.persisted
            .retain(|id, _| self.verified.contains_key(id));
        let mut changed = Vec::new();
        for (id, proof) in &self.verified {
            let digest = fingerprint(proof);
            if self.persisted.get(id) != Some(&digest) {
                changed.push((*id, proof.clone()));
            }
        }
        let unrecorded_conflict_at = events
            .iter()
            .filter(|event| {
                event.count_uncertain
                    && !event.count_pending
                    && self
                        .verified
                        .get(&event.id)
                        .is_none_or(|proof| proof.count_conflict == 0)
            })
            .filter_map(|event| DateTime::parse_from_rfc3339(&event.timestamp).ok())
            .map(|at| at.timestamp_millis())
            .max();
        if changed.is_empty() && unrecorded_conflict_at.is_none() {
            return Ok((0, count_evidence_available(storage, cutoff)?));
        }
        let mut db = open_count_cache(storage)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut resolved = Vec::new();
        let mut written = 0;
        for (id, incoming) in changed {
            let current: Option<(i64, String)> = tx
                .query_row(
                    "SELECT at,data FROM native_attributions WHERE id=?1",
                    [id.as_slice()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let merged = if let Some((at, data)) = &current {
                let proof: Attribution = serde_json::from_str(data)?;
                anyhow::ensure!(proof.valid() && proof.at == *at, "invalid native evidence");
                let digest: [u8; 32] = Sha256::digest(data.as_bytes()).into();
                merge_persisted(&proof, &incoming, self.persisted.get(&id) == Some(&digest))
            } else {
                incoming
            };
            let data = serde_json::to_string(&merged)?;
            if current
                .as_ref()
                .is_none_or(|(at, old)| *at != merged.at || *old != data)
            {
                tx.execute(
                    "INSERT INTO native_attributions(id,at,data) VALUES(?1,?2,?3)
                     ON CONFLICT(id) DO UPDATE SET at=excluded.at,data=excluded.data",
                    params![id.as_slice(), merged.at, data],
                )?;
                written += 1;
            }
            resolved.push((id, fingerprint(&merged), merged));
        }
        if let Some(at) = unrecorded_conflict_at {
            // 缺失屏障不能只留在内存；单条全局屏障至少保留到受影响事件过期。
            let at = at.max(Local::now().timestamp_millis());
            tx.execute(
                "INSERT INTO structured_count_guard(singleton,at) VALUES(1,?1)
                 ON CONFLICT(singleton) DO UPDATE SET at=max(at,excluded.at)",
                [at],
            )?;
        }
        let guarded: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM structured_count_guard WHERE singleton=1 AND at>=?1)",
            [provider_cache::ProviderCache::since(cutoff)],
            |row| row.get(0),
        )?;
        tx.commit()?;
        for (id, digest, proof) in resolved {
            self.persisted.insert(id, digest);
            self.verified.insert(id, proof);
        }
        Ok((written, !guarded))
    }

    pub(super) fn observe_count_conflicts(
        &mut self,
        events: &mut [UsageEvent],
        scan_complete: bool,
    ) -> bool {
        let cutoff = provider_cache::ProviderCache::since(
            Local::now().date_naive() - Days::days(RETENTION_DAYS - 1),
        );
        self.verified.retain(|_, proof| proof.at >= cutoff);
        let mut available = true;
        for event in events {
            let saved = self.verified.get(&event.id);
            let previous = saved.map_or(0, |saved| saved.count_conflict);
            let observed =
                if event.count_uncertain && !event.count_incomplete && !event.count_pending {
                    if event.inherited { 1 } else { 2 }
                } else {
                    0
                };
            let revisited = !event.inherited
                && !event.count_incomplete
                && !event.count_pending
                && scan_complete;
            // 旧算法的分支冲突只对完整重读到的原记录重新核验。
            let revalidate_legacy =
                previous > 0 && revisited && saved.is_some_and(|saved| saved.count_basis == 0);
            let retained = if revalidate_legacy || previous == 1 && revisited {
                0
            } else {
                previous
            };
            let conflict = retained.max(observed);
            event.count_uncertain |= conflict > 0;
            if conflict == previous && !revalidate_legacy {
                continue;
            }
            let Ok(at) = DateTime::parse_from_rfc3339(&event.timestamp) else {
                available = false;
                continue;
            };
            self.verified.insert(
                event.id,
                Attribution {
                    key: RequestMatchKey {
                        session: String::new(),
                        model: String::new(),
                        input: 0,
                        output: 0,
                        cached: 0,
                    },
                    at: at.timestamp_millis(),
                    turn: String::new(),
                    provider: String::new(),
                    version: 3,
                    binding_since: 0,
                    rejected: true,
                    count_conflict: conflict,
                    count_basis: 1,
                    original_model: String::new(),
                },
            );
        }
        available
    }

    #[cfg(test)]
    pub(super) fn unobserved_count_conflicts(&self, seen: &HashMap<[u8; 32], usize>) -> usize {
        self.verified
            .iter()
            .filter(|(id, proof)| proof.count_conflict > 0 && !seen.contains_key(*id))
            .count()
    }

    pub(super) fn apply_count_conflicts(&self, events: &mut [UsageEvent]) {
        for event in events {
            event.count_uncertain |= self
                .verified
                .get(&event.id)
                .is_some_and(|proof| proof.count_conflict > 0);
        }
    }

    pub(super) fn attribute(
        &mut self,
        read_log_paths: impl FnOnce() -> anyhow::Result<Vec<PathBuf>>,
        events: &mut [UsageEvent],
        endpoints: &BTreeMap<String, Option<String>>,
        binding_since: i64,
        session_aliases: &BTreeMap<String, String>,
        captured: &provider_cache::ProviderCache,
        scan: ScanCoverage<'_>,
        scope: Option<&AttributionScope>,
    ) -> Value {
        let aliases = RequestSessionAliases::new(session_aliases);
        let mut blocked_sessions: HashSet<_> = events
            .iter()
            .filter(|event| event.count_incomplete || !event.delta.cached_known)
            .filter_map(|event| aliases.resolve(&event.session))
            .collect();
        if let Some(incomplete) = scan.incomplete_sessions {
            blocked_sessions.extend(
                incomplete.iter().filter_map(|session| aliases.resolve(session)),
            );
        }
        let scan_available = scan.available;
        let scan_complete = scan_available && scan.incomplete_sessions.is_none()
            && !scope.is_some_and(|scope| scope.paired_only);
        let keys: Vec<_> = events
            .iter()
            .map(|event| event_key(event, &aliases))
            .collect();
        let now = Local::now().timestamp_millis();
        let cutoff = provider_cache::ProviderCache::since(
            Local::now().date_naive() - Days::days(RETENTION_DAYS - 1),
        );
        self.verified.retain(|_, proof| proof.at >= cutoff);
        if self.binding_since != binding_since {
            self.negative.clear();
            self.binding_since = binding_since;
        }
        self.negative
            .retain(|_, at| at.elapsed() < Duration::from_secs(300));
        let mut targets: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let mut live_targets = HashSet::new();
        let legacy_until = captured.native_legacy_until();
        let mut unavailable = legacy_until.is_err();
        let legacy_until = legacy_until.unwrap_or(i64::MAX);
        let range = scope.map_or(0..events.len(), |scope| scope.targets.clone());
        for (event, key) in events[range.clone()].iter().zip(&keys[range.clone()]) {
            let Some((key, at)) = key else {
                continue;
            };
            if !scan_available
                || (!scan_complete && !self.verified.contains_key(&event.id))
                || scope.is_some_and(|scope| scope.native_blocked)
                || event.count_uncertain
                || event.context_conflicts.any()
                || blocked_sessions.contains(&key.session)
                || !unknown_provider(&event.provider)
                || event.turn.is_empty()
            {
                continue;
            }
            if self.negative.contains_key(&event.id) {
                continue;
            }
            let saved = self.verified.get(&event.id);
            let retained = saved.is_some_and(|s| {
                !s.rejected
                    && &s.key == key
                    && s.at == *at
                    && s.turn == event.turn
                    && (s.version != 4 || s.original_model.eq_ignore_ascii_case(&event.model))
            }) && now.saturating_sub(*at) > WINDOW_MS;
            if !retained || legacy_until > 0 && at.saturating_sub(WINDOW_MS) <= legacy_until {
                live_targets.insert(key.session.clone());
            }
            targets
                .entry(key.session.clone())
                .and_modify(|(since, until)| {
                    *since = (*since).min(*at);
                    *until = (*until).max(*at);
                })
                .or_insert((*at, *at));
        }
        let mut records = Vec::new();
        let mut reads = 0usize;
        let mut coverage = BTreeMap::new();
        let mut checked = HashSet::new();
        let mut captured_reads = 0usize;
        // 反向展开已解析的别名；查询原始日志 ID，匹配时统一使用规范 ID。
        let mut query_sessions: BTreeMap<String, BTreeSet<String>> = targets
            .keys()
            .map(|session| (session.clone(), BTreeSet::from([session.clone()])))
            .collect();
        for (raw, canonical) in &aliases.canonical {
            if let Some(sessions) = canonical.as_ref().and_then(|id| query_sessions.get_mut(id)) {
                sessions.insert(raw.clone());
            }
        }
        for raw in session_aliases
            .keys()
            .chain(session_aliases.values())
            .chain(events.iter().map(|event| &event.session))
        {
            if let Some(sessions) = aliases
                .resolve(raw)
                .and_then(|id| query_sessions.get_mut(&id))
            {
                sessions.insert(raw.clone());
            }
        }
        // 已采集的请求可早于当前配置的观测 epoch；每条证据保留自己的原始映射。
        for (session, (since, until)) in &targets {
            let mut floor = i64::MIN;
            let mut complete = true;
            let mut available = false;
            for raw in &query_sessions[session] {
                match captured.captured_native(raw, since.saturating_sub(WINDOW_MS), *until) {
                    Ok(batch) => {
                        available = true;
                        floor = floor.max(batch.floor);
                        complete &= batch.complete;
                        captured_reads += batch.rows.len();
                        records.extend(batch.rows);
                    }
                    Err(_) => complete = false,
                }
            }
            if available {
                coverage.insert(session.clone(), (floor, complete));
            }
        }
        if !targets.is_empty() {
            let paths = match read_log_paths() {
                Ok(paths) => paths,
                Err(_) => {
                    unavailable = true;
                    Vec::new()
                }
            };
            let mut live_complete = !paths.is_empty();
            for path in paths {
                let result = (|| -> anyhow::Result<()> {
                    let source = source_identity(&path)?;
                    let db = open_log(&path)?;
                    let snapshot = db.unchecked_transaction()?;
                    let mut statement = db.prepare(
                        "SELECT ts,ts_nanos,feedback_log_body,thread_id,id
                         FROM logs WHERE thread_id=?1 AND ts>=?2 AND ts<=?3
                         AND target='codex_http_client::client'",
                    )?;
                    for (session, (since, until)) in &targets {
                        if !live_targets.contains(session) {
                            continue;
                        }
                        for raw in &query_sessions[session] {
                            let rows = statement.query_map(
                                params![
                                    raw,
                                    since.saturating_sub(WINDOW_MS) / 1000,
                                    until / 1000 + 1
                                ],
                                |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, i64>(1)?,
                                        row.get::<_, String>(2)?,
                                        row.get::<_, String>(3)?,
                                        row.get::<_, i64>(4)?,
                                    ))
                                },
                            )?;
                            for row in rows {
                                let (seconds, nanos, body, raw_session, id) = row?;
                                reads += 1;
                                records.extend(request(
                                    &body,
                                    &raw_session,
                                    (seconds, nanos),
                                    endpoints,
                                    binding_since,
                                    &source,
                                    id,
                                ));
                            }
                        }
                        checked.insert(session.clone());
                    }
                    drop(statement);
                    snapshot.commit()?;
                    anyhow::ensure!(
                        source_identity(&path)? == source,
                        "native log replaced during read"
                    );
                    Ok(())
                })();
                unavailable |= result.is_err();
                live_complete &= result.is_ok();
            }
            if live_complete {
                for session in &checked {
                    coverage.entry(session.clone()).or_insert((i64::MIN, true));
                }
            }
        }
        // 部分读取不能建立唯一性；旧的独立证据仍可保留。
        if unavailable || !scan_complete {
            // 成功读到的反证必须保留；其他来源失败仅禁止建立新的唯一性证明。
            for (_, complete) in coverage.values_mut() {
                *complete = false;
            }
            checked.clear();
        }
        // 同一请求可能同时来自完成缓存和尚未轮转的日志，保留采集时的映射。
        let mut unique = BTreeMap::new();
        for mut row in records {
            let Some(session) = aliases.resolve(&row.session) else {
                continue;
            };
            row.session = session;
            unique
                .entry((row.source.clone(), row.row_id, row.at, row.identity))
                .and_modify(|previous: &mut Request| {
                    if previous.original_model.is_none() {
                        previous.original_model.clone_from(&row.original_model);
                    }
                })
                .or_insert(row);
        }
        let records: Vec<_> = unique.into_values().collect();
        let stats = self.apply_scoped(
            events,
            &keys,
            &records,
            binding_since,
            &coverage,
            scan_available,
            &blocked_sessions,
            scope,
        );
        for (event, key) in events[range.clone()].iter().zip(&keys[range]) {
            if key.as_ref().is_some_and(|(key, at)| {
                checked.contains(&key.session)
                    && coverage.get(&key.session).is_some_and(|(floor, complete)| {
                        *complete && at.saturating_sub(WINDOW_MS) >= *floor
                    })
            }) && unknown_provider(&event.provider)
                && now.saturating_sub(key.as_ref().unwrap().1) > WINDOW_MS
                && self.negative.len() < MAX_NEGATIVE_LOOKUPS
            {
                self.negative.insert(event.id, Instant::now());
            }
        }
        json!({"source":"native-http-endpoint","recoveredEvents":stats.0,"recoveredTokens":stats.1,
            "logRowsRead":reads,"capturedRequestsRead":captured_reads,"limited":false,"unavailable":unavailable,
            "cachedEvents":self.verified.len()})
    }

    #[cfg(test)]
    fn apply(
        &mut self,
        events: &mut [UsageEvent],
        keys: &[Option<(RequestMatchKey, i64)>],
        records: &[Request],
        binding_since: i64,
        coverage: &BTreeMap<String, (i64, bool)>,
        scan_available: bool,
        blocked_sessions: &HashSet<String>,
    ) -> (usize, u64) {
        self.apply_scoped(
            events,
            keys,
            records,
            binding_since,
            coverage,
            scan_available,
            blocked_sessions,
            None,
        )
    }

    fn apply_scoped(
        &mut self,
        events: &mut [UsageEvent],
        keys: &[Option<(RequestMatchKey, i64)>],
        records: &[Request],
        binding_since: i64,
        coverage: &BTreeMap<String, (i64, bool)>,
        scan_available: bool,
        blocked_sessions: &HashSet<String>,
        scope: Option<&AttributionScope>,
    ) -> (usize, u64) {
        type Group = (String, String, String);
        let mut requests: BTreeMap<Group, Vec<&Request>> = BTreeMap::new();
        for row in records {
            requests
                .entry((row.session.clone(), row.turn.clone(), row.model.clone()))
                .or_default()
                .push(row);
        }
        for rows in requests.values_mut() {
            rows.sort_by_key(|row| row.at);
        }
        let mut times: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
        for (event, key) in events.iter().zip(keys) {
            if let Some((key, at)) = key {
                times
                    .entry((key.session.clone(), event.turn.clone()))
                    .or_default()
                    .push(*at);
            }
        }
        for rows in times.values_mut() {
            rows.sort_unstable();
        }
        let (mut recovered, mut tokens) = (0, 0u64);
        let targets = scope.map_or(0..events.len(), |scope| scope.targets.clone());
        for (event, key) in events[targets.clone()].iter_mut().zip(&keys[targets]) {
            if event.context_conflicts.any() || event.count_uncertain && !event.count_pending {
                if let Some(saved) = self.verified.get_mut(&event.id) {
                    saved.rejected = true;
                }
                continue;
            }
            if event.count_pending {
                continue;
            }
            if !scan_available
                || scope.is_some_and(|scope| scope.native_blocked)
                || !unknown_provider(&event.provider)
                || event.turn.is_empty()
            {
                continue;
            }
            let Some((key, at)) = key else {
                continue;
            };
            if blocked_sessions.contains(&key.session) {
                continue;
            }
            let complete_floor = coverage
                .get(&key.session)
                .and_then(|(since, complete)| complete.then_some(*since));
            if complete_floor.is_none() && !self.verified.contains_key(&event.id) {
                continue;
            }
            let group = (key.session.clone(), event.turn.clone(), key.model.clone());
            let boundaries = &times[&(key.session.clone(), event.turn.clone())];
            let position = boundaries.partition_point(|time| time < at);
            if boundaries.partition_point(|time| time <= at) - position != 1 {
                continue;
            }
            let floor = position
                .checked_sub(1)
                .map(|i| boundaries[i])
                .unwrap_or(i64::MIN)
                .max(at.saturating_sub(WINDOW_MS));
            let empty = Vec::new();
            let candidates = requests.get(&group).unwrap_or(&empty);
            let start = candidates.partition_point(|row| row.at <= floor);
            let end = candidates.partition_point(|row| row.at <= *at);
            let observed = &candidates[start..end];
            let original_model = event.model.as_str();
            let legacy = self
                .verified
                .get(&event.id)
                .is_some_and(|saved| saved.version == 2);
            let uncertain = !legacy && observed.iter().any(|row| row.original_model.is_none());
            let rows: Vec<_> = if legacy {
                observed.to_vec()
            } else if uncertain {
                Vec::new()
            } else {
                observed
                    .iter()
                    .copied()
                    .filter(|row| {
                        row.original_model
                            .as_deref()
                            .is_some_and(|model| model.eq_ignore_ascii_case(original_model))
                    })
                    .collect()
            };
            let candidate = rows
                .first()
                .and_then(|first| first.provider.as_ref())
                .filter(|provider| {
                    rows.iter().all(|row| {
                        row.provider.as_ref() == Some(*provider)
                            && row.at
                                >= if row.binding_since > 0 {
                                    row.binding_since
                                } else {
                                    binding_since
                                }
                    })
                });
            if let Some(saved) = self.verified.get_mut(&event.id) {
                if saved.key != *key
                    || saved.at != *at
                    || saved.turn != event.turn
                    || saved.version == 4
                        && !saved.original_model.eq_ignore_ascii_case(original_model)
                    || saved.version == 4 && uncertain
                    || !rows.is_empty() && candidate != Some(&saved.provider)
                {
                    saved.rejected = true;
                }
            }
            if let Some(provider) =
                candidate.filter(|_| complete_floor.is_some_and(|since| floor >= since))
            {
                let since = rows
                    .iter()
                    .map(|row| {
                        if row.binding_since > 0 {
                            row.binding_since
                        } else {
                            binding_since
                        }
                    })
                    .max()
                    .unwrap_or(binding_since);
                let make_proof = || Attribution {
                    key: key.clone(),
                    at: *at,
                    turn: event.turn.clone(),
                    provider: provider.clone(),
                    version: 4,
                    binding_since: since,
                    rejected: false,
                    count_conflict: 0,
                    count_basis: 0,
                    original_model: original_model.to_owned(),
                };
                self.verified
                    .entry(event.id)
                    .and_modify(|saved| {
                        if saved.version == 3 && saved.count_conflict == 0 {
                            *saved = make_proof();
                        }
                    })
                    .or_insert_with(make_proof);
            }
            if let Some(saved) = self.verified.get(&event.id).filter(|s| !s.rejected) {
                event.provider.clone_from(&saved.provider);
                recovered += 1;
                tokens = tokens.saturating_add(event.delta.total_tokens);
            }
        }
        (recovered, tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metered_event(id: [u8; 32], session: &str, turn: &str, now: DateTime<Local>) -> UsageEvent {
        UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id,
            original_id: id,
            session: session.into(),
            turn: turn.into(),
            model: "model".into(),
            timestamp: now.to_rfc3339(),
            date: now.date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        }
    }

    #[test]
    fn negative_lookup_cache_has_an_independent_admission_budget() {
        let root = tempfile::tempdir().unwrap();
        let old = Local::now() - chrono::Duration::minutes(20);
        let floor = old.timestamp_millis() - WINDOW_MS - 1;
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), old.date_naive()).unwrap();
        storage
            .capture_native("source", 0, &[], true, floor, "anchor")
            .unwrap();
        let log = Connection::open(root.path().join("logs_1.sqlite")).unwrap();
        log.execute_batch("CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target)")
            .unwrap();
        drop(log);
        let mut cache = Cache {
            binding_since: floor,
            ..Cache::default()
        };
        let inserted = Instant::now();
        for n in 0..MAX_NEGATIVE_LOOKUPS - 1 {
            let mut id = [0; 32];
            id[..8].copy_from_slice(&(n as u64).to_le_bytes());
            cache.negative.insert(id, inserted);
        }
        let mut events = [
            metered_event([11; 32], "session", "first", old),
            metered_event([12; 32], "session", "second", old),
        ];
        let attribute = |cache: &mut Cache, events: &mut [UsageEvent]| {
            cache.attribute(
                || log_paths(root.path()),
                events,
                &BTreeMap::new(),
                floor,
                &BTreeMap::new(),
                &storage,
                ScanCoverage::COMPLETE,
                None,
            );
        };
        attribute(&mut cache, &mut events);
        assert_eq!(cache.negative.len(), MAX_NEGATIVE_LOOKUPS);
        assert!(cache.negative.contains_key(&events[0].id));
        assert!(!cache.negative.contains_key(&events[1].id));
        assert!(events.iter().all(|event| unknown_provider(&event.provider)));
        *cache.negative.get_mut(&[0; 32]).unwrap() =
            inserted - Duration::from_secs(301);
        attribute(&mut cache, &mut events);
        assert_eq!(cache.negative.len(), MAX_NEGATIVE_LOOKUPS);
        assert!(cache.negative.contains_key(&events[1].id));
    }

    #[test]
    fn dense_captured_native_window_keeps_unique_and_competing_suppliers() {
        let root = tempfile::tempdir().unwrap();
        let now = Local::now();
        let at = now.timestamp_millis();
        let floor = at - WINDOW_MS - 5;
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), now.date_naive()).unwrap();
        let mut rows = Vec::new();
        for i in 0..20_004_i64 {
            let mut id = [0; 32];
            id[..8].copy_from_slice(&i.to_be_bytes());
            let (session, turn, completed, supplier) = match i {
                0 => ("session", "exact", at, "supplier-a"),
                1 => ("session", "competing", at, "supplier-a"),
                20_000 => ("session", "competing", at, "supplier-b"),
                20_001 => ("other-session", "exact", at, "supplier-b"),
                20_002 => ("session", "exact", at + 1, "supplier-b"),
                20_003 => ("session", "exact", floor, "supplier-b"),
                _ => ("session", "other-turn", at, "supplier-b"),
            };
            rows.push((
                id,
                Request {
                    session: session.into(),
                    turn: turn.into(),
                    model: "model".into(),
                    original_model: Some("model".into()),
                    at: completed,
                    provider: Some(supplier.into()),
                    binding_since: floor - 1,
                    identity: id,
                    source: "source".into(),
                    row_id: i + 1,
                },
            ));
        }
        storage
            .capture_native("source", 20_004, &rows, true, floor, "anchor")
            .unwrap();
        let batch = storage.captured_native("session", floor - 1, at).unwrap();
        assert!(batch.complete);
        assert_eq!(batch.floor, floor);
        assert_eq!(batch.rows.len(), 20_001);
        assert!(
            batch
                .rows
                .iter()
                .all(|row| row.at == at && row.session == "session")
        );
        drop(batch);

        let mut events = [
            metered_event([11; 32], "session", "exact", now),
            metered_event([12; 32], "session", "competing", now),
        ];
        let stats = Cache::default().attribute(
            || log_paths(root.path()),
            &mut events,
            &BTreeMap::new(),
            floor - 1,
            &BTreeMap::new(),
            &storage,
            ScanCoverage::COMPLETE,
            None,
        );
        assert_eq!(stats["capturedRequestsRead"], 20_001);
        assert_eq!(stats["logRowsRead"], 0);
        assert_eq!(stats["limited"], false);
        assert_eq!(stats["recoveredEvents"], 1);
        assert_eq!(events[0].provider, "supplier-a");
        assert!(unknown_provider(&events[1].provider));
        assert!(
            events
                .iter()
                .all(|event| event.delta == Tokens::new(100, 20, 10))
        );
    }

    #[test]
    fn dense_live_native_logs_and_captures_cover_every_target_session() {
        let root = tempfile::tempdir().unwrap();
        let now = Local::now();
        let at = now.timestamp_millis();
        let since = at - WINDOW_MS - 1;
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), now.date_naive()).unwrap();
        let mut original = Vec::new();
        let mut rows = Vec::new();
        for i in 0..259_i64 {
            let mut id = [0; 32];
            id[..8].copy_from_slice(&i.to_be_bytes());
            let session = format!("session-{i:03}");
            original.push(metered_event(id, &session, "turn", now));
            rows.push((
                id,
                Request {
                    session,
                    turn: "turn".into(),
                    model: "model".into(),
                    original_model: Some("model".into()),
                    at,
                    binding_since: since,
                    provider: Some("supplier-a".into()),
                    identity: id,
                    source: "source".into(),
                    row_id: i + 1,
                },
            ));
        }
        storage
            .capture_native("source", 259, &rows, true, since, "anchor")
            .unwrap();
        let endpoint = format!("https://other.example/{}/responses", "a".repeat(2100));
        let endpoints = BTreeMap::from([(endpoint.clone(), Some("supplier-b".into()))]);
        let attribute = |cache: &mut Cache,
                         events: &mut [UsageEvent],
                         storage: &provider_cache::ProviderCache,
                         scan| {
            cache.attribute(
                || log_paths(root.path()),
                events,
                &endpoints,
                since,
                &BTreeMap::new(),
                storage,
                scan,
                None,
            )
        };

        let mut cache = Cache::default();
        let mut events = original.clone();
        let stats = attribute(&mut cache, &mut events, &storage, ScanCoverage::COMPLETE);
        assert_eq!(stats["recoveredEvents"], 259);
        assert_eq!(stats["limited"], false);
        assert!(events.iter().all(|event| event.provider == "supplier-a"));

        cache.verified.retain(|id, _| id == &original[257].id);
        let mut competitor = rows[257].1.clone();
        competitor.provider = Some("supplier-b".into());
        competitor.identity = [5; 32];
        competitor.row_id = 260;
        storage
            .capture_native(
                "source",
                260,
                &[(competitor.identity, competitor)],
                true,
                since,
                "next",
            )
            .unwrap();
        let log = Connection::open(root.path().join("logs_1.sqlite")).unwrap();
        log.execute_batch("CREATE TABLE logs(id INTEGER PRIMARY KEY, ts, ts_nanos, feedback_log_body, thread_id, target);
            CREATE INDEX logs_session_time ON logs(thread_id,ts)").unwrap();
        log.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20001)
            INSERT INTO logs SELECT i,?1,?2,'unrelated trace','session-256','codex_http_client::client' FROM n",
            params![at / 1000, at % 1000 * 1_000_000]).unwrap();
        log.execute("INSERT INTO logs VALUES(20002,?1,?2,?3,?4,'codex_http_client::client')", params![
            at / 1000, at % 1000 * 1_000_000,
            format!("{} {{thread.id=session-256 turn.id=turn model=model}}: Request completed method=POST url={endpoint} status=200 headers={{}}", "x".repeat(17_000)),
            "session-256"
        ]).unwrap();
        drop(log);
        // 无关会话扫描不完整时仍要处理反证，但不能建立新的归属。
        let incomplete = HashSet::from(["unrelated".into()]);
        let mut pending = original[257..].to_vec();
        let stats = attribute(
            &mut cache,
            &mut pending,
            &storage,
            ScanCoverage::partial(&incomplete),
        );
        assert_eq!(stats["recoveredEvents"], 0);
        assert!(cache.verified[&pending[0].id].rejected);
        assert!(!cache.verified.contains_key(&pending[1].id));
        assert!(pending.iter().all(|event| unknown_provider(&event.provider)));

        let mut events = original;
        let stats = attribute(&mut cache, &mut events, &storage, ScanCoverage::COMPLETE);
        assert_eq!(stats["capturedRequestsRead"], 260);
        assert_eq!(stats["limited"], false);
        assert_eq!(stats["logRowsRead"], 20_002);
        assert_eq!(stats["recoveredEvents"], 257);
        assert!(cache.verified[&events[257].id].rejected);
        assert!(unknown_provider(&events[256].provider));
        assert!(unknown_provider(&events[257].provider));
        assert_eq!(events[258].provider, "supplier-a");

        // 原始日志已轮转的旧游标不能为新归属担保，但不能撤销已有无冲突的记录。
        let db = Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
        db.execute(
            "INSERT INTO native_capture_cursors VALUES('rotated',1,?1,1,0,'old-anchor')",
            [at],
        )
        .unwrap();
        drop(db);
        let mut previous = events[258].clone();
        previous.provider.clear();
        let mut independent = previous.clone();
        independent.id = [99; 32];
        independent.original_id = independent.id;
        independent.session = "gateway-only".into();
        independent.provider = "gateway-confirmed".into();
        let mut unproven = events[255].clone();
        unproven.provider.clear();
        cache.verified.remove(&unproven.id);
        let mut window = [previous.clone(), independent, unproven];
        let stats = attribute(&mut cache, &mut window, &storage, ScanCoverage::COMPLETE);
        assert_eq!(stats["recoveredEvents"], 1);
        assert_eq!(window[0].provider, "supplier-a");
        assert_eq!(window[1].provider, "gateway-confirmed");
        assert!(unknown_provider(&window[2].provider));
        assert!(!cache.verified[&window[0].id].rejected);

        // 即使旧来源覆盖不完整，仍可用实存竞争记录撤回既有归属。
        let mut competitor = rows[258].1.clone();
        competitor.provider = Some("supplier-b".into());
        competitor.identity = [6; 32];
        competitor.row_id = 261;
        storage
            .capture_native(
                "source",
                261,
                &[(competitor.identity, competitor)],
                true,
                since,
                "later",
            )
            .unwrap();
        let stats = attribute(
            &mut cache,
            std::slice::from_mut(&mut previous),
            &storage,
            ScanCoverage::COMPLETE,
        );
        assert_eq!(stats["recoveredEvents"], 0);
        assert!(unknown_provider(&previous.provider));
        assert!(cache.verified[&previous.id].rejected);
    }

    #[test]
    fn original_model_is_required_for_new_proofs_and_legacy_proofs_are_retained() {
        let at = Local::now().timestamp_millis();
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [71; 32],
            original_id: [71; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "cpx-a/model".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let aliases = RequestSessionAliases::new(&BTreeMap::new());
        let key = event_key(&event, &aliases).unwrap();
        let row = |model: &str, provider: &str| Request {
            session: event.session.clone(),
            turn: event.turn.clone(),
            model: request_base_model(model).to_owned(),
            original_model: Some(model.to_owned()),
            at: at - 10,
            provider: Some(provider.to_owned()),
            binding_since: at - 100,
            identity: [0; 32],
            source: String::new(),
            row_id: 0,
        };
        let exact = row("cpx-a/model", "supplier-a");
        let other = row("cpx-b/model", "supplier-b");
        let coverage = BTreeMap::from([(event.session.clone(), (i64::MIN, true))]);
        let mut cache = Cache::default();
        let mut fresh = vec![event.clone()];
        cache.apply(
            &mut fresh,
            &[Some(key.clone())],
            &[exact.clone(), other],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert_eq!(fresh[0].provider, "supplier-a");
        assert_eq!(fresh[0].model, "cpx-a/model");
        assert_eq!(cache.verified[&event.id].version, 4);
        assert_eq!(cache.verified[&event.id].original_model, event.model);

        // The previous count bounds the native request, but is not itself a target.
        let mut preceding = event.clone();
        preceding.id = [72; 32];
        preceding.timestamp = DateTime::from_timestamp_millis(at - 50)
            .unwrap()
            .to_rfc3339();
        let previous = event_key(&preceding, &aliases).unwrap();
        let mut earlier_request = row("cpx-a/model", "supplier-b");
        earlier_request.at = at - 60;
        let mut scoped_events = vec![preceding, event.clone()];
        let mut scoped_cache = Cache::default();
        let scope = AttributionScope {
            targets: 1..2,
            gateway_blocked: false,
            paired_only: false,
            native_blocked: false,
            resolve_terminal: None,
        };
        scoped_cache.apply_scoped(
            &mut scoped_events,
            &[Some(previous), Some(key.clone())],
            &[earlier_request, exact.clone()],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
            Some(&scope),
        );
        assert!(unknown_provider(&scoped_events[0].provider));
        assert!(!scoped_cache.verified.contains_key(&[72; 32]));
        assert_eq!(scoped_events[1].provider, "supplier-a");

        let root = tempfile::tempdir().unwrap();
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        storage.save_native(&cache.verified).unwrap();
        drop(storage);
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        cache.verified = storage.load_native(cutoff).unwrap();
        let mut restored = vec![event.clone()];
        cache.apply(
            &mut restored,
            &[Some(key.clone())],
            &[],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert_eq!(restored[0].provider, "supplier-a");

        let mut conflict = vec![event.clone()];
        cache.apply(
            &mut conflict,
            &[Some(key.clone())],
            &[row("cpx-a/model", "supplier-b")],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert!(unknown_provider(&conflict[0].provider));
        assert!(cache.verified[&event.id].rejected);

        let mut old_request = exact.clone();
        old_request.original_model = None;
        let mut uncertain_cache = Cache::default();
        let mut first = vec![event.clone()];
        uncertain_cache.apply(
            &mut first,
            &[Some(key.clone())],
            &[exact, old_request.clone()],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert!(unknown_provider(&first[0].provider));
        assert!(!uncertain_cache.verified.contains_key(&event.id));

        let mut uncertain_cache = Cache::default();
        uncertain_cache
            .verified
            .insert(event.id, cache.verified[&event.id].clone());
        uncertain_cache
            .verified
            .get_mut(&event.id)
            .unwrap()
            .rejected = false;
        let mut disputed = vec![event.clone()];
        uncertain_cache.apply(
            &mut disputed,
            &[Some(key.clone())],
            &[old_request.clone()],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert!(unknown_provider(&disputed[0].provider));
        assert!(uncertain_cache.verified[&event.id].rejected);

        let mut cache = Cache::default();
        let mut unverified = vec![event.clone()];
        cache.apply(
            &mut unverified,
            &[Some(key.clone())],
            &[old_request],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert!(unknown_provider(&unverified[0].provider));
        assert!(!cache.verified.contains_key(&event.id));

        cache.verified.insert(
            event.id,
            Attribution {
                key: key.0.clone(),
                at,
                turn: event.turn.clone(),
                provider: "supplier-old".into(),
                version: 2,
                binding_since: at - 100,
                rejected: false,
                count_conflict: 0,
                count_basis: 0,
                original_model: String::new(),
            },
        );
        let old = cache.verified[&event.id].clone();
        let mut historical = vec![event.clone()];
        cache.apply(
            &mut historical,
            &[Some(key)],
            &[],
            at - 100,
            &coverage,
            true,
            &HashSet::new(),
        );
        assert_eq!(historical[0].provider, "supplier-old");
        assert!(cache.verified[&event.id] == old);

        for model in ["cpx-a/Model", "CPX-a/Model"] {
            let mut case_event = event.clone();
            case_event.model = model.to_owned();
            let body = format!(
                "{{thread.id=session turn.id=turn model={model}}}: Request completed method=POST url=https://one.example/v1/responses status=200 headers={{}}"
            );
            let row = request(
                &body,
                "session",
                (at.div_euclid(1000), at.rem_euclid(1000) * 1_000_000),
                &BTreeMap::from([(
                    "https://one.example/v1/responses".into(),
                    Some("supplier-a".into()),
                )]),
                at - 100,
                "source",
                1,
            )
            .unwrap();
            assert_eq!(row.original_model.as_deref(), Some(model));
            assert!(row.valid());
            let mut case_cache = Cache::default();
            let mut events = vec![case_event.clone()];
            case_cache.apply(
                &mut events,
                &[event_key(&case_event, &aliases)],
                &[row],
                at - 100,
                &coverage,
                true,
                &HashSet::new(),
            );
            assert_eq!(events[0].provider, "supplier-a");
            assert_eq!(case_cache.verified[&event.id].original_model, model);
            assert!(case_cache.verified[&event.id].valid());
        }
    }

    #[test]
    fn concurrent_old_and_new_native_proofs_preserve_rejection_and_conflicts() {
        let at = Local::now().timestamp_millis();
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        let id = [72; 32];
        for (first_version, second_version, rejected, conflicting) in [
            (2, 4, false, false),
            (4, 2, false, false),
            (2, 4, true, false),
            (4, 2, true, false),
            (2, 4, false, true),
            (4, 2, false, true),
        ] {
            let proof = |version| Attribution {
                key: RequestMatchKey {
                    session: "session".into(),
                    model: "model".into(),
                    input: 100,
                    output: 10,
                    cached: 20,
                },
                at,
                turn: "turn".into(),
                provider: "supplier-a".into(),
                version,
                binding_since: at - 1,
                rejected: false,
                count_conflict: 0,
                count_basis: 0,
                original_model: if version == 4 {
                    "cpx-a/model".into()
                } else {
                    String::new()
                },
            };
            let root = tempfile::tempdir().unwrap();
            let mut storage = provider_cache::ProviderCache::default();
            storage.open(root.path(), cutoff).unwrap();
            drop(storage);
            let mut first = Cache::default();
            let mut second = Cache::default();
            first.verified.insert(id, proof(first_version));
            let mut incoming = proof(second_version);
            incoming.rejected = rejected;
            if conflicting {
                incoming.provider = "supplier-b".into();
            }
            second.verified.insert(id, incoming);
            first.save_bounded(root.path(), cutoff, &[]).unwrap();
            second.save_bounded(root.path(), cutoff, &[]).unwrap();

            let mut storage = provider_cache::ProviderCache::default();
            storage.open(root.path(), cutoff).unwrap();
            let saved = storage.load_native(cutoff).unwrap();
            assert_eq!(saved[&id].version, first_version);
            assert_eq!(saved[&id].rejected, rejected || conflicting);
        }
    }

    #[test]
    fn unknown_cache_blocks_native_matching_without_revoking_saved_evidence() {
        let at = Local::now().timestamp_millis();
        let key = RequestMatchKey {
            session: "session".into(),
            model: "model-a".into(),
            input: 100,
            output: 10,
            cached: 20,
        };
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [7; 32],
            original_id: [7; 32],
            session: key.session.clone(),
            turn: "turn".into(),
            model: key.model.clone(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let aliases = RequestSessionAliases::new(&BTreeMap::new());
        let mut unknown = event.clone();
        unknown.delta.cached_known = false;
        assert!(event_key(&unknown, &aliases).is_none());
        let mut cache = Cache::default();
        cache.verified.insert(
            event.id,
            Attribution {
                key: key.clone(),
                at,
                turn: event.turn.clone(),
                provider: "supplier-a".into(),
                version: 2,
                binding_since: at - 1,
                rejected: false,
                count_conflict: 0,
                count_basis: 0,
                original_model: String::new(),
            },
        );
        let mut events = vec![event.clone(), unknown];
        let result = cache.apply(
            &mut events,
            &[Some((key, at)), None],
            &[],
            at - 1,
            &BTreeMap::new(),
            true,
            &HashSet::from(["session".to_string()]),
        );
        assert_eq!(result.0, 0);
        assert!(unknown_provider(&events[0].provider));
        assert!(!cache.verified[&event.id].rejected);
    }

    #[test]
    fn observed_conflict_rejects_native_proof_for_later_partial_scans() {
        let at = Local::now().timestamp_millis();
        let key = RequestMatchKey {
            session: "session".into(),
            model: "model-a".into(),
            input: 100,
            output: 10,
            cached: 20,
        };
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [8; 32],
            original_id: [8; 32],
            session: key.session.clone(),
            turn: "turn".into(),
            model: key.model.clone(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        cache.verified.insert(
            event.id,
            Attribution {
                key: key.clone(),
                at,
                turn: event.turn.clone(),
                provider: "supplier-a".into(),
                version: 2,
                binding_since: at - 1,
                rejected: false,
                count_conflict: 0,
                count_basis: 0,
                original_model: String::new(),
            },
        );
        let mut conflicted = event.clone();
        conflicted.context_conflicts.provider = true;
        for candidate_key in [Some((key.clone(), at)), None] {
            cache.verified.get_mut(&event.id).unwrap().rejected = false;
            cache.apply(
                &mut [conflicted.clone()],
                &[candidate_key],
                &[],
                at - 1,
                &BTreeMap::new(),
                false,
                &HashSet::new(),
            );
            assert!(cache.verified[&event.id].rejected);
        }
        let root = tempfile::tempdir().unwrap();
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        storage.save_native(&cache.verified).unwrap();
        drop(storage);
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        cache.verified = storage.load_native(cutoff).unwrap();
        let mut incomplete = vec![event.clone()];
        cache.apply(
            &mut incomplete,
            &[Some((key.clone(), at))],
            &[],
            at - 1,
            &BTreeMap::new(),
            false,
            &HashSet::new(),
        );
        eprintln!(
            "rejected={}, later_provider={}",
            cache.verified[&event.id].rejected, incomplete[0].provider
        );
        assert!(cache.verified[&event.id].rejected);
        assert_eq!(incomplete[0].provider, "");
        let mut complete = vec![event.clone()];
        cache.apply(
            &mut complete,
            &[Some((key, at))],
            &[],
            at - 1,
            &BTreeMap::new(),
            true,
            &HashSet::new(),
        );
        assert_eq!(complete[0].provider, "");
    }

    #[test]
    fn incomplete_scan_does_not_apply_or_reject_an_unconflicted_native_proof() {
        let at = Local::now().timestamp_millis();
        let key = RequestMatchKey {
            session: "session".into(),
            model: "model-a".into(),
            input: 100,
            output: 10,
            cached: 20,
        };
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [9; 32],
            original_id: [9; 32],
            session: key.session.clone(),
            turn: "turn".into(),
            model: key.model.clone(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        cache.verified.insert(
            event.id,
            Attribution {
                key: key.clone(),
                at,
                turn: event.turn.clone(),
                provider: "supplier-a".into(),
                version: 2,
                binding_since: at - 1,
                rejected: false,
                count_conflict: 0,
                count_basis: 0,
                original_model: String::new(),
            },
        );
        let mut partial = vec![event.clone()];
        cache.apply(
            &mut partial,
            &[Some((key.clone(), at))],
            &[],
            at - 1,
            &BTreeMap::new(),
            false,
            &HashSet::new(),
        );
        assert_eq!(partial[0].provider, "");
        assert!(!cache.verified[&event.id].rejected);
        let mut complete = vec![event];
        cache.apply(
            &mut complete,
            &[Some((key, at))],
            &[],
            at - 1,
            &BTreeMap::new(),
            true,
            &HashSet::new(),
        );
        assert_eq!(complete[0].provider, "supplier-a");
    }

    #[test]
    fn incomplete_original_does_not_clear_an_inherited_count_conflict() {
        let at = Local::now().timestamp_millis();
        let mut event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [254; 32],
            original_id: [254; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "model-a".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: true,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: true,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut event), true));
        assert_eq!(cache.verified[&event.id].count_conflict, 1);

        event.inherited = false;
        event.count_uncertain = false;
        event.count_incomplete = true;
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut event), true));
        assert!(event.count_uncertain);
        assert_eq!(cache.verified[&event.id].count_conflict, 1);

        event.count_uncertain = false;
        event.count_incomplete = false;
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut event), true));
        assert!(!event.count_uncertain);
        assert_eq!(cache.verified[&event.id].count_conflict, 0);
    }

    #[test]
    fn incomplete_observation_does_not_persist_a_new_count_conflict() {
        let at = Local::now().timestamp_millis();
        let mut event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [253; 32],
            original_id: [253; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "model-a".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: true,
            count_incomplete: true,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut event), true));
        assert!(event.count_uncertain);
        assert!(!cache.verified.contains_key(&event.id));

        event.count_uncertain = false;
        event.count_incomplete = false;
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut event), true));
        assert!(!event.count_uncertain);
        assert!(!cache.verified.contains_key(&event.id));
    }

    #[test]
    fn legacy_count_barriers_are_only_replaced_after_complete_observed_revalidation() {
        let at = Local::now().timestamp_millis();
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [98; 32],
            original_id: [98; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "model-a".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        let mut disputed = event.clone();
        disputed.count_uncertain = true;
        assert!(cache.observe_count_conflicts(&mut [disputed.clone()], true));
        let mut old = cache.verified[&event.id].clone();
        old.count_basis = 0;
        let missing_id = [99; 32];
        let temporary_id = [100; 32];
        let mut temporary = event.clone();
        temporary.id = temporary_id;
        temporary.count_uncertain = true;
        temporary.count_pending = true;
        let root = tempfile::tempdir().unwrap();
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        storage
            .save_native(&HashMap::from([
                (event.id, old.clone()),
                (missing_id, old.clone()),
            ]))
            .unwrap();
        let mut cache = Cache::default();
        cache.restore_after_failed_load(storage.load_native(cutoff).unwrap());
        let mut partial = event.clone();
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut partial), false));
        assert!(partial.count_uncertain);
        assert_eq!(cache.verified[&event.id].count_basis, 0);
        let mut exact = vec![event.clone(), temporary];
        assert!(cache.observe_count_conflicts(&mut exact, true));
        assert!(!exact[0].count_uncertain);
        assert!(exact[1].count_uncertain);
        assert_eq!(
            cache.save_bounded(root.path(), cutoff, &exact).unwrap(),
            (1, true)
        );
        let reloaded = storage.load_native(cutoff).unwrap();
        assert_eq!(reloaded[&event.id].count_conflict, 0);
        assert_eq!(reloaded[&event.id].count_basis, 1);
        assert_eq!(reloaded[&missing_id].count_conflict, 2);
        assert!(!reloaded.contains_key(&temporary_id));
        assert_eq!(
            merge_persisted(&reloaded[&event.id], &old, false).count_conflict,
            0
        );
        assert_eq!(
            merge_persisted(&old, &reloaded[&event.id], false).count_conflict,
            2
        );
        cache.restore_after_failed_load(reloaded);
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut disputed), true));
        assert_eq!(cache.verified[&event.id].count_conflict, 2);
        assert_eq!(cache.verified[&event.id].count_basis, 1);
    }

    #[test]
    fn count_conflict_markers_expire_and_survive_the_old_row_limit() {
        let at = Local::now().timestamp_millis();
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [255; 32],
            original_id: [255; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "model-a".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: true,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let mut cache = Cache::default();
        assert!(cache.observe_count_conflicts(&mut [event.clone()], true));
        let mut marker = cache.verified[&event.id].clone();
        assert!(marker.valid());
        let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
        marker.at = provider_cache::ProviderCache::since(cutoff) - 1;
        let root = tempfile::tempdir().unwrap();
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        storage
            .save_native(&HashMap::from([(event.id, marker.clone())]))
            .unwrap();
        drop(storage);
        let mut storage = provider_cache::ProviderCache::default();
        storage.open(root.path(), cutoff).unwrap();
        assert!(storage.load_native(cutoff).unwrap().is_empty());

        marker.at = at;
        cache.verified.clear();
        for n in 0..MAX_EVENTS {
            let mut id = [0; 32];
            id[..8].copy_from_slice(&(n as u64).to_le_bytes());
            cache.verified.insert(id, marker.clone());
        }
        let mut disputed = event;
        assert!(cache.observe_count_conflicts(std::slice::from_mut(&mut disputed), true));
        assert!(disputed.count_uncertain);
        assert_eq!(cache.verified.len(), MAX_EVENTS + 1);
        assert_eq!(cache.verified[&disputed.id].count_conflict, 2);
    }

    #[test]
    fn failed_load_retry_preserves_pending_conflicts_and_rejections() {
        let at = Local::now().timestamp_millis();
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [10; 32],
            original_id: [10; 32],
            session: "session".into(),
            turn: "turn".into(),
            model: "model-a".into(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: true,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        let proof = Attribution {
            key: RequestMatchKey {
                session: event.session.clone(),
                model: event.model.clone(),
                input: 100,
                output: 10,
                cached: 20,
            },
            at,
            turn: event.turn.clone(),
            provider: "supplier-a".into(),
            version: 2,
            binding_since: at - 1,
            rejected: false,
            count_conflict: 0,
            count_basis: 0,
            original_model: String::new(),
        };
        assert!(
            serde_json::to_value(&proof)
                .unwrap()
                .get("count_conflict")
                .is_none()
        );
        let mut cache = Cache::default();
        assert!(cache.observe_count_conflicts(&mut [event.clone()], true));
        cache.restore_after_failed_load(HashMap::from([(event.id, proof.clone())]));
        assert_eq!(cache.verified[&event.id].count_conflict, 2);
        assert_eq!(cache.verified[&event.id].version, 3);

        let original_conflict = cache.verified[&event.id].clone();
        let mut inherited_conflict = original_conflict.clone();
        inherited_conflict.count_conflict = 1;
        cache.verified.insert(event.id, inherited_conflict);
        cache.restore_after_failed_load(HashMap::from([(event.id, original_conflict)]));
        assert_eq!(cache.verified[&event.id].count_conflict, 2);

        let mut rejected = proof.clone();
        rejected.rejected = true;
        cache.verified.insert(event.id, rejected);
        cache.restore_after_failed_load(HashMap::from([(event.id, proof)]));
        assert!(cache.verified[&event.id].rejected);
    }

    #[test]
    fn conflicting_duplicate_cannot_restore_cached_native_attribution() {
        let at = Local::now().timestamp_millis();
        let key = RequestMatchKey {
            session: "session".into(),
            model: "model-a".into(),
            input: 100,
            output: 10,
            cached: 20,
        };
        let event = UsageEvent {
            native_response_id: None,
            terminal_response: None,
            id: [7; 32],
            original_id: [7; 32],
            session: key.session.clone(),
            turn: "turn".into(),
            model: key.model.clone(),
            timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            date: Local::now().date_naive(),
            total: Tokens::new(100, 20, 10),
            delta: Tokens::new(100, 20, 10),
            has_file_baseline: false,
            rollout_position: None,
            count_pending: false,
            last: None,
            count_uncertain: false,
            count_incomplete: false,
            provider: String::new(),
            provider_source: None,
            role: "main".into(),
            inherited: false,
            legacy_identity: None,
            context_conflicts: ContextConflicts::default(),
        };
        for conflicted in [false, true] {
            let mut cache = Cache::default();
            cache.verified.insert(
                event.id,
                Attribution {
                    key: key.clone(),
                    at,
                    turn: event.turn.clone(),
                    provider: "supplier-a".into(),
                    version: 2,
                    binding_since: at - 1,
                    rejected: false,
                    count_conflict: 0,
                    count_basis: 0,
                    original_model: String::new(),
                },
            );
            let mut candidate = event.clone();
            candidate.context_conflicts.provider = conflicted;
            let mut events = vec![candidate];
            let result = cache.apply(
                &mut events,
                &[Some((key.clone(), at))],
                &[],
                at - 1,
                &BTreeMap::new(),
                true,
                &HashSet::new(),
            );
            assert_eq!(
                events[0].provider,
                if conflicted { "" } else { "supplier-a" }
            );
            assert_eq!(result.0, usize::from(!conflicted));
        }
    }
}
