//! 本地账号的账号级设置（强调色 `chat_theme`、可用推理级别与持续模式
//! `model_picker_reasoning_effort_visibility`）。
//!
//! 登录 ChatGPT 账号时，部分设置跟着账号走：
//! 读 `settings/user` 里的 `settings.<feature>`，在设置里改时发
//! `PATCH /settings/account_user_setting?feature=<项>&value=<值>`，并核对应答里回写的值，
//! 对不上就报错并回弹原值。
//!
//! 录制里的 `chat_theme` 是录制那个账号自己的（`black`），原样回放会把强调色变成黑色、深色主题下成了白色。
//! 这里改成本机自己记：没改过时强调色是 `default`（和没登录时一样）、推理级别沿用录制基线，
//! 改了就存下来、在 `PATCH` 应答与后续 `GET /settings/user` 里原样回写。

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 没改过时的强调色：Codex 自己的默认值。
pub const DEFAULT_CHAT_THEME: &str = "default";

const FEATURE_CHAT_THEME: &str = "chat_theme";
const FEATURE_REASONING_EFFORT_VISIBILITY: &str = "model_picker_reasoning_effort_visibility";

/// Codex 桌面端支持的推理强度档位规范顺序（含「持续模式」对应的 `persistent`）。
const CANONICAL_REASONING_EFFORTS: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// 默认可见的推理强度档位（不含 `persistent`，与 `GET_backend-api_settings_user.json` 基线一致）。
const DEFAULT_ENABLED_REASONING_EFFORTS: &[&str] = &[
    "none",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
];

/// 本机保存的 `model_picker_reasoning_effort_visibility` 状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEffortVisibility {
    pub enabled: Vec<String>,
    pub source: String,
    pub uses_defaults: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort_visibility: Option<ReasoningEffortVisibility>,
}

/// 存在状态目录里的账号级设置。
pub struct AccountSettingsStore {
    path: PathBuf,
}

impl AccountSettingsStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn load(&self) -> Saved {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, saved: &Saved) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::settings::atomic_write(&self.path, serde_json::to_string_pretty(saved)?.as_bytes())
    }

    /// 当前强调色；没改过是 [`DEFAULT_CHAT_THEME`]。
    pub fn chat_theme(&self) -> String {
        self.load()
            .chat_theme
            .filter(|theme| valid_theme(theme))
            .unwrap_or_else(|| DEFAULT_CHAT_THEME.to_string())
    }

    pub fn set_chat_theme(&self, theme: &str) -> anyhow::Result<()> {
        let mut saved = self.load();
        saved.chat_theme = Some(theme.to_string());
        self.save(&saved)
    }

    /// 已保存的推理级别可见性；没改过返回 `None`（沿用录制基线）。
    pub fn reasoning_effort_visibility(&self) -> Option<ReasoningEffortVisibility> {
        let visibility = self.load().reasoning_effort_visibility?;
        let source = if valid_visibility_source(&visibility.source) {
            visibility.source
        } else if visibility.uses_defaults {
            "default".to_string()
        } else {
            "user".to_string()
        };
        Some(ReasoningEffortVisibility {
            enabled: normalize_enabled_efforts(visibility.enabled),
            source,
            uses_defaults: visibility.uses_defaults,
        })
    }

    pub fn set_reasoning_effort_visibility(
        &self,
        visibility: ReasoningEffortVisibility,
    ) -> anyhow::Result<()> {
        let mut saved = self.load();
        saved.reasoning_effort_visibility = Some(visibility);
        self.save(&saved)
    }
}

pub fn store() -> AccountSettingsStore {
    AccountSettingsStore::at(account_settings_path())
}

fn account_settings_path() -> PathBuf {
    crate::paths::default_app_state_dir().join("chatgpt-compat-account-settings.json")
}

/// 强调色名：小写字母、数字、`-` / `_`，不超过 32 个字符（Codex 的取值是 default、blue、purple 这类）。
fn valid_theme(theme: &str) -> bool {
    !theme.is_empty()
        && theme.len() <= 32
        && theme
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
}

fn valid_reasoning_effort(effort: &str) -> bool {
    CANONICAL_REASONING_EFFORTS.contains(&effort)
}

fn valid_visibility_source(source: &str) -> bool {
    matches!(source, "default" | "migrated" | "user")
}

