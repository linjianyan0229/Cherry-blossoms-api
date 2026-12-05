import { act, renderHook } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  useUpdateModelPricing,
  useDeleteModelPricing,
} from "@/lib/query/usage";
import { usageApi } from "@/lib/api/usage";

const invoke = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

const scope = {
  appType: "claude",
  providerId: "provider-a",
  providerName: "Provider A",
};
const input = {
  modelId: "test-model",
  displayName: "Test",
  inputCost: "0.0028",
  outputCost: "2",
  cacheReadCost: "0",
  cacheCreationCost: "0.5",
};

function wrapper({ children }: { children: React.ReactNode }) {
  return (
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { mutations: { retry: false } } })
      }
    >
      {children}
    </QueryClientProvider>
  );
}

describe("provider pricing mutations", () => {
  beforeEach(() => invoke.mockClear());

  it("writes provider overrides with full scope and never invokes the public update", async () => {
    const { result } = renderHook(() => useUpdateModelPricing(scope), {
      wrapper,
    });
    await act(() => result.current.mutateAsync(input));
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("update_provider_model_pricing", {
      appType: "claude",
      providerId: "provider-a",
      entry: {
        modelId: "test-model",
        displayName: "Test",
        inputCostPerMillion: "0.0028",
        outputCostPerMillion: "2",
        cacheReadCostPerMillion: "0",
        cacheCreationCostPerMillion: "0.5",
      },
    });
  });

  it("removes only the selected provider override", async () => {
    const { result } = renderHook(() => useDeleteModelPricing(scope), {
      wrapper,
    });
    await act(() => result.current.mutateAsync("test-model"));
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(invoke).toHaveBeenCalledWith("delete_provider_model_pricing", {
      appType: "claude",
      providerId: "provider-a",
      modelId: "test-model",
    });
  });

  it("preserves public mutations and automatic synchronization", async () => {
    const { result } = renderHook(() => useUpdateModelPricing(), { wrapper });
    await act(() => result.current.mutateAsync(input));
    expect(invoke).toHaveBeenCalledWith("update_model_pricing", input);
    await usageApi.updateModelPricingBatch([]);
    expect(invoke).toHaveBeenLastCalledWith("update_model_pricing_batch", {
      entries: [],
    });
  });
});
