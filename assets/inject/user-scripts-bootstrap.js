(() => {
  if (window.top !== window || window.self !== window || !window.electronBridge || !/^app:\/\/\-\//i.test(window.location.href)) return;
  if (window.__codexPlusUserScriptsBootstrap) return;
  window.__codexPlusUserScriptsBootstrap = true;
  const load = () => window.dispatchEvent(new Event("codex-plus-load-user-scripts"));
  const loadWhenApiReady = () => {
    if (window.codexPlus) load();
    else window.addEventListener("codex-plus-extension-api-ready", load, { once: true });
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", loadWhenApiReady, { once: true });
  } else loadWhenApiReady();
})();
