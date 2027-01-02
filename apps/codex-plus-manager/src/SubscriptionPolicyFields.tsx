import { useEffect, useState } from "react";
import { RefreshCw } from "lucide-react";
import { t, tf } from "./i18n";
import { QuotaWindows } from "./gateway-ui";
import type { ProviderQuota } from "./gateway-model";
import { normalizeSubscriptionPolicy, subscriptionPercentLimit, withSubscriptionWindowLimit, type SubscriptionPolicy, type SubscriptionPolicyInput } from "./subscription-policy";
import "./NativeAuthControls.css";
import { AppSelect } from "./AppSelect";

export function SubscriptionPolicyFields({ value, onChange, onRefreshQuota, quota, disabled = false }: {
  value?: SubscriptionPolicyInput | null;
  onChange: (policy: SubscriptionPolicy) => void;
  onRefreshQuota?: () => void;
  quota?: ProviderQuota | null;
  disabled?: boolean;
}) {
  const policy = normalizeSubscriptionPolicy(value);
  const update = (patch: Partial<SubscriptionPolicy>) => onChange({ ...policy, ...patch });
  const actual = quota?.windows.flatMap((window) => window.windowMinutes === null ? [] : [String(window.windowMinutes)]) ?? [];
  const windows = [...new Set(quota?.windowsComplete ? actual : [...actual, ...Object.keys(policy.windowUsedPercentLimits)])];
  // 用量有效期按文字编辑：删空、先打一半都允许，合法（1~86400 的整数）时才写回，失焦时不合法就还原。
  const [ageText, setAgeText] = useState(String(policy.maxAgeSeconds));
  useEffect(() => setAgeText(String(policy.maxAgeSeconds)), [policy.maxAgeSeconds]);
  const ageValid = (text: string) => /^\d+$/.test(text.trim()) && Number(text) >= 1 && Number(text) <= 86400;
  return (
    <section className="pf-section">
      <h4>
        {t("ChatGPT 订阅额度")}
        {onRefreshQuota ? (
          <button className="pf-action" disabled={disabled} onClick={onRefreshQuota} type="button">
            <RefreshCw aria-hidden="true" />
            {t("刷新额度")}
          </button>
        ) : null}
      </h4>
      {quota ? <div className="gw-chip-row"><QuotaWindows maxAgeSeconds={policy.maxAgeSeconds} quota={quota} /></div> : <p className="pf-hint">{t("尚未取得官方用量")}</p>}
      <div className="subscription-policy">
        <label>
          <span>{t("所有窗口已用上限（%）")}</span>
          <input aria-label={t("所有窗口已用上限（%）")} disabled={disabled} max={100} min={0} onChange={(event) => { const limit = subscriptionPercentLimit(event.currentTarget.value); if (limit !== undefined) update({ defaultUsedPercentLimit: limit }); }} placeholder="100" step={1} type="number" value={policy.defaultUsedPercentLimit ?? ""} />
        </label>
        <label>
          <span>{t("自动审批保留额度（%）")}</span>
          <input
            aria-label={t("自动审批保留额度（%）")}
            disabled={disabled}
            max={10}
            min={0}
            onChange={(event) => {
              const value = Number(event.currentTarget.value);
              if (Number.isInteger(value) && value >= 0 && value <= 10) update({ autoReviewReservePercent: value });
            }}
            placeholder="0"
            step={1}
            type="number"
            value={policy.autoReviewReservePercent}
          />
          <small>{tf("普通请求最多使用 {0}%，剩余额度留给 codex-auto-review。", [100 - policy.autoReviewReservePercent])}</small>
        </label>
        {windows.map((minutes) => (
          <label key={minutes}>
            <span>{minutes === "300" ? t("5 小时已用上限（%）") : minutes === "10080" ? t("每周已用上限（%）") : tf("{0} 分钟已用上限（%）", [minutes])}</span>
            <input aria-label={tf("{0} 分钟已用上限（%）", [minutes])} disabled={disabled} max={100} min={0} onChange={(event) => onChange(withSubscriptionWindowLimit(policy, minutes, event.currentTarget.value))} placeholder="100" step={1} type="number" value={policy.windowUsedPercentLimits[minutes] ?? ""} />
          </label>
        ))}
        <label>
          <span>{t("达到上限后")}</span>
          <AppSelect ariaLabel={t("达到上限后")} disabled={disabled} onChange={(onLimit) => update({ onLimit: onLimit as SubscriptionPolicy["onLimit"] })} options={[
            { value: "stop", label: t("停止请求") },
            { value: "nextPermitted", label: t("下一个订阅账号") },
            { value: "apiFallback", label: t("回退到 API 供应商") },
          ]} value={policy.onLimit} />
        </label>
        <label>
          <span>{t("用量未知或过期时")}</span>
          <AppSelect ariaLabel={t("用量未知或过期时")} disabled={disabled} onChange={(unknownUsage) => update({ unknownUsage: unknownUsage as SubscriptionPolicy["unknownUsage"] })} options={[
            { value: "block", label: t("阻止请求") },
            { value: "allow", label: t("允许请求") },
          ]} value={policy.unknownUsage} />
        </label>
        <label>
          <span>{t("用量有效期（秒）")}</span>
          <input
            aria-invalid={ageValid(ageText) ? undefined : true}
            aria-label={t("用量有效期（秒）")}
            disabled={disabled}
            inputMode="numeric"
            onBlur={() => { if (!ageValid(ageText)) setAgeText(String(policy.maxAgeSeconds)); }}
            onChange={(event) => {
              const text = event.currentTarget.value;
              setAgeText(text);
              if (ageValid(text)) update({ maxAgeSeconds: Number(text) });
            }}
            type="text"
            value={ageText}
          />
          {ageValid(ageText) ? null : <small className="pf-error">{t("填 1 到 86400 之间的整数，离开输入框时不合法的会还原。")}</small>}
        </label>
      </div>
      {policy.onLimit === "stop" ? (
        <p className="pf-hint">{t("达到上限时，自动组会停止查找后续成员。如需自动换号，请选择「下一个订阅账号」。")}</p>
      ) : null}
      <p className="pf-hint">{t("上限按官方累计已用比例计算，100 或留空表示不设上限。同一真实账号的供应商共享官方额度，原生客户端等其他来源的使用也计入。")}</p>
      <p className="pf-hint">{t("策略约束经本地服务的新请求；用量更新存在延迟，进行中的请求可能超过阈值。")}</p>
    </section>
  );
}
