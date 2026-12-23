import { useRef, useState } from "react";
import {
  type MultiLaunchInstance,
  multiLaunchInstanceFailure,
  multiLaunchInstanceIsMain,
  multiLaunchInstanceLabel as formatMultiLaunchInstanceLabel,
  multiLaunchInstanceRunning,
  multiLaunchInstanceVisible,
  restoreWindowRequest,
} from "./multi-launch-model";
import type { CommandResult, MultiLaunchInstancesResult, RelayProfile } from "./app-types";
import {
  MULTI_LAUNCH_POLL_INTERVAL_MS,
  MULTI_LAUNCH_POLL_TIMEOUT_MS,
  type MultiLaunchResult,
} from "./app-support";
import { t, tf } from "@/i18n";
import { keepIfSame, usePolling } from "./use-polling";
import { isSuccessStatus } from "./app-shared";
import { appConfirm } from "./app-dialog";
import type { AppCore } from "./app-core";

export type MultiLaunchDeps = Pick<AppCore, "run" | "call" | "showNotice" | "route">;

/** 多开实例：启动、列表刷新、重启与停止。 */
export function useMultiLaunch({ run, call, showNotice, route }: MultiLaunchDeps) {
  const [multiLaunchPending, setMultiLaunchPending] = useState<string | null>(null);
  const [multiLaunchInstances, setMultiLaunchInstances] = useState<MultiLaunchInstance[]>([]);
  const [multiLaunchInstancesLoading, setMultiLaunchInstancesLoading] = useState(false);
  const [multiLaunchActionPending, setMultiLaunchActionPending] = useState<string | null>(null);
  const multiLaunchInstancesRequestRef = useRef(false);

  const launchMultiInstance = async (profile: RelayProfile) => {
    if (multiLaunchPending) return;
    setMultiLaunchPending(profile.id);
    try {
      const result = await run(() => call<MultiLaunchResult>("launch_codex_multi_instance", {
        request: { profileId: profile.id },
      }));
      if (!result) return;
      if (result.alreadyRunning) {
        showNotice(t("Codex多开"), result.message, result.status);
        await refreshMultiLaunchInstances(true);
        return;
      }
      // 父进程只知道「worker 已拉起」，真正起来没有要等它就绪（最长 90 秒），
      // 所以这里不直接报成功，改为轮询到有结论再给提示。
      await refreshMultiLaunchInstances(true);
      const outcome = await pollMultiLaunchOutcome(profile.id);
      if (outcome === "ready") {
        showNotice(t("Codex多开"), t("Codex 多开实例已就绪。"), "ok");
      } else if (outcome === "failed") {
        showNotice(t("Codex多开"), t("Codex 实例启动失败，请查看实例列表中的原因。"), "failed");
      } else {
        showNotice(t("Codex多开"), result.message, result.status);
      }
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchPending(null);
    }
  };

  /**
   * 等待某个多开实例给出结论（就绪 / 失败），最长约 2 分钟。
   *
   * worker 是独立进程且 stdout 被丢弃，父进程只能靠 `launch-result.json` 判断成败；
   * 没有这个轮询的话，Windows 上「点了没窗口」会一直没有任何反馈。
   */
  const pollMultiLaunchOutcome = async (instanceId: string): Promise<"ready" | "failed" | "pending"> => {
    const deadline = Date.now() + MULTI_LAUNCH_POLL_TIMEOUT_MS;
    while (Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, MULTI_LAUNCH_POLL_INTERVAL_MS));
      const result = await refreshMultiLaunchInstances(true);
      const instance = result?.instances?.find((item) => item.instanceId === instanceId);
      if (!instance) continue;
      if (multiLaunchInstanceRunning(instance)) return "ready";
      if (multiLaunchInstanceFailure(instance)) return "failed";
    }
    return "pending";
  };

  const refreshMultiLaunchInstances = async (silent = true) => {
    if (multiLaunchInstancesRequestRef.current) return null;
    multiLaunchInstancesRequestRef.current = true;
    if (!silent) setMultiLaunchInstancesLoading(true);
    try {
      const result = await run(() => call<MultiLaunchInstancesResult>("list_codex_multi_instances"));
      if (result) {
        // 失败实例必须留在列表里：多开在 Windows 上起不来时，
        // 界面要给出「启动失败 + 原因」，只留运行中的会让它彻底消失。
        const instances = Array.isArray(result.instances)
          ? result.instances.filter(multiLaunchInstanceVisible)
          : [];
        // 每 3 秒轮询一次：列表没变时沿用旧数组，免得整个 App 重渲染。
        setMultiLaunchInstances((previous) => keepIfSame(previous, instances));
        if (!silent && !isSuccessStatus(result.status)) showNotice(t("当前运行实例"), result.message, result.status);
      }
      return result;
    } finally {
      multiLaunchInstancesRequestRef.current = false;
      if (!silent) setMultiLaunchInstancesLoading(false);
    }
  };

  const restoreMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    const request = restoreWindowRequest(instance);
    if (!request || multiLaunchActionPending) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<MultiLaunchResult>("restore_codex_multi_instance", { request }));
      if (result && !isSuccessStatus(result.status)) {
        showNotice(t("恢复窗口"), t(result.message), result.status);
        await refreshMultiLaunchInstances(true);
      }
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  const restartMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    // #3025: the main process is not a multi-instance. The backend rejects instanceId "main".
    if (multiLaunchInstanceIsMain(instance)) {
      showNotice(t("重启 Codex 实例"), t("主 Codex 请使用顶部的「重启 Codex」。"), "failed");
      return;
    }
    if (multiLaunchActionPending) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<MultiLaunchResult>("restart_codex_multi_instance", {
        request: { instanceId: instance.instanceId },
      }));
      if (result) showNotice(t("重启 Codex 实例"), result.message, result.status);
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  const stopMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    if (multiLaunchInstanceIsMain(instance)) {
      showNotice(t("结束 Codex 实例"), t("主 Codex 请使用侧栏的「停止 Codex」。"), "failed");
      return;
    }
    if (multiLaunchActionPending) return;
    const name = formatMultiLaunchInstanceLabel(instance, { main: t("主 Codex"), fallback: t("Codex 实例") });
    if (!(await appConfirm(tf("确定结束“{0}”吗？", [name]), { title: t("结束实例"), confirmText: t("结束"), danger: true }))) return;
    setMultiLaunchActionPending(instance.instanceId);
    try {
      const result = await run(() => call<CommandResult<{ instanceId?: string }>>("stop_codex_multi_instance", {
        request: { instanceId: instance.instanceId },
      }));
      if (result) showNotice(t("结束 Codex 实例"), result.message, result.status);
      await refreshMultiLaunchInstances(true);
    } finally {
      setMultiLaunchActionPending(null);
    }
  };
  usePolling(() => refreshMultiLaunchInstances(true), 3_000, { enabled: route === "multiLaunch" });

  return {
    refreshMultiLaunchInstances,
    launchMultiInstance,
    restoreMultiLaunchInstance,
    restartMultiLaunchInstance,
    stopMultiLaunchInstance,
    multiLaunchPending,
    multiLaunchInstances,
    multiLaunchInstancesLoading,
    multiLaunchActionPending,
  };
}
