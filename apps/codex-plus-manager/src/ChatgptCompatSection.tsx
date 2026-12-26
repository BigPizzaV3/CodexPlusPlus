// 「解锁更多入口」用的虚拟账号的资料编辑：名字、用户名、邮箱。
// 开关在「Codex 登录身份」的纯 API 下面（NativeAuthControls.tsx）。
import { useRef, useState } from "react";
import { Input } from "@/components/ui/input";
import { t } from "@/i18n";
import type { BackendSettings } from "./app-types";

type ProfileKey = "chatgptCompatName" | "chatgptCompatUsername" | "chatgptCompatEmail";

/// 文本框先改本地草稿，失焦或回车才保存：每敲一个字都存一次设置太重。
function ProfileInput({ field, form, label, placeholder, type, onSave }: {
  field: ProfileKey;
  form: BackendSettings;
  label: string;
  placeholder: string;
  type?: string;
  onSave: (field: ProfileKey, value: string) => Promise<BackendSettings | null>;
}) {
  const saved = form[field] ?? "";
  const [draft, setDraft] = useState<{ value: string } | null>(null);
  const commit = async () => {
    if (draft === null) return;
    const result = await onSave(field, draft.value.trim());
    // 同一个值也可能已重新输入。只有提交的那一版草稿可以被回执清除。
    if (result) setDraft(current => current === draft ? null : current);
  };
  return (
    <Input
      aria-label={label}
      onBlur={commit}
      onChange={(event) => setDraft({ value: event.currentTarget.value })}
      onKeyDown={(event) => { if (event.key === "Enter") event.currentTarget.blur(); }}
      placeholder={placeholder}
      spellCheck={false}
      title={label}
      type={type}
      value={draft?.value ?? saved}
    />
  );
}

/** 打开「解锁更多入口」后的资料：平时折着，点「编辑资料」才展开。 */
export function LocalAccountProfile({ form, onSave }: {
  form: BackendSettings;
  onSave: (next: BackendSettings) => Promise<BackendSettings | null>;
}) {
  // 连续失焦按顺序提交；下一次以刚保存的账号资料和版本为基线，也能把名字改回原值。
  const pending = useRef<Promise<BackendSettings | null> | null>(null);
  const saveField = async (field: ProfileKey, value: string) => {
    const previous = pending.current;
    const write = async () => {
      const base = previous ? await previous ?? form : form;
      if ((base[field] ?? "") === value) return base;
      return onSave({ ...base, [field]: value });
    };
    const request = write();
    pending.current = request;
    try {
      return await request;
    } finally {
      if (pending.current === request) pending.current = null;
    }
  };
  return (
    <details className="cx-set-disclosure local-account-profile">
      <summary>
        <span>{t("编辑资料")}</span>
        <span className="cx-set-summary-hint">{t("Codex 里显示的名字、用户名和邮箱，只在本机使用，留空用默认值")}</span>
      </summary>
      <div className="local-account-fields">
        <ProfileInput field="chatgptCompatName" form={form} label={t("名字")} onSave={saveField} placeholder="Local" />
        <ProfileInput field="chatgptCompatUsername" form={form} label={t("用户名")} onSave={saveField} placeholder="local" />
        <ProfileInput field="chatgptCompatEmail" form={form} label={t("邮箱")} onSave={saveField} placeholder="local@codexplus.invalid" type="email" />
      </div>
    </details>
  );
}
