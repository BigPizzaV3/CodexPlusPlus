/**
 * 后端在管理器表单之外单独改了 settings.json（Computer Use 开关、记下启动引导出现过等）时广播这个事件。
 * 主界面收到后重读设置、同步版本号，否则表单里的旧版本号会让之后的保存报「已被其他操作更新」。
 */
export const BACKEND_SETTINGS_CHANGED_EVENT = "codex-plus:backend-settings-changed";

export type BackendSettingsChangedDetail = {
  /** 为 true 时主界面整份替换 settingsForm，用于云同步拉取等全量写回场景。 */
  replace?: boolean;
  promptPresetsChanged?: boolean;
};

export function announceBackendSettingsChanged(detail?: BackendSettingsChangedDetail) {
  if (detail) {
    window.dispatchEvent(new CustomEvent<BackendSettingsChangedDetail>(BACKEND_SETTINGS_CHANGED_EVENT, { detail }));
  } else {
    window.dispatchEvent(new Event(BACKEND_SETTINGS_CHANGED_EVENT));
  }
}
