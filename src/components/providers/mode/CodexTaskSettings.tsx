import { useId, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQueryClient } from "@tanstack/react-query";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { settingsApi } from "@/lib/api";
import { useSettingsQuery } from "@/lib/query";
import { toast } from "@/lib/toast";
import type { Provider, Settings } from "@/types";
import { extractCodexModelName } from "@/utils/codexConfigUtils";
import { extractErrorMessage } from "@/utils/errorUtils";
import { blockedFromRouting } from "@/components/providers/presentation";
import { isOfficialAccount } from "@/utils/providerCapabilities";

const DEFAULT = "default";
const SESSION = "session";
const AUTO = "auto";
const labelClass = "text-caption font-semibold text-fg-2";
const providerValue = (id: string) => "provider:" + id;

type Task = "image" | "compact";
type Draft = {
  choice: string;
  model: string;
  size: string;
  timeout: string;
  fallback: boolean;
};

function initial(settings: Settings, task: Task): Draft {
  const image = task === "image" ? settings.codexImageRoute : undefined;
  const route = task === "image" ? image : settings.codexCompactTarget;
  return {
    choice: route?.providerId
      ? providerValue(route.providerId)
      : image
        ? SESSION
        : DEFAULT,
    model: route?.model ?? "",
    size: image?.size ?? AUTO,
    timeout: String(image?.timeoutSeconds ?? 300),
    fallback: image?.fallbackToDefault ?? false,
  };
}

function modelOptions(provider: Provider | undefined, image: boolean) {
  const options = new Set<string>();
  const config = provider?.settingsConfig;
  const add = (model: unknown) => {
    if (
      typeof model === "string" &&
      model.trim() &&
      (!image || /image|dall-e|flux|seedream|banana/i.test(model))
    )
      options.add(model.trim());
  };
  if (image) add("gpt-image-2");
  if (typeof config?.config === "string")
    add(extractCodexModelName(config.config));
  const rows = config?.modelCatalog?.models;
  if (Array.isArray(rows)) rows.forEach((row) => add(row?.model));
  return [...options];
}

export function CodexTaskSettings({ providers }: { providers: Provider[] }) {
  const { data: settings } = useSettingsQuery();
  const [saving, setSaving] = useState(false);
  const { t } = useTranslation();
  const previewId = useId();
  const client = useQueryClient();
  if (!settings) return null;
  const savePatch = async (patch: Partial<Settings>) => {
    if (saving) return false;
    setSaving(true);
    try {
      // Read on save so each control preserves settings edited elsewhere.
      await settingsApi.save({ ...(await settingsApi.get()), ...patch });
      await client.invalidateQueries({ queryKey: ["settings"] });
      return true;
    } catch (error) {
      toast.error(
        t("mode.stackSettings.saveFailed", {
          error: extractErrorMessage(error),
        }),
      );
      return false;
    } finally {
      setSaving(false);
    }
  };
  const available = providers.filter(
    (p) =>
      !blockedFromRouting("codex", p) &&
      !(
        settings.codexProxyWithoutOfficialLogin && isOfficialAccount("codex", p)
      ),
  );
  return (
    <>
      {(["image", "compact"] as const).map((task) => (
        <TaskFields
          key={task}
          task={task}
          providers={available}
          settings={settings}
          saving={saving}
          savePatch={savePatch}
        />
      ))}
      <section className="space-y-2 border-b border-border pb-3">
        <div className="flex items-center justify-between gap-2">
          <label
            htmlFor={previewId}
            className="text-body font-semibold text-fg-1"
          >
            {t("codexTasks.compressToolImages")}
          </label>
          <Switch
            id={previewId}
            aria-describedby={previewId + "-help"}
            disabled={saving}
            checked={settings.codexCompressToolImages ?? true}
            onCheckedChange={(enabled) =>
              void savePatch({ codexCompressToolImages: enabled })
            }
          />
        </div>
        <p id={previewId + "-help"} className="text-caption text-fg-2">
          {t("codexTasks.compressToolImagesHelp")}
        </p>
      </section>
    </>
  );
}

