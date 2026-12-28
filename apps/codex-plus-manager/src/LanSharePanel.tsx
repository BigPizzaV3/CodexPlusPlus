/**
 * 局域网共享（#4011）：让同一局域网的其他设备用本机勾选的供应商。默认关闭。
 * 后端走 `gateway_extras_request` 的 loadLanShare / saveLanShare / addLanDevice / removeLanDevice。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Check, Copy, Plus, Trash2 } from "lucide-react";
import { Input } from "@/components/ui/input";
import { tryWriteClipboardText } from "@/lib/utils";
import { appConfirm } from "./app-dialog";
import { CxBadge, CxRow } from "./cx-layout";
import { Switch, type Notify } from "./gateway-ui";
import { t, tf } from "./i18n";
import "./LanSharePanel.css";

type LanShare = {
  enabled: boolean;
  port: number;
  running: boolean;
  error: string | null;
  addresses: string[];
  providers: { id: string; name: string; shared: boolean }[];
  devices: { id: string; name: string; createdAtMs: number }[];
};

type LanShareResponse = { lanShare: LanShare; token: string | null };

export function LanSharePanel({ notify }: { notify: Notify }) {
  const [share, setShare] = useState<LanShare | null>(null);
  const [busy, setBusy] = useState(false);
  const [port, setPort] = useState("");
  const [name, setName] = useState("");
  const [fresh, setFresh] = useState<{ name: string; token: string } | null>(null);
  const [copied, setCopied] = useState("");
  const notifyRef = useRef(notify);
  notifyRef.current = notify;

  const request = useCallback(async (action: string, payload?: Record<string, unknown>) => {
    setBusy(true);
    try {
      const reply = await invoke<LanShareResponse>("gateway_extras_request", { action, payload });
      if (!reply.lanShare) return null;
      setShare(reply.lanShare);
      setPort(String(reply.lanShare.port));
      return reply;
    } catch (error) {
      await notifyRef.current(t("局域网共享"), String(error), "failed");
      return null;
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    void request("loadLanShare");
  }, [request]);

  if (!share) return null;

  const shared = share.providers.filter((provider) => provider.shared).map((provider) => provider.id);
  const save = (next: { enabled?: boolean; port?: number; providers?: string[] }) =>
    request("saveLanShare", { enabled: share.enabled, port: share.port, providers: shared, ...next });

  const toggle = async () => {
    if (!share.enabled && !(await appConfirm(t("开启后，同一局域网里持有设备密钥的设备可以使用你勾选的供应商，费用算在你的 Key 上。连接是未加密的 HTTP，请只在可信网络中使用。确定开启？")))) return;
    await save({ enabled: !share.enabled });
  };

  const savePort = () => {
    const next = Number.parseInt(port, 10);
    if (next === share.port) return;
    if (!(next >= 1024 && next <= 65535)) {
      setPort(String(share.port));
      void notify(t("局域网共享"), t("端口要在 1024 到 65535 之间"), "failed");
      return;
    }
    void save({ port: next });
  };

  const addDevice = async () => {
    const label = name.trim();
    if (!label) return;
    const reply = await request("addLanDevice", { name: label });
    if (reply?.token) {
      setFresh({ name: label, token: reply.token });
      setName("");
    }
  };

  const removeDevice = async (id: string, label: string) => {
    if (!(await appConfirm(tf("移除「{0}」后，它的密钥立即失效。确定移除？", [label])))) return;
    setFresh(null);
    await request("removeLanDevice", { id });
  };

  const copy = (key: string, text: string) => void tryWriteClipboardText(text).then((ok) => {
    if (!ok) return;
    setCopied(key);
    window.setTimeout(() => setCopied(""), 1500);
  });
  const copyButton = (key: string, text: string, label: string) => (
    <button aria-label={label} className="cx-secondary" onClick={() => copy(key, text)} type="button">
      {copied === key ? <Check aria-hidden="true" /> : <Copy aria-hidden="true" />}
      {label}
    </button>
  );

  const badge = !share.enabled ? null
    : share.error ? <CxBadge tone="warn">{t("启动失败")}</CxBadge>
    : share.running ? <CxBadge tone="ok">{t("共享中")}</CxBadge>
    : <CxBadge tone="warn">{t("还没有设备")}</CxBadge>;

  return (
    <details className="cx-set-disclosure">
      <summary>
        {t("局域网共享")}
        {badge}
        <span className="cx-set-summary-hint">{t("让其他设备使用本机的供应商")}</span>
      </summary>
      <CxRow
        detail={share.enabled && share.error ? share.error : t("默认关闭。只共享下面勾选的 API Key 供应商，每台设备用单独的密钥，费用算在你的 Key 上。登录账号和订阅不能共享。")}
        title={t("允许局域网设备连接")}
      >
        <Switch label={t("允许局域网设备连接")} on={share.enabled} onToggle={() => void toggle()} pending={busy} />
      </CxRow>
      {share.enabled ? (
        <>
          <CxRow detail={t("和本机端口分开，只提供共享接口。系统防火墙询问时需要放行。")} title={t("共享端口")}>
            <Input
              aria-label={t("共享端口")}
              className="lan-share-port"
              disabled={busy}
              inputMode="numeric"
              onBlur={savePort}
              onChange={(event) => setPort(event.currentTarget.value)}
              onKeyDown={(event) => { if (event.key === "Enter") event.currentTarget.blur(); }}
              value={port}
            />
          </CxRow>
          <div className="lan-share-box">
            <strong>{t("共享的供应商")}</strong>
            {share.providers.length === 0 ? <p>{t("没有可以共享的供应商。先在共享供应商里添加一家用 API Key 的。")}</p> : (
              <div className="lan-share-providers">
                {share.providers.map((provider) => (
                  <label key={provider.id}>
                    <input
                      checked={provider.shared}
                      disabled={busy}
                      onChange={() => void save({
                        providers: provider.shared ? shared.filter((id) => id !== provider.id) : [...shared, provider.id],
                      })}
                      type="checkbox"
                    />
                    <span>{provider.name || provider.id}</span>
                  </label>
                ))}
              </div>
            )}
          </div>
          <div className="lan-share-box">
            <strong>{t("设备")}</strong>
            {share.devices.map((device) => (
              <div className="lan-share-device" key={device.id}>
                <span>{device.name}</span>
                <small>{new Date(device.createdAtMs).toLocaleDateString()}</small>
                <button
                  aria-label={tf("移除 {0}", [device.name])}
                  className="cx-secondary"
                  disabled={busy}
                  onClick={() => void removeDevice(device.id, device.name)}
                  type="button"
                >
                  <Trash2 aria-hidden="true" />
                </button>
              </div>
            ))}
            <form className="lan-share-device" onSubmit={(event) => { event.preventDefault(); void addDevice(); }}>
              <Input
                aria-label={t("设备名")}
                disabled={busy}
                maxLength={40}
                onChange={(event) => setName(event.currentTarget.value)}
                placeholder={t("设备名，例如 书房电脑")}
                value={name}
              />
              <button className="cx-secondary" disabled={busy || !name.trim()} type="submit">
                <Plus aria-hidden="true" />
                {t("添加设备")}
              </button>
            </form>
            {fresh ? (
              <div className="lan-share-token" role="status">
                <p>{tf("「{0}」的密钥只显示这一次，请现在复制：", [fresh.name])}</p>
                <div>
                  <code>{fresh.token}</code>
                  {copyButton("token", fresh.token, t("复制密钥"))}
                </div>
              </div>
            ) : null}
          </div>
          {share.running ? share.addresses.map((address) => {
            const root = `http://${address}:${share.port}/gw/lan-share`;
            return (
              <CxRow
                detail={<code className="cx-set-path" title={`${root}/v1`}>{root}/v1</code>}
                key={address}
                title={t("其他设备填写的地址")}
                tooltip={t("OpenAI 兼容客户端填这个地址。Claude Code 等 Anthropic 客户端去掉末尾的 /v1。")}
              >
                {copyButton(address, `${root}/v1`, t("复制地址"))}
              </CxRow>
            );
          }) : null}
        </>
      ) : null}
    </details>
  );
}
