// 旧版系统 WebKit 的 API 兜底必须最先执行（#2753），见 legacy-webkit.ts。
import "./legacy-webkit";
import { Component, type ComponentType, type ErrorInfo, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { loadLanguagePack } from "./i18n";
import { applyMacTitlebarClass } from "./mac-titlebar";
/* 各窗口的界面按需加载（见文末）；样式仍在这里一次引入，并保持原来的层叠顺序：
   以前 App / 悬浮预览 / 托盘面板是静态引入的，它们各自引的样式排在 styles.css 前面。
   拆成按需加载后要在这里按原顺序先列出来，否则这些样式会跑到 cursor-ui.css 后面去，压掉覆盖规则。 */
import "./flow-provider-colors.css";
import "./RequestFlow.css";
import "./ProviderQuotaPanel.css";
import "./ProviderFormDialog.css";
import "./NativeAuthControls.css";
import "./HubOverview.css";
import "./ManagementPages.css";
import "./ToolPages.css";
import "./AgentCollaborationPage.css";
import "./DshPluginsPanel.css";
import "./ConfigDoctorPanel.css";
import "./CommunityExtensionsPanel.css";
import "./GatewayPage.css";
import "./OnboardingTour.css";
import "./OnboardingSetup.css";
import "./ComputerUsePage.css";
import "./PluginMarketScreen.css";
import "./SkillSourceMatchDrawer.css";
import "./CuPipWindow.css";
import "./TrayPanel.css";
import "./styles.css";
// Cursor 风格层必须最后加载，压过前面的组件样式。
import "./cursor-ui.css";
import "./cx-pages-gateway.css";
import "./cx-pages-resources.css";
import "./cx-pages-agents.css";
import "./cx-pages-settings.css";
import "./cx-tray.css";
import "./display-preferences.css";
import { loadDisplayPreferences } from "./display-preferences";
import { applyManagerDisplay, setInitialDisplayReady } from "./DisplaySettings";
import { installSwitchOnlyClicks } from "./switch-only";
import { applyResolvedTheme, loadThemePreference, resolveTheme, systemPrefersDark } from "./theme-mode";

/* ── Bundled fonts (offline, no Google Fonts request) ──
     Fontsource packages ship woff2 files that Vite bundles into dist/.
     CSS @font-face declarations are injected at build time.
     界面字体已对齐 DSH：改走系统字体栈（--font-sans），不再打包 Inter；
     这里只保留 DSH 代码字体栈里排第二的 JetBrains Mono 作等宽回退，且只要拉丁字符 400 字重：
     其他字符集（西里尔、希腊、越南）和字重交给后面的系统等宽字体。      */
import "@fontsource/jetbrains-mono/latin-400.css";

/**
 * 启动兜底：渲染期抛错时 React 会卸掉整棵树，窗口只剩深色底，看起来就是「黑屏」（#2753）。
 * 这里接住错误，显示原因和重新加载按钮。样式全部内联，不依赖 styles.css 是否生效。
 */
class StartupErrorBoundary extends Component<{ children: ReactNode }, { error: Error | null }> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: unknown) {
    return { error: error instanceof Error ? error : new Error(String(error)) };
  }

  componentDidCatch(error: unknown, info: ErrorInfo) {
    console.error("[Codex++] 界面渲染失败", error, info.componentStack);
  }

  render() {
    const { error } = this.state;
    if (!error) return this.props.children;
    return (
      <div className="startup-error-fallback" role="alert">
        <style>{`
          .startup-error-fallback {
            box-sizing: border-box;
            min-height: 100vh;
            padding: 32px;
            background: #111318;
            color: #e8e9ed;
            font: 14px/1.6 -apple-system, BlinkMacSystemFont, sans-serif;
          }
          .startup-error-fallback h1 { margin: 0 0 8px; font-size: 18px; }
          .startup-error-fallback p { margin: 0 0 12px; color: #a9adb8; }
          .startup-error-fallback pre {
            margin: 0 0 16px;
            padding: 12px;
            max-height: 40vh;
            overflow: auto;
            white-space: pre-wrap;
            word-break: break-all;
            border-radius: 8px;
            background: #1b1e25;
            color: #f2b8b5;
            font: 12px/1.5 monospace;
          }
          .startup-error-fallback button {
            padding: 6px 14px;
            border: 1px solid #3a3f4b;
            border-radius: 6px;
            background: #2a2f3a;
            color: #e8e9ed;
            cursor: pointer;
          }
          @media (prefers-color-scheme: light) {
            .startup-error-fallback { background: #ffffff; color: #18181b; }
            .startup-error-fallback p { color: #52525b; }
            .startup-error-fallback pre { background: #f4f4f5; color: #b91c1c; border: 1px solid #e4e4e7; }
            .startup-error-fallback button { border-color: #d4d4d8; background: #f4f4f5; color: #18181b; }
          }
        `}</style>
        <h1>Codex++ 界面加载失败 / Codex++ failed to load</h1>
        <p>
          可以先重新加载；如果仍然失败，请将系统（如 macOS）更新到最新版本，并把下面的错误信息附到 GitHub issue 里。
          <br />
          Try reloading. If it keeps failing, update your OS (e.g. macOS) to the latest version and attach the error below to a GitHub issue.
        </p>
        <pre>{error.stack || error.message || String(error)}</pre>
        <button onClick={() => window.location.reload()} type="button">
          重新加载 / Reload
        </button>
      </div>
    );
  }
}

/** 按需加载失败（例如构建产物缺了分块）时交给 StartupErrorBoundary 显示原因。 */
function LoadFailure({ error }: { error: unknown }): never {
  throw error instanceof Error ? error : new Error(String(error));
}

/**
 * 同一个前端也用于 Computer Use 的悬浮预览窗口（`#cu-pip`）和托盘快捷面板（`#tray-panel`）。
 * 按窗口只加载自己的界面：托盘面板常驻在后台，不用再解析整个管理器。
 */
function loadWindowRoot(hash: string): Promise<ComponentType> {
  if (hash === "#tray-panel") return import("./TrayPanel").then((module) => module.TrayPanel);
  if (hash === "#cu-pip") return import("./CuPipWindow").then((module) => module.CuPipWindow);
  return import("./App").then((module) => module.App);
}

const app = document.getElementById("app");

if (app instanceof HTMLElement) {
  const hash = window.location.hash;
  // 开关行只有开关本身可点：所有窗口统一拦掉 label 的整行切换。
  installSwitchOnlyClicks();
  // 只有主窗口去掉了系统标题栏；托盘面板、悬浮预览本来就没有标题栏。
  if (hash !== "#tray-panel" && hash !== "#cu-pip") {
    applyMacTitlebarClass();
    applyResolvedTheme(resolveTheme(loadThemePreference(), systemPrefersDark()));
    const display = loadDisplayPreferences();
    document.documentElement.dataset.managerDensity = display.density;
    if (display.zoom !== 100) {
      setInitialDisplayReady(applyManagerDisplay(display).catch(() => {}));
    }
  }
  const root = createRoot(app);
  // 英文词典和窗口界面一起加载，都到了再渲染第一帧（不会先闪一下中文）。
  Promise.all([loadWindowRoot(hash), loadLanguagePack()])
    .then(([Root]) => {
      root.render(
        <StartupErrorBoundary>
          <Root />
        </StartupErrorBoundary>,
      );
    })
    .catch((error: unknown) => {
      root.render(
        <StartupErrorBoundary>
          <LoadFailure error={error} />
        </StartupErrorBoundary>,
      );
    });
}