function TaskFields({
  task,
  providers,
  settings,
  saving,
  savePatch,
}: {
  task: Task;
  providers: Provider[];
  settings: Settings;
  saving: boolean;
  savePatch: (patch: Partial<Settings>) => Promise<boolean>;
}) {
  const { t } = useTranslation();
  const id = useId();
  const image = task === "image";
  const [draft, setDraft] = useState<Draft>();
  const value = draft ?? initial(settings, task);
  const change = (patch: Partial<Draft>) => setDraft({ ...value, ...patch });
  const provider = providers.find((p) => providerValue(p.id) === value.choice);
  const active = value.choice !== DEFAULT;
  const missing = active && value.choice !== SESSION && !provider;
  const model = value.model.trim();
  const timeout = Number(value.timeout);
  const invalidTimeout =
    !Number.isInteger(timeout) || timeout < 1 || timeout > 3600;
  const invalid = missing || (active && (image ? invalidTimeout : !model));
  const save = async () => {
    if (saving || invalid) return;
    const patch: Partial<Settings> = {};
    if (image) {
      patch.codexImageRoute = active
        ? {
            providerId: provider?.id,
            model: model || undefined,
            size: value.size === AUTO ? undefined : value.size,
            timeoutSeconds: timeout,
            fallbackToDefault: value.fallback,
          }
        : undefined;
    } else {
      patch.codexCompactTarget = provider
        ? { providerId: provider.id, model }
        : undefined;
    }
    if (await savePatch(patch)) setDraft(undefined);
  };
  return (
    <section className="space-y-2 border-b border-border pb-3">
      <h3 className="text-body font-semibold text-fg-1">
        {image ? t("codexTasks.image") : t("codexTasks.compact")}
      </h3>
      <p className="text-caption text-fg-2">
        {image ? t("codexTasks.imageHelp") : t("codexTasks.compactHelp")}
      </p>
      <Select
        value={value.choice}
        disabled={saving}
        onValueChange={(choice) => change({ choice, model: "" })}
      >
        <SelectTrigger
          className="h-9"
          aria-label={
            image
              ? t("codexTasks.imageProvider")
              : t("codexTasks.compactProvider")
          }
        >
          <SelectValue />
        </SelectTrigger>
        <SelectContent className="z-[70]">
          <SelectItem value={DEFAULT}>
            {image
              ? t("codexTasks.defaultImage")
              : t("codexTasks.defaultCompact")}
          </SelectItem>
          {image && (
            <SelectItem value={SESSION}>{t("codexTasks.session")}</SelectItem>
          )}
          {providers.map((p) => (
            <SelectItem key={p.id} value={providerValue(p.id)}>
              {p.name}
            </SelectItem>
          ))}
          {missing && (
            <SelectItem value={value.choice} disabled>
              {t("codexTasks.missing")}
            </SelectItem>
          )}
        </SelectContent>
      </Select>
      {image && provider && (
        <p className="text-caption text-fg-2">
          {t("codexTasks.imageToolHint")}
        </p>
      )}
      {missing && (
        <p role="alert" className="text-caption text-warning-text">
          {t("codexTasks.missing")}
        </p>
      )}
      {active && (
        <div className="space-y-1.5">
          <label className={labelClass} htmlFor={id}>
            {image ? t("codexTasks.imageModel") : t("codexTasks.summaryModel")}
          </label>
          <Input
            id={id}
            list={id + "-models"}
            maxLength={512}
            disabled={saving}
            placeholder={
              image ? t("codexTasks.keepModel") : t("codexTasks.enterModel")
            }
            value={value.model}
            onChange={(e) => change({ model: e.target.value })}
          />
          <datalist id={id + "-models"}>
            {modelOptions(provider, image).map((m) => (
              <option key={m} value={m} />
            ))}
          </datalist>
        </div>
      )}
      {active && image && (
        <>
          <div className="grid grid-cols-2 gap-2">
            <div className="space-y-1.5">
              <label className={labelClass} htmlFor={id + "-size"}>
                {t("codexTasks.size")}
              </label>
              <Select
                value={value.size}
                disabled={saving}
                onValueChange={(size) => change({ size })}
              >
                <SelectTrigger id={id + "-size"} className="h-9">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent className="z-[70]">
                  <SelectItem value={AUTO}>{t("common.auto")}</SelectItem>
                  {["1024x1024", "1536x1024", "1024x1536"].map((s) => (
                    <SelectItem key={s} value={s}>
                      {s.replace("x", " × ")}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-1.5">
              <label className={labelClass} htmlFor={id + "-timeout"}>
                {t("codexTasks.timeout")}
              </label>
              <Input
                id={id + "-timeout"}
                type="number"
                min={1}
                max={3600}
                disabled={saving}
                aria-invalid={invalidTimeout}
                value={value.timeout}
                onChange={(e) => change({ timeout: e.target.value })}
              />
            </div>
          </div>
          <div className="flex items-center justify-between gap-2">
            <label
              className="text-caption text-fg-2"
              htmlFor={id + "-fallback"}
            >
              {t("codexTasks.fallback")}
            </label>
            <Switch
              id={id + "-fallback"}
              checked={value.fallback}
              disabled={saving}
              onCheckedChange={(fallback) => change({ fallback })}
            />
          </div>
        </>
      )}
      {draft && (
        <div className="flex justify-end gap-2">
          <Button
            type="button"
            variant="quiet"
            size="compact"
            disabled={saving}
            onClick={() => setDraft(undefined)}
          >
            {t("common.cancel")}
          </Button>
          <Button
            type="button"
            size="compact"
            disabled={invalid || saving}
            onClick={() => void save()}
          >
            {t("common.save")}
          </Button>
        </div>
      )}
    </section>
  );
}
