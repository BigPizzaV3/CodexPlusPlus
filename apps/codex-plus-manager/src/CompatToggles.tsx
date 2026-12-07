/** 兼容开关组件：网关供应商的编辑弹窗和直连供应商编辑页共用一张选项表（见 compat-toggle-options.ts），
 * 文案只写一份；按供应商协议过滤——Responses 显示全部，Chat Completions 只显示后端同样支持的大图压缩。 */
import { getLanguage, t } from "./i18n";
import { visibleCompatToggleOptions } from "./compat-toggle-options";
import type { CompatToggleKey, CompatToggleOption } from "./compat-toggle-options";

export type { CompatToggleKey, CompatToggleOption, CompatToggleProtocol } from "./compat-toggle-options";

/** 一个开关的完整说明：通用说明（直连再加补充），最后是「默认关闭」。英文句子之间补空格。 */
export function compatToggleDescription(option: CompatToggleOption, variant: "gateway" | "direct"): string {
  const parts = [t(option.description), variant === "direct" ? t(option.directNote) : "", t("默认关闭。")].filter(Boolean);
  return parts.join(getLanguage() === "en" ? " " : "");
}

export function CompatToggles({
  variant,
  values,
  onChange,
  protocol,
}: {
  /** gateway：编辑弹窗里的 pf-switch 样式；direct：直连编辑页的 switch-row 样式。 */
  variant: "gateway" | "direct";
  values: Partial<Record<CompatToggleKey, boolean | undefined>>;
  onChange: (patch: Partial<Record<CompatToggleKey, boolean>>) => void;
  /** 供应商协议；只渲染适用于该协议的开关，不传则显示全部。 */
  protocol?: string;
}) {
  return (
    <>
      {visibleCompatToggleOptions(protocol).map((option) => {
        const input = (
          <input
            checked={values[option.key] === true}
            onChange={(event) => onChange({ [option.key]: event.currentTarget.checked })}
            type="checkbox"
          />
        );
        const text = (
          <span>
            <strong>{t(option.title)}</strong>
            <small>{compatToggleDescription(option, variant)}</small>
          </span>
        );
        return variant === "gateway" ? (
          <label className="pf-switch" key={option.key}>
            {input}
            {text}
            <span aria-hidden="true" className="toggle-switch-visual">
              <span className="toggle-switch-thumb" />
            </span>
          </label>
        ) : (
          <label className={`switch-row compact relay-switch-row ${option.fieldClass}`} key={option.key}>
            {input}
            {text}
            <span aria-hidden="true" className="toggle-switch-visual">
              <span className="toggle-switch-thumb" />
            </span>
          </label>
        );
      })}
    </>
  );
}
