/**
 * 供应商行上的「账号与分配」/「Key 分配」：Codex「连接与供应商」和 Claude「供应商」共用。
 * 这里只有轻量的判断和行上的文字；弹窗和登录在按需加载的 ProviderCredentialsHost 里。
 */
import { t, tf } from "./i18n";
import { credentialRotationLabel, type CredentialSettings, type GatewayPayload, type GatewayPoolEntry } from "./gateway-model";

export function hasCredentialOverrides(settings: CredentialSettings): boolean {
  return Boolean(settings.disabled || settings.models?.length || settings.weight != null || settings.usedPercentLimit != null);
}

/** 登录型账号总能加账号；删到单 Key 后原有的凭据限制也能改。 */
export function hasCredentialSettings(entry: GatewayPoolEntry): boolean {
  const credentials = entry.credentials ?? [];
  return Boolean(entry.account) || credentials.length > 1 || credentials.some((item) => hasCredentialOverrides(item.settings));
}

/** 行菜单里那一项的名字。 */
export function credentialMenuLabel(entry: GatewayPoolEntry): string {
  return entry.account ? t("账号与分配") : t("Key 分配");
}

/** 多个账号 / Key 之间怎么分（「额度优先」「依次」）；只有一个时为空。 */
export function credentialRotationText(entry: GatewayPoolEntry, payload: GatewayPayload | null): string {
  if ((entry.credentials?.length ?? 0) < 2) return "";
  const rotation = entry.rotation ?? (payload?.gateway.keyPolicy?.mode === "roundRobin" ? "rotate" : "inOrder");
  return t(credentialRotationLabel(rotation));
}

/** 行上的一句话：「3 个账号 · 额度优先」「2 个 Key · 依次」；只有一个时为空。 */
export function credentialSummary(entry: GatewayPoolEntry, payload: GatewayPayload | null): string {
  const count = entry.credentials?.length ?? 0;
  if (count < 2) return "";
  return [entry.account ? tf("{0} 个账号", [count]) : tf("{0} 个 Key", [count]), credentialRotationText(entry, payload)].join(" · ");
}
