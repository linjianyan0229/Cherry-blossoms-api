import { useEffect, useRef, useState } from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { Loader2, Plus, RefreshCw, Trash2 } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import type {
  ApiKeyPool,
  ApiKeyPoolEntry,
  ApiKeyPoolUsage,
  ApiKeySchedulingStrategy,
  UsageData,
} from "@/types";
import { providersApi } from "@/lib/api/providers";
import type { AppId } from "@/lib/api/types";
import { extractCodexExperimentalBearerToken } from "@/utils/codexConfigUtils";
import { parseGrokBuildConfig } from "@/utils/grokBuildConfig";
import ApiKeyInput from "./ApiKeyInput";
import { isValidSessionRotationLimit } from "./SessionIdRotationField";

export type ApiKeyPoolDraftEntry = Omit<
  ApiKeyPoolEntry,
  "steps" | "weightTenths"
> & {
  steps: string;
  weight?: string;
};

export type ApiKeyPoolError =
  | "primaryKeyRequired"
  | "atLeastTwoKeys"
  | "keyRequired"
  | "duplicateKey"
  | "invalidKeyId"
  | "invalidSteps"
  | "invalidWeight";

export const apiKeyPoolErrorDefaults: Record<ApiKeyPoolError, string> = {
  primaryKeyRequired:
    "Enter a valid primary API key above before enabling multiple keys.",
  atLeastTwoKeys:
    "Add at least one additional API key, different from the primary key.",
  keyRequired:
    "Every additional API key must be non-empty and valid for HTTP authentication.",
  duplicateKey: "API keys must be different, including the primary key.",
  invalidKeyId:
    "Each additional API key must have a unique ID. Remove the invalid row and add it again.",
  invalidSteps: "Model steps must be an integer from 1 to 4294967295.",
  invalidWeight:
    "Enter a weight from 0.1 to 1000 with at most one decimal place.",
};

type ApiKeyPoolDraft = {
  enabled: boolean;
  strategy: ApiKeySchedulingStrategy;
  quotaPriority: boolean;
  primaryName: string;
  primarySteps: string;
  primaryWeight?: string;
  keys: ApiKeyPoolDraftEntry[];
};

const emptyKey = (): ApiKeyPoolDraftEntry => ({
  id: crypto.randomUUID(),
  name: "",
  apiKey: "",
  steps: "1",
});

const initialDraft = (initial?: ApiKeyPool): ApiKeyPoolDraft => ({
  enabled: initial?.enabled ?? false,
  strategy: initial?.strategy ?? "session",
  quotaPriority: initial?.quotaPriority ?? false,
  primaryName: initial?.primaryName ?? "",
  primarySteps: String(initial?.primarySteps ?? 1),
  primaryWeight: String((initial?.primaryWeightTenths ?? 10) / 10),
  keys: (initial?.keys ?? []).map(({ weightTenths, ...key }) => ({
    ...key,
    steps: String(key.steps ?? 1),
    weight: String((weightTenths ?? 10) / 10),
  })),
});

function weightTenths(raw = "1") {
  const normalized = raw.replace(",", ".");
  const n = Number(normalized);
  return /^(?:\d+|\d*\.\d)$/.test(normalized) && n >= 0.1 && n <= 1000
    ? Math.round(n * 10)
    : undefined;
}

/** Mirrors HTTP HeaderValue validation; spaces/tabs within a key are allowed. */
export function isValidPoolApiKey(raw: string): boolean {
  const key = raw.trim();
  return (
    !!key &&
    key !== "PROXY_MANAGED" &&
    !/[\u0000-\u0008\u000a-\u001f\u007f]/.test(key)
  );
}

export function validateApiKeyPool(
  draft: ApiKeyPoolDraft,
  primaryKey: string,
): ApiKeyPoolError | undefined {
  if (!draft.enabled) return undefined;
  if (!isValidPoolApiKey(primaryKey)) return "primaryKeyRequired";
  if (draft.keys.length === 0) return "atLeastTwoKeys";
  if (!isValidSessionRotationLimit(draft.primarySteps)) return "invalidSteps";
  if (draft.strategy === "weighted" && !weightTenths(draft.primaryWeight))
    return "invalidWeight";
  const seenKeys = new Set([primaryKey.trim()]);
  const seenIds = new Set(["primary"]);
  for (const entry of draft.keys) {
    if (!entry.id || entry.id !== entry.id.trim() || seenIds.has(entry.id))
      return "invalidKeyId";
    seenIds.add(entry.id);
    const key = entry.apiKey.trim();
    if (!isValidPoolApiKey(key)) return "keyRequired";
    if (seenKeys.has(key)) return "duplicateKey";
    seenKeys.add(key);
    if (!isValidSessionRotationLimit(entry.steps)) return "invalidSteps";
    if (draft.strategy === "weighted" && !weightTenths(entry.weight))
      return "invalidWeight";
  }
  return undefined;
}

