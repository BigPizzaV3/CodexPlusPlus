import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { renderCodexPlusMarkdown } from "./extension-markdown.js";
import { t } from "./i18n";
import { errorText } from "./lib/utils";

export type ExtensionReadmeSource = { key: string } | { repo: string; sha?: string };
type Readme = { markdown: string; assets: Record<string, string>; baseUrl?: string; truncated: boolean };

export function ExtensionReadme({ source, onPreview }: {
  source: ExtensionReadmeSource;
  onPreview: (url: string) => void;
}) {
  const [content, setContent] = useState<{ html: string; truncated: boolean }>();
  const [error, setError] = useState("");
  const [attempt, setAttempt] = useState(0);
  const key = "key" in source ? source.key : "";
  const repo = "repo" in source ? source.repo : "";
  const sha = "sha" in source ? source.sha : undefined;
  useEffect(() => {
    let active = true;
    setError("");
    setContent(undefined);
    const payload = key ? { key } : { repo, sha };
    void invoke<Readme>("extension_community_request", { action: "readme", payload }).then((doc) => {
      if (active) setContent({ html: renderCodexPlusMarkdown(doc.markdown, doc), truncated: doc.truncated });
    }).catch((failure) => {
      if (active) setError(errorText(failure));
    });
    return () => { active = false; };
  }, [key, repo, sha, attempt]);

  if (error && !content) return <div role="alert" className="community-ext-notice is-error">{error} <button type="button" onClick={() => setAttempt(attempt + 1)}>{t("重试")}</button></div>;
  if (!content) return <p role="status">{t("正在读取 README…")}</p>;
  if (!content.html) return <p>{t("这个拓展没有提供 README。")}</p>;
  return (
    <>
      {error ? <div role="alert" className="community-ext-notice is-error">{error}</div> : null}
      <div
        className="codex-plus-markdown"
        dangerouslySetInnerHTML={{ __html: content.html }}
        onClick={(event) => {
          const node = event.target as HTMLElement;
          const link = node.closest("a");
          if (link) {
            event.preventDefault();
            const anchor = link.dataset.codexPlusMdAnchor;
            if (anchor !== undefined) {
              event.currentTarget.querySelector(`#${CSS.escape(`codex-plus-md-${anchor}`)}`)?.scrollIntoView({ block: "nearest" });
            } else {
              setError("");
              void invoke<{ status: string; message: string }>("open_external_url", { url: link.href }).then((result) => {
                if (result.status === "failed") setError(result.message);
              }, (failure) => setError(errorText(failure)));
            }
          } else if (node instanceof HTMLImageElement) {
            onPreview(node.src);
          }
        }}
      />
      {content.truncated ? <p>{t("README 过长，仅显示部分内容。")}</p> : null}
    </>
  );
}
