export function codexPlusValidPublishVersion(version: string): boolean;
export function codexPlusValidPublishRepoName(value: string): boolean;
export const WEB_PLAZA_BASE_URL: string;
export function extensionWebPlazaUrl(repo: string): string;
export function extensionDeepLinkUrl(repo: string, options?: { id?: string; channel?: string; source?: string }): string;
export function buildExtensionShareMarkdown(params: { name: string; repo: string; description?: string; version?: string }, english?: boolean): string;
export function codexPlusPublishVersion(version: string, part: "major" | "minor" | "patch"): string;
export function codexPlusPublishPayload(
  report: { id: string; version: string; gh: { account?: string }; publishedRepo: string | null; suggestedRepoName: string; hasLicense: boolean },
  draft: { version: string; repoName: string; license: string },
): Record<string, unknown>;
