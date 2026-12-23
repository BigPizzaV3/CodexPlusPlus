// App 外壳交给各个 use-*.ts 的公共能力：设置状态、后端调用、提示与当前页面。
import type { Dispatch, SetStateAction } from "react";
import type { BackendSettings, NoticeAction, SettingsResult } from "./app-types";
import type { Route } from "./routes";

export type AppCore = {
  route: Route;
  /** 最近一次从后端读到的设置；没读到时是 null。 */
  settings: SettingsResult | null;
  setSettings: (next: SetStateAction<SettingsResult | null>) => void;
  /** 正在编辑、可能还没保存的设置。 */
  settingsForm: BackendSettings;
  setSettingsForm: Dispatch<SetStateAction<BackendSettings>>;
  /** 调用后端命令；保存设置时自动带上版本并处理冲突。 */
  call: <T>(command: string, args?: Record<string, unknown>) => Promise<T>;
  /** 执行一个任务，出错时弹出提示并返回 null。 */
  run: <T>(task: () => Promise<T>) => Promise<T | null>;
  showNotice: (title: string, message: string, status?: string, action?: NoticeAction) => void;
  showResultNotice: (title: string, result: { status: string; message: string }, options?: { silentSuccess?: boolean }) => void;
};
