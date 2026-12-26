/** ⌘K 命令面板：跳到任意页面、切到某个 Agent 的页面、执行几个常用操作。 */
import { useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { CornerDownLeft, Search } from "lucide-react";
import { t } from "./i18n";
import { filterCommands, type PaletteCommand } from "./command-palette-model";
import { useEscapeLayer } from "./use-escape-layer";
import { useModalFocus } from "./use-modal-focus";

export type { PaletteCommand };

/** 页面命令的额外搜索词（按路由 id）：Skydive 的入口在「连接与供应商」页，⌘K 搜 skydive 直接跳过去。 */
const routeSearchAliases: Record<string, string> = { relay: "skydive" };

function withRouteAliases(commands: PaletteCommand[]): PaletteCommand[] {
  return commands.map((command) => {
    const alias = routeSearchAliases[command.id.slice(command.id.lastIndexOf(":") + 1)];
    return alias ? { ...command, keywords: `${command.keywords ?? ""} ${alias}`.trim() } : command;
  });
}

export function CommandPalette({ open, commands, onClose }: { open: boolean; commands: PaletteCommand[]; onClose: () => void }) {
  const [query, setQuery] = useState("");
  const [highlight, setHighlight] = useState(0);
  const dialog = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const listId = useId();
  const results = useMemo(() => filterCommands(withRouteAliases(commands), query), [commands, query]);
  const active = Math.min(highlight, results.length - 1);
  // 登记进 Esc 栈：面板盖在弹窗上时，Esc 只关面板，不关下面的弹窗。
  useEscapeLayer(open, onClose);
  useModalFocus(dialog, open);

  useEffect(() => {
    if (!open) return;
    setQuery("");
    setHighlight(0);
  }, [open]);

  useEffect(() => {
    if (!list.current) return;
    if (active <= 0) list.current.scrollTop = 0;
    else list.current.querySelector(`[data-index="${active}"]`)?.scrollIntoView({ block: "nearest" });
  }, [active, query]);

  if (!open) return null;

  const choose = (command: (typeof results)[number] | undefined) => {
    if (!command) return;
    onClose();
    command.run(command.matchedLabel);
  };

  let lastGroup = "";
  return createPortal(
    <div className="palette-backdrop" onMouseDown={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <div aria-label={t("快速跳转")} aria-modal="true" className="palette" ref={dialog} role="dialog" tabIndex={-1}>
        <div className="palette-input">
          <Search aria-hidden="true" className="h-4 w-4" />
          <input
            aria-label={t("跳到页面、Agent 或执行操作…")}
            aria-activedescendant={active >= 0 ? `${listId}-${active}` : undefined}
            aria-autocomplete="list"
            aria-controls={listId}
            aria-expanded="true"
            data-autofocus=""
            onChange={(event) => { setQuery(event.currentTarget.value); setHighlight(0); }}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              if (event.key === "ArrowDown") {
                event.preventDefault();
                if (!results.length) return;
                setHighlight(Math.min(results.length - 1, active + 1));
              }
              if (event.key === "ArrowUp") { event.preventDefault(); setHighlight(Math.max(0, active - 1)); }
              if (event.key === "Enter") { event.preventDefault(); choose(results[active]); }
            }}
            placeholder={t("跳到页面、Agent 或执行操作…")}
            role="combobox"
            value={query}
          />
          <kbd>Esc</kbd>
        </div>
        <div aria-label={t("快速跳转")} className="palette-results" id={listId} ref={list} role="listbox">
          {results.length === 0 ? <p className="palette-empty" role="status">{t("没有匹配项")}</p> : null}
          {results.map((command, index) => {
            const heading = command.group !== lastGroup ? command.group : null;
            lastGroup = command.group;
            return (
              <div key={command.id}>
                {heading ? <div className="palette-group">{heading}</div> : null}
                <button
                  aria-selected={index === active}
                  className="palette-item"
                  data-index={index}
                  id={`${listId}-${index}`}
                  onClick={() => choose(command)}
                  onMouseDown={(event) => event.preventDefault()}
                  onMouseMove={() => setHighlight(index)}
                  role="option"
                  tabIndex={-1}
                  type="button"
                >
                  <span className="palette-icon">{command.icon}</span>
                  <span className="palette-label">{command.label}</span>
                  {index === active ? <CornerDownLeft aria-hidden="true" className="palette-enter" /> : null}
                </button>
              </div>
            );
          })}
        </div>
      </div>
    </div>,
    document.body,
  );
}
