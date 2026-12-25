import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import type { UseQueryResult } from "@tanstack/react-query";
import { QuotaLines } from "@/components/quota/QuotaLines";
import {
  failedLines,
  remainingLimitLine,
  type QuotaDisplay,
  type QuotaLine,
} from "@/components/quota/quotaRules";
import { useQuotaDisplay } from "@/components/quota/useQuotaDisplay";
import type { ApiKeyPoolUsage, UsageData } from "@/types";

function quotaValue(
  plan: UsageData | undefined,
  t: TFunction,
  display: QuotaDisplay,
): Pick<QuotaLine, "text" | "tone" | "left" | "detail"> {
  if (plan?.isValid === false) {
    return {
      text: t("quota.planExpired"),
      tone: "danger",
      left: -1,
      detail: plan.invalidMessage,
    };
  }
  if (plan?.total === -1) {
    return {
      text: t("apiKeyPool.unlimited", { defaultValue: "Unlimited quota" }),
      tone: "normal",
      left: Infinity,
    };
  }
  const format = (value: number) =>
    value.toLocaleString(undefined, { maximumFractionDigits: 2 });
  const amount = (value: number) =>
    [format(value), plan?.unit].filter(Boolean).join(" ");
  const remaining =
    plan?.remaining ??
    (typeof plan?.total === "number" && typeof plan.used === "number"
      ? plan.total - plan.used
      : undefined);
  if (typeof remaining === "number" && Number.isFinite(remaining)) {
    if (plan?.remainingKind === "keyLimit") {
      return remainingLimitLine(t, {
        remaining,
        total: plan.total,
        used: plan.used,
        unit: plan.unit,
        display,
        detail: t("quota.remainingLimitFull", { value: amount(remaining) }),
      });
    }
    return {
      text: amount(remaining),
      detail: t("apiKeyPool.remaining", {
        defaultValue: "Remaining {{value}} {{unit}}",
        value: format(remaining),
        unit: plan?.unit ?? "",
      }),
      tone: remaining <= 0 ? "danger" : "normal",
      left: remaining,
    };
  }
  if (typeof plan?.used === "number" && Number.isFinite(plan.used)) {
    return {
      text: t("usage.used") + " " + amount(plan.used),
      tone: "plain",
      left: Infinity,
    };
  }
  return {
    text: t("quota.failed", { defaultValue: "Quota unavailable" }),
    tone: "danger",
    left: -2,
  };
}

function keyLines(
  entry: ApiKeyPoolUsage,
  index: number,
  t: TFunction,
  display: QuotaDisplay,
): QuotaLine[] {
  const label =
    entry.name?.trim() ||
    t("apiKeyPool.keyLabel", {
      defaultValue: "Key {{number}}",
      number: index + 1,
    });
  const data = entry.result.success ? entry.result.data : undefined;
  const plans = data?.length ? data : [undefined];
  return plans.map((plan, planIndex) => {
    const value = quotaValue(plan, t, display);
    const name = [label, plan?.planName].filter(Boolean).join(" · ");
    const prefix = plans.length > 1 ? name : label;
    return {
      ...value,
      key: entry.keyId + "/" + planIndex,
      prefix,
      detail: name + ": " + (value.detail || value.text),
    };
  });
}

export function ApiKeyPoolQuotaFooter({
  query,
}: {
  query: UseQueryResult<ApiKeyPoolUsage[]>;
}) {
  const { t } = useTranslation();
  const display = useQuotaDisplay();
  const { data, dataUpdatedAt, isFetching, isError, refetch } = query;
  if (!data && !isError) return null;
  const lines =
    !isError && data?.length
      ? data.flatMap((entry, index) => keyLines(entry, index, t, display))
      : failedLines(t);
  return (
    <div
      role="group"
      aria-label={t("apiKeyPool.cardQuota", { defaultValue: "API key quotas" })}
    >
      <QuotaLines
        lines={lines}
        max={lines.length}
        queriedAt={dataUpdatedAt}
        loading={isFetching}
        onRefresh={async () => {
          const result = await refetch();
          return {
            isError:
              result.isError ||
              !result.data?.length ||
              result.data.some(
                (entry) => !entry.result.success || !entry.result.data?.length,
              ),
          };
        }}
      />
    </div>
  );
}
