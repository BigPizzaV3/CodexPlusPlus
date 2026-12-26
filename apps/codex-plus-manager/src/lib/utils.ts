import { clsx, type ClassValue } from "clsx";
import { twMerge } from "tailwind-merge";

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs));
}

/** 把 invoke / fetch 抛出的错误变成给人看的一句话。 */
export function errorText(error: unknown): string {
  return typeof error === "string" ? error : error instanceof Error ? error.message : String(error);
}

/** WebView 可能没有剪贴板接口，也可能在写入时拒绝访问。 */
export async function tryWriteClipboardText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/** 界面上显示的路径：家目录缩成 `~`，不把用户名露在界面和截图里；完整路径放在悬停提示。 */
export function homePath(path: string | null | undefined): string {
  return (path ?? "")
    .replace(/^\/(?:Users|home)\/[^/]+(?=\/|$)/, "~")
    .replace(/^[A-Za-z]:\\Users\\[^\\]+(?=\\|$)/, "~");
}
