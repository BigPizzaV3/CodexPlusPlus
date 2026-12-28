//! 原生输入预测（实验）只投影开关和用于核对会话的供应商 ID。

use crate::settings::BackendSettings;
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeSettings {
    pub enhancements_enabled: bool,
    pub codex_app_native_predictions: bool,
    pub native_predictions_local_api_configured: bool,
    pub native_predictions_provider: Option<String>,
}

pub(crate) fn runtime_settings(
    settings: &BackendSettings,
    api: &crate::native_fast::LocalApiModes,
) -> RuntimeSettings {
    RuntimeSettings {
        enhancements_enabled: settings.enhancements_enabled,
        codex_app_native_predictions: settings.codex_app_native_predictions,
        native_predictions_local_api_configured: api.predictions_provider.is_some(),
        native_predictions_provider: api.predictions_provider.clone(),
    }
}

/// 任一原生模块补丁开启时才需要模块补丁通道。
pub(crate) fn native_modules_requested(settings: &BackendSettings) -> bool {
    settings.native_model_modules_requested()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn projection_contains_only_feature_flags_and_provider_id() {
        let mut settings = BackendSettings::default();
        assert!(!settings.codex_app_native_predictions);
        assert!(!settings.codex_app_prediction_manual);
        assert!(!settings.codex_app_prediction_cache);
        assert!(!native_modules_requested(&settings));
        settings.codex_app_native_predictions = true;
        assert!(native_modules_requested(&settings));
        settings.enhancements_enabled = false;
        assert!(!native_modules_requested(&settings));
        settings.enhancements_enabled = true;
        let api = crate::native_fast::LocalApiModes {
            fast: false,
            predictions_provider: Some("custom".into()),
        };
        assert_eq!(
            serde_json::to_value(runtime_settings(&settings, &api)).unwrap(),
            json!({
                "enhancementsEnabled": true,
                "codexAppNativePredictions": true,
                "nativePredictionsLocalApiConfigured": true,
                "nativePredictionsProvider": "custom",
            })
        );
        settings.codex_app_native_predictions = false;
        settings.codex_app_native_fast_unlock = true;
        assert!(native_modules_requested(&settings));
    }
}
