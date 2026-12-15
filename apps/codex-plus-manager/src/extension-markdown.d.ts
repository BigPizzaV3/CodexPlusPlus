export function renderCodexPlusMarkdown(source: string, options?: {
  assets?: Record<string, string>;
  baseUrl?: string;
}): string;
export function loadExtensionPreview(
  src: string,
  request: (action: "preview", payload: { src: string }) => Promise<{ url: string }>,
): Promise<string>;
