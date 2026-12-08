/** 模型「验证推理档位」：逐档发一条最小请求，看上游接受不接受、思考有没有真的变。
 *
 * 只由用户在思考等级弹窗里手动展开并点「开始验证」；请求走网关同一条出站路径
 * （协议转换、这家供应商的代理与 Key），但和「测试」一样不计入路由、限速与统计。
 * 结果只留在本次会话（不落盘）；要用验证结果收敛档位，需二次确认后写进该模型的
 * 思考等级覆盖（「恢复内置」可还原）。 */
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "@/components/ui/button";
import { t, tf } from "./i18n";
import { appConfirm } from "./app-dialog";
import { formatProbeMs, probeWireLabel } from "./provider-test";
import {
  reasoningLevelDetail,
  reasoningStatusLabel,
  reasoningVerdictHint,
  rejectedLevels,
  verifiedLevels,
  type ReasoningProbeReport,
} from "./model-reasoning-probe";

type VerifyResponse = Partial<ReasoningProbeReport> & { status: string; message: string };

export function ModelReasoningVerify({
  providerId,
  model,
  levels,
  mode,
  open,
  onToggle,
  onApply,
}: {
  /** 共享供应商的标识：验证读的是它已保存的地址、Key 与模型资料。 */
  providerId: string;
  model: string;
  /** 当前勾选的档位：只验证这些，按勾选顺序逐档发请求。 */
  levels: string[];
  /** 该模型的「思考参数」写法；`omit` 时根本不会发档位，验证结果没有参考价值。 */
  mode: string;
  /** 展开状态由上一层管：同一个弹窗里同时只展开一个模型的验证面板。 */
  open: boolean;
  onToggle: () => void;
  /** 用户二次确认后写回该模型的档位覆盖（空档位不会被传进来）。 */
  onApply: (levels: string[]) => void;
}) {
  const [running, setRunning] = useState(false);
  const [report, setReport] = useState<ReasoningProbeReport | null>(null);
  const [error, setError] = useState("");
  // 每次开始验证加一：取消、关面板、换模型之后回来的旧结果不再显示。
  const seq = useRef(0);
  const runningRef = useRef(false);
  const levelsKey = levels.join(",");
  const lastLevelsRef = useRef(levelsKey);

  const cancel = () => {
    seq.current += 1;
    if (runningRef.current) {
      void invoke("cancel_gateway_model_reasoning_probe").catch(() => undefined);
    }
    runningRef.current = false;
    setRunning(false);
  };
  // 面板收起、切走页面都中止后台验证，别让测试请求继续烧 token。
  useEffect(() => {
    if (!open) cancel();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);
  useEffect(() => () => {
    seq.current += 1;
    if (runningRef.current) {
      void invoke("cancel_gateway_model_reasoning_probe").catch(() => undefined);
    }
  }, []);
  // 勾选的档位变了：上一次的结果不再代表当前选择。
  useEffect(() => {
    if (lastLevelsRef.current === levelsKey) return;
    lastLevelsRef.current = levelsKey;
    setReport(null);
    setError("");
  }, [levelsKey]);
  useEffect(() => {
    setReport(null);
    setError("");
  }, [model]);

  const run = async () => {
    if (!providerId || !model || !levels.length || runningRef.current) return;
    const current = ++seq.current;
    runningRef.current = true;
    setRunning(true);
    setReport(null);
    setError("");
    try {
      const response = await invoke<VerifyResponse>("probe_gateway_model_reasoning_levels", {
        id: providerId,
        model,
        levels,
      });
      if (current !== seq.current) return;
      if (response.status === "ok") setReport(response as ReasoningProbeReport);
      else if (response.status !== "cancelled") setError(t(response.message));
    } catch (failure) {
      // 命令本身失败时抛出来的也是后端中文消息，同样过一遍词典。
      if (current === seq.current) setError(t(String(failure)));
    } finally {
      if (current === seq.current) {
        runningRef.current = false;
        setRunning(false);
      }
    }
  };

  const rejected = report ? rejectedLevels(report) : [];
  const kept = report ? verifiedLevels(report) : [];
  const verdict = report ? reasoningVerdictHint(report) : null;
  // 验证读的是已保存的供应商配置：还没保存的供应商（没有 id）没法探。
  const canProbe = Boolean(providerId) && Boolean(model);

  const apply = async () => {
    if (!kept.length) return;
    const confirmed = await appConfirm(
      tf(
        rejected.length
          ? "只保留验证通过的档位：{0}？被拒的 {1} 档会从该模型的覆盖里移除，可用「恢复内置」还原。"
          : "按验证结果把档位收敛为：{0}？可用「恢复内置」还原。",
        rejected.length ? [kept.join(", "), rejected.join(", ")] : [kept.join(", ")],
      ),
      { confirmText: t("按结果收敛") },
    );
    if (confirmed) onApply(kept);
  };

  return (
    <div className="pf-reasoning-verify">
      <button
        aria-expanded={open}
        className="pf-reasoning-verify-toggle"
        onClick={onToggle}
        type="button"
      >
        {open ? t("收起验证") : t("验证档位")}
      </button>
      {open ? (
        <div className="pf-reasoning-verify-panel">
          <p className="pf-note">
            {levels.length
              ? tf(
                  "将向上游依次发送 {0} 条最小测试请求（每个档位一条），可能产生少量 Token 消耗；不计入路由、限速与统计。",
                  [String(levels.length)],
                )
              : t("先勾选至少一个档位再验证。")}
          </p>
          {!canProbe ? (
            <p className="pf-note" data-tone="error">{t("先保存这家供应商，再验证档位。")}</p>
          ) : null}
          {mode === "omit" ? (
            <p className="pf-note" data-tone="error">
              {t("当前设为「不发送思考参数」：验证不会带上档位，结果只说明这一点。")}
            </p>
          ) : null}
          <p className="pf-note">{t("验证读的是已保存的供应商配置；这里的改动请先保存。")}</p>
          <div className="pf-reasoning-verify-actions">
            <Button
              disabled={running || !levels.length || !canProbe}
              onClick={() => void run()}
              size="sm"
              type="button"
            >
              {running ? t("验证中…") : report ? t("重新验证") : t("开始验证")}
            </Button>
            {running ? (
              <Button onClick={cancel} size="sm" type="button" variant="ghost">
                {t("取消验证")}
              </Button>
            ) : null}
            {kept.length && rejected.length ? (
              <Button onClick={() => void apply()} size="sm" type="button" variant="ghost">
                {t("按结果收敛档位")}
              </Button>
            ) : null}
            {report ? <span className="pf-reasoning-verify-meta">{tf("共 {0}", [formatProbeMs(report.totalMs)])}</span> : null}
          </div>
          {error ? <p className="pf-note" data-tone="error">{error}</p> : null}
          {report ? (
            <>
              <table className="pf-reasoning-verify-table">
                <thead>
                  <tr>
                    <th>{t("档位")}</th>
                    <th>{t("结果")}</th>
                    <th>{t("耗时")}</th>
                    <th>{t("说明")}</th>
                  </tr>
                </thead>
                <tbody>
                  {report.levels.map((probe) => {
                    const detail = reasoningLevelDetail(probe);
                    const detailArgs = probe.status === "rejected" && probe.error
                      ? [t(probe.error)]
                      : detail.args;
                    const detailText = detailArgs.length === 0 ? t(detail.text) : tf(detail.text, detailArgs);
                    return (
                      <tr data-status={probe.status} key={probe.level}>
                        <td><code>{probe.level}</code></td>
                        <td>
                          <span className="pf-reasoning-verify-badge" data-status={probe.status}>
                            {t(reasoningStatusLabel(probe.status))}
                          </span>
                        </td>
                        <td>{formatProbeMs(probe.totalMs)}</td>
                        <td title={detailText}>{detailText}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
              {report.stopped ? (
                <p className="pf-note" data-tone="error">{tf("已中止剩余档位：{0}", [t(report.stopped)])}</p>
              ) : null}
              {verdict ? <p className="pf-note">{verdict.args.length === 0 ? t(verdict.text) : tf(verdict.text, verdict.args)}</p> : null}
              <p className="pf-note">{tf("按已保存的供应商配置验证，实际协议：{0}。", [probeWireLabel(report.wireApi)])}</p>
            </>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
