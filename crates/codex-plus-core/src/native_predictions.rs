//! 原生输入预测（实验）的运行时投影；只输出布尔值，不把供应商地址或凭据送入补丁。

use crate::settings::BackendSettings;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeSettings {
    pub enhancements_enabled: bool,
    pub codex_app_native_predictions: bool,
    /// 自定义 Responses API，包括有独立认证的混合登录配置。
    pub native_predictions_local_api_configured: bool,
}

pub(crate) fn runtime_settings(settings: &BackendSettings) -> RuntimeSettings {
    runtime_settings_with_local_api(
        settings,
        crate::native_fast::local_api_modes(&crate::codex_home::default_codex_home_dir())
            .predictions,
    )
}

pub(crate) fn runtime_settings_with_local_api(
    settings: &BackendSettings,
    local_api_configured: bool,
) -> RuntimeSettings {
    RuntimeSettings {
        enhancements_enabled: settings.enhancements_enabled,
        codex_app_native_predictions: settings.codex_app_native_predictions,
        native_predictions_local_api_configured: local_api_configured,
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
    fn projection_contains_only_feature_flags() {
        let mut settings = BackendSettings::default();
        assert!(!settings.codex_app_native_predictions);
        assert!(!native_modules_requested(&settings));
        settings.codex_app_native_predictions = true;
        assert!(native_modules_requested(&settings));
        settings.enhancements_enabled = false;
        assert!(!native_modules_requested(&settings));
        settings.enhancements_enabled = true;
        assert_eq!(
            serde_json::to_value(runtime_settings_with_local_api(&settings, true)).unwrap(),
            json!({
                "enhancementsEnabled": true,
                "codexAppNativePredictions": true,
                "nativePredictionsLocalApiConfigured": true,
            })
        );
        settings.codex_app_native_predictions = false;
        settings.codex_app_native_fast_unlock = true;
        assert!(native_modules_requested(&settings));
    }
}