/** Reads the credential actually used by the local proxy, including JSON/TOML edits. */
export function apiKeyPoolPrimaryKey(appId: AppId, value: unknown): string {
  try {
    const config = (typeof value === "string" ? JSON.parse(value) : value) as
      | Record<string, any>
      | undefined;
    const first = (...values: unknown[]) =>
      values.find((item) => typeof item === "string" && item.trim()) as
        | string
        | undefined;
    if (appId === "codex") {
      return (
        first(
          config?.env?.OPENAI_API_KEY,
          config?.auth?.OPENAI_API_KEY,
          config?.apiKey ?? config?.api_key,
          config?.config?.api_key ?? config?.config?.apiKey,
        ) ||
        (typeof config?.config === "string"
          ? extractCodexExperimentalBearerToken(config.config)
          : "") ||
        ""
      ).trim();
    }
    if (appId === "grokbuild") {
      return typeof config?.config === "string"
        ? parseGrokBuildConfig(config.config).apiKey.trim()
        : "";
    }
    if (appId === "gemini") {
      return (
        first(config?.env?.GEMINI_API_KEY, config?.apiKey ?? config?.api_key) ??
        ""
      ).trim();
    }
    if (appId === "agy") {
      return (first(config?.env?.GEMINI_API_KEY) ?? "").trim();
    }
    return (
      first(
        config?.env?.ANTHROPIC_AUTH_TOKEN,
        config?.env?.ANTHROPIC_API_KEY,
        config?.env?.OPENROUTER_API_KEY,
        config?.env?.OPENAI_API_KEY,
        config?.env?.GEMINI_API_KEY,
        config?.env?.AWS_BEARER_TOKEN_BEDROCK,
        config?.apiKey ?? config?.api_key,
      ) ?? ""
    ).trim();
  } catch {
    return "";
  }
}

export function useApiKeyPool(
  initial?: ApiKeyPool,
  resetKey?: unknown,
  primaryKey = "",
) {
  const [draft, setDraft] = useState(() => initialDraft(initial));
  const [configured, setConfigured] = useState(Boolean(initial));
  const syncedFor = useRef({ initial, resetKey });
  useEffect(() => {
    if (
      syncedFor.current.initial === initial &&
      syncedFor.current.resetKey === resetKey
    )
      return;
    syncedFor.current = { initial, resetKey };
    setDraft(initialDraft(initial));
    setConfigured(Boolean(initial));
  }, [initial, resetKey]);
  const error = validateApiKeyPool(draft, primaryKey);
  const config: ApiKeyPool | undefined = configured
    ? {
        enabled: draft.enabled,
        quotaPriority: draft.quotaPriority,
        strategy: draft.strategy,
        ...(weightTenths(draft.primaryWeight) !== 10 && {
          primaryWeightTenths: weightTenths(draft.primaryWeight),
        }),
        primaryName: draft.primaryName.trim() || undefined,
        primarySteps: isValidSessionRotationLimit(draft.primarySteps)
          ? Number(draft.primarySteps)
          : 1,
        keys: draft.keys.map((key) => ({
          id: key.id,
          ...(key.name?.trim() ? { name: key.name.trim() } : {}),
          apiKey: key.apiKey.trim(),
          ...(weightTenths(key.weight) !== 10 && {
            weightTenths: weightTenths(key.weight),
          }),
          steps: isValidSessionRotationLimit(key.steps) ? Number(key.steps) : 1,
        })),
      }
    : undefined;
  return {
    config,
    valid: !error,
    validate: (currentPrimaryKey: string) =>
      validateApiKeyPool(draft, currentPrimaryKey),
    fieldProps: {
      ...draft,
      error,
      onEnabledChange: (enabled: boolean) => {
        setConfigured(true);
        setDraft((current) => ({
          ...current,
          enabled,
          keys:
            enabled && current.keys.length === 0 ? [emptyKey()] : current.keys,
        }));
      },
      onStrategyChange: (strategy: ApiKeySchedulingStrategy) =>
        setDraft((current) => ({ ...current, strategy })),
      onQuotaPriorityChange: (quotaPriority: boolean) =>
        setDraft((current) => ({ ...current, quotaPriority })),
      onPrimaryStepsChange: (primarySteps: string) =>
        setDraft((current) => ({ ...current, primarySteps })),
      onPrimaryWeightChange: (primaryWeight: string) =>
        setDraft((current) => ({ ...current, primaryWeight })),
      onPrimaryNameChange: (primaryName: string) =>
        setDraft((current) => ({ ...current, primaryName })),
      onAddKey: () =>
        setDraft((current) => ({
          ...current,
          keys: [...current.keys, emptyKey()],
        })),
      onDeleteKey: (id: string) =>
        setDraft((current) => ({
          ...current,
          keys: current.keys.filter((key) => key.id !== id),
        })),
      onKeyChange: (id: string, change: Partial<ApiKeyPoolDraftEntry>) =>
        setDraft((current) => ({
          ...current,
          keys: current.keys.map((key) =>
            key.id === id ? { ...key, ...change, id: key.id } : key,
          ),
        })),
    },
  };
}

