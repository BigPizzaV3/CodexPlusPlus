type CatalogResult = {
  status: string;
  message: string;
  preview?: { file: string; revision: string } | null;
};

/** 只把预览版本传回后端。目录路径与当前供应商在确认时重新检查。 */
export async function releaseManagedCatalog(
  request: (revision?: string) => Promise<CatalogResult>,
  confirm: (file: string) => Promise<boolean>,
): Promise<"none" | "cancelled" | "released"> {
  const result = await request();
  if (result.status !== "ok") throw new Error(result.message);
  if (!result.preview?.file || !result.preview.revision) return "none";
  const { file, revision } = result.preview;
  if (!(await confirm(file))) return "cancelled";
  const saved = await request(revision);
  if (saved.status !== "ok") throw new Error(saved.message);
  return "released";
}
