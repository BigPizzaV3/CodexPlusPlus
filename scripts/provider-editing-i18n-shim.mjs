// 注入页打包供应商编辑函数时替换 @/i18n：中文界面原文直出，英文界面委托给注入页词典翻译。
export function t(zh) {
  const translate = globalThis.__codexPlusTranslateText;
  return typeof translate === "function" ? translate(zh) : zh;
}

export function tf(key, args) {
  const translateTemplate = globalThis.__codexPlusTranslateTemplate;
  if (typeof translateTemplate === "function") return translateTemplate(key, args);
  return String(key).replace(/\{(\d+)\}/g, (match, index) => {
    const value = args[Number(index)];
    return value === undefined || value === null ? match : String(value);
  });
}
