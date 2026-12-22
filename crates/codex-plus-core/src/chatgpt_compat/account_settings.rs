//! 本地账号的账号级设置（强调色 `chat_theme`、可用推理级别与持续模式
//! `model_picker_reasoning_effort_visibility`、原生自定义侧边栏 `sidebar_customization`）。
//!
//! 登录 ChatGPT 账号时，部分设置跟着账号走：
//! 读 `settings/user` 里的 `settings.<feature>`，在设置里改时发
//! `PATCH /settings/account_user_setting?feature=<项>&value=<值>`，并核对应答里回写的值，
//! 对不上就报错并回弹原值。
//!
//! 录制里的 `chat_theme` 是录制那个账号自己的（`black`），原样回放会把强调色变成黑色、深色主题下成了白色。
//! 这里改成本机自己记：没改过时强调色是 `default`（和没登录时一样）、推理级别沿用录制基线，
//! 改了就存下来、在 `PATCH` 应答与后续 `GET /settings/user` 里原样回写。

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// 没改过时的强调色：Codex 自己的默认值。
pub const DEFAULT_CHAT_THEME: &str = "default";

const FEATURE_CHAT_THEME: &str = "chat_theme";
const FEATURE_REASONING_EFFORT_VISIBILITY: &str = "model_picker_reasoning_effort_visibility";
const FEATURE_SIDEBAR_CUSTOMIZATION: &str = "sidebar_customization";

/// Codex 桌面端 `sidebar_customization` Zod 校验边界。
const MAX_SIDEBAR_ITEM_ID_UTF16: usize = 512;
const MAX_SIDEBAR_ENTRIES: usize = 256;
const MAX_SIDEBAR_PINNED_ITEMS: usize = 8;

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

/// 纯 API 解锁更多入口时无法使用、用户未自定义侧栏时默认不固定的内置项（用户仍可手动打开或固定）。
const DEFAULT_UNPINNED_SIDEBAR_ITEMS: &[&str] = &["builtin:health", "builtin:maps"];

/// 本机保存的 `model_picker_reasoning_effort_visibility` 状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningEffortVisibility {
    pub enabled: Vec<String>,
    pub source: String,
    pub uses_defaults: bool,
}

