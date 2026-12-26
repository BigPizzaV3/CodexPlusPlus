import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ExternalLink, FileUp } from "lucide-react";
import { t, tf } from "./i18n";
import { appConfirm } from "./app-dialog";
import { CxBanner, CxCard, CxEmpty, CxRow, CxSection, CxToolbar } from "./cx-layout";
import { matchesManagementQuery } from "./management-model";
import { addChatLinks, chatHistorySnapshot, currentChatHistory, importChatHistory, replaceChatHistory, subscribeChatHistory } from "./chatgpt-history";
import { Textarea } from "@/components/ui/textarea";

export function ChatGptHistory({ openUrl }: { openUrl: (url: string) => void }) {
  const rows = useSyncExternalStore(subscribeChatHistory, currentChatHistory);
  const [links, setLinks] = useState("");
  const [linkNotice, setLinkNotice] = useState("");
  const [copied, setCopied] = useState("");
  const [{ query, automatic }, setSearch] = useState({ query: "", automatic: false });
  const [limit, setLimit] = useState(100);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const filtered = useMemo(() => rows.filter(item => matchesManagementQuery([item.title, item.id], query)), [rows, query]);
  const [saved, setSaved] = useState(false);
  useEffect(() => { setSaved(false); }, [rows]);
  const search = (value: string, automatic = false) => {
    setSearch({ query: value, automatic });
    setLimit(100);
  };
  const clearIndex = async () => {
    const confirmed = await appConfirm(tf("将从临时索引移除全部 {0} 条会话，云端对话会保留。", [rows.length]), {
      title: t("清空临时索引"), confirmText: t("清空"), danger: true,
    });
    if (!confirmed || currentChatHistory() !== rows) return;
    replaceChatHistory([]);
    search("");
    setLinkNotice("");
    setCopied("");
    setError("");
  };
  const addLinks = () => {
    const result = addChatLinks(links);
    setLinkNotice("");
    if (result.error === "limit") {
      setError(t("每次最多添加 500 条链接，文本总长度不超过 262144 个字符。"));
      return;
    }
    if (result.error === "invalid") {
      setError(tf("请检查第 {0} 行。每行只填一个 https://chatgpt.com/c/ 链接，不含查询参数或片段。", [result.line]));
      return;
    }
    search(result.singleId ?? "", Boolean(result.singleId));
    setLinks("");
    setError("");
    if (!result.added && !result.named) {
      setLinkNotice(t("这些会话已在索引中。"));
    } else {
      setLinkNotice(tf("新增 {0} 条会话，补全 {1} 个缺失标题。", [result.added, result.named]));
    }
  };
  const readSidebar = async () => {
    const confirmed = await appConfirm(t("请先核对桌面端登录的账号。仅读取主窗口侧栏已显示的 ChatGPT 标题和会话 ID，最多 500 条。不会读取正文或请求云端记录。"), {
      title: t("从桌面侧栏导入？"), confirmText: t("导入"),
    });
    if (!confirmed || currentChatHistory() !== rows) return;
    setLinkNotice("");
    setLoading(true);
    setError("");
    try {
      const result = await importChatHistory(rows, [async () => {
        const items = await invoke<unknown[]>("import_chatgpt_sidebar");
        return items.length ? items : null;
      }]);
      if (result === "changed") {
        setError(t("会话索引已变化，请重新导入。"));
      } else if (result === "cancelled") {
        setLinkNotice(t("未找到已显示的 ChatGPT 会话。请展开桌面主窗口的聊天侧栏，或改用导出文件。"));
      } else {
        search("");
        setLinkNotice(t("已合并侧栏会话。可滚动加载更多后再次导入。"));
      }
    } catch {
      setError(t("无法读取桌面侧栏。请通过 Codex++ 启动桌面端，确认只有一个主窗口后重试。"));
    } finally {
      setLoading(false);
    }
  };
  const read = async (zip: boolean) => {
    setLinkNotice("");
    setLoading(true);
    setError("");
    try {
      const result = await importChatHistory(rows, [() => invoke("import_chatgpt_export", { zip })]);
      if (result === "cancelled") return;
      if (result === "changed") {
        setError(t("索引在读取过程中发生变化，请重新选择文件。"));
        return;
      }
      search("");
    } catch (reason) {
      setError(reason === "index_too_large" ? t("索引最多包含 50000 条会话，大小上限为 16 MiB。请分批导入并分别保存。")
        : zip ? t("无法读取 ZIP。请选择 ChatGPT 原始导出包，或解压后分批读取对话 JSON。")
        : t("无法识别对话文件，请选择 ChatGPT 导出的 conversations.json 或分卷文件。"));
    } finally {
      setLoading(false);
    }
  };
  const saveIndex = async () => {
    setLoading(true);
    setError("");
    try {
      const written = await invoke<boolean>("save_chatgpt_index", { rows: chatHistorySnapshot(rows) });
      setSaved(written && currentChatHistory() === rows);
    } catch (reason) {
      setError(reason === "index_too_large" ? t("索引最多包含 50000 条会话，大小上限为 16 MiB。请移除部分条目后再保存。")
        : t("索引保存失败。请使用新的 JSON 文件名，并检查磁盘空间和写入权限。"));
    } finally {
      setLoading(false);
    }
  };
  return <div className="cx-page cx-sessions">
    <CxToolbar query={query} onQuery={search} placeholder={t("搜索标题或会话 ID")}>
      <button type="button" className="cx-secondary" disabled={loading} onClick={() => void readSidebar()}>{t("从桌面侧栏导入")}</button>
      <button type="button" className="cx-secondary" disabled={loading} onClick={() => void read(true)}><FileUp />{t("导入 ZIP")}</button>
      <button type="button" className="cx-secondary" disabled={loading} onClick={() => void read(false)}>{t("读取 JSON")}</button>
    </CxToolbar>
    <CxCard><CxRow className="cx-chat-link" title={t("添加会话地址")}
      detail={t("每行一个链接。可在地址前写标题，用空格分隔，也可粘贴 Markdown 链接。")}>
      <Textarea aria-label={t("添加会话地址")} rows={2} className="min-h-16 min-w-0 flex-1 resize-y" spellCheck={false} autoComplete="off"
        placeholder={t("标题 https://chatgpt.com/c/…")}
        disabled={loading} value={links} onChange={event => { setLinks(event.currentTarget.value); setLinkNotice(""); setError(""); }} />
      <button className="cx-secondary" type="button" disabled={loading || !links.trim()} onClick={addLinks}>{t("添加")}</button>
    </CxRow></CxCard>
    {linkNotice && <p role="status" className="cx-set-note">{linkNotice}</p>}
    {error && <CxBanner tone="warn" title={error} />}
    <CxSection title={t("ChatGPT 会话索引")} count={filtered.length} aside={rows.length > 0 && <>
      <button type="button" className="cx-link" disabled={loading} onClick={() => void saveIndex()}>{t("另存索引")}</button>
      <button type="button" className="cx-link" disabled={loading} onClick={() => void clearIndex()}>{t("清空临时索引")}</button>
    </>}>
      <p className="cx-set-note">{t("索引仅保留到关闭窗口或切换管理器账号。另存会将全部标题、ID、时间和归档状态写入明文 JSON，可稍后重新读取。")}</p>
      {loading && <p role="status" className="cx-set-note">{t("处理中…")}</p>}
      {saved && <p role="status" className="cx-set-note">{t("索引已保存")}</p>}
      <CxCard>
        {!rows.length ? <CxEmpty title={t("查看 ChatGPT 模式下的对话")} detail={t("可从桌面侧栏导入已显示的会话。查看完整历史时，请选择 ChatGPT 导出的原始 ZIP 或 conversations.json 分卷。")}/> : !filtered.length ? (
          <CxEmpty title={t("没有匹配的会话")}><button className="cx-secondary" onClick={() => search("")} type="button">{t("清除搜索")}</button></CxEmpty>
        ) : null}
        {filtered.slice(0, limit).map(item => <CxRow key={item.id} title={item.title || t("未命名会话")} detail={[item.archived && t("已归档"), item.updated && new Date(item.updated).toLocaleString(), item.id].filter(Boolean).join(" · ")}>
          <button className="cx-link" type="button" disabled={loading} title={t("只移除本地索引，不影响云端对话。")}
            onClick={() => {
              replaceChatHistory(rows.filter(row => row.id !== item.id));
              if (automatic && query === item.id) search("");
              setLinkNotice(t("已从临时索引移除，云端对话未变更。"));
            }}>{t("从索引移除")}</button>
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
