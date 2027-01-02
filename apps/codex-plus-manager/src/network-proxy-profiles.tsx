import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { t, tf } from "./i18n";
import type { GatewayPayload, GatewayProxyProfile, GatewayResult } from "./gateway-model";
import type { GatewayOutboundProxySettings } from "./gateway-model";
import type { Notify } from "./gateway-ui";
import { publishGatewayPayload, refreshGateway, useGatewayState } from "./gateway-store";
import { CxCard, CxRow, CxSection } from "./cx-layout";
import { AppSelect } from "./AppSelect";

/** 把网关供应商接到直连、档案或取消接管。集中在一处，避免设置页与总览写不同载荷。 */
export async function setGatewayProviderProxyProfile(providerId: string, profileId: string): Promise<GatewayResult> {
  return invoke<GatewayResult>("set_gateway_provider_proxy_profile", { id: providerId, profileId });
}

export function gatewayProxyProfiles(payload: GatewayPayload | null): GatewayProxyProfile[] {
  return payload?.proxyProfiles ?? payload?.gateway.proxyProfiles ?? [];
}

export function validProxyProfileUrl(value: string): boolean {
  try {
    const url = new URL(value.trim());
    return ["http:", "https:", "socks4:", "socks4a:", "socks5:", "socks5h:"].includes(url.protocol)
      && Boolean(url.hostname)
      && (!url.pathname || url.pathname === "/")
      && !url.search
      && !url.hash;
  } catch {
    return false;
  }
}

export function outboundProxySettings(payload: GatewayPayload | null): GatewayOutboundProxySettings {
  return payload?.outboundProxy ?? payload?.gateway.outboundProxy ?? {};
}

function proxyPolicyOptions(profiles: GatewayProxyProfile[]) {
  return [
    { value: "", label: t("沿用原设置") },
    { value: "direct", label: t("直连") },
    ...profiles.map((profile) => ({ value: profile.id, label: profile.name })),
  ];
}

