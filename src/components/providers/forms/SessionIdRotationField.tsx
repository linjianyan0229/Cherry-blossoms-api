import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import type { SessionIdRotation } from "@/types";

export function isValidSessionRotationLimit(raw: string): boolean {
  const value = raw.trim();
  return (
    /^\d+$/.test(value) && Number(value) >= 1 && Number(value) <= 4294967295
  );
}

export function useSessionIdRotation(
  initial?: SessionIdRotation,
  resetKey?: unknown,
) {
  const [enabled, setEnabled] = useState(initial?.enabled ?? false);
  const [maxCalls, setMaxCalls] = useState(String(initial?.maxCalls ?? 10));
  useEffect(() => {
    setEnabled(initial?.enabled ?? false);
    setMaxCalls(String(initial?.maxCalls ?? 10));
  }, [initial, resetKey]);
  const valid = !enabled || isValidSessionRotationLimit(maxCalls);
  const config: SessionIdRotation | undefined =
    enabled || initial
      ? {
          enabled,
          maxCalls: isValidSessionRotationLimit(maxCalls)
            ? Number(maxCalls)
            : 10,
        }
      : undefined;
  return {
    config,
    valid,
    fieldProps: {
      enabled,
      onEnabledChange: setEnabled,
      maxCalls,
      onMaxCallsChange: setMaxCalls,
    },
  };
}

interface Props {
  id: string;
  enabled: boolean;
  onEnabledChange: (value: boolean) => void;
  maxCalls: string;
  onMaxCallsChange: (value: string) => void;
}

export function SessionIdRotationField({
  id,
  enabled,
  onEnabledChange,
  maxCalls,
  onMaxCallsChange,
}: Props) {
  const { t } = useTranslation();
  const invalid = enabled && !isValidSessionRotationLimit(maxCalls);
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor={id}>
          {t("providerForm.sessionIdRotation", {
            defaultValue: "Rotate upstream session ID",
          })}
        </Label>
        <Switch id={id} checked={enabled} onCheckedChange={onEnabledChange} />
      </div>
      <p id={`${id}-help`} className="text-xs text-muted-foreground">
        {t("providerForm.sessionIdRotationHelp", {
          defaultValue:
            "Local proxy only. Each dispatched model copy counts as one step, including failures, cancellations and tool continuations. Internal proxy retries reuse that copy’s step and ID. Tool execution, auxiliary requests and SSE chunks do not add steps. After N steps, the next copy starts a new ID. Local history is preserved. Requires a stable client session ID; upstream counting may differ.",
        })}
      </p>
      {enabled && (
        <>
          <Label htmlFor={`${id}-limit`}>
            {t("providerForm.sessionIdRotationLimit", {
              defaultValue: "Model steps per session ID",
            })}
          </Label>
          <Input
            id={`${id}-limit`}
            type="text"
            inputMode="numeric"
            value={maxCalls}
            onChange={(event) => onMaxCallsChange(event.target.value)}
            aria-invalid={invalid}
            aria-describedby={`${id}-help${invalid ? ` ${id}-error` : ""}`}
          />
          {invalid && (
            <p
              id={`${id}-error`}
              role="alert"
              className="text-xs text-destructive"
            >
              {t("providerForm.sessionIdRotationInvalid", {
                defaultValue: "Enter an integer from 1 to 4294967295.",
              })}
            </p>
          )}
        </>
      )}
    </div>
  );
}
