import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQueryClient } from "@tanstack/react-query";
import { toast } from "@/lib/toast";
import type { Settings, Provider } from "@/types";
import { CodexTaskSettings } from "./CodexTaskSettings";
import type { ProxyStackSubagentModel } from "@/types/proxy";
import { settingsApi } from "@/lib/api";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { useSettingsQuery } from "@/lib/query";
import { extractErrorMessage } from "@/utils/errorUtils";
import {
  Sheet,
  SheetBody,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { APP_DISPLAY_NAME } from "@/components/shell/AppGlyph";
import {
  StackSubagentFields,
  stackSubagentSettings,
  stackSubagentValue,
} from "./StackSubagentFields";
import { HelpTip } from "@/components/ui/help-tip";
import { CodexPauseOfficialLoginSection } from "./CodexPauseOfficialLogin";

// Radix Select 不收空值：代表「不写覆盖、用 Codex 的默认审批模型」。
const CODEX_DEFAULT_REVIEWER = "__codex_default__";
// 审批和主模型用同一家。和后端 `CODEX_STACK_REVIEW_FOLLOWS_PROVIDER` 一致。
const FOLLOW_MAIN_PROVIDER = "follow-main-provider";

const warningClass =
  "rounded-control bg-warning-soft px-3 py-2 text-caption text-warning-text";

interface StackSettingsSheetProps {
  providers?: Provider[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 子代理可选模型，含默认官方供应商已发布的原生模型。 */
  models: ProxyStackSubagentModel[];
  /** 压缩选项额外包含第三方默认供应商的原生模型。 */
  compactModels?: ProxyStackSubagentModel[];
  /** 默认那家是官方：合并目录里有官方的 codex-auto-review，自动审批默认用它 */
  routeOfficial?: boolean;
}

/**
 * Codex 聚合页签上的「聚合设置 ›」：最上面是「暂停使用官方登录」，下面是子代理默认用的模型
 * 和推理强度、经典子代理开关、自动审批（Auto Review）用的模型。都是设备级设置，改了就保存；后端按合并目录校验再写进
 * 客户端（不在目录里就用默认：子代理跟随主模型，审批用 Codex 的默认）。
 */
export function StackSettingsSheet({
  providers = [],
  open,
  onOpenChange,
  models,
  compactModels = [],
  routeOfficial = false,
}: StackSettingsSheetProps) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const { data: settings } = useSettingsQuery();
  const [saving, setSaving] = useState(false);
  const thresholdInput = useRef<HTMLInputElement>(null);

  const save = async (patch: Partial<Settings>) => {
    setSaving(true);
    try {
      const current = await settingsApi.get();
      await settingsApi.save({ ...current, ...patch });
    } catch (error) {
      console.error("[StackSettingsSheet] Failed to save", error);
      toast.error(
        t("mode.stackSettings.saveFailed", {
          error: extractErrorMessage(error),
        }),
      );
    } finally {
      await queryClient.invalidateQueries({ queryKey: ["settings"] });
      // 压缩模型即时生效，其他设置可能改变模型目录，需要重新检查已启动的客户端。
      if (!("codexStackCompactModel" in patch)) {
        await queryClient.invalidateQueries({
          queryKey: ["providers", "codex", "stack"],
        });
      }
      setSaving(false);
    }
  };

  // 官方原生模型仅补入子代理选项，审批选项保持原来的范围。
  const autoReviewModels = models.filter((model) =>
    model.id.startsWith("ccs-"),
  );
  const autoReviewModel = settings?.codexStackAutoReviewModel || undefined;
  const autoReviewSelected = autoReviewModels.find(
    (candidate) => candidate.id === autoReviewModel,
  );
  // 选过的模型不在名单里了：后端不写，用 Codex 的默认审批模型
  const autoReviewFollows = autoReviewModel === FOLLOW_MAIN_PROVIDER;
  const autoReviewUnavailable =
    autoReviewModel !== undefined &&
    !autoReviewFollows &&
    autoReviewSelected === undefined;
  const autoReviewLabel = t("mode.stackSettings.autoReviewModel");

  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent
        width={420}
        closeLabel={t("common.close")}
        onEscapeKeyDown={(event) => {
          if (event.target === thresholdInput.current) event.preventDefault();
        }}
      >
        <SheetHeader>
          <SheetTitle>{t("mode.stackSettings.title")}</SheetTitle>
          <SheetDescription>{APP_DISPLAY_NAME.codex}</SheetDescription>
        </SheetHeader>
        <SheetBody className="space-y-3">
          <CodexPauseOfficialLoginSection />
          <CodexTaskSettings providers={providers} />
          <StackSubagentFields
            models={models}
            value={stackSubagentValue(settings)}
            onChange={(value) => void save(stackSubagentSettings(value))}
            disabled={saving}
          />
          <p className="text-caption text-fg-2">
            {t("mode.stackSettings.subagentDescription")}
          </p>

          <div className="space-y-1.5 border-t border-border pt-3">
            <div className="flex items-center gap-1">
              <label className="text-caption font-semibold text-fg-2">
                {autoReviewLabel}
              </label>
              <HelpTip title={autoReviewLabel}>
                {t("mode.stackSettings.autoReviewDescription")}
              </HelpTip>
            </div>
            <Select
              value={autoReviewModel ?? CODEX_DEFAULT_REVIEWER}
              onValueChange={(next) =>
                void save({
                  codexStackAutoReviewModel:
                    next === CODEX_DEFAULT_REVIEWER ? undefined : next,
                })
              }
              disabled={saving}
            >
              <SelectTrigger className="h-9" aria-label={autoReviewLabel}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent className="z-[70]">
                <SelectItem value={CODEX_DEFAULT_REVIEWER}>
                  {routeOfficial
                    ? t("mode.stackSettings.autoReviewDefaultOfficial")
                    : t("mode.stackSettings.autoReviewDefaultMain")}
                </SelectItem>
                <SelectItem value={FOLLOW_MAIN_PROVIDER}>
                  {t("mode.stackSettings.autoReviewFollowProvider")}
                </SelectItem>
                {autoReviewModels.map((candidate) => (
                  <SelectItem key={candidate.id} value={candidate.id}>
                    {candidate.displayName}
                  </SelectItem>
                ))}
                {autoReviewUnavailable && (
                  <SelectItem value={autoReviewModel}>
                    {t("mode.stackSettings.unavailableOption", {
                      model: autoReviewModel,
                    })}
                  </SelectItem>
                )}
              </SelectContent>
            </Select>
            {autoReviewFollows && (
              <p className="text-caption text-fg-2">
                {t("mode.stackSettings.autoReviewFollowProviderNote")}
              </p>
            )}
            {autoReviewUnavailable && (
              <p
                data-testid="stack-auto-review-unavailable"
                className={warningClass}
              >
                {t("mode.stackSettings.autoReviewUnavailable")}
              </p>
            )}
            <p className="text-caption text-fg-2">
              {t("mode.stackSettings.autoReviewRestartNote")}
            </p>
          </div>
          <CompactionFields
            models={compactModels}
            settings={settings}
            disabled={saving}
            save={save}
            inputRef={thresholdInput}
          />
        </SheetBody>
      </SheetContent>
    </Sheet>
  );
}

