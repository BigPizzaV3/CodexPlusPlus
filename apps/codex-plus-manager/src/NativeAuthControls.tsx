import { useEffect, useRef, useState, type CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { Check, Loader2, RefreshCw, RotateCw } from "lucide-react";
import { t } from "./i18n";
import { CODEX_GATEWAY_RELAY_ID, enhancementPlatform } from "./app-shared";
import { loginChoiceAvailable, loginIdentityArgs, metadataRepairAccount, nativeAuthSelection, savedAuthLabel, type LoginChoice, type NativeAuthResult, type NativeAuthState } from "./native-auth-model";
import { AppSelect } from "./AppSelect";
import { CxCard, CxRow } from "./cx-layout";
import { maskAccountName } from "./gateway-model";
import { AGENT_ICONS, Switch } from "./gateway-ui";
import { LocalAccountProfile } from "./ChatgptCompatSection";
import type { BackendSettings } from "./app-types";
import "./NativeAuthControls.css";

function useSavedAuthAccounts() {
  const [state, setState] = useState<NativeAuthState | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const sequence = useRef(0);
  const reload = async () => {
    const current = ++sequence.current;
    setLoading(true);
    setError("");
    try {
      const result = await invoke<NativeAuthResult>("get_native_auth_state");
      if (current !== sequence.current) return;
      if (result.status !== "ok") throw new Error(result.message);
      setState(result);
    } catch (failure) {
      if (current === sequence.current) setError(String(failure));
    } finally {
      if (current === sequence.current) setLoading(false);
    }
  };
  useEffect(() => {
    void reload();
    // 别处改了登录身份（Codex 里的供应商页、另一个窗口）：后端发设置变更事件，这里跟着重读。
    let disposed = false;
    let stop: (() => void) | undefined;
    void listen("codex-plus-settings-changed", () => { if (!disposed) void reload(); })
      .then((unlisten) => { if (disposed) unlisten(); else stop = unlisten; })
      .catch(() => {});
    return () => {
      disposed = true;
      stop?.();
      sequence.current += 1;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  return { state, setState, loading, error, setError, reload };
}

/**
 * 「Codex 登录身份」：ChatGPT 账号或纯 API；纯 API 下可以打开「解锁更多入口」（后端的本地账号，默认关）。
 * 后端 `set_codex_login_identity` 一起改原生登录选择和解锁开关，两边写 auth.json 不互相覆盖。
 */
export function NativeAuthControl({ onRestart, onImportAuthJson, form, onSave }: {
  onRestart?: () => Promise<boolean>;
  /** 可选：直接打开 ChatGPT auth.json 导入弹窗，便于恢复已有订阅凭据（#3936）。 */
  onImportAuthJson?: () => void;
  /** 有这两项才显示「解锁更多入口」的「编辑资料」。 */
  form?: BackendSettings;
  onSave?: (next: BackendSettings) => Promise<BackendSettings | null>;
}) {
  const { state, setState, loading, error, setError, reload } = useSavedAuthAccounts();
  const [chosen, setChosen] = useState<LoginChoice | null>(null);
  const [saving, setSaving] = useState(false);
  const [restarting, setRestarting] = useState(false);
  const current = state ? nativeAuthSelection(state) : "";
  const invalid = Boolean(chosen && state && !loginChoiceAvailable(chosen, state));
  const value = invalid ? current : chosen?.value ?? current;
  // 下拉里选了别的账号但还没写入。
  const pending = value !== current;
  useEffect(() => {
    if (!chosen || saving) return;
    if (invalid) setError(t("已选账号不可用"));
    if (invalid || chosen.value === current) setChosen(null);
  }, [chosen, current, invalid, saving, setError]);
  // 「解锁更多入口」只属于已经生效的纯 API；还没点「应用」时不能提前改。
  const pureApi = value === "none" && !pending;
  const localProjectAvailable = !pending && value.startsWith("account:")
    && form?.relayProfilesEnabled && form.activeRelayId === CODEX_GATEWAY_RELAY_ID;
  const unlocked = pureApi && Boolean(state?.localLogin);
  const [repairing, setRepairing] = useState(false);
  const [openingProject, setOpeningProject] = useState(false);
  const busy = loading || saving || restarting || repairing || openingProject;
  const startLocalThread = async () => {
    if (busy || !localProjectAvailable) return;
    setOpeningProject(true);
    setError("");
    try {
      const project = await open({ directory: true, multiple: false, title: t("选择工作目录") });
      if (!project) return;
      const result = await invoke<{ status: string; message: string }>("open_local_project_thread", { project });
      if (result.status !== "ok") setError(t(result.message));
    } catch (failure) {
      setError(String(failure));
    } finally {
      setOpeningProject(false);
    }
  };
  const repairAccount = metadataRepairAccount(state, pending);
  const repair = async () => {
    if (busy || !repairAccount) return;
    setRepairing(true);
    try {
      await invoke("repair_codex_login_metadata", { accountRef: repairAccount });
      await reload();
    } catch (failure) {
      await reload();
      setError(String(failure));
    } finally {
      setRepairing(false);
    }
  };
  const save = async (target = value) => {
    if (!state || !target || saving || loading) return;
    setSaving(true);
    setError("");
    try {
      const result = await invoke<NativeAuthResult>("set_codex_login_identity", loginIdentityArgs(target, state.accounts));
      if (result.status !== "ok") throw new Error(result.message);
      setState(result);
      setChosen(null);
    } catch (failure) {
      setChosen(null);
      await reload();
      setError(String(failure));
    } finally {
      setSaving(false);
    }
  };
  const restart = async () => {
    if (!onRestart || busy) return;
    setRestarting(true);
    setError("");
    try {
      if (await onRestart()) {
        setChosen(null);
        await reload();
      }
    } catch (failure) {
      setError(String(failure));
    } finally {
      setRestarting(false);
    }
  };
  // 失败原因优先，避免用「待应用」提示遮住失效的账号选择。
  const notice: { text: string; tone: "error" | "muted"; role?: "alert" | "status" } | null = error
    ? { text: error, tone: "error", role: "alert" }
    : pending ? {
      text: value.startsWith("current:")
        ? t("点击「应用」将把当前 ChatGPT 登录保存到本机账号库，保留中转 Key 和模型选择。重启 Codex 后生效。")
        : t("选择还没生效，点「应用」后才会写入 Codex 的登录凭证。"),
      tone: "muted",
      role: "status",
    }
    : state?.drift
        ? { text: t(state.drift), tone: "error", role: "status" }
        : state?.restartBlockedReason
          ? { text: t(state.restartBlockedReason), tone: "muted", role: "status" }
          : state?.localLoginLaunchHint && unlocked
            ? { text: t(state.localLoginLaunchHint), tone: "muted", role: "status" }
            : value === "none" && !unlocked && enhancementPlatform === "windows" && form?.relayProfilesEnabled && form.activeRelayId === CODEX_GATEWAY_RELAY_ID
              ? { text: t("用纯 API 时，Codex 自带的 Computer Use 可能无法列出应用和窗口。可保留模型中转，在这里选择 ChatGPT 账号并点击「应用」，再退出所有 Codex 实例并重启。"), tone: "muted", role: "status" }
              : state?.managed
                ? { text: t("更改登录选择后，请关闭所有 Codex 实例并重新启动。"), tone: "muted", role: "status" }
                : null;
  const noSavedAccounts = Boolean(state && !state.currentLoginRevision && state.accounts.length === 0);
  return (
    <CxCard className="native-auth-control">
      <CxRow
        className="native-auth-current"
        detail={state ? `${t("当前身份：")}${state.actualLabel ? maskAccountName(t(state.actualLabel)) : t("未登录")}` : undefined}
        icon={<i aria-hidden="true" className="gw-agent-mono native-auth-codex-icon" style={{ "--gw-agent-icon": `url("${AGENT_ICONS.codex}")` } as CSSProperties} />}
        // 「Codex 登录身份」：Codex 自己用哪个身份登录；和各供应商绑定的「供应商登录账号」区分开。
        title={t("Codex 登录身份")}
      >
        <AppSelect
          ariaLabel={t("Codex 当前登录")}
          disabled={!state || busy}
          id="native-auth-account"
          onChange={(next) => {
            setError("");
            const { accountRevision } = loginIdentityArgs(next, state?.accounts);
            setChosen(next && next !== current ? { value: next, accountRevision } : null);
          }}
          size="sm"
          options={[
            ...(!current ? [{ value: "", label: state?.actualLabel ? t(state.actualLabel) : t("尚未指定") }] : []),
            ...(state?.currentLoginRevision ? [{
              value: "current:" + state.currentLoginRevision,
              label: t("保存并使用当前 ChatGPT 登录"),
              hint: t("保存在本机，不启用账号轮换"),
            }] : []),
            { value: "none", label: t("纯 API"), hint: t("已保存的账号会保留") },
            ...(state?.accounts.map((account) => ({ value: `account:${account.id}`, label: maskAccountName(savedAuthLabel(account)) })) ?? []),
            ...(current.startsWith("account:") && !state?.accounts.some((account) => `account:${account.id}` === current) ? [{ value: current, label: t("已选账号不可用") }] : []),
          ]}
          value={value}
        />
        {/* 下拉里换了账号还没应用：给一个带字的「应用」按钮，不再只是一个容易漏看的 ✓ 图标。 */}
        {pending || saving ? (
          <button aria-label={saving ? t("保存中") : t("应用当前登录选择")} className="cx-primary native-auth-apply" disabled={!state || !value || busy} onClick={() => void save(value === "none" ? "api" : value)} title={t("应用当前登录选择")} type="button">
            {saving ? <Loader2 className="animate-spin" /> : <Check />}
            {saving ? t("保存中") : t("应用")}
          </button>
        ) : null}
        {repairAccount ? (
          <button className="cx-secondary native-auth-restart" disabled={busy} onClick={() => void repair()} type="button">
            {repairing ? <Loader2 className="animate-spin" /> : null}
            {t("修复登录标记")}
          </button>
        ) : null}
        {state?.managed && onRestart ? (
          // 和右边的「刷新」图标长得太像：重启写成带字的按钮。
          <button aria-label={t("重启 Codex 应用登录选择")} className="cx-secondary native-auth-restart" disabled={busy || chosen !== null || !!state.drift || !!state.restartBlockedReason} onClick={() => void restart()} title={t("重启 Codex 应用登录选择")} type="button">
            <RotateCw className={restarting ? "animate-spin" : ""} />
            {t("重启 Codex")}
          </button>
        ) : null}
        {onImportAuthJson ? (
          <button className="cx-secondary native-auth-restart" disabled={busy} onClick={onImportAuthJson} title={t("粘贴或读取已有 ChatGPT 订阅 auth.json 凭据")} type="button">
            {t("导入 auth.json")}
          </button>
        ) : null}
        <button aria-label={t("刷新登录账号")} className="native-auth-action" disabled={busy} onClick={() => { setChosen(null); void reload(); }} title={t("刷新登录账号")} type="button">
          <RefreshCw className={loading ? "animate-spin" : ""} />
        </button>
      </CxRow>
      {localProjectAvailable ? (
        <CxRow title={t("本地 Codex 对话")} detail={t("ChatGPT 的 Work 新对话可能只显示云端模型。选择本地项目后，可使用聚合供应商、模型组和对应的思考强度。")}>
          <button className="cx-secondary" disabled={busy} onClick={() => void startLocalThread()} type="button">
            {openingProject ? <Loader2 className="animate-spin" /> : null}
            {t("选择项目并新建")}
          </button>
        </CxRow>
      ) : null}
      {pureApi ? (
        <CxRow
          className="native-auth-unlock"
          // 官方登录供应商下模型请求要用真实登录，解锁后就连不上：不让打开并说明原因；已经开着的仍可关。
          detail={state?.localLoginBlockedReason ? t(state.localLoginBlockedReason) : t("开启后可打开代码审查、图像、资料库等入口，模型仍走所选供应商。需要从 Codex++ 启动 Codex，重启后生效。")}
          title={t("解锁更多入口")}
        >
          <Switch
            disabled={!state || (busy && !saving) || (Boolean(state.localLoginBlockedReason) && !unlocked)}
            label={t("解锁更多入口")}
            on={unlocked}
            onToggle={() => void save(unlocked ? "none" : "local")}
            pending={saving}
          />
        </CxRow>
      ) : null}
      {unlocked && form && onSave ? <LocalAccountProfile form={form} onSave={onSave} /> : null}
      {repairAccount && !error ? (
        <p className="native-auth-pending native-auth-notice" role="status">
          {t("已选 ChatGPT 账号的登录标记不完整，可能影响 Dot、远程控制和 Skydive。修复会保留现有令牌和代理 Key，完成后请重启 Codex。")}
        </p>
      ) : notice ? <p className={notice.tone === "error" ? "native-auth-error native-auth-notice" : "native-auth-pending native-auth-notice"} role={notice.role}>{notice.text}</p> : null}
      {form?.codexAppSkipCloudSession && value.startsWith("account:") && !pending ? (
        <p className="native-auth-pending native-auth-notice">
          {t("已开启「跳过云会话连接」。使用 Dot、远程控制或 Skydive 前，请在设置中关闭该选项并重启 Codex。")}
        </p>
      ) : null}
      {noSavedAccounts ? (
        <p className="native-auth-pending native-auth-notice">
          {onImportAuthJson
            ? t("尚未保存 ChatGPT 订阅账号；可点击「导入 auth.json」恢复已有凭据，或点页面右上角「添加供应商」登录 ChatGPT 账号。")
            : t("尚未保存 ChatGPT 订阅账号；点击页面右上角「添加供应商」登录 ChatGPT 账号后，即可在这里切换使用。")}
        </p>
      ) : null}
    </CxCard>
  );
}

/** 供应商绑定只保存引用；当前原生登录由上方独立控件选择。 */
export function SavedAuthAccountField({ value, onChange }: { value: string; onChange: (value: string) => void }) {
  const { state, loading, error, reload } = useSavedAuthAccounts();
  return (
    <div className="native-auth-control">
      <div className="native-auth-row">
        <label>
          <span>{t("供应商登录账号")}</span>
          <AppSelect
            ariaLabel={t("供应商登录账号")}
            disabled={!state || loading}
            onChange={onChange}
            options={[
              { value: "", label: t("未绑定账号") },
              ...(state?.accounts.map((account) => ({ value: account.id, label: maskAccountName(savedAuthLabel(account)) })) ?? []),
              ...(value && !state?.accounts.some((account) => account.id === value) ? [{ value, label: t("已绑定账号不可用") }] : []),
            ]}
            value={value}
          />
        </label>
        <button aria-label={t("刷新登录账号")} className="gw-icon-button" disabled={loading} onClick={() => void reload()} title={t("刷新登录账号")} type="button"><RefreshCw className={loading ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} /></button>
      </div>
      {error ? <p className="native-auth-error" role="alert">{error}</p> : null}
    </div>
  );
}
