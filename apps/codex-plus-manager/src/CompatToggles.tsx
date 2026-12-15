/** 兼容开关组件：网关供应商的编辑弹窗和直连供应商编辑页共用一张选项表（见 compat-toggle-options.ts），
 * 文案只写一份；按供应商协议过滤——Responses 显示全部，Chat Completions 只显示后端同样支持的大图压缩。 */
import { getLanguage, t } from "./i18n";
import { AppSelect } from "./AppSelect";
import { imageCompressionForProtocol, visibleCompatToggleOptions } from "./compat-toggle-options";
import type { CompatValues, CompatToggleOption } from "./compat-toggle-options";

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
  values: CompatValues;
  onChange: (patch: CompatValues) => void;
  /** 供应商协议；只渲染适用于该协议的开关，不传则显示全部。 */
  protocol?: string;
}) {
  return (
    <>
      {visibleCompatToggleOptions(protocol).map((option) => {
        if (option.key === "imageCompress") {
          const mode = imageCompressionForProtocol(values.imageCompress, protocol);
          const supportsHistory = !protocol || protocol === "responses";
          const description = mode === "history"
            ? t("工具图片累计达到 4 MiB 后，仅压缩较早的工具截图（至少 96 KiB，最长边 960px）。保留用户原图和最近两批工具图片，仅适用于 HTTP Responses。")
            : t("标准压缩会将至少 256 KiB 的内联图片转为 JPEG，最长边 1600px。");
          return (
            <div className={variant === "gateway" ? "pf-switch" : "switch-row compact relay-switch-row relay-field-image-compress"} key={option.key}>
              <span>
                <strong>{t(option.title)}</strong>
                <small>{description} {variant === "direct" && t(option.directNote)}</small>
              </span>
              <AppSelect
                ariaLabel={t(option.title)}
                value={mode === "history" ? "history" : mode ? "standard" : "off"}
                onChange={(value) => onChange({ imageCompress: value === "history" ? "history" : value === "standard" })}
                options={[
                  { value: "off", label: t("关闭") },
                  { value: "standard", label: t("标准压缩") },
                  ...(supportsHistory ? [{ value: "history", label: t("智能历史压缩") }] : []),
                ]}
              />
            </div>
          );
        }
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