/** 常规设置页里的网关代理档案编辑器；与总览显示/接线读写同一份 gateway.json。 */
export function GatewayProxyProfiles({ notify, inline = false }: { notify?: Notify; inline?: boolean }) {
  const { payload } = useGatewayState(5000);
  const profiles = gatewayProxyProfiles(payload);
  const outbound = outboundProxySettings(payload);
  const [rows, setRows] = useState<GatewayProxyProfile[]>(() => profiles.map((profile) => ({ ...profile })));
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [outboundDraft, setOutboundDraft] = useState<GatewayOutboundProxySettings>(() => ({ ...outbound }));

  useEffect(() => {
    if (!dirty) {
      setRows(profiles.map((profile) => ({ ...profile })));
      setOutboundDraft({ ...outbound });
    }
  }, [payload, dirty, outbound.dreamSkinCommunity?.profileId, outbound.pluginGit?.profileId, outbound.pluginGitToken]);

  const update = (index: number, patch: Partial<GatewayProxyProfile>) => {
    setDirty(true);
    setError("");
    setRows((current) => current.map((row, i) => i === index ? { ...row, ...patch } : row));
  };
  const add = () => {
    setDirty(true);
    setError("");
    setRows((current) => [...current, {
      id: `profile-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`,
      name: t("新代理"),
      url: "",
      noProxy: "",
    }]);
  };
  const remove = (id: string) => {
    setDirty(true);
    setError("");
    setRows((current) => current.filter((row) => row.id !== id));
    setOutboundDraft((current) => ({
      ...current,
      dreamSkinCommunity: current.dreamSkinCommunity?.profileId === id ? { profileId: "" } : current.dreamSkinCommunity,
      pluginGit: current.pluginGit?.profileId === id ? { profileId: "" } : current.pluginGit,
    }));
  };
  const save = async () => {
    if (rows.some((row) => !row.name.trim() || !row.url.trim())) {
      setError(t("请填写代理名称和地址"));
      return;
    }
    if (rows.some((row) => !validProxyProfileUrl(row.url))) {
      setError(t("代理地址要写成 http://主机:端口，也支持 https:// 与 socks4/4a/5/5h://"));
      return;
    }
    setBusy(true);
    try {
      const result = await invoke<GatewayResult>("save_gateway_proxy_settings", {
        profiles: rows.map((row) => ({ id: row.id, name: row.name.trim(), url: row.url.trim(), noProxy: row.noProxy.trim() })),
        outbound: {
          dreamSkinCommunity: { profileId: outboundDraft.dreamSkinCommunity?.profileId ?? "" },
          pluginGit: { profileId: outboundDraft.pluginGit?.profileId ?? "" },
          pluginGitToken: outboundDraft.pluginGitToken ?? "privateOnly",
        },
      });
      if (result.status !== "ok") {
        setError(result.message);
        await notify?.(t("代理设置"), result.message, "failed");
        return;
      }
      if (result.gateway && result.pool) publishGatewayPayload(result);
      else void refreshGateway();
      setDirty(false);
      await notify?.(t("代理设置"), result.message, "ok");
    } catch (failure) {
      const message = String(failure);
      setError(message);
      await notify?.(t("代理设置"), message, "failed");
    } finally {
      setBusy(false);
    }
  };

  const content = (
    <>
      {!inline ? <CxRow detail={t("在「本地服务」总览里显示代理中间件后，可为不同供应商分别连接直连或指定档案。")} title={t("可复用代理档案")} /> : null}
      <div className="gateway-proxy-profiles">
        {rows.map((row, index) => (
          <section className="gateway-proxy-profile-row" key={row.id}>
            <Label className="field"><span>{t("名称")}</span><Input aria-label={tf("{0} 的代理名称", [row.name])} onChange={(event) => update(index, { name: event.currentTarget.value })} value={row.name} /></Label>
            <Label className="field"><span>{t("代理地址")}</span><Input aria-label={tf("{0} 的代理地址", [row.name])} onChange={(event) => update(index, { url: event.currentTarget.value })} placeholder="http://127.0.0.1:7890" spellCheck={false} value={row.url} /></Label>
            <Label className="field"><span>{t("不使用代理的地址")}</span><Input aria-label={tf("{0} 的不使用代理地址", [row.name])} onChange={(event) => update(index, { noProxy: event.currentTarget.value })} spellCheck={false} value={row.noProxy} /></Label>
            <button className="hub-link" onClick={() => remove(row.id)} type="button">{t("删除")}</button>
          </section>
        ))}
        {!rows.length ? <p className="field-hint">{t("还没有代理档案。")}</p> : null}
        <button className="hub-link" onClick={add} type="button">{t("添加代理档案")}</button>
        {error ? <p className="field-hint cx-set-error" role="alert">{error}</p> : null}
        {inline ? <Button disabled={busy || !dirty} onClick={() => void save()} size="sm" type="button">{t("保存")}</Button> : null}
      </div>
      <div className="gateway-proxy-outbound">
        <strong>{t("高级端点接线")}</strong>
        <CxRow
          detail={t("控制 Dream Skin 社区目录与主题下载；默认沿用原设置。")}
          title={t("Dream Skin 社区")}
        >
          <AppSelect
            ariaLabel={t("Dream Skin 社区的代理")}
            onChange={(value) => { setDirty(true); setOutboundDraft((current) => ({ ...current, dreamSkinCommunity: { profileId: value } })); }}
            options={proxyPolicyOptions(rows)}
            size="sm"
            value={outboundDraft.dreamSkinCommunity?.profileId || ""}
          />
        </CxRow>
        <CxRow
          detail={t("控制插件安装时 Git 的网络；403 时可切直连、档案或调整 gh token。")}
          title={t("插件 Git 下载")}
        >
          <AppSelect
            ariaLabel={t("插件 Git 的代理")}
            onChange={(value) => { setDirty(true); setOutboundDraft((current) => ({ ...current, pluginGit: { profileId: value } })); }}
            options={proxyPolicyOptions(rows)}
            size="sm"
            value={outboundDraft.pluginGit?.profileId || ""}
          />
        </CxRow>
        <CxRow
          detail={t("私有仓库可自动用 gh auth token；选择「始终」可缓解匿名 Git 403，选择「禁用」可排查令牌问题。")}
          title={t("插件 Git 的 gh token")}
        >
          <AppSelect
            ariaLabel={t("插件 Git 的 gh token")}
            onChange={(value) => { setDirty(true); setOutboundDraft((current) => ({ ...current, pluginGitToken: value })); }}
            options={[
              { value: "privateOnly", label: t("仅私有仓库") },
              { value: "always", label: t("始终使用") },
              { value: "never", label: t("禁用") },
            ]}
            size="sm"
            value={outboundDraft.pluginGitToken || "privateOnly"}
          />
        </CxRow>
      </div>
    </>
  );
  return inline
    ? <CxRow detail={t("可复用代理档案")} title={t("代理档案")}>{content}</CxRow>
    : <CxSection title={t("代理档案")} aside={<Button disabled={busy || !dirty} onClick={() => void save()} size="sm" type="button">{t("保存")}</Button>}><CxCard>{content}</CxCard></CxSection>;
}

export function GatewayProxyProfilesPanel({ notify }: { notify?: Notify }) {
  return <GatewayProxyProfiles notify={notify} inline />;
}
