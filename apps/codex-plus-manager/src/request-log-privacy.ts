// 只处理展示、复制和编辑用的副本。带占位符的正文不能作为重放参数。
export const CREDENTIAL_MASK = "[REDACTED]";

const credentialName = /(?:proxy[-_]?)?authorization|(?:set[-_]?)?cookie|(?:x[-_]?(?:goog[-_]?)?)?api[-_ ]?key|key|(?:access|refresh|id|auth|session|bearer)?[-_]?token|(?:client[-_]?)?secret|password|passwd|private[-_]?key|credentials?|auth|signature/i;
const credentialField = new RegExp(`^(?:${credentialName.source})$`, "i");
const assignment = new RegExp(String.raw`(\b(?:${credentialName.source})["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"?|'[^']*'?|[^\s,;&"'}]+)`, "gi");

// 只展示排查协议与版本需要的头，避免意外回显身份、会话或自定义认证头。
const displayHeaders = new Set([
  "accept", "content-type", "user-agent", "version", "originator", "anthropic-version",
  "anthropic-beta", "openai-beta", "x-codex-beta-features", "x-codex-plus-replay",
  "x-stainless-arch", "x-stainless-lang", "x-stainless-os", "x-stainless-package-version",
  "x-stainless-runtime", "x-stainless-runtime-version",
]);

export function canDisplayRequestHeader(name: string): boolean {
  return displayHeaders.has(name.toLowerCase());
}

// 还要覆盖错误消息、SSE 片段、截断的 JSON 和嵌在普通字符串中的凭据。
function maskText(text: string): string {
  return text
    .replace(/(https?:\/\/)[^\s/"'?#]+@/gi, `$1${CREDENTIAL_MASK}@`)
    .replace(/\b(?:Bearer|Basic)\s+[\w.+/~=-]+/gi, CREDENTIAL_MASK)
    .replace(/\b(?:sk-|gh[pousr]_|github_pat_|AIza|xox[baprs]-)[\w-]{6,}/g, CREDENTIAL_MASK)
    .replace(/\beyJ[\w-]+\.[\w-]+\.[\w-]+/g, CREDENTIAL_MASK)
    .replace(/(\b(?:set-cookie|cookie)\s*:\s*)[^\r\n]+/gi, `$1${CREDENTIAL_MASK}`)
    .replace(assignment, `$1"${CREDENTIAL_MASK}"`);
}

export function maskRequestText(text: string): string {
  // 同时处理 JSON 转义的字符串和嵌套鉴权字段，未命中时保留原始排版和数值精度。
  if (/^\s*[\[{]/.test(text)) {
    try {
      let changed = false;
      const parsed = JSON.parse(text, (key, value) => {
        const safe = credentialField.test(key) ? CREDENTIAL_MASK : typeof value === "string" ? maskText(value) : value;
        if (safe !== value) changed = true;
        return safe;
      });
      return changed ? JSON.stringify(parsed) : text;
    } catch {
      // 非完整 JSON 仍按文本过滤。
    }
  }
  return maskText(text);
}

export function requestPathLabel(path: string): string {
  return maskRequestText(path.split(/[?#]/, 1)[0]);
}