const FOLLOW_CURRENT = "__follow_current__";
const PRESETS = [undefined, 128000, 200000, 272000, 500000, 800000];

/** Empty restores the provider default. Invalid input is distinct from clearing. */
export function parseCompactThreshold(raw: string): number | undefined | null {
  const text = raw.trim();
  if (!text) return undefined;
  const match = /^(\d+)(?:\.(\d+))?([km]?)$/i.exec(text);
  if (!match) return null;
  const [, whole, fraction = "", unit] = match;
  const places = unit.toLowerCase() === "m" ? 6 : unit ? 3 : 0;
  if ((!unit && fraction) || fraction.replace(/0+$/, "").length > places)
    return null;
  const value = Number(whole + fraction.slice(0, places).padEnd(places, "0"));
  return Number.isSafeInteger(value) && value >= 10000 ? value : null;
}

export function formatCompactThreshold(value?: number): string {
  if (!value) return "";
  if (value % 1000000 === 0) return String(value / 1000000) + "M";
  if (value % 1000 === 0) return String(value / 1000) + "K";
  return String(value);
}

function CompactionFields({
  models,
  settings,
  disabled,
  save,
  inputRef,
}: {
  models: ProxyStackSubagentModel[];
  settings?: Settings;
  disabled: boolean;
  save: (patch: Partial<Settings>) => Promise<void>;
  inputRef: React.RefObject<HTMLInputElement>;
}) {
  const { t } = useTranslation();
  const model = settings?.codexStackCompactModel;
  const unavailable =
    model && !models.some((candidate) => candidate.id === model);
  const threshold = settings?.codexStackCompactThreshold;
  const [draft, setDraft] = useState<string>();
  const [invalid, setInvalid] = useState(false);
  const [override, setOverride] = useState(false);

  useEffect(() => {
    setOverride(false);
    if (!threshold) return;
    let cancelled = false;
    void settingsApi
      .codexHasTopLevelCompactLimit()
      .then((found) => {
        if (!cancelled) setOverride(found);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [threshold]);

  const commit = (next: number | undefined | null) => {
    setDraft(undefined);
    setInvalid(next === null);
    if (next !== null && next !== threshold) {
      void save({ codexStackCompactThreshold: next });
    }
  };
  const modelLabel = t("mode.stackSettings.compactModel");
  return (
    <section className="space-y-3 border-t border-border pt-3">
      <h3 className="text-body font-semibold text-fg-1">
        {t("mode.stackSettings.compactSectionTitle")}
      </h3>
      {!settings?.codexCompactTarget && (
        <div className="space-y-1.5">
          <label
            htmlFor="stack-compact-model"
            className="text-caption font-semibold text-fg-2"
          >
            {modelLabel}
          </label>
          <p className="text-caption text-fg-2">
            {t("mode.stackSettings.compactModelDescription")}
          </p>
          <Select
            value={model || FOLLOW_CURRENT}
            disabled={disabled}
            onValueChange={(next) =>
              void save({
                codexStackCompactModel:
                  next === FOLLOW_CURRENT ? undefined : next,
              })
            }
          >
            <SelectTrigger
              id="stack-compact-model"
              aria-label={modelLabel}
              className="h-9"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent className="z-[70]">
              <SelectItem value={FOLLOW_CURRENT}>
                {t("mode.stackSettings.compactModelFollowCurrent")}
              </SelectItem>
              {models.map((candidate) => (
                <SelectItem key={candidate.id} value={candidate.id}>
                  {candidate.displayName}
                </SelectItem>
              ))}
              {unavailable && (
                <SelectItem value={model}>
                  {t("mode.stackSettings.unavailableOption", { model })}
                </SelectItem>
              )}
            </SelectContent>
          </Select>
          {unavailable && (
            <p
              data-testid="stack-compact-model-unavailable"
              className={warningClass}
            >
              {t("mode.stackSettings.compactModelUnavailable")}
            </p>
          )}
        </div>
      )}
      <div className="space-y-1.5">
        <label
          className="text-caption font-semibold text-fg-2"
          htmlFor="stack-compact-threshold"
        >
          {t("mode.stackSettings.compactThreshold")}
        </label>
        <p className="text-caption text-fg-2">
          {t("mode.stackSettings.compactThresholdDescription")}
        </p>
        <Input
          id="stack-compact-threshold"
          ref={inputRef}
          disabled={disabled}
          placeholder={t("mode.stackSettings.compactThresholdPlaceholder")}
          aria-invalid={invalid}
          value={draft ?? formatCompactThreshold(threshold)}
          onChange={(event) => {
            setDraft(event.target.value);
            setInvalid(false);
          }}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === "Enter") {
              event.preventDefault();
              event.currentTarget.blur();
            } else if (event.key === "Escape") {
              event.preventDefault();
              setDraft(undefined);
              setInvalid(false);
            }
          }}
          onBlur={() => {
            if (draft !== undefined) commit(parseCompactThreshold(draft));
          }}
        />
        {invalid && (
          <p role="alert" className="text-caption text-danger">
            {t("mode.stackSettings.compactThresholdInvalid")}
          </p>
        )}
        <div className="flex flex-wrap gap-1.5">
          {PRESETS.map((value) => (
            <Button
              type="button"
              key={value ?? "default"}
              size="sm"
              className="px-2 text-caption"
              variant={threshold === value ? "stack" : "neutral"}
              aria-pressed={threshold === value}
              disabled={disabled}
              onMouseDown={(event) => event.preventDefault()}
              onClick={() => commit(value)}
            >
              {formatCompactThreshold(value) ||
                t("mode.stackSettings.compactThresholdDefault")}
            </Button>
          ))}
        </div>
        {threshold && override && (
          <p
            data-testid="stack-compact-threshold-override"
            className={warningClass}
          >
            {t("mode.stackSettings.compactThresholdTopLevelOverride")}
          </p>
        )}
      </div>
    </section>
  );
}
