import { useCallback, useEffect, useRef, useState } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { toast } from "@/lib/toast";
import type { AppId } from "@/lib/api";
import type { ModelIntelligenceTestResult, Provider } from "@/types";
import {
  getModelIntelligenceResults,
  testProviderModelIntelligence,
  type ModelIntelligenceUpdatedEvent,
} from "@/lib/api/model-intelligence-test";

const resultKey = (appId: AppId) =>
  ["modelIntelligenceResults", appId] as const;

/** Mount once in the provider list; all cards share one IPC query. */
export function useModelIntelligenceResults(
  appId: AppId,
  providers?: Record<string, Provider>,
) {
  const queryClient = useQueryClient();
  const { t } = useTranslation();
  const pending = useRef(new Set<string>());
  const [checkingIds, setCheckingIds] = useState(new Set<string>());
  const signatures = providers
    ? Object.fromEntries(
        Object.entries(providers).map(([id, provider]) => [
          id,
          JSON.stringify({
            settings: provider.settingsConfig,
            category: provider.category,
            test: provider.meta?.modelIntelligenceTest,
            keys: provider.meta?.apiKeyPool,
            apiFormat: provider.meta?.apiFormat,
            isFullUrl: provider.meta?.isFullUrl,
            authBinding: provider.meta?.authBinding,
            providerType: provider.meta?.providerType,
            customUserAgent: provider.meta?.customUserAgent,
            requestOverrides: provider.meta?.localProxyRequestOverrides,
          }),
        ]),
      )
    : {};
  // Signatures are local memory only; they contain credentials and are never
  // used as labels, persisted, or sent to the result IPC command.
  const previousSignatures = useRef(signatures);
  const changedIds = Object.keys(signatures).filter(
    (id) => previousSignatures.current[id] !== signatures[id],
  );
  const query = useQuery({
    queryKey: resultKey(appId),
    queryFn: () => getModelIntelligenceResults(appId),
    enabled: appId === "codex",
    staleTime: 30_000,
    // Events keep the page live; polling recovers a missed notification.
    refetchInterval: appId === "codex" ? 60_000 : false,
  });

  useEffect(() => {
    if (appId !== "codex" || !providers || changedIds.length === 0) return;
    let disposed = false;
    void (async () => {
      // An IPC read begun before the edit must not restore an old green result.
      await queryClient.cancelQueries({ queryKey: resultKey(appId) });
      if (disposed) return;
      queryClient.setQueryData<Record<string, ModelIntelligenceTestResult>>(
        resultKey(appId),
        (current) =>
          Object.fromEntries(
            Object.entries(current ?? {}).filter(
              ([id]) => !changedIds.includes(id),
            ),
          ),
      );
      previousSignatures.current = signatures;
      await queryClient.invalidateQueries({ queryKey: resultKey(appId) });
    })();
    return () => {
      disposed = true;
    };
  }, [appId, providers, queryClient]);

  useEffect(() => {
    if (appId !== "codex") return;
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    void listen<ModelIntelligenceUpdatedEvent>(
      "model-intelligence-test-updated",
      ({ payload }) => {
        if (payload.appType !== appId) return;
        void queryClient.invalidateQueries({ queryKey: resultKey(appId) });
      },
    )
      .then((off) => {
        if (disposed) off();
        else {
          unlisten = off;
          // Close the initial-query/listener registration gap.
          void queryClient.invalidateQueries({ queryKey: resultKey(appId) });
        }
      })
      .catch((error) => {
        console.error("Failed to subscribe model intelligence results", error);
      });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [appId, queryClient]);

  const checkProvider = useCallback(
    async (providerId: string) => {
      const identity = `${appId}:${providerId}`;
      if (appId !== "codex" || pending.current.has(identity)) return null;
      pending.current.add(identity);
      setCheckingIds((current) => new Set(current).add(identity));
      try {
        const result = await testProviderModelIntelligence(appId, providerId);
        // The provider may have been edited during the test request. Re-read the
        // backend's fingerprint-filtered results instead of restoring this reply.
        return result;
      } catch (error) {
        toast.error(
          t("modelIntelligence.testError", {
            defaultValue: "模型智商测试失败：{{error}}",
            error: String(error),
          }),
        );
        return null;
      } finally {
        pending.current.delete(identity);
        setCheckingIds((current) => {
          const next = new Set(current);
          next.delete(identity);
          return next;
        });
        void queryClient.invalidateQueries({ queryKey: resultKey(appId) });
      }
    },
    [appId, queryClient, t],
  );

  const isChecking = useCallback(
    (providerId: string) =>
      checkingIds.has(`${appId}:${providerId}`) ||
      query.data?.[providerId]?.running === true,
    [appId, checkingIds, query.data],
  );

  return {
    results: Object.fromEntries(
      Object.entries(query.data ?? {}).filter(
        ([id]) => !changedIds.includes(id) && (!providers || id in providers),
      ),
    ),
    checkProvider,
    isChecking,
    isLoading: appId === "codex" && query.isPending,
    error: query.error,
  };
}
