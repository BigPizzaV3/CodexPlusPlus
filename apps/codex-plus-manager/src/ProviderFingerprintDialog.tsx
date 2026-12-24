/** 共享供应商的「模型数字指纹测试」弹窗：
 *
 * 基于 Ikaleio/dubias（lmfpd）数字偏好指纹法：向模型发送 1–3 轮独立随机整数挑战，
 * 请求复用 Codex++ 网关真实出站路径（协议转换、代理、API Key 或官方订阅账号），
 * 不计入路由、限速、冷却与统计；参考库缓存在本地，打分全程本地离线完成。 */
import { useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { AlertTriangle, CheckCircle2, Database, Fingerprint, Loader2, RefreshCw, X, XCircle } from "lucide-react";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import { AppSelect } from "./AppSelect";
import { maskAccountName, maskAccountText, subscriptionBlockReason, type GatewayPoolEntry } from "./gateway-model";
import { Avatar } from "./gateway-ui";
import { useModalShell } from "./use-modal-shell";
import { formatProbeMs, probeWireLabel } from "./provider-test";
import {
  fingerprintDecisionLabel,
  fingerprintHints,
  fingerprintVerdict,
  formatFingerprintProbability,
  formatFingerprintScore,
  formatFingerprintTokens,
  type FingerprintBankStatus,
  type FingerprintReport,
} from "./model-fingerprint";
import "./ProviderFormDialog.css";

type BankResponse = Partial<FingerprintBankStatus> & { status: string; message: string };
type FingerprintResponse = Partial<FingerprintReport> & { status: string; message: string };

const CURRENT_KEY = "";
const ROUND_OPTIONS = [
  { value: "3", label: "3 轮完整（约 2,500 tokens，含置信度）" },
  { value: "1", label: "1 轮快速（约 800 tokens，仅排名）" },
];
const REASONING_EFFORT_OPTIONS = [
  { value: "", label: "默认（不指定）" },
  { value: "none", label: "关闭（none）" },
  { value: "minimal", label: "极低（minimal）" },
  { value: "low", label: "低（low）" },
  { value: "medium", label: "中（medium）" },
  { value: "high", label: "高（high）" },
];

export function ProviderFingerprintDialog({
  entry,
  keyId,
  initialModel,
  initialAccountId,
  lockModel = false,
  onEditSubscription,
  onClose,
}: {
  entry: GatewayPoolEntry;
  keyId: string | null;
  initialModel?: string;
  initialAccountId?: string;
  lockModel?: boolean;
  onEditSubscription?: () => void;
  onClose: () => void;
}) {
  const imageModels = (entry.imageModels ?? []).map((model) => model.toLowerCase());
  const models = entry.models.filter((model) => !imageModels.includes(model.toLowerCase()));
  if (initialModel && !models.includes(initialModel)) models.unshift(initialModel);
  const keys = entry.keys ?? [];
  const [model, setModel] = useState(initialModel ?? models[0] ?? "");
  const [key, setKey] = useState(keyId ?? CURRENT_KEY);
  const accounts = entry.account === "chatgpt" ? entry.credentials?.filter((item) => item.kind === "account") ?? [] : [];
  const [accountId, setAccountId] = useState(
    initialAccountId ?? accounts.find((item) => item.id === "official")?.id ?? accounts[0]?.id ?? "",
  );
  const [rounds, setRounds] = useState("3");
  const [reasoningEffort, setReasoningEffort] = useState("");
  const [bank, setBank] = useState<FingerprintBankStatus | null>(null);
  const [refreshingBank, setRefreshingBank] = useState(false);
  const [bankError, setBankError] = useState("");
  const [running, setRunning] = useState(false);
  const [report, setReport] = useState<FingerprintReport | null>(null);
  const [error, setError] = useState("");

  const selected = accounts.find((item) => item.id === accountId);
  const quotaEntry = selected && selected.id !== "official"
    ? { ...entry, quota: selected.quota, subscriptionBlockReason: undefined }
    : entry;
  const subscriptionBlocked = subscriptionBlockReason(quotaEntry);

  const seq = useRef(0);
  const runningRef = useRef(false);
  const clearResult = () => {
    setReport(null);
    setError("");
  };

  useEffect(() => {
    let active = true;
    void invoke<BankResponse>("get_fingerprint_bank_status")
      .then((res) => {
        if (!active) return;
        if (res.status === "ok") {
          setBank({
            ready: Boolean(res.ready),
            builtAt: res.builtAt ?? "",
            modelCount: res.modelCount ?? 0,
            detectorSha256: res.detectorSha256 ?? "",
            updatedAtMs: res.updatedAtMs ?? null,
            source: res.source ?? "",
          });
        }
      })
      .catch(() => undefined);
    return () => {
      active = false;
    };
  }, []);

  const cancel = () => {
    seq.current += 1;
    if (runningRef.current) void invoke("cancel_gateway_model_fingerprint").catch(() => undefined);
    runningRef.current = false;
    setRunning(false);
  };
  const close = () => {
    cancel();
    onClose();
  };
  const titleId = useId();
  const { backdropProps, dialogProps } = useModalShell<HTMLFormElement>({ onClose: close, labelledBy: titleId });
  useEffect(() => () => {
    seq.current += 1;
    if (runningRef.current) void invoke("cancel_gateway_model_fingerprint").catch(() => undefined);
  }, []);

  const refreshBank = async () => {
    if (refreshingBank || runningRef.current) return;
    setRefreshingBank(true);
    setBankError("");
    try {
      const res = await invoke<BankResponse>("refresh_fingerprint_bank");
      if (res.status === "ok") {
        setBank({
          ready: Boolean(res.ready),
          builtAt: res.builtAt ?? "",
          modelCount: res.modelCount ?? 0,
          detectorSha256: res.detectorSha256 ?? "",
          updatedAtMs: res.updatedAtMs ?? null,
          source: res.source ?? "",
        });
      } else {
        setBankError(t(res.message));
      }
    } catch (failure) {
      setBankError(String(failure));
    } finally {
      setRefreshingBank(false);
    }
  };

  const start = async () => {
    if (!model || runningRef.current || refreshingBank || subscriptionBlockReason(quotaEntry)) return;
    const current = ++seq.current;
    runningRef.current = true;
    setRunning(true);
    setReport(null);
    setError("");
    setBankError("");
    try {
      const response = await invoke<FingerprintResponse>("run_gateway_model_fingerprint", {
        id: entry.id,
        model,
        keyId: key || null,
        accountId: accountId || null,
        rounds: Number(rounds) || 3,
        reasoningEffort: reasoningEffort || null,
        autoDownload: true,
      });
      if (current !== seq.current) return;
      if (response.status === "ok") {
        const next = response as FingerprintReport;
        setReport(next);
        if (next.bankBuiltAt && next.bankModelCount > 0) {
          setBank((prev) => ({
            ready: true,
            builtAt: next.bankBuiltAt,
            modelCount: next.bankModelCount,
            detectorSha256: prev?.detectorSha256 ?? "",
            updatedAtMs: prev?.updatedAtMs ?? Date.now(),
            source: prev?.source ?? "",
          }));
        }
      } else if (response.status !== "cancelled") {
        setError(t(response.message));
      }
    } catch (failure) {
      if (current === seq.current) setError(String(failure));
    } finally {
      if (current === seq.current) {
        runningRef.current = false;
        setRunning(false);
      }
    }
  };

  const keyOptions = [
    { value: CURRENT_KEY, label: t("当前选中的 Key") },
    ...keys.map((item) => ({ value: item.id, label: item.masked })),
  ];
  const usedKey = report?.keyId ? keys.find((item) => item.id === report.keyId)?.masked ?? "" : "";
  const verdict = report ? fingerprintVerdict(report) : null;
  const hints = report ? fingerprintHints(report, Boolean(entry.account)) : [];
  const tokenSummary = report ? formatFingerprintTokens(report.totalInputTokens, report.totalOutputTokens) : null;

  return createPortal(
    <div className="gw-modal-backdrop gw-portal" {...backdropProps}>
      <form
        {...dialogProps}
        className="pf-modal pf-extras-modal pt-modal pfp-modal"
        onSubmit={(event) => {
          event.preventDefault();
          void start();
        }}
      >
        <header className="pf-head">
          <Avatar baseUrl={entry.baseUrl} name={entry.name} />
          <div>
            <strong id={titleId}>{tf("模型数字指纹 · {0}", [maskAccountName(entry.name)])}</strong>
            <small>{t("基于随机整数分布做本地离线打分，不上传密钥与回复，不计入路由与统计")}</small>
          </div>
          <button aria-label={t("关闭")} className="pf-icon" onClick={close} type="button"><X /></button>
        </header>

        <div className="pf-body">
          <section className="pf-section">
            <div className="pf-field">
              <span>{t("模型")}</span>
              {models.length ? (
                <AppSelect
                  ariaLabel={t("测试用的模型")}
                  disabled={running || lockModel}
                  onChange={(value) => { clearResult(); setModel(value); }}
                  options={models.map((item) => ({ value: item, label: item }))}
                  value={model}
                />
              ) : (
                <span className="pf-note" data-tone="error">{t("这个供应商还没有模型，先在「模型」一行添加")}</span>
              )}
            </div>
            {keys.length > 1 ? (
              <div className="pf-field">
                <span>Key</span>
                <AppSelect
                  ariaLabel={t("测试用的 Key")}
                  disabled={running}
                  onChange={(value) => { clearResult(); setKey(value); }}
                  options={keyOptions}
                  value={key}
                />
              </div>
            ) : null}
            {accounts.length > 1 ? (
              <div className="pf-field">
                <span>{t("账号")}</span>
                <AppSelect
                  ariaLabel={t("测试用的账号")}
                  disabled={running}
                  onChange={(value) => { clearResult(); setAccountId(value); }}
                  options={accounts.map((item) => ({ value: item.id, label: maskAccountName(item.label) }))}
                  value={accountId}
                />
              </div>
            ) : null}
            <div className="pf-field">
              <span>{t("采样模式")}</span>
              <AppSelect
                ariaLabel={t("采样模式")}
                disabled={running}
                onChange={(value) => { clearResult(); setRounds(value); }}
                options={ROUND_OPTIONS.map((item) => ({ value: item.value, label: t(item.label) }))}
                value={rounds}
              />
            </div>
            <div className="pf-field">
              <span>{t("思考档位")}</span>
              <AppSelect
                ariaLabel={t("思考档位")}
                disabled={running}
                onChange={(value) => { clearResult(); setReasoningEffort(value); }}
                options={REASONING_EFFORT_OPTIONS.map((item) => ({ value: item.value, label: t(item.label) }))}
                value={reasoningEffort}
              />
            </div>

            <div className="pfp-bank-bar">
              <div className="pfp-bank-info">
                <Database aria-hidden="true" className="h-3.5 w-3.5" />
                <span>
                  {bank?.ready
                    ? tf("参考库已就绪（收录 {0} 个模型，构建于 {1}）", [String(bank.modelCount), bank.builtAt.slice(0, 10) || "—"])
                    : t("尚未缓存参考库：首次运行将自动下载约 7.3 MB 公开参考库到本地")}
                </span>
              </div>
              <Button
                disabled={refreshingBank || running}
                onClick={() => void refreshBank()}
                size="sm"
                type="button"
                variant="ghost"
              >
                <RefreshCw className={refreshingBank ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
                {bank?.ready ? t("更新参考库") : t("下载参考库")}
              </Button>
            </div>
            {bankError ? <p className="pf-note" data-tone="error">{bankError}</p> : null}

            <p className="pf-note">
              {t("仅在点击「开始指纹测试」后发送请求，可能产生计费或消耗订阅额度；排名仅覆盖参考库已收录模型，得分与置信度仅供参考。")}
            </p>
            {subscriptionBlocked ? <p className="pf-note" data-tone="error">{t(maskAccountText(subscriptionBlocked))}</p> : null}
          </section>

          {running ? (
            <section className="pt-result" data-state="running">
              <div className="pt-status">
                <Loader2 aria-hidden="true" className="animate-spin" />
                <strong>{tf("正在运行 {0} 轮指纹采样与本地打分…", [rounds])}</strong>
              </div>
            </section>
          ) : null}

          {report && verdict ? (
            <section className="pt-result pfp-result" data-state={verdict.tone === "error" ? "failed" : verdict.tone === "warn" ? "warn" : "ok"}>
              <div className="pt-status">
                {verdict.tone === "ok" ? <CheckCircle2 aria-hidden="true" /> : verdict.tone === "warn" ? <AlertTriangle aria-hidden="true" /> : <XCircle aria-hidden="true" />}
                <strong>{t(fingerprintDecisionLabel(report.decision))}</strong>
                <span className="pt-chip">{probeWireLabel(report.wireApi)}</span>
                {report.bankModelCount > 0 ? <span className="pt-chip">{tf("{0} 个参考模型", [String(report.bankModelCount)])}</span> : null}
              </div>

              <p className="pfp-verdict">{verdict.summary.args.length ? tf(verdict.summary.text, verdict.summary.args) : t(verdict.summary.text)}</p>
              {verdict.detail ? (
                <p className="pf-note">{verdict.detail.args.length ? tf(verdict.detail.text, verdict.detail.args) : t(verdict.detail.text)}</p>
              ) : null}

              <dl className="pt-metrics">
                <div>
                  <dt>{t("首选匹配")}</dt>
                  <dd className="pt-mono" title={report.predictionName || report.prediction}>
                    {report.predictionName || report.prediction || "—"}
                  </dd>
                </div>
                <div>
                  <dt>{t("校准置信度")}</dt>
                  <dd>{formatFingerprintProbability(report.probability)}</dd>
                </div>
                <div>
                  <dt>{t("有效轮次")}</dt>
                  <dd>{`${report.usedOutputs}/${report.rounds.length}`}</dd>
                </div>
                <div>
                  <dt>{t("总耗时")}</dt>
                  <dd>{formatProbeMs(report.totalMs)}</dd>
                </div>
                {tokenSummary ? (
                  <div>
                    <dt>{t("Token 消耗")}</dt>
                    <dd>{tf(tokenSummary.text, tokenSummary.args)}</dd>
                  </div>
                ) : null}
                {usedKey ? (
                  <div>
                    <dt>Key</dt>
                    <dd className="pt-mono">{usedKey}</dd>
                  </div>
                ) : null}
              </dl>

              {report.candidates.length ? (
                <div className="pt-block">
                  <span>{t("Top 候选模型排名")}</span>
                  <ol className="pfp-candidates">
                    {report.candidates.map((item, index) => (
                      <li className="pfp-candidate" key={item.model}>
                        <span className="pfp-rank">#{index + 1}</span>
                        <div className="pfp-candidate-main">
                          <span className="pfp-candidate-name" title={item.model}>{item.displayName || item.model}</span>
                          <small className="pfp-candidate-family">{item.familyName || item.family}</small>
                        </div>
                        <code className="pt-chip">{formatFingerprintScore(item.score)}</code>
                        <span className="pfp-prob">{formatFingerprintProbability(item.probability)}</span>
                      </li>
                    ))}
                  </ol>
                </div>
              ) : null}

              {report.rounds.length ? (
                <div className="pt-block">
                  <span>{t("各轮采样明细")}</span>
                  <ul className="pfp-rounds">
                    {report.rounds.map((round) => (
                      <li className="pfp-round" data-accepted={round.accepted ? "true" : "false"} key={round.index}>
                        <span className="pfp-round-idx">{tf("第 {0} 轮", [String(round.index)])}</span>
                        <span>
                          {round.error
                            ? round.error
                            : tf("解析 {0}/{1} 个整数（最低 {2}）", [String(round.parsedNumbers), String(round.expectedCount), String(round.minimumNumbers)])}
                        </span>
                        <span className="pt-chip">{formatProbeMs(round.totalMs)}</span>
                      </li>
                    ))}
                  </ul>
                </div>
              ) : null}

              <div className="pt-block">
                <span>{t("上游报告的模型")}</span>
                {report.reportedModels.length
                  ? <pre className="pt-text">{report.reportedModels.map((item) => `${item.source}: ${item.model}`).join("\n")}</pre>
                  : <small className="pf-note">{t("未提供")}</small>}
              </div>

              {hints.length ? (
                <ul className="pt-hints">
                  {hints.map((item) => <li key={item.text}>{item.args.length ? tf(item.text, item.args) : t(item.text)}</li>)}
                </ul>
              ) : null}

              {!report.ok && report.error ? (
                <div className="pt-block">
                  <span>{t("错误原文")}</span>
                  <pre className="pt-text pt-error">{report.error}</pre>
                </div>
              ) : null}
            </section>
          ) : null}
        </div>

        <footer className="pf-foot">
          <span className="pf-error">{error}</span>
          {subscriptionBlocked && onEditSubscription ? (
            <Button onClick={() => { close(); onEditSubscription(); }} size="sm" type="button" variant="ghost">{t("设置订阅额度")}</Button>
          ) : null}
          {running ? (
            <Button onClick={cancel} size="sm" type="button" variant="secondary">{t("取消测试")}</Button>
          ) : (
            <Button onClick={close} size="sm" type="button" variant="secondary">{t("关闭")}</Button>
          )}
          <Button disabled={running || refreshingBank || !model || Boolean(subscriptionBlocked)} size="sm" type="submit">
            <Fingerprint className="h-3.5 w-3.5" />
            {report || error ? t("再测一次") : t("开始指纹测试")}
          </Button>
        </footer>
      </form>
    </div>,
    document.body,
  );
}