fn normalize_enabled_efforts(efforts: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: HashSet<String> = efforts
        .into_iter()
        .filter(|effort| valid_reasoning_effort(effort))
        .collect();
    CANONICAL_REASONING_EFFORTS
        .iter()
        .filter(|effort| set.contains(**effort))
        .map(|effort| (*effort).to_string())
        .collect()
}

fn baseline_visibility(settings_user_body: &str) -> ReasoningEffortVisibility {
    let from_recording = serde_json::from_str::<Value>(settings_user_body)
        .ok()
        .and_then(|value| {
            let vis = value
                .get("settings")
                .and_then(|settings| settings.get(FEATURE_REASONING_EFFORT_VISIBILITY))?;
            let enabled = vis
                .get("enabled")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|effort| valid_reasoning_effort(effort))
                        .map(str::to_string)
                        .collect::<HashSet<_>>()
                })?;
            let source = vis
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| valid_visibility_source(s))
                .unwrap_or("migrated")
                .to_string();
            let uses_defaults = vis
                .get("uses_defaults")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(ReasoningEffortVisibility {
                enabled: normalize_enabled_efforts(enabled),
                source,
                uses_defaults,
            })
        });
    from_recording.unwrap_or_else(|| ReasoningEffortVisibility {
        enabled: DEFAULT_ENABLED_REASONING_EFFORTS
            .iter()
            .map(|effort| (*effort).to_string())
            .collect(),
        source: "default".to_string(),
        uses_defaults: true,
    })
}

fn baseline_enabled_efforts(settings_user_body: &str) -> HashSet<String> {
    baseline_visibility(settings_user_body)
        .enabled
        .into_iter()
        .collect()
}

