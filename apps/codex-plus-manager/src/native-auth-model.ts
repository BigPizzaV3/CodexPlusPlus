export type SavedAuthAccount = {
  id: string;
  accountRevision?: string;
  name: string;
  email: string;
  workspaceId: string;
  source: string;
};

export type NativeAuthState = {
  managed: boolean;
  selection: { mode: "none" } | { mode: "account"; accountRef: string } | null;
  actualAccountRef: string | null;
  actualLabel: string;
  accounts: SavedAuthAccount[];
  drift: string | null;
  restartBlockedReason?: string | null;
  metadataRepairAvailable?: boolean;
  currentLoginRevision?: string | null;
  /** 纯 API 下开着「解锁更多入口」（用虚拟账号打开 ChatGPT 专属入口）。 */
  localLogin?: boolean;
  /** 「解锁更多入口」现在不能用的原因（官方登录供应商等）。 */
  localLoginBlockedReason?: string | null;
  /** 开了「解锁更多入口」但没开自动接管：提醒要从 Codex++ 启动 Codex。 */
  localLoginLaunchHint?: string | null;
};

export type NativeAuthResult = NativeAuthState & { status: string; message: string };

/** 下拉的值："none" 纯 API（解锁更多入口是它下面的开关）、"account:<id>" ChatGPT 账号、"" 尚未指定。 */
export function nativeAuthSelection(state: NativeAuthState): string {
  if (state.localLogin) return "none";
  if (state.selection?.mode === "none") return "none";
  if (state.selection?.mode === "account") return `account:${state.selection.accountRef}`;
  return "";
}

export function savedAuthLabel(account: SavedAuthAccount): string {
  const label = account.name || account.email || account.id;
  const email = account.email && account.email !== label ? ` · ${account.email}` : "";
  const workspace = account.workspaceId ? ` · ${account.workspaceId}` : "";
  return `${label}${email}${workspace}`;
}

/**
 * 下拉的值换成 `set_codex_login_identity` 的参数。
 * 在下拉里选「纯 API」传 "api"：解锁开关照上次的来（#3904）；"local" / "none" 只由「解锁更多入口」开关发，表示用户亲手开 / 关。
 */
export function loginIdentityArgs(value: string, accounts?: SavedAuthAccount[]): { kind: "account" | "current" | "api" | "local" | "none"; accountRef: string | null; accountRevision?: string } {
  if (value.startsWith("current:")) return { kind: "current", accountRef: value.slice("current:".length) };
  if (value.startsWith("account:")) {
    const accountRef = value.slice("account:".length);
    const accountRevision = accounts?.find(account => account.id === accountRef)?.accountRevision;
    return { kind: "account", accountRef, ...(accountRevision ? { accountRevision } : {}) };
  }
  return { kind: value === "local" || value === "api" ? value : "none", accountRef: null };
}

export type LoginChoice = { value: string; accountRevision?: string };

/** 同一供应商的主账号引用可以复用，选择要和当时展示的账号版本一起核对。 */
export function loginChoiceAvailable(choice: LoginChoice, state: NativeAuthState): boolean {
  if (choice.value.startsWith("current:")) return Boolean(state.currentLoginRevision) && choice.value === `current:${state.currentLoginRevision}`;
  if (choice.value.startsWith("account:")) {
    return state.accounts.some(account => choice.value === `account:${account.id}` && choice.accountRevision === account.accountRevision);
  }
  return choice.value === "none";
}

/**
 * 是否展示独立的「Codex 登录身份」选择器。
 *
 * 直连纯官方账号时，上方供应商列表已经直接选定了官方账号（切换别的账号也在列表里点「使用」），
 * 且「解锁更多入口」在此模式下不可用；此时再放一个身份下拉只会重复。
 * 配置切换关闭（列表隐藏）或「解锁更多入口」仍残留开启时保留显示，便于查看或切回。
 */
export function shouldShowCodexLoginIdentity(options: {
  relayProfilesEnabled: boolean;
  mode: "direct" | "aggregate";
  activeOfficialDirect: boolean;
  localLoginEnabled?: boolean;
}): boolean {
  return !(
    options.relayProfilesEnabled
    && options.mode === "direct"
    && options.activeOfficialDirect
    && !options.localLoginEnabled
  );
}

/** 仅允许修复当前已选、仍匹配的真实账号。不能借此应用尚未确认的下拉选择。 */
export function metadataRepairAccount(state: NativeAuthState | null, pending: boolean): string | null {
  if (!state?.managed || !state.metadataRepairAvailable || state.localLogin || pending
      || state.drift || state.restartBlockedReason || state.selection?.mode !== "account") return null;
  const ref = state.selection.accountRef;
  return ref && ref === state.actualAccountRef && state.accounts.some((account) => account.id === ref) ? ref : null;
}

/** 识别 auth.json 内容是否包含真实的 ChatGPT 订阅 OAuth 凭据（标准嵌套或顶层平铺格式），排除本地虚拟账号占位凭据。 */
export function authJsonLooksLikeChatGptSubscription(contents: string, requirePair = false): boolean {
  const trimmed = contents.trim();
  if (!trimmed) return false;
  try {
    const parsed = JSON.parse(trimmed);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return false;
    const tokens = parsed.tokens && typeof parsed.tokens === "object" && !Array.isArray(parsed.tokens)
      ? parsed.tokens
      : parsed;
    const accessToken = typeof tokens.access_token === "string" ? tokens.access_token.trim() : "";
    const refreshToken = typeof tokens.refresh_token === "string" ? tokens.refresh_token.trim() : "";
    const accountId = typeof tokens.account_id === "string" ? tokens.account_id.trim() : "";
    if (requirePair ? !accessToken || !refreshToken : !accessToken && !refreshToken) return false;
    if (refreshToken === "local-refresh" || accountId === "acc-local") return false;
    return true;
  } catch {
    return false;
  }
}
