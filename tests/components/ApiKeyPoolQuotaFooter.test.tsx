import { QueryClientProvider } from "@tanstack/react-query";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ProviderCard } from "@/components/providers/ProviderCard";
import { providersApi } from "@/lib/api/providers";
import { usageApi } from "@/lib/api/usage";
import { providerUsageKeys } from "@/lib/query/usage";
import type { AppId } from "@/lib/api/types";
import type { ApiKeyPoolUsage, Provider } from "@/types";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/ProviderIcon", () => ({ ProviderIcon: () => null }));
vi.mock("@/components/quota/useQuotaDisplay", () => ({
  useQuotaDisplay: () => "left",
}));
vi.mock("@/lib/query/failover", () => ({
  useProviderHealth: () => ({ data: undefined }),
}));

const quotas: ApiKeyPoolUsage[] = [
  {
    keyId: "primary",
    result: { success: true, data: [{ remaining: 23, unit: "USD" }] },
  },
  {
    keyId: "backup",
    name: "Backup",
    result: { success: true, data: [{ total: 10, used: 3, unit: "USD" }] },
  },
];

function renderCard({
  appId = "claude",
  enabled = true,
  poolEnabled = true,
  interval = 0,
  rows = quotas,
  cached = false,
}: {
  appId?: AppId;
  enabled?: boolean;
  poolEnabled?: boolean;
  interval?: number;
  rows?: ApiKeyPoolUsage[];
  cached?: boolean;
} = {}) {
  const provider: Provider = {
    id: "pool-provider",
    name: "Pool provider",
    category: "custom",
    settingsConfig: {
      env: {
        ANTHROPIC_BASE_URL: "https://example.com",
        ANTHROPIC_AUTH_TOKEN: "primary-secret",
      },
    },
    meta: {
      usage_script: {
        enabled,
        language: "javascript",
        code: "{{apiKey}}",
        autoQueryInterval: interval,
      },
      apiKeyPool: {
        enabled: poolEnabled,
        strategy: "session",
        quotaPriority: false,
        primarySteps: 1,
        keys: [
          { id: "backup", name: "Backup", apiKey: "extra-secret", steps: 1 },
        ],
      },
    },
  };
  const query = vi
    .spyOn(providersApi, "queryApiKeyPoolUsage")
    .mockResolvedValue(rows);
  const script = vi.spyOn(usageApi, "query").mockResolvedValue({
    success: true,
    data: [{ remaining: 39, unit: "USD" }],
  });
  const client = createTestQueryClient();
  if (cached)
    client.setQueryData(providerUsageKeys.script(provider.id, appId), {
      success: true,
      data: [
        { planName: "old A", remaining: 1 },
        { planName: "old B", remaining: 2 },
      ],
    });
  const view = render(
    <QueryClientProvider client={client}>
      <ProviderCard
        provider={provider}
        appId={appId}
        isCurrent={false}
        presentation={{ chips: [], buttons: [] }}
        onEdit={vi.fn()}
        onDelete={vi.fn()}
        onConfigureUsage={vi.fn()}
        onOpenWebsite={vi.fn()}
      />
    </QueryClientProvider>,
  );
  return { ...view, query, script, client };
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("per-key quotas on provider cards", () => {
  it.each(["claude", "claude-desktop"] as const)(
    "shows primary and extra quotas on %s without querying twice",
    async (appId) => {
      const { query, script, container } = renderCard({ appId, cached: true });
      const group = await screen.findByRole("group", {
        name: "API key quotas",
      });
      expect(group).toHaveTextContent("Key 1:23 USD");
      expect(group).toHaveTextContent("Backup:7 USD");
      expect(query).toHaveBeenCalledWith("pool-provider", appId);
      expect(query).toHaveBeenCalledTimes(1);
      expect(script).not.toHaveBeenCalled();
      expect(container.innerHTML).not.toMatch(
        /primary-secret|extra-secret|old A|old B/,
      );
      query.mockResolvedValue([
        {
          keyId: "primary",
          result: { success: true, data: [{ remaining: 19, unit: "USD" }] },
        },
        quotas[1],
      ]);
      fireEvent.click(within(group).getByRole("button"));
      expect(await screen.findByText("19 USD")).toBeInTheDocument();
      expect(query).toHaveBeenCalledTimes(2);
    },
  );

  it("distinguishes OpenRouter key limits from account balances and usage", async () => {
    renderCard({
      rows: [
        {
          keyId: "primary",
          result: {
            success: true,
            data: [
              {
                total: 10,
                used: 3,
                remaining: 7,
                remainingKind: "keyLimit",
                unit: "USD",
              },
            ],
          },
        },
        {
          keyId: "backup",
          name: "Backup",
          result: { success: true, data: [{ used: 9, unit: "USD" }] },
        },
      ],
    });
    const group = await screen.findByRole("group", { name: "API key quotas" });
    expect(group).toHaveTextContent("Key 1:quota.remainingLimit");
    expect(group).toHaveTextContent("Backup:usage.used 9 USD");
  });

  it("keeps all plans, duplicate names and partial query failures separate", async () => {
    const { container, script } = renderCard({
      rows: [
        {
          keyId: "primary",
          name: "Backup",
          result: {
            success: true,
            data: [
              { planName: "wallet", remaining: 0, unit: "USD" },
              { planName: "plan", total: -1, used: 10 },
            ],
          },
        },
        {
          keyId: "backup",
          name: "Backup",
          result: { success: false, error: "private error" },
        },
      ],
    });
    expect(await screen.findByText("0 USD")).toBeInTheDocument();
    expect(screen.getByText("Unlimited quota")).toBeInTheDocument();
    expect(screen.getByText("Quota unavailable")).toBeInTheDocument();
    expect(container.innerHTML).not.toContain("private error");
    expect(script).not.toHaveBeenCalled();
  });

  it("preserves the original account quota when per-key queries are unsupported", async () => {
    const { script } = renderCard({
      rows: quotas.map((entry) => ({
        ...entry,
        perKeySupported: false,
        result: { success: false },
      })),
    });
    expect(await screen.findByText("quota.balance")).toBeInTheDocument();
    expect(script).toHaveBeenCalledTimes(1);
    expect(
      screen.queryByRole("group", { name: "API key quotas" }),
    ).not.toBeInTheDocument();
  });

  it("keeps the single-key footer when the pool is disabled", async () => {
    const { query, script } = renderCard({ poolEnabled: false });
    expect(await screen.findByText("quota.balance")).toBeInTheDocument();
    expect(script).toHaveBeenCalledTimes(1);
    expect(query).not.toHaveBeenCalled();
  });

  it("does not query when usage is disabled", () => {
    const { query, script } = renderCard({ enabled: false });
    expect(query).not.toHaveBeenCalled();
    expect(script).not.toHaveBeenCalled();
  });

  it("uses the provider's refresh interval even when quota priority is off", async () => {
    vi.useFakeTimers();
    const { query, script, unmount, client } = renderCard({ interval: 1 });
    await act(() => vi.advanceTimersByTimeAsync(59000));
    expect(query).toHaveBeenCalledTimes(1);
    await act(() => vi.advanceTimersByTimeAsync(1100));
    expect(query).toHaveBeenCalledTimes(2);
    expect(script).not.toHaveBeenCalled();
    unmount();
    client.clear();
  });
});
