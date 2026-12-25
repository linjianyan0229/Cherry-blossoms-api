import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import type { AppId } from "@/lib/api";
import type {
  ModelIntelligenceReasoningEffort,
  ModelIntelligenceTestConfig,
  ProviderMeta,
} from "@/types";
import {
  fetchModelsForConfig,
  showFetchModelsError,
  type FetchedModel,
} from "@/lib/api/model-fetch";
import { extractProviderBaseUrl } from "@/utils/codexConfigUtils";
import { apiKeyPoolPrimaryKey } from "./ApiKeyPoolField";
import { FetchedModelPicker } from "./FetchedModelPicker";

export function validateModelIntelligenceTestConfig(
  config: ModelIntelligenceTestConfig,
): boolean {
  return (
    !config.enabled ||
    (config.models.length > 0 &&
      config.models.length <= 32 &&
      new Set(config.models).size === config.models.length &&
      config.models.every(
        (model) =>
          model.trim().length > 0 &&
          model === model.trim() &&
          new TextEncoder().encode(model).length <= 256 &&
          !/[\u0000-\u001f\u007f-\u009f]/.test(model),
      ) &&
      Number.isFinite(config.intervalHours) &&
      config.intervalHours >= 0.1 &&
      config.intervalHours <= 8760 &&
      (!config.reasoningEffort || EFFORTS.includes(config.reasoningEffort)))
  );
}

interface Props {
  config: ModelIntelligenceTestConfig;
  onChange: (config: ModelIntelligenceTestConfig) => void;
  appId: AppId;
  settingsConfig: unknown;
  meta?: ProviderMeta;
  fetchedModels?: FetchedModel[];
}

const EFFORTS: ModelIntelligenceReasoningEffort[] = [
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
  "ultra",
];