/// 读取当前对虚拟账号实际生效的 `model_picker_reasoning_effort_visibility`（已保存优先，否则沿用录制基线）。
pub fn effective_reasoning_effort_visibility(
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> ReasoningEffortVisibility {
    store
        .reasoning_effort_visibility()
        .unwrap_or_else(|| baseline_visibility(settings_user_body))
}

fn apply_reasoning_effort_visibility_patch(
    patch_map: &serde_json::Map<String, Value>,
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> Option<ReasoningEffortVisibility> {
    if patch_map.is_empty() {
        return None;
    }
    for (effort, val) in patch_map {
        if !valid_reasoning_effort(effort) || !(val.is_boolean() || val.is_null()) {
            return None;
        }
    }

    let mut enabled: HashSet<String> = store
        .reasoning_effort_visibility()
        .map(|saved| saved.enabled.into_iter().collect())
        .unwrap_or_else(|| baseline_enabled_efforts(settings_user_body));

    for (effort, val) in patch_map {
        match val {
            Value::Bool(true) => {
                enabled.insert(effort.clone());
            }
            Value::Bool(false) => {
                enabled.remove(effort);
            }
            Value::Null => {
                if DEFAULT_ENABLED_REASONING_EFFORTS.contains(&effort.as_str()) {
                    enabled.insert(effort.clone());
                } else {
                    enabled.remove(effort);
                }
            }
            _ => return None,
        }
    }

    let reset_to_defaults = patch_map.values().all(Value::is_null);
    Some(ReasoningEffortVisibility {
        enabled: normalize_enabled_efforts(enabled),
        source: if reset_to_defaults {
            "default".to_string()
        } else {
            "user".to_string()
        },
        uses_defaults: reset_to_defaults,
    })
}

fn parse_reasoning_effort_visibility_patch(
    raw_value: &str,
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> Option<ReasoningEffortVisibility> {
    let Value::Object(patch_map) = serde_json::from_str::<Value>(raw_value).ok()? else {
        return None;
    };
    apply_reasoning_effort_visibility_patch(&patch_map, settings_user_body, store)
}

/// 按局部 patch 更新虚拟账号的 `model_picker_reasoning_effort_visibility` 并从磁盘回读，
/// 仅修改 patch 中出现的档位，不覆盖其他档位或强调色。
pub fn patch_reasoning_effort_visibility(
    patch_map: &serde_json::Map<String, Value>,
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> anyhow::Result<ReasoningEffortVisibility> {
    let next = apply_reasoning_effort_visibility_patch(patch_map, settings_user_body, store)
        .ok_or_else(|| anyhow::anyhow!("推理档位偏好参数不合法"))?;
    if next.enabled.is_empty() {
        anyhow::bail!("至少需要保留一个可用的推理强度档位");
    }
    store.set_reasoning_effort_visibility(next)?;
    Ok(effective_reasoning_effort_visibility(
        settings_user_body,
        store,
    ))
}

/// 将虚拟账号的 `model_picker_reasoning_effort_visibility` 恢复为默认基线（不含 `persistent`），不改动其他账号设置。
pub fn reset_reasoning_effort_visibility(
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> anyhow::Result<ReasoningEffortVisibility> {
    let next = ReasoningEffortVisibility {
        enabled: DEFAULT_ENABLED_REASONING_EFFORTS
            .iter()
            .map(|effort| (*effort).to_string())
            .collect(),
        source: "default".to_string(),
        uses_defaults: true,
    };
    store.set_reasoning_effort_visibility(next)?;
    Ok(effective_reasoning_effort_visibility(
        settings_user_body,
        store,
    ))
}

/// `settings/user` 应答：把 `settings.chat_theme` 换成本机记的强调色。
pub fn with_saved_theme(body: &str, theme: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    if let Some(settings) = value.get_mut("settings").and_then(Value::as_object_mut) {
        settings.insert(FEATURE_CHAT_THEME.to_string(), json!(theme));
    }
    serde_json::to_string(&value).unwrap_or_else(|_| body.to_string())
}

/// `settings/user` 应答：把已保存的本机账号设置覆写到 `settings` 对象里。
pub fn with_saved_settings(body: &str, store: &AccountSettingsStore) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    if let Some(settings) = value.get_mut("settings").and_then(Value::as_object_mut) {
        settings.insert(FEATURE_CHAT_THEME.to_string(), json!(store.chat_theme()));
        if let Some(visibility) = store.reasoning_effort_visibility() {
            settings.insert(
                FEATURE_REASONING_EFFORT_VISIBILITY.to_string(),
                json!(visibility),
            );
        }
    }
    serde_json::to_string(&value).unwrap_or_else(|_| body.to_string())
}

fn settings_object_reply(settings_user_body: &str, store: &AccountSettingsStore) -> String {
    let fallback = || {
        let mut object = serde_json::Map::new();
        object.insert(FEATURE_CHAT_THEME.to_string(), json!(store.chat_theme()));
        if let Some(visibility) = store.reasoning_effort_visibility() {
            object.insert(
                FEATURE_REASONING_EFFORT_VISIBILITY.to_string(),
                json!(visibility),
            );
        }
        Value::Object(object)
    };
    serde_json::from_str::<Value>(&with_saved_settings(settings_user_body, store))
        .ok()
        .and_then(|value| value.get("settings").cloned())
        .unwrap_or_else(fallback)
        .to_string()
}

/// 改账号级设置的请求（`/settings/account_user_setting?feature=…&value=…`）。
///
/// 识别强调色（`chat_theme`）与可用推理级别 / 持续模式（`model_picker_reasoning_effort_visibility`）：
/// 存下来，应答回写整份 `settings`（Codex 按设置对象的形状解析并核对对应字段）。
/// 别的设置项照旧回空对象，不记。值不合法时回 400，Codex 会回弹原值。
pub fn account_user_setting_reply(
    path: &str,
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> (u16, String) {
    let query = reqwest::Url::parse(&format!("https://localhost{path}"))
        .ok()
        .map(|url| {
            url.query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let get = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    match get("feature") {
        Some(FEATURE_CHAT_THEME) => {
            let Some(theme) = get("value").filter(|theme| valid_theme(theme)) else {
                return (400, r#"{"detail":"invalid chat_theme"}"#.to_string());
            };
            if store.set_chat_theme(theme).is_err() {
                return (500, r#"{"detail":"could not save chat_theme"}"#.to_string());
            }
            (200, settings_object_reply(settings_user_body, store))
        }
        Some(FEATURE_REASONING_EFFORT_VISIBILITY) => {
            let Some(visibility) = get("value").and_then(|raw| {
                parse_reasoning_effort_visibility_patch(raw, settings_user_body, store)
            }) else {
                return (
                    400,
                    r#"{"detail":"invalid model_picker_reasoning_effort_visibility"}"#.to_string(),
                );
            };
            if store.set_reasoning_effort_visibility(visibility).is_err() {
                return (
                    500,
                    r#"{"detail":"could not save model_picker_reasoning_effort_visibility"}"#
                        .to_string(),
                );
            }
            (200, settings_object_reply(settings_user_body, store))
        }
        _ => (200, "{}".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS_USER: &str = r#"{"user_id":"user-local","settings":{"chat_theme":"black","contrast_mode":"default","model_picker_reasoning_effort_visibility":{"enabled":["none","low","medium","high","xhigh","max","ultra"],"source":"migrated","uses_defaults":false}}}"#;

    #[test]
    fn settings_user_reports_default_until_changed_then_the_saved_theme() {
        let store = AccountSettingsStore::at(tempfile::tempdir().unwrap().keep().join("s.json"));
        assert_eq!(store.chat_theme(), "default");
        let body: Value =
            serde_json::from_str(&with_saved_theme(SETTINGS_USER, &store.chat_theme())).unwrap();
        assert_eq!(body["settings"]["chat_theme"], "default", "录制里的 black 不能原样回放");
        assert_eq!(body["settings"]["contrast_mode"], "default", "别的字段不动");

        let (status, reply) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=chat_theme&value=purple",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["chat_theme"], "purple", "Codex 核对回写的值");
        assert_eq!(reply["contrast_mode"], "default");
        assert_eq!(store.chat_theme(), "purple");
    }

    #[test]
    fn reasoning_effort_visibility_persists_persistent_toggle_and_reset_to_default() {
        let store = AccountSettingsStore::at(tempfile::tempdir().unwrap().keep().join("s.json"));
        // 先改一次强调色，确认两者共存且互不覆盖。
        let (status, _) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=chat_theme&value=blue",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);

        // 打开「持续模式」开关：客户端发送 percent-encoded 的 JSON 映射。
        let (status, reply) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22none%22%3Atrue%2C%22low%22%3Atrue%2C%22medium%22%3Atrue%2C%22high%22%3Atrue%2C%22xhigh%22%3Atrue%2C%22max%22%3Atrue%2C%22ultra%22%3Atrue%2C%22persistent%22%3Atrue%7D",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["chat_theme"], "blue", "应保留已保存的强调色");
        assert_eq!(
            reply["model_picker_reasoning_effort_visibility"],
            json!({
                "enabled": ["none", "low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
                "source": "user",
                "uses_defaults": false
            }),
            "Codex 26.1209 用 Zod 校验回写的 model_picker_reasoning_effort_visibility 字段"
        );

        // 在「可用推理级别」下拉中取消勾选 none 与 ultra，并保持 persistent 开启。
        let (status, reply) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22none%22%3Afalse%2C%22low%22%3Atrue%2C%22medium%22%3Atrue%2C%22high%22%3Atrue%2C%22xhigh%22%3Atrue%2C%22max%22%3Atrue%2C%22ultra%22%3Afalse%2C%22persistent%22%3Atrue%7D",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            reply["model_picker_reasoning_effort_visibility"],
            json!({
                "enabled": ["low", "medium", "high", "xhigh", "max", "persistent"],
                "source": "user",
                "uses_defaults": false
            })
        );

        // 点击「可用推理级别」下拉里的「默认」：客户端只对非 persistent 档位发 null。
        let (status, reply) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22none%22%3Anull%2C%22low%22%3Anull%2C%22medium%22%3Anull%2C%22high%22%3Anull%2C%22xhigh%22%3Anull%2C%22max%22%3Anull%2C%22ultra%22%3Anull%7D",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            reply["model_picker_reasoning_effort_visibility"],
            json!({
                "enabled": ["none", "low", "medium", "high", "xhigh", "max", "ultra", "persistent"],
                "source": "default",
                "uses_defaults": true
            }),
            "重置下拉默认值应恢复默认档位并标记 uses_defaults=true，同时保留未传的 persistent"
        );
    }

    #[test]
    fn rejects_invalid_reasoning_effort_visibility_payloads() {
        let store = AccountSettingsStore::at(tempfile::tempdir().unwrap().keep().join("s.json"));
        for bad_path in [
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility",
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=not-json",
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%5B%22high%22%5D",
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%7D",
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22unknown%22%3Atrue%7D",
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22high%22%3A%22yes%22%7D",
        ] {
            let (status, _) = account_user_setting_reply(bad_path, SETTINGS_USER, &store);
            assert_eq!(status, 400, "非法请求应回 400: {bad_path}");
        }
    }

    #[test]
    fn rejects_bad_values_and_ignores_other_features() {
        let store = AccountSettingsStore::at(tempfile::tempdir().unwrap().keep().join("s.json"));
        let (status, _) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=chat_theme&value=%3Cscript%3E",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 400);
        let (status, reply) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=other&value=x",
            SETTINGS_USER,
            &store,
        );
        assert_eq!((status, reply.as_str()), (200, "{}"));
        assert_eq!(store.chat_theme(), "default");
    }

    #[test]
    fn with_saved_settings_keeps_recorded_visibility_until_customized_and_reads_legacy_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        std::fs::write(&path, r#"{"chatTheme":"green"}"#).unwrap();
        let store = AccountSettingsStore::at(&path);
        assert_eq!(store.chat_theme(), "green");
        assert_eq!(store.reasoning_effort_visibility(), None);

        let body: Value = serde_json::from_str(&with_saved_settings(SETTINGS_USER, &store)).unwrap();
        assert_eq!(body["settings"]["chat_theme"], "green");
        assert_eq!(
            body["settings"]["model_picker_reasoning_effort_visibility"]["source"],
            "migrated"
        );
    }

    #[test]
    fn patch_and_reset_reasoning_effort_visibility_preserves_other_efforts_and_explicit_off() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountSettingsStore::at(dir.path().join("s.json"));
        store.set_chat_theme("purple").unwrap();

        // 初始未自定义时返回录制基线：不含 persistent。
        let initial = effective_reasoning_effort_visibility(SETTINGS_USER, &store);
        assert!(!initial.enabled.iter().any(|e| e == "persistent"));
        assert_eq!(initial.source, "migrated");

        // 先关闭 ultra，再单独开启 persistent：不得覆盖 ultra=false 或强调色。
        let mut off_ultra = serde_json::Map::new();
        off_ultra.insert("ultra".into(), Value::Bool(false));
        let after_ultra = patch_reasoning_effort_visibility(&off_ultra, SETTINGS_USER, &store).unwrap();
        assert!(!after_ultra.enabled.iter().any(|e| e == "ultra"));

        let mut on_persistent = serde_json::Map::new();
        on_persistent.insert("persistent".into(), Value::Bool(true));
        let after_on =
            patch_reasoning_effort_visibility(&on_persistent, SETTINGS_USER, &store).unwrap();
        assert!(after_on.enabled.iter().any(|e| e == "persistent"));
        assert!(!after_on.enabled.iter().any(|e| e == "ultra"));
        assert_eq!(after_on.source, "user");
        assert_eq!(store.chat_theme(), "purple");

        // 显式关闭 persistent 后持久化保留，不会被自动重新开启。
        let mut off_persistent = serde_json::Map::new();
        off_persistent.insert("persistent".into(), Value::Bool(false));
        let after_off =
            patch_reasoning_effort_visibility(&off_persistent, SETTINGS_USER, &store).unwrap();
        assert!(!after_off.enabled.iter().any(|e| e == "persistent"));
        assert_eq!(after_off.source, "user");
        assert_eq!(effective_reasoning_effort_visibility(SETTINGS_USER, &store), after_off);

        // 禁止清空全部档位。
        let mut clear_all = serde_json::Map::new();
        for effort in &after_off.enabled {
            clear_all.insert(effort.clone(), Value::Bool(false));
        }
        assert!(patch_reasoning_effort_visibility(&clear_all, SETTINGS_USER, &store).is_err());

        // 恢复默认：回到默认基线（不含 persistent），保留强调色。
        let reset = reset_reasoning_effort_visibility(SETTINGS_USER, &store).unwrap();
        assert!(!reset.enabled.iter().any(|e| e == "persistent"));
        assert!(reset.enabled.iter().any(|e| e == "ultra"));
        assert_eq!(reset.source, "default");
        assert!(reset.uses_defaults);
        assert_eq!(store.chat_theme(), "purple");
    }
}
