import { ChevronDown, Loader2, Play } from "lucide-react";
import { useTranslation } from "react-i18next";
import type {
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
  const pendingCount = results.filter((row) =>
    ["pending", "queued", "running"].includes(row.status),
  ).length;
  const passedCount = results.filter(
    (row) => row.success && row.status === "passed",
  ).length;
  const failedCount = results.length - pendingCount - passedCount;
  const summary = [
    {
      count: failedCount,
      label: t("modelIntelligence.failedCount", {
        defaultValue: "失败 {{count}}",
        count: failedCount,
      }),
      className: "text-danger-text",
    },
    {
      count: passedCount,
      label: t("modelIntelligence.passedCount", {
        defaultValue: "成功 {{count}}",
        count: passedCount,
      }),
      className: "text-success-text",
    },
    {
      count: pendingCount,
      label: t("modelIntelligence.pendingCount", {
        defaultValue: "待完成 {{count}}",
        count: pendingCount,
      }),
      className: "text-fg-3",
    },
  ].filter((item) => item.count > 0);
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
        title={t("modelIntelligence.title", { defaultValue: "模型智商测试" })}
      >
        {t("modelIntelligence.title", { defaultValue: "模型智商测试" })}
      </span>
      {running && enabled ? (
        <span className="inline-flex shrink-0 items-center gap-1">
          <Loader2 size={12} className="animate-spin" />
          {t("modelIntelligence.testing", { defaultValue: "测试中" })}
        </span>
      ) : results.length === 0 ? (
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
              title={`${summary.map((item) => item.label).join(" · ")} · ${viewResultsLabel}`}
              onClick={(event) => event.stopPropagation()}
            >
              <span className="min-w-0 truncate tabular-nums">
                {summary.map((item, index) => (
                  <span key={item.className}>
                    {index > 0 && <span aria-hidden="true"> · </span>}
                    <span className={item.className}>{item.label}</span>
                  </span>
                ))}
              </span>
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
              {t("modelIntelligence.title", { defaultValue: "模型智商测试" })}
            </div>
            <div className="space-y-1">
              {results.map((row) => {
                const pending = ["pending", "queued", "running"].includes(
                  row.status,
                );
                const passed = row.success && row.status === "passed";
                const keyName =
                  row.keyName ||
                  (row.keyId === "primary"
                    ? t("modelIntelligence.primaryKey", {
                        defaultValue: "主 Key",
                      })
                    : row.keyId);
                const detail = [
                  `${providerName}-${keyName} · ${row.model}`,
                  t("modelIntelligence.testedAt", {
                    defaultValue: "测试时间：{{time}}",
                    time: formatTestTime(row.testedAt),
                  }),
                  row.answer &&
                    t("modelIntelligence.answer", {
                      defaultValue: "模型回答：{{answer}}",
                      answer: row.answer,
                    }),
                  row.error &&
                    t("modelIntelligence.error", {
                      defaultValue: "失败原因：{{error}}",
                      error: row.error,
                    }),
                ]
                  .filter(Boolean)
                  .join("\n");
                return (
                  <div
                    key={`${row.keyId}:${row.model}`}
                    className={cn(
                      "flex min-w-0 items-center gap-2 whitespace-nowrap py-1",
                      pending
                        ? "text-fg-3"
                        : passed
                          ? "text-success-text"
                          : "text-danger-text",
                    )}
                    title={detail}
                  >
                    <span className="w-24 shrink-0 truncate" title={keyName}>
                      {keyName}
                    </span>
                    <span className="min-w-0 flex-1 truncate" title={row.model}>
                      {row.model}
                    </span>
                    <span className="shrink-0 tabular-nums">
                      {pending
                        ? row.status === "running"
                          ? t("modelIntelligence.testing", {
                              defaultValue: "测试中",
                            })
                          : t("modelIntelligence.notTested", {
                              defaultValue: "待测试",
                            })
                        : passed
                          ? row.responseTimeMs === undefined
                            ? t("modelIntelligence.successWithoutDuration", {
                                defaultValue: "成功",
                              })
                            : t("modelIntelligence.success", {
                                defaultValue: "成功，{{time}}ms",
                                time: Math.round(row.responseTimeMs),
                              })
                          : t("modelIntelligence.failed", {
                              defaultValue: "失败",
                            })}
                    </span>
                  </div>
                );
              })}
            </div>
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
