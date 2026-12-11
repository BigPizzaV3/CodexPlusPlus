export function displayWeixinWorkDir(path: string): string {
  return path.replace(/^\\\\\?\\UNC\\(?=[^\\]+\\[^\\]+)/i, "\\\\")
    .replace(/^\\\\\?\\(?=[A-Za-z]:\\)/, "");
}
