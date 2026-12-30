import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { ChevronDown, Loader2, Play } from "lucide-react";
import { useTranslation } from "react-i18next";
import type {
  FingerprintRoundSummary,
  ModelIntelligenceModelResult,
  ModelIntelligenceTestConfig,
  ModelIntelligenceTestResult,
} from "@/types";
import { cn } from "@/lib/utils";
import { HoverTip } from "@/components/ui/hover-tip";
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from "@/components/ui/popover";

interface Props {
  providerName: string;
  config?: ModelIntelligenceTestConfig;
  result?: ModelIntelligenceTestResult;
  isTesting?: boolean;
  onTest?: () => void;
}

function formatTestTime(value: number) {
  return new Date(value < 1e12 ? value * 1000 : value).toLocaleString();
}

function useTodayRounds(history?: FingerprintRoundSummary[]) {
  const [today, setToday] = useState(() => new Date().toDateString());
  const hasHistory = Boolean(history?.length);
  useEffect(() => {
    if (!hasHistory) return;
    let timer: number;
    const refresh = () => {
      window.clearTimeout(timer);
      const now = new Date();
      setToday(now.toDateString());
      const midnight = new Date(now);
      midnight.setHours(24, 0, 0, 0);
      timer = window.setTimeout(refresh, midnight.getTime() - now.getTime());
    };
    refresh();
    // A suspended webview may miss the midnight timer.
    document.addEventListener("visibilitychange", refresh);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [hasHistory]);

  return (history ?? []).filter(
    (round) =>
      round.total > 0 && new Date(round.testedAt).toDateString() === today,
  );
}

function roundColor({ matched, total }: FingerprintRoundSummary) {
  if (matched === total) return "bg-success";
  return matched * 5 >= total * 4 ? "bg-yellow-400" : "bg-danger";
}

function RoundBlocks({ rounds }: { rounds: FingerprintRoundSummary[] }) {
  const { t, i18n } = useTranslation();
  const strip = useRef<HTMLSpanElement>(null);
  const latest = rounds[rounds.length - 1];
  useLayoutEffect(() => {
    const node = strip.current;
    if (node) node.scrollLeft = node.scrollWidth;
  }, [rounds.length]);

  const percent = new Intl.NumberFormat(i18n.language, {
    style: "percent",
    maximumFractionDigits: 1,
  });
  return (
    <>
      <span
        ref={strip}
        className="flex min-w-0 max-w-56 gap-0.5 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      >
        {rounds.map((round, index) => {
          const label = t("modelIntelligence.roundResult", {
            defaultValue:
              "第 {{number}} 轮 · {{time}} · 首选匹配 {{matched}}/{{total}}（{{rate}}）",
            number: index + 1,
            time: new Date(round.testedAt).toLocaleTimeString(),
            matched: round.matched,
            total: round.total,
            rate: percent.format(round.matched / round.total),
          });
          return (
            <span
              key={`${round.testedAt}-${index}`}
              role="img"
              aria-label={label}
              title={label}
              className={cn(
                "h-3.5 w-2.5 min-w-1 rounded-[2px]",
                roundColor(round),
              )}
            />
          );
        })}
      </span>
      <span className="shrink-0 tabular-nums text-fg-2">
        {percent.format(latest.matched / latest.total)}
      </span>
    </>
  );
}

export function ModelIntelligenceTestStatus({
  providerName,
  config,
  result,
  isTesting = false,
  onTest,
}: Props) {
  const { t } = useTranslation();
  const enabled = config?.enabled === true && config.models.length > 0;
  const running = isTesting || result?.running === true;
  const results = enabled
    ? (result?.models ?? []).filter((row) => config.models.includes(row.model))
    : [];
  const rounds = useTodayRounds(
    results.length ? result?.dailyHistory : undefined,
  );
  const viewResultsLabel = t("modelIntelligence.viewResults", {
    defaultValue: "查看模型测试结果",
  });

  return (
    <div
      className="mt-1 flex h-6 min-w-0 items-center gap-1.5 whitespace-nowrap text-caption text-fg-3"
      aria-live="polite"
    >
      <span
        className="min-w-0 max-w-[40%] truncate"
        title={t("modelIntelligence.title", { defaultValue: "模型指纹检测" })}
      >
        {t("modelIntelligence.title", { defaultValue: "模型指纹检测" })}
      </span>
      {running && enabled ? (
        <span className="inline-flex shrink-0 items-center gap-1">
          <Loader2 size={12} className="animate-spin" />
          {t("modelIntelligence.testing", { defaultValue: "测试中" })}
        </span>
      ) : rounds.length === 0 ? (
        <span className="min-w-0 truncate">
          {enabled
            ? t("modelIntelligence.notTested", { defaultValue: "待测试" })
            : t("modelIntelligence.disabled", { defaultValue: "未启用" })}
        </span>
      ) : null}
      {results.length > 0 && (
        <Popover>
          <PopoverTrigger asChild>
            <button
              type="button"
              className="inline-flex min-w-0 items-center gap-1 rounded-control px-1 py-0.5 text-start hover:bg-subtle focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              aria-label={viewResultsLabel}
              title={viewResultsLabel}
              onClick={(event) => event.stopPropagation()}
            >
              {rounds.length > 0 && <RoundBlocks rounds={rounds} />}
              <ChevronDown size={12} className="shrink-0" />
            </button>
          </PopoverTrigger>
          <PopoverContent
            align="start"
            collisionPadding={16}
            aria-label={viewResultsLabel}
            className="max-h-[min(360px,var(--radix-popover-content-available-height))] w-[520px] max-w-[calc(100vw-32px)] overflow-y-auto p-3 text-caption"
            onClick={(event) => event.stopPropagation()}
          >
            <div
              className="mb-2 truncate font-medium text-fg-1"
              title={providerName}
            >
              {providerName} ·{" "}
              {t("modelIntelligence.title", { defaultValue: "模型指纹检测" })}
            </div>
            <p className="mb-1 text-fg-2">
              {t("modelIntelligence.roundHelp", {
                defaultValue:
                  "每块代表今天一轮检测。首选模型与所测模型一致的组合占比为 100% 显示绿色，80% 至不足 100% 显示黄色，低于 80% 显示红色。",
              })}
            </p>
            <p className="mb-2 text-fg-3">
              {t("modelIntelligence.referenceNotice", {
                defaultValue:
                  "置信度仅表示库内候选的相对可能性，不能证明模型身份或衡量推理能力。",
              })}
            </p>
            {results.map((row) => (
              <ResultRow
                key={JSON.stringify([row.keyId, row.model])}
                row={row}
              />
            ))}
          </PopoverContent>
        </Popover>
      )}
      {enabled && onTest && (
        <HoverTip
          content={t("modelIntelligence.testNow", {
            defaultValue: "立即测试",
          })}
        >
          <button
            type="button"
            className="shrink-0 rounded-control p-1 text-fg-3 hover:bg-subtle hover:text-fg-1 disabled:cursor-wait disabled:opacity-50"
            aria-label={t("modelIntelligence.testNow", {
              defaultValue: "立即测试",
            })}
            disabled={running}
            onClick={(event) => {
              event.stopPropagation();
              onTest();
            }}
          >
            <Play size={12} />
          </button>
        </HoverTip>
      )}
    </div>
  );
}

function ResultRow({ row }: { row: ModelIntelligenceModelResult }) {
  const { t, i18n } = useTranslation();
  const keyName =
    row.keyName ||
    (row.keyId === "primary"
      ? t("modelIntelligence.primaryKey", { defaultValue: "主 Key" })
      : row.keyId);
  const pending = ["pending", "queued", "running"].includes(row.status);
  const labels: Record<string, string> = {
    running: t("modelIntelligence.testing", { defaultValue: "测试中" }),
    scored: t("modelIntelligence.ranked", { defaultValue: "已排名" }),
    partial: t("modelIntelligence.partial", { defaultValue: "部分样本" }),
    not_model: t("modelIntelligence.notModel", {
      defaultValue: "数列形态异常",
    }),
    unscorable: t("modelIntelligence.unscorable", {
      defaultValue: "有效样本不足",
    }),
  };
  const report = row.fingerprint;
  const probability = report?.candidates[0]?.probability;
  const percent = new Intl.NumberFormat(i18n.language, {
    style: "percent",
    maximumFractionDigits: 1,
  });
  return (
    <div className="border-t border-border py-1.5">
      <div
        className={cn(
          "flex min-w-0 items-center gap-2 whitespace-nowrap",
          pending
            ? "text-fg-3"
            : row.status === "partial"
              ? "text-fg-2"
              : row.success
                ? "text-fg-1"
                : "text-danger-text",
        )}
      >
        <span className="w-24 shrink-0 truncate" title={keyName}>
          {keyName}
        </span>
        <span className="min-w-0 flex-1 truncate" title={row.model}>
          {row.model}
        </span>
        <span
          className="shrink-0"
          title={t("modelIntelligence.testedAt", {
            defaultValue: "测试时间：{{time}}",
            time: formatTestTime(row.testedAt),
          })}
        >
          {labels[row.status] ??
            (pending
              ? t("modelIntelligence.notTested", { defaultValue: "待测试" })
              : t("modelIntelligence.failed", { defaultValue: "失败" }))}
        </span>
      </div>
      {report && (
        <div className="mt-1 space-y-1 whitespace-normal text-fg-2">
          <p title={report.referenceBuiltAt}>
            {t("modelIntelligence.validSamples", {
              defaultValue: "有效样本 {{used}} / {{total}}",
              used: report.usedSamples,
              total: report.samples.length,
            })}
            {probability != null && probability < 0.75 && (
              <>
                {" "}
                ·{" "}
                {t("modelIntelligence.lowConfidence", {
                  defaultValue: "置信度不足",
                })}
              </>
            )}
          </p>
          {report.candidates.length > 0 && (
            <ol className="space-y-0.5">
              {report.candidates.map((candidate, index) => (
                <li
                  key={candidate.model}
                  className="flex justify-between gap-2"
                >
                  <span className="min-w-0 truncate" title={candidate.model}>
                    {index + 1}. {candidate.displayName}
                  </span>
                  {candidate.probability != null && (
                    <span className="shrink-0 tabular-nums">
                      {percent.format(candidate.probability)}
                    </span>
                  )}
                </li>
              ))}
            </ol>
          )}
          {report.samples.map(
            (sample, index) =>
              sample.error && (
                <p key={index} className="break-all text-danger-text">
                  {t("modelIntelligence.sampleError", {
                    defaultValue: "样本 {{number}} 请求失败：{{error}}",
                    number: index + 1,
                    error: sample.error,
                  })}
                </p>
              ),
          )}
        </div>
      )}
      {row.error && <p className="break-all text-danger-text">{row.error}</p>}
    </div>
  );
}
