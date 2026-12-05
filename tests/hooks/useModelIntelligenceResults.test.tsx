import { act, renderHook, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { describe, expect, it } from "vitest";
import { http, HttpResponse } from "msw";
import { useModelIntelligenceResults } from "@/hooks/useModelIntelligenceResults";
import type { ModelIntelligenceTestResult, Provider } from "@/types";
import { server } from "../msw/server";
import { emitTauriEvent } from "../msw/tauriMocks";
import { createTestQueryClient } from "../utils/testQueryClient";

const provider: Provider = {
  id: "provider",
  name: "Provider",
  settingsConfig: { auth: { OPENAI_API_KEY: "test-only-old-key" } },
  meta: {
    modelIntelligenceTest: {
      enabled: true,
      models: ["model-a"],
      intervalHours: 1,
    },
  },
};
const passed: ModelIntelligenceTestResult = {
  providerId: "provider",
  appType: "codex",
  testedAt: 1_700_000_000_000,
  running: false,
  models: [
    {
      model: "model-a",
      keyId: "primary",
      status: "passed",
      success: true,
      responseTimeMs: 123,
      testedAt: 1_700_000_000_000,
    },
  ],
};
function wrapper() {
  const client = createTestQueryClient();
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
}

describe("useModelIntelligenceResults", () => {
  it("refreshes completed and running results from backend notifications", async () => {
    let current = { provider: passed };
    server.use(
      http.post("http://tauri.local/get_model_intelligence_results", () =>
        HttpResponse.json(current),
      ),
    );
    const { result } = renderHook(
      () => useModelIntelligenceResults("codex", { provider }),
      { wrapper: wrapper() },
    );
    await waitFor(() =>
      expect(result.current.results.provider).toEqual(passed),
    );
    current = { provider: { ...passed, running: true } };
    act(() =>
      emitTauriEvent("model-intelligence-test-updated", {
        appType: "codex",
        providerId: "provider",
        result: current.provider,
      }),
    );
    await waitFor(() =>
      expect(result.current.isChecking("provider")).toBe(true),
    );
  });

  it.each([
    {
      change: "key",
      updatedProvider: {
        ...provider,
        settingsConfig: { auth: { OPENAI_API_KEY: "test-only-new-key" } },
      },
    },
    {
      change: "User-Agent",
      updatedProvider: {
        ...provider,
        meta: { ...provider.meta, customUserAgent: "updated-test-agent" },
      },
    },
    {
      change: "request header",
      updatedProvider: {
        ...provider,
        meta: {
          ...provider.meta,
          localProxyRequestOverrides: {
            headers: { "X-Test": "updated-header" },
          },
        },
      },
    },
  ])(
    "clears an old verdict as soon as the $change changes and never restores a stale manual reply",
    async ({ updatedProvider }) => {
      let current: Record<string, ModelIntelligenceTestResult> = {
        provider: passed,
      };
      let finishTest: (() => void) | undefined;
      let started = false;
      server.use(
        http.post("http://tauri.local/get_model_intelligence_results", () =>
          HttpResponse.json(current),
        ),
        http.post(
          "http://tauri.local/test_provider_model_intelligence",
          async ({ request }) => {
            expect(await request.json()).toEqual({
              appType: "codex",
              providerId: "provider",
            });
            started = true;
            await new Promise<void>((resolve) => {
              finishTest = resolve;
            });
            return HttpResponse.json(passed);
          },
        ),
      );
      const { result, rerender } = renderHook(
        ({ providers }) => useModelIntelligenceResults("codex", providers),
        {
          initialProps: { providers: { provider } },
          wrapper: wrapper(),
        },
      );
      await waitFor(() =>
        expect(result.current.results.provider).toEqual(passed),
      );
      let pendingTest: Promise<ModelIntelligenceTestResult | null>;
      act(() => {
        pendingTest = result.current.checkProvider("provider");
      });
      await waitFor(() => expect(started).toBe(true));
      current = {};
      rerender({
        providers: {
          provider: updatedProvider,
        },
      });
      expect(result.current.results.provider).toBeUndefined();
      await act(async () => {
        finishTest?.();
        await pendingTest!;
      });
      await waitFor(() =>
        expect(result.current.isChecking("provider")).toBe(false),
      );
      expect(result.current.results.provider).toBeUndefined();
    },
  );

  it("does not read or run model tests for other applications", async () => {
    const { result } = renderHook(
      () => useModelIntelligenceResults("claude", { provider }),
      { wrapper: wrapper() },
    );
    expect(result.current.results).toEqual({});
    expect(await result.current.checkProvider("provider")).toBeNull();
    expect(result.current.isLoading).toBe(false);
  });
});
