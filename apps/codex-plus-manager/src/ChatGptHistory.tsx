import { useMemo, useRef, useState, useSyncExternalStore } from "react";
import { ExternalLink, FileUp } from "lucide-react";
import { t } from "./i18n";
import { CxBanner, CxCard, CxEmpty, CxRow, CxSection, CxToolbar } from "./cx-layout";
import { matchesManagementQuery } from "./management-model";
import { addChatLink, currentChatHistory, indexChatHistory, replaceChatHistory, subscribeChatHistory } from "./chatgpt-history";
import { Input } from "@/components/ui/input";

export function ChatGptHistory({ openUrl }: { openUrl: (url: string) => void }) {
  const input = useRef<HTMLInputElement>(null);
  const rows = useSyncExternalStore(subscribeChatHistory, currentChatHistory);
  const [link, setLink] = useState("");
  const [copied, setCopied] = useState("");
  const [query, setQuery] = useState("");
  const [limit, setLimit] = useState(100);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const filtered = useMemo(() => rows.filter(item => matchesManagementQuery([item.title, item.id], query)), [rows, query]);
  const read = async (files: File[]) => {
    if (!files.length) return;
    setLoading(true);
    setError("");
    try {
      let next = rows;
      for (const file of files) {
        if (file.size > 128 * 1024 * 1024) {
          setError(t("单个文件超过 128 MB，请分批导出。"));
          return;
        }
        next = indexChatHistory(JSON.parse(await file.text()), next);
      }
      if (currentChatHistory() !== rows) {
        setError(t("索引在读取过程中发生变化，请重新选择文件。"));
        return;
      }
      replaceChatHistory(next);
      setQuery("");
      setLimit(100);
    } catch {
      setError(t("无法识别对话文件，请选择 ChatGPT 导出的 conversations.json 或分卷文件。"));
    } finally {
      setLoading(false);
    }
  };
  return <div className="cx-page cx-sessions">
    <input ref={input} hidden type="file" accept=".json" multiple disabled={loading} onChange={event => {
      const files = Array.from(event.currentTarget.files ?? []);
      event.currentTarget.value = "";
      void read(files);
    }} />
    <CxToolbar query={query} onQuery={text => { setQuery(text); setLimit(100); }} placeholder={t("搜索标题或会话 ID")}>
      <button type="button" className="cx-secondary" disabled={loading} onClick={() => input.current?.click()}><FileUp />{loading ? t("读取中…") : t("读取对话文件")}</button>
    </CxToolbar>
    <CxCard><CxRow className="cx-chat-link" title={t("添加会话地址")}>
      <Input aria-label={t("添加会话地址")} placeholder="https://chatgpt.com/c/…" disabled={loading} value={link} onChange={event => setLink(event.currentTarget.value)} />
      <button className="cx-secondary" type="button" disabled={loading || !link.trim()} onClick={() => {
        if (!addChatLink(link.trim())) { setError(t("请粘贴 chatgpt.com/c/ 下的会话地址，不含查询参数。")); return; }
        setQuery(link.trim().split("/").pop() ?? "");
        setError(""); setLink("");
      }}>{t("添加")}</button>
    </CxRow></CxCard>
    {error && <CxBanner tone="warn" title={error} />}
    <CxSection title={t("ChatGPT 会话索引")} count={filtered.length} aside={rows.length > 0 && <button type="button" className="cx-link" disabled={loading} onClick={() => { replaceChatHistory([]); setCopied(""); setQuery(""); setError(""); }}>{t("清空临时索引")}</button>}>
      <p className="cx-muted">{t("索引保留到窗口关闭。打开对话会跳转至 ChatGPT，需要登录可访问该对话的账号。")}</p>
      <CxCard>
        {!rows.length ? <CxEmpty title={t("查看 ChatGPT 模式下的对话")} detail={t("在 ChatGPT 的设置中导出数据，解压后选择 conversations.json 或多个分卷。这里不会自动同步云端记录。")}/> : !filtered.length ? <CxEmpty title={t("没有匹配的会话")} /> : null}
        {filtered.slice(0, limit).map(item => <CxRow key={item.id} title={item.title || t("未命名会话")} detail={[item.archived && t("已归档"), item.updated && new Date(item.updated).toLocaleString(), item.id].filter(Boolean).join(" · ")}>
          <button className="cx-secondary" type="button" onClick={async () => {
            try {
              await navigator.clipboard.writeText(`https://chatgpt.com/c/${item.id}`);
              setCopied(item.id); setError("");
            } catch { setError(t("复制失败，请重试。")); }
          }}>{copied === item.id ? t("已复制") : t("复制链接")}</button>
          <button className="cx-secondary" type="button" onClick={() => openUrl(`https://chatgpt.com/c/${item.id}`)}><ExternalLink/>{t("打开")}</button>
        </CxRow>)}
        {limit < filtered.length && <button className="cx-secondary" type="button" onClick={() => setLimit(limit + 100)}>{t("再显示 100 条")}</button>}
      </CxCard>
    </CxSection>
  </div>;
}
