import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import type { RequestConcurrency } from "@/types";

export function isValidRequestConcurrencyCount(raw: string): boolean {
  const value = raw.trim();
  return /^\d+$/.test(value) && Number(value) >= 1 && Number(value) <= 32;
}

export function useRequestConcurrency(
  initial?: RequestConcurrency,
  resetKey?: unknown,
) {
  const [enabled, setEnabled] = useState(initial?.enabled ?? false);
  const [count, setCount] = useState(String(initial?.count ?? 10));
  const [configured, setConfigured] = useState(Boolean(initial));
  useEffect(() => {
    setEnabled(initial?.enabled ?? false);
    setCount(String(initial?.count ?? 10));
    setConfigured(Boolean(initial));
  }, [initial, resetKey]);
  const valid = !enabled || isValidRequestConcurrencyCount(count);
  const config: RequestConcurrency | undefined = configured
    ? {
        enabled,
        count: isValidRequestConcurrencyCount(count) ? Number(count) : 10,
      }
    : undefined;
  return {
    config,
    valid,
    fieldProps: {
      enabled,
      onEnabledChange: (value: boolean) => {
        setConfigured(true);
        setEnabled(value);
      },
      count,
      onCountChange: (value: string) => {
        setConfigured(true);
        setCount(value);
      },
    },
  };
}

interface Props {
  id: string;
  enabled: boolean;
  onEnabledChange: (value: boolean) => void;
  count: string;
  onCountChange: (value: string) => void;
}

export function RequestConcurrencyField({
  id,
  enabled,
  onEnabledChange,
  count,
  onCountChange,
}: Props) {
  const { t } = useTranslation();
  const invalid = enabled && !isValidRequestConcurrencyCount(count);
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor={id}>
          {t("providerForm.requestConcurrency", {
            defaultValue: "Concurrent requests",
          })}
        </Label>
        <Switch id={id} checked={enabled} onCheckedChange={onEnabledChange} />
      </div>
      <p id={`${id}-help`} className="text-xs text-muted-foreground">
        {t("providerForm.requestConcurrencyHelp", {
          defaultValue:
            "Local proxy only. Send copies of each model request concurrently using the same key. Return the first valid successful response and cancel the others. Each copy counts as a model step. Auxiliary requests are not copied. More requests may increase usage and cost; cancellation does not guarantee that the upstream stops billing.",
        })}
      </p>
      {enabled && (
        <>
          <Label htmlFor={`${id}-count`}>
            {t("providerForm.requestConcurrencyCount", {
              defaultValue: "Concurrent request count",
            })}
          </Label>
          <Input
            id={`${id}-count`}
            type="text"
            inputMode="numeric"
            value={count}
            onChange={(event) => onCountChange(event.target.value)}
            aria-invalid={invalid}
            aria-describedby={`${id}-help${invalid ? ` ${id}-error` : ""}`}
          />
          {invalid && (
            <p
              id={`${id}-error`}
              role="alert"
              className="text-xs text-destructive"
            >
              {t("providerForm.requestConcurrencyInvalid", {
                defaultValue: "Enter an integer from 1 to 32.",
              })}
            </p>
          )}
        </>
      )}
    </div>
  );
}