/// 本机保存的 `sidebar_customization` 状态（与 Codex 桌面端 Zod 结构一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SidebarCustomization {
    pub pin_overrides: BTreeMap<String, bool>,
    pub order: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort_visibility: Option<ReasoningEffortVisibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sidebar_customization: Option<SidebarCustomization>,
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

    /// 读出来改一项再整份写回。各设置同存一个文件，请求又是并发处理的，不排队会用旧内容盖掉别的设置。
    fn update(&self, change: impl FnOnce(&mut Saved)) -> anyhow::Result<()> {
        self.try_update::<(), anyhow::Error>(|saved| {
            change(saved);
            Ok(())
        })
    }

    /// 在同一把写锁内完成「读取 → 校验/合并 → 落盘」，避免局部 PATCH 并发丢更新。
    fn try_update<T, E>(&self, change: impl FnOnce(&mut Saved) -> Result<T, E>) -> Result<T, E>
    where
        E: From<anyhow::Error>,
    {
        static WRITE: Mutex<()> = Mutex::new(());
        let _guard = WRITE.lock().unwrap_or_else(|error| error.into_inner());
        let mut saved = self.load();
        let output = change(&mut saved)?;
        self.save(&saved)?;
        Ok(output)
    }

    /// 当前强调色；没改过是 [`DEFAULT_CHAT_THEME`]。
    pub fn chat_theme(&self) -> String {
        self.load()
            .chat_theme
            .filter(|theme| valid_theme(theme))
            .unwrap_or_else(|| DEFAULT_CHAT_THEME.to_string())
    }

    pub fn set_chat_theme(&self, theme: &str) -> anyhow::Result<()> {
        self.update(|saved| saved.chat_theme = Some(theme.to_string()))
    }

    /// 已保存的推理级别可见性；没改过返回 `None`（沿用录制基线）。
    pub fn reasoning_effort_visibility(&self) -> Option<ReasoningEffortVisibility> {
        normalize_saved_visibility(self.load().reasoning_effort_visibility?)
    }

    pub fn set_reasoning_effort_visibility(
        &self,
        visibility: ReasoningEffortVisibility,
    ) -> anyhow::Result<()> {
        self.update(|saved| saved.reasoning_effort_visibility = Some(visibility))
    }

    /// 已保存的原生侧边栏自定义配置；没改过或磁盘值不合法时返回 `None`（沿用录制基线）。
    pub fn sidebar_customization(&self) -> Option<SidebarCustomization> {
        self.load()
            .sidebar_customization
            .filter(valid_sidebar_customization)
    }

    pub fn set_sidebar_customization(
        &self,
        customization: SidebarCustomization,
    ) -> anyhow::Result<()> {
        self.update(|saved| saved.sidebar_customization = Some(customization))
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

/// 侧边栏项标识：匹配 Codex 桌面端 `/^(builtin|mcp):.+/` 且 UTF-16 长度不超过 512。
fn valid_sidebar_item_id(id: &str) -> bool {
    let rest = id
        .strip_prefix("builtin:")
        .or_else(|| id.strip_prefix("mcp:"));
    let Some(rest) = rest else {
        return false;
    };
    !rest.is_empty()
        && id.encode_utf16().count() <= MAX_SIDEBAR_ITEM_ID_UTF16
        && !id.contains('\n')
        && !id.contains('\r')
        && !id.contains('\u{2028}')
        && !id.contains('\u{2029}')
}

fn valid_sidebar_customization(customization: &SidebarCustomization) -> bool {
    if customization.pin_overrides.len() > MAX_SIDEBAR_ENTRIES
        || customization.order.len() > MAX_SIDEBAR_ENTRIES
    {
        return false;
    }
    let pinned_count = customization
        .pin_overrides
        .values()
        .filter(|pinned| **pinned)
        .count();
    if pinned_count > MAX_SIDEBAR_PINNED_ITEMS {
        return false;
    }
    customization
        .pin_overrides
        .keys()
        .all(|id| valid_sidebar_item_id(id))
        && customization
            .order
            .iter()
            .all(|id| valid_sidebar_item_id(id))
}

fn parse_sidebar_customization(raw_value: &str) -> Option<SidebarCustomization> {
    let Value::Object(map) = serde_json::from_str::<Value>(raw_value).ok()? else {
        return None;
    };
    let Value::Object(pin_overrides_obj) = map.get("pinOverrides")? else {
        return None;
    };
    let Value::Array(order_arr) = map.get("order")? else {
        return None;
    };
    let mut pin_overrides = BTreeMap::new();
    for (key, value) in pin_overrides_obj {
        let pinned = value.as_bool()?;
        pin_overrides.insert(key.clone(), pinned);
    }
    let mut order = Vec::with_capacity(order_arr.len());
    for item in order_arr {
        let id = item.as_str()?;
        order.push(id.to_string());
    }
    let customization = SidebarCustomization {
        pin_overrides,
        order,
    };
    valid_sidebar_customization(&customization).then_some(customization)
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

fn normalize_saved_visibility(
    visibility: ReasoningEffortVisibility,
) -> Option<ReasoningEffortVisibility> {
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

fn validate_reasoning_effort_visibility_patch(
    patch_map: &serde_json::Map<String, Value>,
) -> bool {
    !patch_map.is_empty()
        && patch_map
            .iter()
            .all(|(effort, val)| valid_reasoning_effort(effort) && (val.is_boolean() || val.is_null()))
}

fn merge_reasoning_effort_visibility_patch(
    current: Option<ReasoningEffortVisibility>,
    patch_map: &serde_json::Map<String, Value>,
    settings_user_body: &str,
) -> Option<ReasoningEffortVisibility> {
    if !validate_reasoning_effort_visibility_patch(patch_map) {
        return None;
    }

    let mut enabled: HashSet<String> = current
        .and_then(normalize_saved_visibility)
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

enum PatchVisibilityError {
    Invalid,
    SaveFailed,
}

impl From<anyhow::Error> for PatchVisibilityError {
    fn from(_: anyhow::Error) -> Self {
        Self::SaveFailed
    }
}

/// 按局部 patch 更新虚拟账号的 `model_picker_reasoning_effort_visibility` 并从磁盘回读，
/// 仅修改 patch 中出现的档位，不覆盖其他档位或强调色；读、合并、写在同一把锁内完成。
pub fn patch_reasoning_effort_visibility(
    patch_map: &serde_json::Map<String, Value>,
    settings_user_body: &str,
    store: &AccountSettingsStore,
) -> anyhow::Result<ReasoningEffortVisibility> {
    if !validate_reasoning_effort_visibility_patch(patch_map) {
        anyhow::bail!("推理档位偏好参数不合法");
    }
    store.try_update(|saved| {
        let next = merge_reasoning_effort_visibility_patch(
            saved.reasoning_effort_visibility.clone(),
            patch_map,
            settings_user_body,
        )
        .ok_or_else(|| anyhow::anyhow!("推理档位偏好参数不合法"))?;
        if next.enabled.is_empty() {
            anyhow::bail!("至少需要保留一个可用的推理强度档位");
        }
        saved.reasoning_effort_visibility = Some(next.clone());
        Ok(next)
    })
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
        if let Some(sidebar) = store.sidebar_customization() {
            settings.insert(FEATURE_SIDEBAR_CUSTOMIZATION.to_string(), json!(sidebar));
        } else if let Some(pin_overrides) = settings
            .get_mut(FEATURE_SIDEBAR_CUSTOMIZATION)
            .and_then(|sidebar| sidebar.get_mut("pinOverrides"))
            .and_then(Value::as_object_mut)
        {
            for item in DEFAULT_UNPINNED_SIDEBAR_ITEMS {
                pin_overrides.insert((*item).to_string(), json!(false));
            }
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
        if let Some(sidebar) = store.sidebar_customization() {
            object.insert(FEATURE_SIDEBAR_CUSTOMIZATION.to_string(), json!(sidebar));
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
/// 识别强调色（`chat_theme`）、可用推理级别 / 持续模式（`model_picker_reasoning_effort_visibility`）
/// 与原生自定义侧边栏（`sidebar_customization`）：
/// 存下来，应答回写整份 `settings`（Codex 按设置对象的形状解析并核对对应字段，或立即重拉 `settings/user`）。
/// 别的设置项照旧回空对象，不记。值不合法时回 400/422，Codex 会回弹原值。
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
            let Some(Value::Object(patch_map)) = get("value")
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            else {
                return (
                    400,
                    r#"{"detail":"invalid model_picker_reasoning_effort_visibility"}"#.to_string(),
                );
            };
            if !validate_reasoning_effort_visibility_patch(&patch_map) {
                return (
                    400,
                    r#"{"detail":"invalid model_picker_reasoning_effort_visibility"}"#.to_string(),
                );
            }
            match store.try_update(|saved| {
                let next = merge_reasoning_effort_visibility_patch(
                    saved.reasoning_effort_visibility.clone(),
                    &patch_map,
                    settings_user_body,
                )
                .ok_or(PatchVisibilityError::Invalid)?;
                saved.reasoning_effort_visibility = Some(next);
                Ok(())
            }) {
                Ok(()) => (200, settings_object_reply(settings_user_body, store)),
                Err(PatchVisibilityError::Invalid) => (
                    400,
                    r#"{"detail":"invalid model_picker_reasoning_effort_visibility"}"#.to_string(),
                ),
                Err(PatchVisibilityError::SaveFailed) => (
                    500,
                    r#"{"detail":"could not save model_picker_reasoning_effort_visibility"}"#
                        .to_string(),
                ),
            }
        }
        Some(FEATURE_SIDEBAR_CUSTOMIZATION) => {
            let Some(customization) = get("value").and_then(parse_sidebar_customization) else {
                return (
                    422,
                    r#"{"detail":"invalid sidebar_customization"}"#.to_string(),
                );
            };
            if store.set_sidebar_customization(customization).is_err() {
                return (
                    500,
                    r#"{"detail":"could not save sidebar_customization"}"#.to_string(),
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

    const SETTINGS_USER: &str = r#"{"user_id":"user-local","settings":{"chat_theme":"black","contrast_mode":"default","model_picker_reasoning_effort_visibility":{"enabled":["none","low","medium","high","xhigh","max","ultra"],"source":"migrated","uses_defaults":false},"sidebar_customization":{"pinOverrides":{"builtin:projects":true,"builtin:health":true,"builtin:maps":true},"order":["builtin:pull-requests","builtin:projects","builtin:health","builtin:maps"]}}}"#;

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

    #[test]
    fn concurrent_changes_to_different_settings_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..200 {
            let store = AccountSettingsStore::at(dir.path().join(format!("{round}.json")));
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    store.set_chat_theme("purple").unwrap();
                });
                scope.spawn(|| {
                    start.wait();
                    store
                        .set_sidebar_customization(SidebarCustomization {
                            pin_overrides: BTreeMap::new(),
                            order: vec!["builtin:projects".to_string()],
                        })
                        .unwrap();
                });
            });
            assert_eq!(store.chat_theme(), "purple", "第 {round} 次丢了强调色");
            assert!(store.sidebar_customization().is_some(), "第 {round} 次丢了侧边栏设置");
        }
    }

    fn sidebar_setting_path(raw: Option<&str>) -> String {
        let mut params = vec![("feature", "sidebar_customization".to_string())];
        if let Some(value) = raw {
            params.push(("value", value.to_string()));
        }
        let url = reqwest::Url::parse_with_params(
            "https://localhost/backend-api/settings/account_user_setting",
            &params,
        )
        .unwrap();
        format!("{}?{}", url.path(), url.query().unwrap_or_default())
    }

    #[test]
    fn sidebar_customization_persists_toggles_order_reset_and_coexists_with_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountSettingsStore::at(dir.path().join("s.json"));

        // 未修改过时沿用录制基线。
        let initial: Value = serde_json::from_str(&with_saved_settings(SETTINGS_USER, &store)).unwrap();
        assert_eq!(
            initial["settings"]["sidebar_customization"]["pinOverrides"]["builtin:projects"],
            json!(true)
        );

        // 先保存强调色与推理档位偏好，验证三者共存不互相覆盖。
        let (status, _) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=chat_theme&value=purple",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let (status, _) = account_user_setting_reply(
            "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22persistent%22%3Atrue%7D",
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);

        // 取消勾选 builtin:health / builtin:maps，勾选 builtin:images 与 mcp:demo，并调整顺序。
        let updated = json!({
            "pinOverrides": {
                "builtin:health": false,
                "builtin:images": true,
                "builtin:maps": false,
                "builtin:projects": true,
                "mcp:demo": true
            },
            "order": [
                "builtin:images",
                "builtin:projects",
                "mcp:demo"
            ]
        });
        let updated_raw = updated.to_string();
        let (status, reply) = account_user_setting_reply(
            &sidebar_setting_path(Some(&updated_raw)),
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["chat_theme"], "purple");
        assert!(
            reply["model_picker_reasoning_effort_visibility"]["enabled"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "persistent")
        );
        assert_eq!(reply["sidebar_customization"], updated);

        let reloaded: Value =
            serde_json::from_str(&with_saved_settings(SETTINGS_USER, &store)).unwrap();
        assert_eq!(reloaded["settings"]["sidebar_customization"], updated);

        // 允许最多 8 个 true 同时附带多个 false。
        let eight_pinned = json!({
            "pinOverrides": {
                "builtin:a": true,
                "builtin:b": true,
                "builtin:c": true,
                "builtin:d": true,
                "builtin:e": true,
                "builtin:f": true,
                "builtin:g": true,
                "builtin:h": true,
                "builtin:i": false,
                "mcp:j": false
            },
            "order": ["builtin:a", "builtin:b"]
        });
        let eight_raw = eight_pinned.to_string();
        let (status, reply) = account_user_setting_reply(
            &sidebar_setting_path(Some(&eight_raw)),
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["sidebar_customization"], eight_pinned);

        // 重置为清空覆盖与默认顺序。
        let reset = json!({
            "pinOverrides": {},
            "order": []
        });
        let reset_raw = reset.to_string();
        let (status, reply) = account_user_setting_reply(
            &sidebar_setting_path(Some(&reset_raw)),
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["sidebar_customization"], reset);
        let after_reset: Value =
            serde_json::from_str(&with_saved_settings(SETTINGS_USER, &store)).unwrap();
        assert_eq!(after_reset["settings"]["sidebar_customization"], reset);
    }

    #[test]
    fn rejects_invalid_sidebar_customization_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountSettingsStore::at(dir.path().join("s.json"));

        let nine_pinned = json!({
            "pinOverrides": {
                "builtin:1": true,
                "builtin:2": true,
                "builtin:3": true,
                "builtin:4": true,
                "builtin:5": true,
                "builtin:6": true,
                "builtin:7": true,
                "builtin:8": true,
                "builtin:9": true
            },
            "order": []
        });
        let overlong_id = format!("builtin:{}", "a".repeat(505));
        let too_long_payload = json!({
            "pinOverrides": { overlong_id: true },
            "order": []
        });
        let too_many_order = json!({
            "pinOverrides": {},
            "order": (0..257).map(|i| format!("builtin:item-{i}")).collect::<Vec<_>>()
        });
        let newline_id = json!({
            "pinOverrides": { "builtin:bad\nid": true },
            "order": []
        });

        let bad_values = vec![
            None,
            Some("not-json".to_string()),
            Some("[]".to_string()),
            Some("{}".to_string()),
            Some(r#"{"pinOverrides":{}}"#.to_string()),
            Some(r#"{"order":[]}"#.to_string()),
            Some(r#"{"pinOverrides":{"projects":true},"order":[]}"#.to_string()),
            Some(r#"{"pinOverrides":{"builtin:":true},"order":[]}"#.to_string()),
            Some(r#"{"pinOverrides":{"mcp:":true},"order":[]}"#.to_string()),
            Some(r#"{"pinOverrides":{"builtin:projects":"yes"},"order":[]}"#.to_string()),
            Some(r#"{"pinOverrides":{},"order":["invalid-id"]}"#.to_string()),
            Some(r#"{"pinOverrides":{},"order":[123]}"#.to_string()),
            Some(nine_pinned.to_string()),
            Some(too_long_payload.to_string()),
            Some(too_many_order.to_string()),
            Some(newline_id.to_string()),
        ];

        for bad in bad_values {
            let path = sidebar_setting_path(bad.as_deref());
            let (status, _) = account_user_setting_reply(&path, SETTINGS_USER, &store);
            assert_eq!(status, 422, "非法 sidebar_customization 应回 422: {path}");
        }
    }

    #[test]
    fn default_sidebar_unpins_health_and_maps_while_keeping_user_saved_pins() {
        let dir = tempfile::tempdir().unwrap();
        let store = AccountSettingsStore::at(dir.path().join("s.json"));

        // 未自定义侧栏时：回放把健康与地图设为不固定，其它默认项保留。
        for baseline in [SETTINGS_USER, super::super::settings_user_baseline_body()] {
            let initial: Value = serde_json::from_str(&with_saved_settings(baseline, &store)).unwrap();
            let pins = &initial["settings"]["sidebar_customization"]["pinOverrides"];
            assert_eq!(pins["builtin:projects"], json!(true));
            assert_eq!(pins["builtin:health"], json!(false), "未自定义时健康应默认不固定");
            assert_eq!(pins["builtin:maps"], json!(false), "未自定义时地图应默认不固定");
        }

        // 用户主动保存过侧栏设置（含固定健康/地图）时，原样返回。
        let user_saved = json!({
            "pinOverrides": {
                "builtin:health": true,
                "builtin:maps": true,
                "builtin:projects": true
            },
            "order": ["builtin:health", "builtin:maps", "builtin:projects"]
        });
        let (status, _) = account_user_setting_reply(
            &sidebar_setting_path(Some(&user_saved.to_string())),
            SETTINGS_USER,
            &store,
        );
        assert_eq!(status, 200);
        let reloaded: Value = serde_json::from_str(&with_saved_settings(SETTINGS_USER, &store)).unwrap();
        assert_eq!(reloaded["settings"]["sidebar_customization"], user_saved);
    }

    #[test]
    fn concurrent_reasoning_effort_visibility_patches_do_not_lose_updates() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..200 {
            let store = AccountSettingsStore::at(dir.path().join(format!("effort-{round}.json")));
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    let mut patch = serde_json::Map::new();
                    patch.insert("ultra".into(), Value::Bool(false));
                    patch_reasoning_effort_visibility(&patch, SETTINGS_USER, &store).unwrap();
                });
                scope.spawn(|| {
                    start.wait();
                    let (status, _) = account_user_setting_reply(
                        "/backend-api/settings/account_user_setting?feature=model_picker_reasoning_effort_visibility&value=%7B%22persistent%22%3Atrue%7D",
                        SETTINGS_USER,
                        &store,
                    );
                    assert_eq!(status, 200);
                });
            });
            let effective = effective_reasoning_effort_visibility(SETTINGS_USER, &store);
            assert!(
                !effective.enabled.iter().any(|item| item == "ultra"),
                "第 {round} 轮并发丢了 ultra=false：{:?}",
                effective.enabled
            );
            assert!(
                effective.enabled.iter().any(|item| item == "persistent"),
                "第 {round} 轮并发丢了 persistent=true：{:?}",
                effective.enabled
            );
        }
    }
}
