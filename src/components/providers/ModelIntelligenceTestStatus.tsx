import { Loader2, Play } from "lucide-react";
import { useTranslation } from "react-i18next";
import type {
  ModelIntelligenceTestConfig,
  ModelIntelligenceTestResult,
} from "@/types";
import { cn } from "@/lib/utils";
import { HoverTip } from "@/components/ui/hover-tip";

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

  return (
    <div className="mt-1.5 space-y-1 text-caption" aria-live="polite">
      <div className="flex min-w-0 items-center gap-1.5 text-fg-3">
        <span>
          {t("modelIntelligence.title", { defaultValue: "模型智商测试" })}
        </span>
        {running && enabled ? (
          <span className="inline-flex items-center gap-1">
            <Loader2 size={12} className="animate-spin" />
            {t("modelIntelligence.testing", { defaultValue: "测试中" })}
          </span>
        ) : results.length === 0 ? (
          <span>
            {enabled
              ? t("modelIntelligence.notTested", { defaultValue: "待测试" })
              : t("modelIntelligence.disabled", { defaultValue: "未启用" })}
          </span>
        ) : null}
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
      {results.map((row) => {
        const pending = ["pending", "queued", "running"].includes(row.status);
        const passed = row.success && row.status === "passed";
        const keyName =
          row.keyName ||
          (row.keyId === "primary"
            ? t("modelIntelligence.primaryKey", { defaultValue: "主 Key" })
            : row.keyId);
        const label = `${providerName}-${keyName}`;
        const detail = [
          `${label} · ${row.model}`,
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
              "flex min-w-0 flex-wrap items-center gap-x-1.5",
              pending
                ? "text-fg-3"
                : passed
                  ? "text-success-text"
                  : "text-danger-text",
            )}
            title={detail}
          >
            <span className="max-w-full truncate">{label}</span>
            <span className="max-w-full truncate">{row.model}</span>
            <span className="shrink-0">
              {pending
                ? row.status === "running"
                  ? t("modelIntelligence.testing", { defaultValue: "测试中" })
                  : t("modelIntelligence.notTested", { defaultValue: "待测试" })
                : passed
                  ? row.responseTimeMs === undefined
                    ? t("modelIntelligence.successWithoutDuration", {
                        defaultValue: "成功",
                      })
                    : t("modelIntelligence.success", {
                        defaultValue: "成功，{{time}}ms",
                        time: Math.round(row.responseTimeMs),
                      })
                  : t("modelIntelligence.failure", {
                      defaultValue: "失败，{{model}}模型",
                      model: row.model,
                    })}
            </span>
          </div>
        );
      })}
    </div>
  );
}
