use super::*;
use sha2::{Digest, Sha256};

pub(super) fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub(super) fn file_id() -> String {
    format!("file_ni{}", uuid::Uuid::new_v4().simple())
}
pub(super) fn owned(file: &str) -> bool {
    file.strip_prefix("file_ni")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn library_id(file: &str) -> Option<String> {
    let suffix = file.strip_prefix("file_ni")?;
    (suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| format!("libfile_{suffix}"))
}

pub(super) fn owned_library(file: &str) -> bool {
    file.strip_prefix("libfile_").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(super) fn owned_library_favorite(favorite: &str) -> bool {
    favorite.strip_prefix("libfav_").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// 自己建的文件夹；资料库根目录不算。
pub(super) fn owned_library_directory(directory: &str) -> bool {
    directory.strip_prefix("libdir_local_").is_some_and(|suffix| {
        suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(super) fn to_internal_file(file: &str) -> Option<String> {
    let suffix = file.strip_prefix("libfile_")?;
    (suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| format!("file_ni{suffix}"))
}

fn last(body: &Value) -> Option<&Value> {
    body.get("messages")?
        .as_array()?
        .last()
        .filter(|v| v.pointer("/author/role").and_then(Value::as_str) == Some("user"))
}
fn operation(message: &Value) -> Option<&Value> {
    message.pointer("/metadata/dalle/from_client/operation")
}
fn from_images_app(message: &Value) -> bool {
    message
        .pointer("/metadata/message_submission_source")
        .and_then(Value::as_str)
        == Some("images_app")
}
fn hint(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v == "picture_v2"))
}
pub(super) fn explicit(body: &Value) -> bool {
    let Some(m) = last(body) else { return false };
    hint(&body["system_hints"])
        || hint(&m["metadata"]["system_hints"])
        || from_images_app(m)
        || operation(m)
            .and_then(|v| v["original_file_id"].as_str())
            .is_some_and(owned)
}

#[cfg(any(test, debug_assertions))]
pub(super) fn diagnostic_flags(body: &Value) -> Value {
    let message = last(body);
    let content_type = message
        .and_then(|m| m.pointer("/content/content_type"))
        .and_then(Value::as_str);
    json!({
        "action_next": body["action"] == "next",
        "last_message_is_user": message.is_some(),
        "top_level_picture_v2": hint(&body["system_hints"]),
        "message_picture_v2": message.is_some_and(|m| hint(&m["metadata"]["system_hints"])),
        "images_app": message.is_some_and(from_images_app),
        "owned_edit_operation": message
            .and_then(operation)
            .and_then(|v| v["original_file_id"].as_str())
            .is_some_and(owned),
        "content_type": match content_type {
            Some("text") => "text",
            Some("multimodal_text") => "multimodal_text",
            _ => "other",
        },
    })
}

pub(super) struct Job {
    pub key: String,
    pub conversation: String,
    pub message: String,
    pub prompt: String,
    pub images: Vec<String>,
    pub mask: Option<String>,
    pub summary: Value,
    pub fingerprint: String,
    pub temporary: bool,
}

impl Job {
    pub fn parse(body: &Value) -> Result<Self> {
        ensure!(explicit(body) && body["action"] == "next", "intent");
        let m = last(body).context("message")?;
        let meta = &m["metadata"];
        let mut hints = vec![];
        for list in [&body["system_hints"], &meta["system_hints"]] {
            if list.is_null() {
                continue;
            }
            for h in list.as_array().context("hints")? {
                ensure!(h == "picture_v2", "mixed hints");
                if hints.is_empty() {
                    hints.push("picture_v2");
                }
            }
        }
        if hints.is_empty() && from_images_app(m) {
            hints.push("picture_v2");
        }
        let message = m["id"].as_str().context("id")?.to_owned();
        let key = uuid::Uuid::parse_str(&message)?.to_string();
        let conversation = match &body["conversation_id"] {
            Value::Null => id(),
            Value::String(s) => uuid::Uuid::parse_str(s)?.to_string(),
            _ => anyhow::bail!("conversation"),
        };
        ensure!(
            matches!(
                m["content"]["content_type"].as_str(),
                Some("text" | "multimodal_text")
            ),
            "type"
        );
        let mut words = vec![];
        let mut images = vec![];
        for part in m["content"]["parts"].as_array().context("parts")? {
            if let Some(text) = part.as_str() {
                words.push(text);
                continue;
            }
            ensure!(
                part["content_type"] == "image_asset_pointer",
                "unsupported attachment"
            );
            let pointer = part["asset_pointer"].as_str().context("pointer")?;
            let file = pointer
                .strip_prefix("sediment://")
                .or_else(|| pointer.strip_prefix("file-service://"))
                .context("asset")?;
            ensure!(owned(file), "foreign image");
            if !images.iter().any(|f| f == file) {
                images.push(file.to_owned());
            }
        }
        let prompt = words.join("\n").trim().to_owned();
        ensure!(
            !prompt.is_empty() && prompt.chars().count() <= 32000,
            "prompt"
        );
        let mut mask = None;
        let mut kind = None;
        if let Some(op) = operation(m) {
            let orig = op["original_file_id"]
                .as_str()
                .filter(|f| owned(f))
                .context("unknown asset")?;
            images.retain(|f| f != orig);
            images.insert(0, orig.to_owned());
            kind = op["type"].as_str();
            match kind {
                Some("transformation") => ensure!(op["mask_file_id"].is_null(), "mask"),
                Some("inpainting") => {
                    mask = Some(
                        op["mask_file_id"]
                            .as_str()
                            .filter(|f| owned(f) && *f != orig)
                            .context("mask")?
                            .to_owned(),
                    )
                }
                _ => anyhow::bail!("edit"),
            }
        }
        if !meta["attachments"].is_null() {
            for a in meta["attachments"].as_array().context("attachments")? {
                let f = a["id"]
                    .as_str()
                    .or_else(|| a["file_id"].as_str())
                    .context("attachment")?;
                ensure!(
                    images.iter().any(|i| i == f) || mask.as_deref() == Some(f),
                    "unknown attachment"
                );
            }
        }
        ensure!(images.len() <= 8, "count");
        let cfg = meta
            .get("image_generation_settings")
            .or_else(|| body.get("image_generation_settings"));
        let mut settings = json!({});
        if let Some(cfg) = cfg.filter(|v| !v.is_null()) {
            ensure!(cfg.is_object(), "settings");
            for field in ["aspect_ratio", "image_count", "style_id"] {
                if let Some(value) = cfg.get(field).filter(|v| !v.is_null()) {
                    ensure!(
                        if field == "image_count" {
                            value.is_u64()
                        } else {
                            value.is_string()
                        },
                        "settings"
                    );
                    settings[field] = value.clone();
                }
            }
            if let Some(choice) = cfg.get("user_selection").filter(|v| !v.is_null()) {
                ensure!(choice.is_object(), "settings");
                for field in ["aspect_ratio", "image_count", "style_label"] {
                    if let Some(value) = choice.get(field).filter(|v| !v.is_null()) {
                        ensure!(
                            if field == "image_count" {
                                value.is_u64()
                            } else {
                                value.is_string()
                            },
                            "settings"
                        );
                        settings["user_selection"][field] = value.clone();
                    }
                }
            }
        }
        let summary = json!({"version":1,"path":"/backend-api/f/conversation","method":"POST","role":"user","action":"next",
            "systemHints":hints,"references":images.len(),"localSource":!images.is_empty(),"hasMask":mask.is_some(),
            "unsupportedAttachments":false,"editKind":kind,"settings":settings});
        let temporary = body["history_and_training_disabled"] == true;
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&json!([
                body["conversation_id"],
                prompt,
                images,
                mask,
                summary,
                temporary
            ]))?)
        );
        Ok(Self {
            key,
            conversation,
            message,
            prompt,
            images,
            mask,
            summary,
            fingerprint,
            temporary,
        })
    }

    pub fn fields(&self, plan: &Value) -> Result<Value> {
        let cfg = &self.summary["settings"];
        let chosen = &cfg["user_selection"];
        let count = chosen
            .get("image_count")
            .or_else(|| cfg.get("image_count"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        ensure!(
            (1..=4).contains(&count)
                && (count == 1 || chosen["image_count"] == count)
                && plan["n"] == count,
            "count"
        );
        let op = if self.images.is_empty() {
            "generations"
        } else {
            "edits"
        };
        let provider_id = plan["providerId"].as_str().context("provider")?;
        ensure!(
            !provider_id.is_empty()
                && provider_id.len() <= 128
                && provider_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                && provider_id != "."
                && provider_id != ".."
                && plan["operation"] == op
                && plan["maxAttempts"] == 1,
            "policy"
        );
        let mut prompt = self.prompt.clone();
        let style = chosen["style_label"].as_str().or_else(|| {
            let id = cfg["style_id"].as_str()?;
            styles().get(id).map(String::as_str)
        });
        if let Some(style) = style {
            ensure!(
                !style.is_empty() && style.len() <= 400 && !style.chars().any(char::is_control),
                "style"
            );
            prompt.push_str(&format!("\nStyle: {style}"));
        } else {
            ensure!(cfg["style_id"].is_null(), "unknown style");
        }
        let mut fields = json!({"prompt":prompt,"model":plan["model"],"n":count});
        let ratio = chosen["aspect_ratio"]
            .as_str()
            .or_else(|| cfg["aspect_ratio"].as_str())
            .unwrap_or("auto");
        ensure!(
            matches!(ratio, "auto" | "1:1" | "3:4" | "4:3" | "16:9" | "9:16"),
            "ratio"
        );
        if ratio != "auto" {
            fields["aspect_ratio"] = json!(ratio);
        }
        Ok(fields)
    }
}

fn styles() -> &'static std::collections::HashMap<String, String> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        let v: Value = serde_json::from_str(include_str!(
            "../recordings/GET_backend-api_images_styles.json"
        ))
        .unwrap_or_default();
        let mut map = std::collections::HashMap::new();
        for style in v["styles"].as_array().into_iter().flatten() {
            let Some(title) = style["title"].as_str() else {
                continue;
            };
            for item in
                std::iter::once(style).chain(style["variants"].as_array().into_iter().flatten())
            {
                for key in ["id", "asset_id"] {
                    if let Some(id) = item[key].as_str() {
                        map.insert(id.to_string(), title.to_string());
                    }
                }
            }
        }
        map
    })
}
