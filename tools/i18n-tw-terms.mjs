// 繁中術語覆蓋共用模組：在 OpenCC s2twp 转换之后统一套用，供所有产生繁中文本的产线
// （tools/i18n-gen-zh-tw.mjs、tools/i18n-catalog-tw.mjs、scripts/assemble-inject-i18n-tw.mjs）
// 使用，保证管理器词典、catalog 的 Tw 字段与注入页词典用词一致。
//
// s2twp 已覆盖多数台湾地区用语（设置→設定、登录→登入、托盘→托盤 等），但以下项目用词
// 不在它的词库里，按产品约定在这里替换（匹配对象是 post-twp 文本）：
//   拓展→擴充套件、通用→全域、配置→組態、常規→一般、桌寵→寵物、拖拽→拖曳、
//   雲會話→雲端會話、托盤圖示→系統匣圖示、本地→本機、訪問→存取、皮膚→主題、
//   口令→密碼、自定義→自訂、安裝包下載源→安裝來源、憑據→憑證、導航行→導航列、
//   多開→多重啟動、賬號→帳號、許可權→權限（後兩條是 s2twp 自身把簡中「账号/权限」
//   輸出成「賬號/許可權」，與臺灣慣用詞不符，在此覆正）。
// 注意：裸「托盤」（托盘，如「最小化到托盤」）保留原样，只替换「托盤圖示」复合词。
// 「皮膚主題」（简中「皮肤主题」）先去重为「主題」，再走「皮膚→主題」，避免产出「主題主題」。
//
// 「應用」特殊处理：简中源文「应用」有动词（apply）与名词（app）两义，s2twp 都输出「應用」。
// 规则：整串是状态词/Apply 按钮（應用/應用中/應用失敗/已應用/待應用）不轉；命中動詞或
// 引號按鈕上下文（APPLY_PROTECT_PATTERNS）不轉；「應用程序」（简中「应用进程」，系统进程）
// 不轉；其余出现处按名词「app」转为「應用程式」。

const TERM_REPLACEMENTS = [
  // 去重要先于「皮膚→主題」：「皮膚主題」整体收成「主題」。
  ["皮膚主題", "主題"],
  ["拓展", "擴充套件"],
  ["通用", "全域"],
  ["配置", "組態"],
  ["常規", "一般"],
  ["桌寵", "寵物"],
  ["拖拽", "拖曳"],
  ["雲會話", "雲端會話"],
  ["托盤圖示", "系統匣圖示"],
  ["本地", "本機"],
  ["訪問", "存取"],
  ["皮膚", "主題"],
  ["口令", "密碼"],
  ["自定義", "自訂"],
  ["安裝包下載源", "安裝來源"],
  ["憑據", "憑證"],
  ["導航行", "導航列"],
  ["多開", "多重啟動"],
  ["賬號", "帳號"],
  ["許可權", "權限"],
];

// 「應用」作动词/状态词的整串（含 Apply 按钮），保持不变。
const APPLY_EXACT_KEEP = new Set(["應用", "應用中", "應用失敗", "已應用", "待應用"]);

// 「應用」不能当作「app」的动词/引用语境界定；匹配区间覆盖到某次出现时该次保留。
const APPLY_PROTECT_PATTERNS = [
  /「應用」/g, /“應用”/g, // 引号里的按钮名，如「点『应用』读取新数据库」
  /應用程序/g,           // 简中「应用进程」：系统进程，不是 app
  /無法應用/g,           // 如「無法應用顯示設定」
  /應用到/g, /應用所選/g, /應用當前/g, /應用本機/g, /應用登入/g, // 动词 + 宾语（「本地」已被术语表转成「本機」）
  /後應用/g, /再應用/g, /並應用/g, /重新應用/g, /時應用/g,       // 状语后置动词，如「重啟後應用」「接入後再應用」
];

/** 把 post-twp 文本里的「應用」（名词 = app）换成「應用程式」，动词/引用语境的按上面的规则保留。 */
function applyAppTerm(text) {
  if (APPLY_EXACT_KEEP.has(text)) return text;
  if (!text.includes("應用")) return text;
  const protect = [];
  for (const re of APPLY_PROTECT_PATTERNS) {
    for (const match of text.matchAll(re)) protect.push([match.index, match.index + match[0].length]);
  }
  let out = "";
  let i = 0;
  for (;;) {
    const idx = text.indexOf("應用", i);
    if (idx === -1) break;
    out += text.slice(i, idx);
    const kept = protect.some(([start, end]) => idx >= start && idx < end);
    out += kept ? "應用" : "應用程式";
    i = idx + "應用".length;
  }
  return out + text.slice(i);
}

/** 对一条已经过 s2twp 转换的文本套用繁中术语覆盖；非字符串原样返回。 */
export function applyTwTerms(text) {
  if (typeof text !== "string" || !text) return text;
  let out = text;
  for (const [from, to] of TERM_REPLACEMENTS) {
    if (out.includes(from)) out = out.split(from).join(to);
  }
  return applyAppTerm(out);
}