export type ApiKeyPoolFieldProps = ReturnType<
  typeof useApiKeyPool
>["fieldProps"] & {
  id: string;
  appId: AppId;
  providerId?: string;
};

function quotaText(plan: UsageData, t: TFunction) {
  if (plan.isValid === false) {
    return (
      plan.invalidMessage ||
      t("apiKeyPool.quotaInvalid", {
        defaultValue: "Quota exhausted or invalid; this key is skipped.",
      })
    );
  }
  if (plan.total === -1) {
    return t("apiKeyPool.unlimited", { defaultValue: "Unlimited quota" });
  }
  const amount = (value: number) =>
    [value.toLocaleString(), plan.unit].filter(Boolean).join(" ");
  const remaining =
    plan.remaining ??
    (typeof plan.total === "number" && typeof plan.used === "number"
      ? plan.total - plan.used
      : undefined);
  if (typeof remaining === "number" && Number.isFinite(remaining)) {
    return plan.remainingKind === "keyLimit"
      ? t("quota.remainingLimit", { value: amount(remaining) })
      : t("apiKeyPool.remaining", {
          defaultValue: "Remaining: {{value}} {{unit}}",
          value: remaining.toLocaleString(),
          unit: plan.unit ?? "",
        });
  }
  if (typeof plan.used === "number" && Number.isFinite(plan.used)) {
    return t("quota.usedAmount", { value: amount(plan.used) });
  }
  return t("apiKeyPool.quotaUnavailable", {
    defaultValue: "Quota unavailable; the fallback strategy applies.",
  });
}

