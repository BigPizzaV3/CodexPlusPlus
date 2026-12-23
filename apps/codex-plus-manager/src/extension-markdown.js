/**
 * 拓展 README 的 Markdown 渲染。原样先转义，原始 HTML 一律当文字显示（HTML 注释直接去掉）；
 * 链接只放行 http(s)、mailto 和页内锚点，图片只放行 https、常见图片 data URL 和包内 `assets/` 资源
 * （`options.assets`：后台随 README 给的 路径 → data URL）。覆盖 README 常用语法：标题（含 Setext）、段落、
 * 无序/有序/任务列表（可嵌套）、引用、围栏/缩进代码块、表格、分隔线，行内代码、粗体、斜体、删除线、链接、图片、自动链接、换行。
 */
export function renderCodexPlusMarkdown(source, options = {}) {
  const escapeHtml = (value) => String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;").replaceAll('"', "&quot;").replaceAll("'", "&#39;");
  const assets = options.assets && typeof options.assets === "object" ? options.assets : {};
  const text = String(source || "").replace(/\0/g, "").replace(/\r\n?/g, "\n").replace(/<!--[\s\S]*?-->/g, "").replace(/\t/g, "    ");
  const slugs = new Map();
  const slug = (value) => {
    const base = String(value).toLowerCase().replace(/<[^>]*>/g, "").replace(/&[a-z#0-9]+;/g, "").trim()
      .replace(/[^\p{L}\p{N}\s-]/gu, "").replace(/\s+/g, "-") || "section";
    const count = slugs.get(base) || 0;
    slugs.set(base, count + 1);
    return count ? `${base}-${count}` : base;
  };
  const safeHref = (url) => {
    const value = String(url || "").trim();
    if (value.includes("\0")) return null;
    if (/^(https?:|mailto:)/i.test(value)) return { href: value, external: true };
    if (/^#[^\s]*$/.test(value)) return { anchor: value.slice(1) };
    return null;
  };
  const safeSrc = (url) => {
    const value = String(url || "").trim();
    if (value.includes("\0")) return "";
    if (/^https:\/\//i.test(value) || /^data:image\/(png|jpe?g|gif|webp);base64,[a-z0-9+/=]+$/i.test(value)) return value;
    const relative = value.replace(/^\.?\//, "");
    if (Object.hasOwn(assets, relative) && typeof assets[relative] === "string") return assets[relative];
    if (options.baseUrl && !/^(?:[a-z][\w+.-]*:|[/\\])/i.test(value) && !/^(?:[a-z][\w+.-]*:|[/\\])/i.test(relative)) {
      try {
        const resolved = new URL(relative, options.baseUrl);
        if (resolved.href.startsWith(options.baseUrl)) return resolved.href;
      } catch {
        return "";
      }
    }
    return "";
  };

  const inline = (raw, stash = []) => {
    const keep = (html) => `\u0000${stash.push(html) - 1}\u0000`;
    // 行内标记只能在文本里还原，不允许把暂存的 HTML 插入属性。
    const attr = (value) => escapeHtml(value.replace(/\0\d+\0/g, ""));
    let value = String(raw);
    value = value.replace(/(`+)([\s\S]*?[^`])\1(?!`)/g, (_, _ticks, code) => keep(`<code>${escapeHtml(code.trim())}</code>`));
    value = value.replace(/\\([\\`*_{}\[\]()#+\-.!|~<>])/g, (_, char) => keep(escapeHtml(char)));
    value = value.replace(/!\[([^\]]*)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))+)>?(?:\s+"([^"]*)")?\s*\)/g, (_, alt, url, title) => {
      const src = safeSrc(url);
      if (!src) return keep(escapeHtml(alt));
      return keep(`<img src="${escapeHtml(src)}" alt="${attr(alt)}"${title ? ` title="${attr(title)}"` : ""} loading="lazy" referrerpolicy="no-referrer" />`);
    });
    value = value.replace(/<(https?:\/\/[^\s>\0]+)>/g, (_, url) => keep(`<a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(url)}</a>`));
    value = value.replace(/\[((?:[^\[\]]|\[[^\]]*\])+)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))+)>?(?:\s+"([^"]*)")?\s*\)/g, (_, label, url) => {
      const link = safeHref(url);
      const body = inline(label, stash);
      if (!link) return keep(body);
      if (link.anchor !== undefined) return keep(`<a href="#" data-codex-plus-md-anchor="${escapeHtml(link.anchor)}">${body}</a>`);
      return keep(`<a href="${escapeHtml(link.href)}" target="_blank" rel="noreferrer">${body}</a>`);
    });
    value = value.replace(/https?:\/\/[^\s<>()\u0000]+[^\s<>()\u0000.,;:!?'"]/g, (url) => keep(`<a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(url)}</a>`));
    value = escapeHtml(value)
      .replace(/(\*\*|__)(?=\S)([\s\S]*?\S)\1/g, "<strong>$2</strong>")
      .replace(/~~(?=\S)([\s\S]*?\S)~~/g, "<del>$1</del>")
      .replace(/\*(?=[^\s*])([\s\S]*?[^\s*])\*/g, "<em>$1</em>")
      .replace(/(^|[^\p{L}\p{N}_])_(?=\S)([\s\S]*?\S)_(?![\p{L}\p{N}_])/gu, "$1<em>$2</em>")
      .replace(/(?: {2,}|\\)\n/g, "<br />")
      .replace(/\n/g, " ");
    return value.replace(/\u0000(\d+)\u0000/g, (_, index) => stash[Number(index)]);
  };

  const fenceRe = /^ {0,3}(`{3,}|~{3,})\s*([^`\s]*)/;
  const headingRe = /^ {0,3}(#{1,6})(?:\s+(.*?))?\s*#*\s*$/;
  const hrRe = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/;
  const listRe = /^( *)([-*+]|\d{1,9}[.)])(?:\s+(.*)|$)/;
  const quoteRe = /^ {0,3}>/;
  const tableSepRe = /^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*\|?\s*$/;
  const leading = (line) => line.match(/^ */)[0].length;
  const isBlockStart = (line) => fenceRe.test(line) || headingRe.test(line) || hrRe.test(line) || listRe.test(line) || quoteRe.test(line);
  const splitRow = (line) => line.trim().replace(/\\\|/g, "\0").replace(/^\||\|$/g, "")
    .split("|").map((cell) => cell.trim().replaceAll("\0", "|"));

  const blocks = (lines, depth = 0) => {
    if (depth >= 32) return escapeHtml(lines.join("\n"));
    const out = [];
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (!line.trim()) { i++; continue; }
      const fence = line.match(fenceRe);
      if (fence) {
        const marker = fence[1];
        const body = [];
        i++;
        while (i < lines.length && !new RegExp(`^ {0,3}${marker[0] === "`" ? "`" : "~"}{${marker.length},}\\s*$`).test(lines[i])) body.push(lines[i++]);
        i++;
        const lang = fence[2] ? ` data-lang="${escapeHtml(fence[2])}"` : "";
        out.push(`<pre><code${lang}>${escapeHtml(body.join("\n"))}</code></pre>`);
        continue;
      }
      if (leading(line) >= 4) {
        const body = [];
        while (i < lines.length && (leading(lines[i]) >= 4 || !lines[i].trim())) body.push(lines[i++].slice(4));
        while (body.length && !body[body.length - 1].trim()) body.pop();
        out.push(`<pre><code>${escapeHtml(body.join("\n"))}</code></pre>`);
        continue;
      }
      const heading = line.match(headingRe);
      if (heading) {
        const level = heading[1].length;
        const html = inline(heading[2] || "");
        out.push(`<h${level} id="codex-plus-md-${escapeHtml(slug(html))}">${html}</h${level}>`);
        i++;
        continue;
      }
      if (hrRe.test(line)) { out.push("<hr />"); i++; continue; }
      if (quoteRe.test(line)) {
        const body = [];
        while (i < lines.length && lines[i].trim() && (quoteRe.test(lines[i]) || !isBlockStart(lines[i]))) {
          body.push(lines[i].replace(/^ {0,3}> ?/, ""));
          i++;
        }
        out.push(`<blockquote>${blocks(body, depth + 1)}</blockquote>`);
        continue;
      }
      const list = line.match(listRe);
      if (list) {
        const indent = list[1].length;
        const ordered = /\d/.test(list[2]);
        const start = ordered ? parseInt(list[2], 10) : 1;
        const items = [];
        let loose = false;
        while (i < lines.length) {
          if (!lines[i].trim()) {
            let next = i;
            while (next < lines.length && !lines[next].trim()) next++;
            const sibling = lines[next]?.match(listRe);
            if (!sibling || sibling[1].length !== indent || /\d/.test(sibling[2]) !== ordered) break;
            loose = true;
            i = next;
          }
          const item = lines[i].match(listRe);
          if (!item || item[1].length !== indent || /\d/.test(item[2]) !== ordered) break;
          const contentIndent = item[1].length + item[2].length + 1;
          const body = [item[3] || ""];
          i++;
          while (i < lines.length) {
            const current = lines[i];
            if (!current.trim()) {
              let next = i;
              while (next < lines.length && !lines[next].trim()) next++;
              if (next < lines.length && leading(lines[next]) > indent && !(listRe.test(lines[next]) && leading(lines[next]) === indent)) {
                body.push("");
                loose = true;
                i++;
                continue;
              }
              break;
            }
            if (leading(current) > indent) { body.push(current.slice(Math.min(leading(current), contentIndent))); i++; continue; }
            if (!isBlockStart(current) && !(i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && current.includes("|"))) { body.push(current.trim()); i++; continue; }
            break;
          }
          items.push(body);
        }
        const html = items.map((body) => {
          let first = body[0];
          let check = "";
          const task = first.match(/^\[([ xX])\]\s+/);
          if (task) {
            check = `<input type="checkbox" disabled${task[1] === " " ? "" : " checked"} /> `;
            first = first.slice(task[0].length);
          }
          let content = blocks([first, ...body.slice(1)], depth + 1);
          if (!loose) content = content.replace(/<p>([\s\S]*?)<\/p>/g, "$1");
          return `<li${task ? ' class="codex-plus-markdown-task"' : ""}>${check}${content}</li>`;
        }).join("");
        out.push(ordered ? `<ol${start !== 1 ? ` start="${start}"` : ""}>${html}</ol>` : `<ul>${html}</ul>`);
        continue;
      }
      if (line.includes("|") && i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && lines[i + 1].includes("-")) {
        const head = splitRow(line);
        const aligns = splitRow(lines[i + 1]).map((cell) => (cell.startsWith(":") && cell.endsWith(":") ? "center" : cell.endsWith(":") ? "right" : cell.startsWith(":") ? "left" : ""));
        i += 2;
        const rows = [];
        while (i < lines.length && lines[i].trim() && lines[i].includes("|")) rows.push(splitRow(lines[i++]));
        const cell = (tag, value, index) => `<${tag}${aligns[index] ? ` style="text-align:${aligns[index]}"` : ""}>${inline(value || "")}</${tag}>`;
        out.push(`<div class="codex-plus-markdown-table"><table><thead><tr>${head.map((value, index) => cell("th", value, index)).join("")}</tr></thead><tbody>${rows.map((row) => `<tr>${head.map((_, index) => cell("td", row[index], index)).join("")}</tr>`).join("")}</tbody></table></div>`);
        continue;
      }
      const paragraph = [];
      while (i < lines.length && lines[i].trim()) {
        if (paragraph.length && /^ {0,3}(=+|-+)\s*$/.test(lines[i])) break;
        if (paragraph.length && (isBlockStart(lines[i]) || (lines[i].includes("|") && i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && lines[i + 1].includes("-")))) break;
        paragraph.push(paragraph.length ? lines[i].replace(/^ +/, "") : lines[i].trim());
        i++;
      }
      const setext = i < lines.length ? lines[i].match(/^ {0,3}(=+|-+)\s*$/) : null;
      if (setext && paragraph.length) {
        const level = setext[1][0] === "=" ? 1 : 2;
        const html = inline(paragraph.join("\n"));
        out.push(`<h${level} id="codex-plus-md-${escapeHtml(slug(html))}">${html}</h${level}>`);
        i++;
        continue;
      }
      out.push(`<p>${inline(paragraph.join("\n"))}</p>`);
    }
    return out.join("");
  };
  return blocks(text.split("\n"));
}

// 本机封面使用带文件版本的引用；只缓存最近的图片，失败后允许重试。
const extensionPreviews = new Map();
export async function loadExtensionPreview(src, request) {
  if (!src.startsWith("codexpp-preview:")) return src;
  const existing = extensionPreviews.get(src);
  if (existing) return existing;
  const pending = request("preview", { src }).then(({ url }) => url);
  extensionPreviews.set(src, pending);
  if (extensionPreviews.size > 16) extensionPreviews.delete(extensionPreviews.keys().next().value);
  try {
    return await pending;
  } catch (error) {
    if (extensionPreviews.get(src) === pending) extensionPreviews.delete(src);
    throw error;
  }
}
