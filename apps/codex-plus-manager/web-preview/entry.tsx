import { createRoot } from "react-dom/client";
import "./tailwind-source.css";
import "@fontsource/jetbrains-mono";

const previewLanguage = new URLSearchParams(window.location.search).get("lang");
if (previewLanguage === "en" || previewLanguage === "zh") {
  window.localStorage.setItem("codex-plus-lang", previewLanguage);
}

async function start() {
  const app = document.getElementById("app");
  if (!(app instanceof HTMLElement)) return;
  if (window.location.hash === "#flow-demo") {
    const { FlowDemo } = await import("./FlowDemo");
    createRoot(app).render(<FlowDemo />);
    return;
  }
  // 和正式版 main.tsx 一样，渲染前先加载英文词典（只有英文才加载）；不等它，?lang=en 首屏全是中文。
  const { loadLanguagePack } = await import("../src/i18n");
  await loadLanguagePack();
  if (new URLSearchParams(window.location.search).has("flowPreview")) {
    window.localStorage.setItem("codex-plus-tray-tab", "flow");
  }
  // 和正式版 main.tsx 一样，`#tray-panel` 打开托盘快捷面板。
  if (window.location.hash === "#tray-panel") {
    const { TrayPanel } = await import("../src/TrayPanel");
    // 和正式版一样加载 Cursor 风格层（main.tsx 里是全局导入，托盘窗口也用它）。
    await import("../src/cursor-ui.css");
    await import("../src/cx-tray.css");
    createRoot(app).render(<TrayPanel />);
    return;
  }
  const { App } = await import("../src/App");
  // 和正式版 main.tsx 一样，先补齐按需页面共用的组件样式，再加载 Cursor 风格层，避免首屏缺少 .gw-switch 等规则。
  await Promise.all([
    import("../src/HubOverview.css"),
    import("../src/GatewayPage.css"),
    import("../src/ProviderQuotaPanel.css"),
    import("../src/ProviderFormDialog.css"),
    import("../src/NativeAuthControls.css"),
    import("../src/CommunityExtensionsPanel.css"),
    import("../src/ManagementPages.css"),
  ]);
  await import("../src/cursor-ui.css");
  await Promise.all([import("../src/cx-pages-gateway.css"), import("../src/cx-pages-resources.css"), import("../src/cx-pages-agents.css"), import("../src/cx-pages-settings.css")]);
  // 和正式版 main.tsx 一样判断是否去掉系统标题栏；预览里用 ?macTitlebar=1 模拟。
  const { applyMacTitlebarClass } = await import("../src/mac-titlebar");
  applyMacTitlebarClass();
  createRoot(app).render(<App />);
}

void start();
