import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import type { CodexHandoff } from "@/types";
import { isValidSessionRotationLimit } from "./SessionIdRotationField";

const defaults: CodexHandoff = {
  enabled: false,
  calls: [70, 78, 80],
  inputTokens: [160000, 180000, 200000],
};

const stages = ["draft", "start", "stop"] as const;
const metrics = ["calls", "inputTokens"] as const;

function toForm(value = defaults) {
  return {
    enabled: value.enabled,
    calls: value.calls.map(String),
    inputTokens: value.inputTokens.map(String),
  };
}

function parseRange(values: string[]): CodexHandoff["calls"] | undefined {
  if (!values.every(isValidSessionRotationLimit)) return;
  const [draft, start, stop] = values.map(Number);
  if (draft <= start && start <= stop) return [draft, start, stop];
}

export function useCodexHandoff(initial?: CodexHandoff, providerId?: string) {
  const [form, setForm] = useState(() => toForm(initial));
  useEffect(() => setForm(toForm(initial)), [initial, providerId]);
  const calls = parseRange(form.calls);
  const inputTokens = parseRange(form.inputTokens);
  const valid = !form.enabled || (!!calls && !!inputTokens);
  const config =
    form.enabled || initial
      ? {
          enabled: form.enabled,
          calls: calls ?? initial?.calls ?? defaults.calls,
          inputTokens:
            inputTokens ?? initial?.inputTokens ?? defaults.inputTokens,
        }
      : undefined;
  return { config, valid, fieldProps: { form, setForm, valid } };
}

export function CodexHandoffField({
  form,
  setForm,
  valid,
}: ReturnType<typeof useCodexHandoff>["fieldProps"]) {
  const { t } = useTranslation();
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor="codex-handoff">{t("providerForm.handoff.title")}</Label>
        <Switch
          id="codex-handoff"
          checked={form.enabled}
          onCheckedChange={(enabled) => setForm({ ...form, enabled })}
          aria-describedby="codex-handoff-help"
        />
      </div>
      <p id="codex-handoff-help" className="text-xs text-muted-foreground">
        {t("providerForm.handoff.help")}
      </p>
      {form.enabled && (
        <>
          <table className="w-full table-fixed text-left text-xs">
            <thead>
              <tr>
                <th scope="col">{t("providerForm.handoff.stage")}</th>
                {metrics.map((metric) => (
                  <th key={metric} scope="col">
                    {t(`providerForm.handoff.${metric}`)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {stages.map((stage, index) => (
                <tr key={stage}>
                  <th scope="row" className="pr-2 font-medium">
                    {t(`providerForm.handoff.${stage}`)}
                  </th>
                  {metrics.map((metric) => (
                    <td key={metric} className="pr-2 pt-2">
                      <Input
                        inputMode="numeric"
                        aria-label={`${t(`providerForm.handoff.${stage}`)} · ${t(`providerForm.handoff.${metric}`)}`}
                        aria-invalid={!parseRange(form[metric])}
                        aria-describedby={
                          valid ? undefined : "codex-handoff-error"
                        }
                        value={form[metric][index]}
                        onChange={(event) => {
                          const values = [...form[metric]];
                          values[index] = event.target.value;
                          setForm({ ...form, [metric]: values });
                        }}
                      />
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
          {!valid && (
            <p
              id="codex-handoff-error"
              role="alert"
              className="text-xs text-destructive"
            >
              {t("providerForm.handoff.invalid")}
            </p>
          )}
          <p className="text-xs text-muted-foreground">
            {t("providerForm.handoff.behavior")}
          </p>
        </>
      )}
    </div>
  );
}
