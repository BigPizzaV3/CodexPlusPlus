/** 开关图形。包着它的 `<label>` 行只有点这个图形才切换，点文字不切换（switch-only.ts 统一处理）。 */
export function ToggleVisual() {
  return (
    <span aria-hidden="true" className="toggle-switch-visual">
      <span className="toggle-switch-thumb" />
    </span>
  );
}