/** Opt-in is saved on the provider; tests connect from this device to the provider. */
export function ModelIntelligenceTestField({
  config,
  onChange,
  appId,
  settingsConfig,
  meta,
  fetchedModels,
}: Props) {
  const { t } = useTranslation();
  const [models, setModels] = useState<FetchedModel[]>([]);
  const [isFetching, setIsFetching] = useState(false);
  const fetchGeneration = useRef(0);
  const baseUrl = extractProviderBaseUrl(settingsConfig) ?? "";
  const apiKey =
    apiKeyPoolPrimaryKey("codex", settingsConfig) ||
    (meta?.apiKeyPool?.enabled
      ? meta.apiKeyPool.keys.find((key) => key.apiKey.trim())?.apiKey
      : undefined) ||
    "";
  const customUserAgent = meta?.customUserAgent;
  const isFullUrl = meta?.isFullUrl;
  const requestHeaders = meta?.localProxyRequestOverrides?.headers;
  const requestHeadersSignature = JSON.stringify(requestHeaders ?? {});

  useEffect(() => {
    fetchGeneration.current += 1;
    setModels([]);
    setIsFetching(false);
    return () => {
      fetchGeneration.current += 1;
    };
  }, [baseUrl, apiKey, customUserAgent, isFullUrl, requestHeadersSignature]);

  useEffect(() => {
    if (fetchedModels) setModels(fetchedModels);
  }, [fetchedModels]);

  if (appId !== "codex") return null;

  const availableModels = models.filter((model) => !model.isCopilotAuto);
  const intervalInvalid =
    !Number.isFinite(config.intervalHours) ||
    config.intervalHours < 0.1 ||
    config.intervalHours > 8760;
  const fetchModels = async () => {
    if (!baseUrl || !apiKey) {
      showFetchModelsError(null, t, {
        hasBaseUrl: Boolean(baseUrl),
        hasApiKey: Boolean(apiKey),
      });
      return;
    }
    const generation = ++fetchGeneration.current;
    setIsFetching(true);
    try {
      const fetched = await fetchModelsForConfig(
        baseUrl,
        apiKey,
        isFullUrl,
        undefined,
        customUserAgent,
        { requestHeaders },
      );
      if (fetchGeneration.current !== generation) return;
      setModels(fetched);
    } catch (error) {
      if (fetchGeneration.current === generation) {
        showFetchModelsError(error, t);
      }
    } finally {
      if (fetchGeneration.current === generation) setIsFetching(false);
    }
  };

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-2">
        <Label htmlFor="model-intelligence-enabled">
          {t("modelIntelligence.title", { defaultValue: "模型指纹检测" })}
        </Label>
        <Switch
          id="model-intelligence-enabled"
          checked={config.enabled}
          onCheckedChange={(enabled) => onChange({ ...config, enabled })}
        />
      </div>
      <p className="text-xs text-muted-foreground">
        {t("modelIntelligence.shareNotice", {
          defaultValue:
            "开启后由本机按 Codex App 请求头与 Responses 格式直接请求供应商的 /responses 接口，沿用供应商的网络和请求头配置，并消耗上游额度。多 Key 已开启时分别测试全部 Key。",
        })}
      </p>
      {config.enabled && (
        <div className="space-y-3">
          <div className="flex items-center justify-between gap-2">
            <Label>
              {t("modelIntelligence.models", { defaultValue: "测试模型" })}
            </Label>
            <FetchedModelPicker
              models={availableModels}
              configuredModelIds={config.models}
              isFetching={isFetching}
              onFetch={() => void fetchModels()}
              onApply={({ add, remove }) => {
                const removed = new Set(remove);
                onChange({
                  ...config,
                  models: [
                    ...new Set([
                      ...config.models.filter((model) => !removed.has(model)),
                      ...add,
                    ]),
                  ],
                });
              }}
            />
          </div>
          {config.models.length > 0 ? (
            <div className="flex flex-wrap gap-1.5">
              {config.models.map((model) => (
                <span
                  key={model}
                  className="max-w-full truncate rounded-control bg-subtle px-2 py-1 text-xs text-fg-2"
                  title={model}
                >
                  {model}
                </span>
              ))}
            </div>
          ) : (
            <p className="text-xs text-destructive" role="alert">
              {t("modelIntelligence.modelRequired", {
                defaultValue: "请从获取的模型列表中选择至少一个测试模型。",
              })}
            </p>
          )}
          <div className="space-y-1.5">
            <Label htmlFor="model-intelligence-interval">
              {t("modelIntelligence.intervalHours", {
                defaultValue: "测试间隔（小时）",
              })}
            </Label>
            <Input
              id="model-intelligence-interval"
              type="number"
              min="0.1"
              max="8760"
              step="any"
              value={
                Number.isFinite(config.intervalHours)
                  ? config.intervalHours
                  : ""
              }
              onChange={(event) =>
                onChange({
                  ...config,
                  intervalHours: Number(event.target.value),
                })
              }
              aria-invalid={intervalInvalid}
              aria-describedby={
                intervalInvalid
                  ? "model-intelligence-interval-error"
                  : undefined
              }
            />
            {intervalInvalid && (
              <p
                id="model-intelligence-interval-error"
                role="alert"
                className="text-xs text-destructive"
              >
                {t("modelIntelligence.intervalInvalid", {
                  defaultValue: "请输入 0.1 至 8760 的小时数。",
                })}
              </p>
            )}
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="model-intelligence-effort">
              {t("modelIntelligence.reasoningEffort", {
                defaultValue: "测试推理强度",
              })}
            </Label>
            <Select
              value={config.reasoningEffort ?? "low"}
              onValueChange={(
                reasoningEffort: ModelIntelligenceReasoningEffort,
              ) => onChange({ ...config, reasoningEffort })}
            >
              <SelectTrigger id="model-intelligence-effort">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {EFFORTS.map((effort) => (
                  <SelectItem key={effort} value={effort}>
                    {effort}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <p className="text-xs text-muted-foreground">
            {t("modelIntelligence.samplingNotice", {
              defaultValue:
                "每轮对每个模型和 Key 组合发送三条 Dubias 挑战。首次运行需要下载公开参考数据。保存后开始定时检测，默认每小时一次，也可从供应商卡片手动检测。",
            })}
          </p>
        </div>
      )}
    </div>
  );
}
