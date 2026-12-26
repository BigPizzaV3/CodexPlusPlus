/** 「本地服务」页顶部的三个页签：总览、服务与接入、路由（供应商在各 Agent 自己的页面管理，服务设置已并入「服务与接入」）。
 * 每个页签是一条路由（见 routes.ts 的 localServiceRoutes），侧栏里只有一个「本地服务」入口，和「用量」的做法一样。 */
import { t } from "./i18n";
import { localServiceRoutes, routeTitle, type Route } from "./routes";
import { onTabListKeyDown } from "./tablist-keys";

export function LocalServiceTabs({ value, onChange }: { value: Route; onChange: (next: Route) => void }) {
  const active = value === "gatewaySettings" ? "gateway" : value;
  return (
    <nav aria-label={t("本地服务")} className="tp-tabs usage-tabs" onKeyDown={onTabListKeyDown} role="tablist">
      {localServiceRoutes.map((id) => (
        <button aria-selected={active === id} data-active={active === id} key={id} onClick={() => onChange(id)} role="tab" tabIndex={active === id ? 0 : -1} type="button">
          {/* 路由表里叫「本地服务总览」（⌘K 里单独出现时要看得懂），页签上已经有「本地服务」的标题，只写「总览」。 */}
          {id === "hub" ? t("总览") : routeTitle(id)}
        </button>
      ))}
    </nav>
  );
}
