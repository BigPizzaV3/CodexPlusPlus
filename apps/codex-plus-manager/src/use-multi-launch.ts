import { useRef, useState } from "react";
import {
  type MultiLaunchInstance,
  multiLaunchInstanceIsMain,
  multiLaunchInstanceLabel as formatMultiLaunchInstanceLabel,
  multiLaunchInstanceRequest,
  multiLaunchInstanceVisible,
  multiLaunchOutcome,
  restoreWindowRequest,
} from "./multi-launch-model";
import type { Actions, CommandResult, MultiLaunchInstancesResult, RelayProfile } from "./app-types";
import {
  MULTI_LAUNCH_POLL_INTERVAL_MS,
  MULTI_LAUNCH_POLL_TIMEOUT_MS,
  type MultiLaunchResult,
} from "./app-support";
import { t, tf } from "@/i18n";
import { keepIfSame, usePolling } from "./use-polling";
import { isSuccessStatus } from "./app-shared";
import { appConfirm } from "./app-dialog";
import { errorText } from "./lib/utils";
import type { AppCore } from "./app-core";

export type MultiLaunchDeps = Pick<AppCore, "run" | "call" | "showNotice" | "route">;

/** 多开实例：启动、列表刷新、重启与停止。 */
export function useMultiLaunch({ run, call, showNotice, route }: MultiLaunchDeps) {
  const [multiLaunchPending, setMultiLaunchPending] = useState<string | null>(null);
  const [multiLaunchInstances, setMultiLaunchInstances] = useState<MultiLaunchInstance[]>([]);
  const [multiLaunchInstancesLoading, setMultiLaunchInstancesLoading] = useState(true);
  const [multiLaunchInstancesError, setMultiLaunchInstancesError] = useState("");
  const [multiLaunchActionPending, setMultiLaunchActionPending] = useState<Actions["multiLaunchActionPending"]>(null);
  const instancesRequest = useRef<Promise<MultiLaunchInstancesResult | null> | null>(null);

  const instancesSequence = useRef(0);
  const latestInstances = useRef<MultiLaunchInstance[] | null>(null);

  const launchMultiInstance = async (profile: RelayProfile) => {
    if (multiLaunchPending || multiLaunchActionPending) return;
    setMultiLaunchPending(profile.id);
    try {
      const result = await run(() => call<MultiLaunchResult>("launch_codex_multi_instance", {
        request: { profileId: profile.id },
      }));
      await reportMultiLaunch(t("Codex多开"), result);
    } finally {
      setMultiLaunchPending(null);
    }
  };

  // 启动和重启返回时仅创建了 worker，成功必须有同一代的就绪回执。
  const reportMultiLaunch = async (title: string, result: MultiLaunchResult | null) => {
    if (!result || !isSuccessStatus(result.status) || result.alreadyRunning) {
      if (result) showNotice(title, result.message, result.status);
      void refreshMultiLaunchInstances();
      return;
    }
    const { instanceId, generation } = result;
    const outcome = instanceId && typeof generation === "number" && generation > 0 && Number.isSafeInteger(generation)
      ? await pollMultiLaunchOutcome(instanceId, generation)
      : "pending";
    if (outcome === "ready") {
      showNotice(title, t("Codex 多开实例已就绪。"), "ok");
    } else if (outcome === "failed") {
      showNotice(title, t("Codex 实例启动失败，请查看实例列表中的原因。"), "failed");
    } else {
      showNotice(title, t("启动状态未知，请刷新实例列表确认。"), "warning", {
        label: t("刷新"), run: () => void refreshMultiLaunchInstances(false),
      });
    }
  };

  const pollMultiLaunchOutcome = async (instanceId: string, generation: number) => {
    const deadline = Date.now() + MULTI_LAUNCH_POLL_TIMEOUT_MS;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const expired = new Promise<undefined>((resolve) => {
      timer = setTimeout(() => resolve(undefined), MULTI_LAUNCH_POLL_TIMEOUT_MS);
    });
    try {
      while (Date.now() < deadline) {
        const pending = refreshMultiLaunchInstances();
        const snapshot = await Promise.race([pending, expired]);
        if (snapshot === undefined) {
          // 列表 IPC 也可能挂起。让用户能重新读取，丢弃超时请求可能迟到的结果。
          if (instancesRequest.current === pending) {
            instancesSequence.current++;
            instancesRequest.current = null;
            setMultiLaunchInstancesLoading(false);
          }
          break;
        }
        const instance = snapshot?.instances.find((item) => item.instanceId === instanceId);
        if (instance) {
          const outcome = multiLaunchOutcome(instance, generation);
          if (outcome !== "pending") return outcome;
          if ((instance.generation ?? 0) > generation) break;
        }
        const delay = Math.min(deadline - Date.now(), MULTI_LAUNCH_POLL_INTERVAL_MS);
        if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
      }
      return "pending";
    } finally {
      clearTimeout(timer);
    }
  };

  const readInstances = async () => {
    const sequence = ++instancesSequence.current;
    try {
      const result = await call<MultiLaunchInstancesResult>("list_codex_multi_instances");
      if (sequence !== instancesSequence.current) return null;
      // 读取失败也可能带有空数组。只用成功的快照替换列表，保留其中启动失败的实例及原因。
      if (!isSuccessStatus(result.status) || !Array.isArray(result.instances)) {
        setMultiLaunchInstancesError(result.message || t("读取失败"));
        return null;
      }
      const instances = result.instances.filter(multiLaunchInstanceVisible);
      latestInstances.current = instances;
      setMultiLaunchInstances((previous) => keepIfSame(previous, instances));
      setMultiLaunchInstancesError("");
      return result;
    } catch (error) {
      if (sequence === instancesSequence.current) setMultiLaunchInstancesError(errorText(error) || t("读取失败"));
      return null;
    }
  };

  const refreshMultiLaunchInstances = (silent = true) => {
    if (!silent) setMultiLaunchInstancesLoading(true);
    // 手动刷新与后台轮询同时发生时，共用这一轮的结果。
    if (instancesRequest.current) return instancesRequest.current;
    const pending = readInstances().finally(() => {
      if (instancesRequest.current !== pending) return;
      instancesRequest.current = null;
      setMultiLaunchInstancesLoading(false);
    });
    instancesRequest.current = pending;
    return pending;
  };

  const restoreMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    const request = restoreWindowRequest(instance);
    if (!request || multiLaunchActionPending) return;
    setMultiLaunchActionPending({ instanceId: instance.instanceId, action: "restore" });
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
    if (multiLaunchActionPending || multiLaunchPending === instance.profileId) return;
    const request = multiLaunchInstanceRequest(instance);
    if (!request) {
      showNotice(t("重启 Codex 实例"), t("实例已换代，请刷新后重试。"), "failed");
      void refreshMultiLaunchInstances();
      return;
    }
    setMultiLaunchActionPending({ instanceId: instance.instanceId, action: "restart" });
    try {
      const result = await run(() => call<MultiLaunchResult>("restart_codex_multi_instance", { request }));
      await reportMultiLaunch(t("重启 Codex 实例"), result);
    } finally {
      setMultiLaunchActionPending(null);
    }
  };

  const stopMultiLaunchInstance = async (instance: MultiLaunchInstance) => {
    if (multiLaunchInstanceIsMain(instance)) {
      showNotice(t("结束 Codex 实例"), t("主 Codex 请使用侧栏的「停止 Codex」。"), "failed");
      return;
    }
    if (multiLaunchActionPending || multiLaunchPending === instance.profileId) return;
    const request = multiLaunchInstanceRequest(instance);
    if (!request) {
      showNotice(t("结束 Codex 实例"), t("实例已换代，请刷新后重试。"), "failed");
      void refreshMultiLaunchInstances();
      return;
    }
    const name = formatMultiLaunchInstanceLabel(instance, { main: t("主 Codex"), fallback: t("Codex 实例") });
    setMultiLaunchActionPending({ instanceId: instance.instanceId, action: "stop" });
    try {
      const label = request.pid ? `${name} · PID ${request.pid}` : name;
      if (!(await appConfirm(tf("确定结束“{0}”吗？", [label]), { title: t("结束实例"), confirmText: t("结束"), danger: true }))) return;
      const current = latestInstances.current?.find((item) => item.instanceId === request.instanceId);
      if (latestInstances.current && (!current || current.generation !== request.generation
        || current.startedAtMs !== request.startedAtMs || (current.pid ?? null) !== request.pid)) {
        showNotice(t("结束 Codex 实例"), t("实例已换代，请刷新后重试。"), "failed");
        return;
      }
      const result = await run(() => call<CommandResult<{ instanceId?: string }>>("stop_codex_multi_instance", { request }));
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
    multiLaunchInstancesError,
    multiLaunchActionPending,
  };
}