export function ApiKeyPoolField({
  id,
  appId,
  providerId,
  enabled,
  strategy,
  quotaPriority,
  primaryName,
  primarySteps,
  primaryWeight,
  keys,
  error,
  onEnabledChange,
  onStrategyChange,
  onQuotaPriorityChange,
  onPrimaryNameChange,
  onPrimaryStepsChange,
  onPrimaryWeightChange,
  onAddKey,
  onDeleteKey,
  onKeyChange,
}: ApiKeyPoolFieldProps) {
  const { t } = useTranslation();
  const [usage, setUsage] = useState<ApiKeyPoolUsage[] | null>(null);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const [queryFailed, setQueryFailed] = useState(false);
  const requestId = useRef(0);
  useEffect(() => {
    requestId.current += 1;
    setUsage(null);
    setQueryFailed(false);
    setIsRefreshing(false);
    return () => {
      requestId.current += 1;
    };
  }, [appId, providerId]);

  const refreshUsage = async () => {
    if (!providerId || isRefreshing) return;
    const currentRequest = ++requestId.current;
    setIsRefreshing(true);
    setQueryFailed(false);
    try {
      const result = await providersApi.queryApiKeyPoolUsage(providerId, appId);
      if (requestId.current === currentRequest) setUsage(result);
    } catch {
      if (requestId.current === currentRequest) {
        setUsage(null);
        setQueryFailed(true);
      }
    } finally {
      if (requestId.current === currentRequest) setIsRefreshing(false);
    }
  };

  return (
    <div className="space-y-3 rounded-lg border border-border p-4">
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor={id}>
          {t("apiKeyPool.title", { defaultValue: "Multiple API keys" })}
        </Label>
        <Switch id={id} checked={enabled} onCheckedChange={onEnabledChange} />
      </div>
      <p className="text-xs leading-relaxed text-fg-2">
        {t("apiKeyPool.proxyOnly", {
          defaultValue:
            "Applies through the local proxy, including aggregation mode. Direct connections use only the primary API key above.",
        })}
      </p>
      {enabled && (
        <>
          <div className="flex items-center justify-between gap-2">
            <Label htmlFor={`${id}-quota`}>
              {t("apiKeyPool.quotaPriority", {
                defaultValue: "Prefer remaining quota",
              })}
            </Label>
            <Switch
              id={`${id}-quota`}
              checked={quotaPriority}
              onCheckedChange={onQuotaPriorityChange}
            />
          </div>
          {quotaPriority && (
            <p className="text-xs leading-relaxed text-fg-2">
              {t("apiKeyPool.quotaHelp", {
                defaultValue:
                  "Uses the key with the most remaining quota when assigning a session or switching keys. The assigned key is kept until its scheduled switch or quota exhaustion. An exhausted key is replaced early. If quota cannot be queried, a query fails, or units cannot be compared, the fallback strategy applies.",
              })}
            </p>
          )}
          <div className="space-y-2">
            <Label htmlFor={`${id}-strategy`}>
              {quotaPriority
                ? t("apiKeyPool.fallbackStrategy", {
                    defaultValue: "Fallback strategy",
                  })
                : t("apiKeyPool.strategy", {
                    defaultValue: "Scheduling strategy",
                  })}
            </Label>
            <Select
              value={strategy}
              onValueChange={(value) =>
                onStrategyChange(value as ApiKeySchedulingStrategy)
              }
            >
              <SelectTrigger id={`${id}-strategy`}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="session">
                  {t("apiKeyPool.session", {
                    defaultValue: "One key per session",
                  })}
                </SelectItem>
                <SelectItem value="roundRobin">
                  {t("apiKeyPool.roundRobin", {
                    defaultValue: "Rotate by model steps",
                  })}
                </SelectItem>
                <SelectItem value="weighted">
                  {t("apiKeyPool.weighted")}
                </SelectItem>
                <SelectItem value="ordered">
                  {t("apiKeyPool.ordered")}
                </SelectItem>
              </SelectContent>
            </Select>
            <p className="text-xs leading-relaxed text-fg-2">
              {strategy === "weighted"
                ? t("apiKeyPool.weightedHelp")
                : strategy === "ordered"
                  ? t("apiKeyPool.orderedHelp")
                  : strategy === "session"
                    ? t("apiKeyPool.sessionHelp", {
                        defaultValue:
                          "New sessions are assigned keys in order: session A → Key 1, B → Key 2, C → Key 1. A session keeps its assigned key. Without a stable client session ID, each request is assigned a key instead.",
                      })
                    : t("apiKeyPool.stepsHelp", {
                        defaultValue:
                          "Within each session, keys rotate after their configured number of model steps. Concurrent copies stay on the same key, and each counts as a step; reaching the limit switches keys for the next request batch. Failures, cancellations and tool continuations count; internal retries keep the same key. Without a session ID, steps are counted across requests.",
                      })}
            </p>
          </div>
          <p className="text-xs text-fg-2">
            {t("apiKeyPool.primaryHint", {
              defaultValue:
                "Key 1 is the primary API key above. Add at least one different key below.",
            })}
          </p>
          <div className="space-y-2">
            <Label htmlFor={`${id}-primary-name`}>
              {t("apiKeyPool.keyName", {
                defaultValue: "Key {{number}} name (optional)",
                number: 1,
              })}
            </Label>
            <Input
              id={`${id}-primary-name`}
              value={primaryName}
              onChange={(event) => onPrimaryNameChange(event.target.value)}
            />
          </div>
          {(strategy === "roundRobin" || strategy === "weighted") && (
            <div className="space-y-2">
              <Label htmlFor={`${id}-primary-steps`}>
                {strategy === "weighted"
                  ? t("apiKeyPool.weight", { number: 1 })
                  : t("apiKeyPool.primarySteps", {
                      defaultValue: "Key 1 model steps",
                    })}
              </Label>
              <Input
                id={`${id}-primary-steps`}
                type="text"
                inputMode={strategy === "weighted" ? "decimal" : "numeric"}
                value={
                  strategy === "weighted"
                    ? (primaryWeight ?? "1")
                    : primarySteps
                }
                onChange={(event) =>
                  (strategy === "weighted"
                    ? onPrimaryWeightChange
                    : onPrimaryStepsChange)(event.target.value)
                }
                aria-invalid={
                  strategy === "weighted"
                    ? !weightTenths(primaryWeight)
                    : !isValidSessionRotationLimit(primarySteps)
                }
              />
            </div>
          )}
          {keys.map((key, index) => (
            <div key={key.id} className="space-y-3 rounded-md bg-subtle p-3">
              <div className="flex items-center justify-between gap-2">
                <Label htmlFor={`${id}-${key.id}-name`}>
                  {t("apiKeyPool.keyName", {
                    defaultValue: "Key {{number}} name (optional)",
                    number: index + 2,
                  })}
                </Label>
                <Button
                  type="button"
                  variant="ghost"
                  size="icon"
                  onClick={() => onDeleteKey(key.id)}
                  aria-label={t("apiKeyPool.deleteKey", {
                    defaultValue: "Delete Key {{number}}",
                    number: index + 2,
                  })}
                >
                  <Trash2 className="h-4 w-4" />
                </Button>
              </div>
              <Input
                id={`${id}-${key.id}-name`}
                value={key.name ?? ""}
                onChange={(event) =>
                  onKeyChange(key.id, { name: event.target.value })
                }
              />
              <ApiKeyInput
                id={`${id}-${key.id}-key`}
                label={t("apiKeyPool.keyLabel", {
                  defaultValue: "Key {{number}}",
                  number: index + 2,
                })}
                value={key.apiKey}
                onChange={(apiKey) => onKeyChange(key.id, { apiKey })}
                required
              />
              {(strategy === "roundRobin" || strategy === "weighted") && (
                <div className="space-y-2">
                  <Label htmlFor={`${id}-${key.id}-steps`}>
                    {strategy === "weighted"
                      ? t("apiKeyPool.weight", { number: index + 2 })
                      : t("apiKeyPool.keySteps", {
                          defaultValue: "Key {{number}} model steps",
                          number: index + 2,
                        })}
                  </Label>
                  <Input
                    id={`${id}-${key.id}-steps`}
                    type="text"
                    inputMode={strategy === "weighted" ? "decimal" : "numeric"}
                    value={
                      strategy === "weighted" ? (key.weight ?? "1") : key.steps
                    }
                    onChange={(event) =>
                      onKeyChange(
                        key.id,
                        strategy === "weighted"
                          ? { weight: event.target.value }
                          : { steps: event.target.value },
                      )
                    }
                    aria-invalid={
                      strategy === "weighted"
                        ? !weightTenths(key.weight)
                        : !isValidSessionRotationLimit(key.steps)
                    }
                  />
                </div>
              )}
            </div>
          ))}
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={onAddKey}
            className="gap-2"
          >
            <Plus className="h-4 w-4" />
            {t("apiKeyPool.addKey", { defaultValue: "Add API key" })}
          </Button>
          {error && (
            <p role="alert" className="text-xs text-destructive">
              {t(`apiKeyPool.${error}`, {
                defaultValue: apiKeyPoolErrorDefaults[error],
              })}
            </p>
          )}
          {quotaPriority && (
            <div className="space-y-2 border-t border-border pt-3">
              {providerId && (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={refreshUsage}
                  disabled={isRefreshing}
                  className="gap-2"
                >
                  {isRefreshing ? (
                    <Loader2 className="h-4 w-4 animate-spin" />
                  ) : (
                    <RefreshCw className="h-4 w-4" />
                  )}
                  {t("apiKeyPool.refreshQuota", {
                    defaultValue: "Refresh key quotas",
                  })}
                </Button>
              )}
              <p className="text-xs text-fg-2">
                {t("apiKeyPool.savedQuotaHint", {
                  defaultValue:
                    "Quota queries use the saved keys and usage-query settings. Save changes before refreshing.",
                })}
              </p>
              {queryFailed && (
                <p role="status" className="text-xs text-fg-2">
                  {t("apiKeyPool.quotaUnavailable", {
                    defaultValue:
                      "Quota unavailable; the fallback strategy applies.",
                  })}
                </p>
              )}
              {usage?.map((entry, index) => (
                <div key={entry.keyId} className="space-y-1 text-xs text-fg-2">
                  <p className="font-medium">
                    {entry.name ||
                      t("apiKeyPool.keyLabel", {
                        defaultValue: "Key {{number}}",
                        number: entry.keyId === "primary" ? 1 : index + 1,
                      })}
                  </p>
                  {entry.result.success && entry.result.data?.length ? (
                    entry.result.data.map((plan, planIndex) => (
                      <p key={planIndex}>
                        {plan.planName && `${plan.planName}: `}
                        {quotaText(plan, t)}
                      </p>
                    ))
                  ) : (
                    <p>
                      {t("apiKeyPool.quotaUnavailable", {
                        defaultValue:
                          "Quota unavailable; the fallback strategy applies.",
                      })}
                    </p>
                  )}
                </div>
              ))}
            </div>
          )}
        </>
      )}
    </div>
  );
}
