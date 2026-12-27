import {
  act,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormProps,
} from "@/components/providers/forms/ProviderForm";
import {
  apiKeyPoolPrimaryKey,
  useApiKeyPool,
  validateApiKeyPool,
} from "@/components/providers/forms/ApiKeyPoolField";
import { GrokBuildProviderForm } from "@/components/providers/forms/GrokBuildProviderForm";
import { ClaudeDesktopProviderForm } from "@/components/providers/forms/ClaudeDesktopProviderForm";
import { buildGrokBuildConfig } from "@/utils/grokBuildConfig";
import { providersApi } from "@/lib/api/providers";
import type { ApiKeyPool } from "@/types";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/JsonEditor", () => ({
  default: ({
    value,
    onChange,
  }: {
    value: string;
    onChange: (value: string) => void;
  }) => (
    <textarea
      aria-label="Configuration JSON"
      value={value}
      onChange={(event) => onChange(event.target.value)}
    />
  ),
}));

const scrollIntoViewDescriptor = Object.getOwnPropertyDescriptor(
  HTMLElement.prototype,
  "scrollIntoView",
);
beforeEach(() => {
  Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
    configurable: true,
    value: vi.fn(),
  });
});
afterEach(() => {
  vi.restoreAllMocks();
  if (scrollIntoViewDescriptor)
    Object.defineProperty(
      HTMLElement.prototype,
      "scrollIntoView",
      scrollIntoViewDescriptor,
    );
  else delete (HTMLElement.prototype as Partial<HTMLElement>).scrollIntoView;
});

const pool: ApiKeyPool = {
  enabled: true,
  strategy: "session",
  quotaPriority: false,
  primarySteps: 1,
  keys: [
    { id: "key-backup", name: "Backup", apiKey: "extra-secret", steps: 2 },
  ],
};
const initialData: ProviderFormProps["initialData"] = {
  name: "Test relay",
  category: "third_party",
  settingsConfig: {
    env: {
      ANTHROPIC_AUTH_TOKEN: "primary-secret",
      ANTHROPIC_BASE_URL: "https://example.com/v1",
      ANTHROPIC_MODEL: "model-a",
    },
  },
  meta: { isPartner: true, customUserAgent: "test-agent" },
};
const switchName = "Multiple API keys";

function renderProvider(props: Partial<ProviderFormProps> = {}) {
  const submit = vi.fn();
  const view = render(
    <QueryClientProvider client={createTestQueryClient()}>
      <ProviderForm
        appId="claude"
        providerId="relay"
        submitLabel="save-provider"
        onSubmit={submit}
        onCancel={vi.fn()}
        initialData={initialData}
        {...props}
      />
    </QueryClientProvider>,
  );
  return { ...view, submit };
}

async function save(submit: ReturnType<typeof vi.fn>, label = "save-provider") {
  fireEvent.click(screen.getByRole("button", { name: label }));
  await waitFor(() => expect(submit).toHaveBeenCalledOnce());
  return submit.mock.calls[0][0];
}

describe("multi-key configuration constraints", () => {
  const validDraft = {
    enabled: true,
    strategy: "roundRobin" as const,
    quotaPriority: false,
    primaryName: "",
    primarySteps: "1",
    keys: [{ id: "backup", apiKey: "backup-secret", steps: "2" }],
  };

  it.each(["", "0", "1.5", "1e2", "4294967296"])(
    "rejects invalid model-step count %s",
    (steps) => {
      expect(
        validateApiKeyPool(
          { ...validDraft, primarySteps: steps },
          "primary-secret",
        ),
      ).toBe("invalidSteps");
      expect(
        validateApiKeyPool(
          { ...validDraft, keys: [{ ...validDraft.keys[0], steps }] },
          "primary-secret",
        ),
      ).toBe("invalidSteps");
    },
  );

  it("requires different keys and unique IDs, including the primary key ID", () => {
    expect(validateApiKeyPool(validDraft, "primary-secret")).toBeUndefined();
    expect(
      validateApiKeyPool(
        {
          ...validDraft,
          keys: [{ ...validDraft.keys[0], apiKey: " primary-secret " }],
        },
        "primary-secret",
      ),
    ).toBe("duplicateKey");
    expect(
      validateApiKeyPool(
        { ...validDraft, keys: [{ ...validDraft.keys[0], id: "primary" }] },
        "primary-secret",
      ),
    ).toBe("invalidKeyId");
    expect(
      validateApiKeyPool(
        {
          ...validDraft,
          keys: [...validDraft.keys, { ...validDraft.keys[0], id: "other" }],
        },
        "primary-secret",
      ),
    ).toBe("duplicateKey");
    expect(
      validateApiKeyPool(
        {
          ...validDraft,
          keys: [{ ...validDraft.keys[0], apiKey: "PROXY_MANAGED" }],
        },
        "primary-secret",
      ),
    ).toBe("keyRequired");
    expect(
      validateApiKeyPool(
        {
          ...validDraft,
          keys: [{ ...validDraft.keys[0], apiKey: "key\r\nvalue" }],
        },
        "primary-secret",
      ),
    ).toBe("keyRequired");
    expect(
      validateApiKeyPool({ ...validDraft, enabled: false, keys: [] }, ""),
    ).toBeUndefined();
  });

  it("reads active proxy credentials rather than unrelated or inactive editor fields", () => {
    expect(
      apiKeyPoolPrimaryKey("claude", {
        ...initialData?.settingsConfig,
        apiKey: "unrelated-key",
      }),
    ).toBe("primary-secret");
    expect(
      apiKeyPoolPrimaryKey("claude", {
        env: { ANTHROPIC_AUTH_TOKEN: "", ANTHROPIC_API_KEY: "api-key" },
      }),
    ).toBe("api-key");
    expect(
      apiKeyPoolPrimaryKey("codex", {
        auth: { OPENAI_API_KEY: "auth-key" },
        config:
          'model_provider = "active"\n[model_providers.active]\nexperimental_bearer_token = "bearer-key"\n',
      }),
    ).toBe("auth-key");
    expect(
      apiKeyPoolPrimaryKey("codex", {
        auth: {},
        config:
          'model_provider = "active"\n[model_providers.other]\nexperimental_bearer_token = "unused-key"\n[model_providers.active]\nexperimental_bearer_token = "bearer-key"\n',
      }),
    ).toBe("bearer-key");
    expect(
      apiKeyPoolPrimaryKey("gemini", {
        env: { GEMINI_API_KEY: "gemini-key" },
        apiKey: "unused-key",
      }),
    ).toBe("gemini-key");
    expect(
      apiKeyPoolPrimaryKey("agy", {
        env: {
          ANTHROPIC_AUTH_TOKEN: "unused-key",
          GEMINI_API_KEY: "agy-key",
        },
        apiKey: "unused-key",
      }),
    ).toBe("agy-key");
    expect(apiKeyPoolPrimaryKey("agy", { apiKey: "unused-key" })).toBe("");
  });

  it("loads missing per-key weights as one and resets when the edited provider changes", () => {
    const legacy = {
      ...pool,
      primarySteps: undefined,
      keys: [{ ...pool.keys[0], steps: undefined }],
    } as unknown as ApiKeyPool;
    const { result, rerender } = renderHook(
      ({ resetKey }) => useApiKeyPool(legacy, resetKey, "primary-secret"),
      { initialProps: { resetKey: "a" } },
    );
    expect(result.current.config?.primarySteps).toBe(1);
    expect(result.current.config?.keys[0].steps).toBe(1);
    act(() =>
      result.current.fieldProps.onKeyChange("key-backup", {
        apiKey: "edited-secret",
        steps: "3",
      }),
    );
    expect(result.current.config?.keys[0].apiKey).toBe("edited-secret");
    rerender({ resetKey: "b" });
    expect(result.current.config?.keys[0].id).toBe("key-backup");
    expect(result.current.config?.keys[0].apiKey).toBe("extra-secret");
  });

  it("loads, trims, clears and resets the primary key remark", () => {
    const namedPool = { ...pool, primaryName: "github" };
    const { result, rerender } = renderHook(
      ({ resetKey }) => useApiKeyPool(namedPool, resetKey, "primary-secret"),
      { initialProps: { resetKey: "a" } },
    );
    expect(result.current.fieldProps.primaryName).toBe("github");
    act(() => result.current.fieldProps.onPrimaryNameChange(" linuxdo "));
    expect(result.current.config?.primaryName).toBe("linuxdo");
    act(() => result.current.fieldProps.onPrimaryNameChange("   "));
    expect(result.current.config?.primaryName).toBeUndefined();
    rerender({ resetKey: "b" });
    expect(result.current.fieldProps.primaryName).toBe("github");
  });
});

describe("provider API key pool forms", () => {
  it("defaults off and preserves native credentials and unrelated metadata", async () => {
    const { submit } = renderProvider();
    expect(
      await screen.findByRole("switch", { name: switchName }),
    ).not.toBeChecked();
    expect(screen.queryByLabelText("Key 2")).not.toBeInTheDocument();
    const value = await save(submit);
    expect(value.meta.apiKeyPool).toBeUndefined();
    expect(value.meta.isPartner).toBe(true);
    expect(value.meta.customUserAgent).toBe("test-agent");
    expect(JSON.parse(value.settingsConfig).env.ANTHROPIC_AUTH_TOKEN).toBe(
      "primary-secret",
    );
  });

  it("adds multiple masked keys with stable IDs and saves only additional keys", async () => {
    const { submit } = renderProvider();
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    fireEvent.change(screen.getByLabelText("Key 1 name (optional)"), {
      target: { value: " github " },
    });
    const second = screen.getByLabelText("Key 2");
    expect(second).toHaveAttribute("type", "password");
    fireEvent.change(second, { target: { value: " second-secret " } });
    fireEvent.change(screen.getByLabelText("Key 2 name (optional)"), {
      target: { value: " Backup " },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add API key" }));
    fireEvent.change(screen.getByLabelText("Key 3"), {
      target: { value: "third-secret" },
    });
    const value = await save(submit);
    expect(value.meta.apiKeyPool).toMatchObject({
      enabled: true,
      strategy: "session",
      quotaPriority: false,
      primaryName: "github",
      primarySteps: 1,
      keys: [
        { name: "Backup", apiKey: "second-secret", steps: 1 },
        { apiKey: "third-secret", steps: 1 },
      ],
    });
    const ids = value.meta.apiKeyPool.keys.map((key: { id: string }) => key.id);
    expect(new Set(ids).size).toBe(2);
    expect(
      ids.every((id: string) => id !== "primary" && /^[0-9a-f-]{36}$/.test(id)),
    ).toBe(true);
    expect(
      value.meta.apiKeyPool.keys.some(
        (key: { apiKey: string }) => key.apiKey === "primary-secret",
      ),
    ).toBe(false);
  });

  it("saves model-step weights and quota priority with the chosen fallback", async () => {
    const user = userEvent.setup();
    const { submit } = renderProvider({
      initialData: {
        ...initialData,
        meta: { ...initialData?.meta, apiKeyPool: pool },
      },
    });
    fireEvent.click(
      await screen.findByRole("switch", { name: "Prefer remaining quota" }),
    );
    await user.click(
      screen.getByRole("combobox", { name: "Fallback strategy" }),
    );
    await user.click(
      screen.getByRole("option", { name: "Rotate by model steps" }),
    );
    expect(screen.getByLabelText("Key 1 model steps")).toHaveValue("1");
    expect(screen.getByLabelText("Key 2 model steps")).toHaveValue("2");
    fireEvent.change(screen.getByLabelText("Key 1 model steps"), {
      target: { value: "0" },
    });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Model steps must be an integer",
    );
    expect(submit).not.toHaveBeenCalled();
    fireEvent.change(screen.getByLabelText("Key 1 model steps"), {
      target: { value: "3" },
    });
    const value = await save(submit);
    expect(value.meta.apiKeyPool).toEqual({
      ...pool,
      quotaPriority: true,
      strategy: "roundRobin",
      primarySteps: 3,
    });
  });

  it.each(["weighted", "ordered"] as const)(
    "saves %s routing with existing per-key values",
    async (strategy) => {
      const user = userEvent.setup();
      const { submit } = renderProvider({
        initialData: { ...initialData, meta: { apiKeyPool: pool } },
      });
      await user.click(
        await screen.findByRole("combobox", { name: "Scheduling strategy" }),
      );
      await user.click(
        screen.getByRole("option", { name: "apiKeyPool." + strategy }),
      );
      if (strategy === "weighted") {
        const [primary, secondary] =
          screen.getAllByLabelText("apiKeyPool.weight");
        expect(secondary).toHaveValue("1");
        for (const bad of ["0", "1.25", "1001"]) {
          fireEvent.change(primary, { target: { value: bad } });
          expect(primary).toHaveAttribute("aria-invalid", "true");
        }
        fireEvent.change(primary, { target: { value: "0.5" } });
        fireEvent.change(secondary, { target: { value: "1.5" } });
      }
      const value = await save(submit);
      expect(value.meta.apiKeyPool).toEqual({
        ...pool,
        strategy,
        ...(strategy === "weighted" && {
          primaryWeightTenths: 5,
          keys: [{ ...pool.keys[0], weightTenths: 15 }],
        }),
      });
    },
  );

  it("retains keys and scheduling preferences when disabled", async () => {
    const { submit } = renderProvider({
      initialData: {
        ...initialData,
        meta: { apiKeyPool: { ...pool, quotaPriority: true } },
      },
    });
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    expect(screen.queryByLabelText("Key 2")).not.toBeInTheDocument();
    const value = await save(submit);
    expect(value.meta.apiKeyPool).toEqual({
      ...pool,
      enabled: false,
      quotaPriority: true,
    });
  });

  it("blocks duplicate keys after an edit to the primary key in JSON", async () => {
    const { submit } = renderProvider({
      initialData: { ...initialData, meta: { apiKeyPool: pool } },
    });
    const editor = await screen.findByLabelText("Configuration JSON");
    fireEvent.change(editor, {
      target: {
        value: JSON.stringify({
          env: {
            ANTHROPIC_AUTH_TOKEN: "extra-secret",
            ANTHROPIC_BASE_URL: "https://example.com/v1",
          },
        }),
      },
    });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "API keys must be different",
    );
    expect(submit).not.toHaveBeenCalled();
  });

  it("blocks saving after all additional keys have been removed", async () => {
    const { submit } = renderProvider({
      initialData: { ...initialData, meta: { apiKeyPool: pool } },
    });
    fireEvent.click(
      await screen.findByRole("button", { name: "Delete Key 2" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Add at least one",
    );
    expect(submit).not.toHaveBeenCalled();
  });

  it.each(["claude", "codex"] as const)(
    "saves multiple keys from the %s aggregation form",
    async (appId) => {
      const { submit } = renderProvider({
        appId,
        modeView: "stack",
        initialData: {
          ...initialData,
          settingsConfig:
            appId === "claude"
              ? initialData?.settingsConfig
              : {
                  auth: {},
                  config:
                    'model_provider = "custom"\nmodel = "model-a"\n[model_providers.custom]\nname = "custom"\nbase_url = "https://example.com/v1"\nexperimental_bearer_token = "primary-secret"\n',
                },
          meta: { apiKeyPool: pool, stackModels: [{ model: "model-a" }] },
        },
      });
      expect(
        await screen.findByRole("switch", { name: switchName }),
      ).toBeChecked();
      const value = await save(submit);
      expect(value.meta.apiKeyPool).toEqual(pool);
    },
  );

  it.each(["gemini", "agy"] as const)(
    "uses %s's saved env key as the primary credential",
    async (appId) => {
      const { submit } = renderProvider({
        appId,
        initialData: {
          ...initialData,
          settingsConfig: {
            env: {
              GEMINI_API_KEY: "primary-secret",
              GOOGLE_GEMINI_BASE_URL: "https://example.com",
            },
            config: {},
          },
          meta: { apiKeyPool: pool },
        },
      });
      expect(
        await screen.findByRole("switch", { name: switchName }),
      ).toBeChecked();
      const value = await save(submit);
      expect(value.meta.apiKeyPool).toEqual(pool);
      expect(JSON.parse(value.settingsConfig).env.GEMINI_API_KEY).toBe(
        "primary-secret",
      );
    },
  );

  it.each([
    { category: "official" as const, meta: {} },
    { category: "third_party" as const, meta: { providerType: "codex_oauth" } },
    {
      category: "third_party" as const,
      meta: { providerType: "github_copilot" },
    },
    {
      category: "cloud_provider" as const,
      settingsConfig: {
        env: { AWS_ACCESS_KEY_ID: "access", AWS_SECRET_ACCESS_KEY: "secret" },
      },
      meta: {},
    },
  ])(
    "hides scheduling for unsupported authentication %#",
    async (overrides) => {
      renderProvider({ initialData: { ...initialData, ...overrides } });
      await screen.findByRole("button", { name: "save-provider" });
      expect(
        screen.queryByRole("switch", { name: switchName }),
      ).not.toBeInTheDocument();
    },
  );

  it.each(["gemini", "agy"] as const)(
    "hides scheduling for %s Google OAuth tokens",
    async (appId) => {
      renderProvider({
        appId,
        initialData: {
          ...initialData,
          settingsConfig: { env: { GEMINI_API_KEY: "ya29.oauth-token" } },
        },
      });
      await screen.findByRole("button", { name: "save-provider" });
      expect(
        screen.queryByRole("switch", { name: switchName }),
      ).not.toBeInTheDocument();
    },
  );

  it.each(["grokbuild", "claude-desktop"] as const)(
    "disables a retained key pool when saving a %s official provider",
    async (appId) => {
      vi.spyOn(providersApi, "getClaudeDesktopDefaultRoutes").mockResolvedValue(
        [],
      );
      const { submit } = renderProvider({
        appId,
        initialData: {
          ...initialData,
          category: "official",
          meta: { apiKeyPool: pool },
        },
      });
      expect(
        screen.queryByRole("switch", { name: switchName }),
      ).not.toBeInTheDocument();
      const value = await save(submit);
      expect(value.meta.apiKeyPool).toEqual({ ...pool, enabled: false });
    },
  );

  it("saves multiple keys through Grok Build's structured TOML editor", async () => {
    const submit = vi.fn();
    const config = buildGrokBuildConfig({
      model: "grok-test",
      baseUrl: "https://example.com/v1",
      name: "Grok relay",
      apiKey: "primary-secret",
      apiBackend: "responses",
      contextWindow: 500000,
    });
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <GrokBuildProviderForm
          providerId="grok-relay"
          submitLabel="save-grok"
          onSubmit={submit}
          onCancel={vi.fn()}
          initialData={{
            name: "Grok relay",
            category: "third_party",
            settingsConfig: { config },
            meta: { apiKeyPool: pool },
          }}
        />
      </QueryClientProvider>,
    );
    expect(
      await screen.findByRole("switch", { name: switchName }),
    ).toBeChecked();
    const value = await save(submit, "save-grok");
    expect(value.meta.apiKeyPool).toEqual(pool);
    expect(
      apiKeyPoolPrimaryKey("grokbuild", JSON.parse(value.settingsConfig)),
    ).toBe("primary-secret");
  });

  it.each([false, true])(
    "saves and reopens Claude Desktop's key pool with full URL enabled=%s",
    async (isFullUrl) => {
      vi.spyOn(providersApi, "getClaudeDesktopDefaultRoutes").mockResolvedValue(
        [],
      );
      const submit = vi.fn();
      const endpoint = isFullUrl
        ? "https://open.bigmodel.cn/api/paas/v4/chat/completions"
        : "https://example.com/v1";
      const view = render(
        <QueryClientProvider client={createTestQueryClient()}>
          <ClaudeDesktopProviderForm
            providerId="desktop-relay"
            submitLabel="save-desktop"
            onSubmit={submit}
            onCancel={vi.fn()}
            initialData={{
              ...initialData,
              settingsConfig: {
                env: {
                  ANTHROPIC_AUTH_TOKEN: "primary-secret",
                  ANTHROPIC_BASE_URL: endpoint,
                },
              },
              meta: {
                apiKeyPool: pool,
                apiFormat: "openai_chat",
                claudeDesktopMode: "proxy",
                claudeDesktopModelRoutes: {
                  "claude-sonnet-4-6": { model: "model-a" },
                },
              },
            }}
          />
        </QueryClientProvider>,
      );
      expect(
        await screen.findByRole("switch", { name: switchName }),
      ).toBeChecked();
      if (isFullUrl) {
        fireEvent.click(screen.getByRole("switch", { name: "完整 URL" }));
      }
      const value = await save(submit, "save-desktop");
      expect(value.meta.apiKeyPool).toEqual(pool);
      expect(value.meta.claudeDesktopMode).toBe("proxy");
      expect(value.meta.isFullUrl).toBe(isFullUrl || undefined);
      expect(JSON.parse(value.settingsConfig).env.ANTHROPIC_BASE_URL).toBe(
        endpoint,
      );
      expect(
        apiKeyPoolPrimaryKey(
          "claude-desktop",
          JSON.parse(value.settingsConfig),
        ),
      ).toBe("primary-secret");

      view.unmount();
      renderProvider({
        appId: "claude-desktop",
        providerId: "desktop-relay",
        initialData: {
          name: value.name,
          category: "third_party",
          settingsConfig: JSON.parse(value.settingsConfig),
          meta: value.meta,
        },
      });
      expect(
        await screen.findByRole("switch", { name: switchName }),
      ).toBeChecked();
      expect(screen.getByRole("switch", { name: "完整 URL" })).toHaveAttribute(
        "aria-checked",
        String(isFullUrl),
      );
    },
  );

  it("refreshes saved per-key quotas without displaying credential material", async () => {
    const query = vi
      .spyOn(providersApi, "queryApiKeyPoolUsage")
      .mockResolvedValue([
        {
          keyId: "primary",
          result: {
            success: true,
            data: [
              { remaining: 23, unit: "USD" },
              { remaining: 7, remainingKind: "keyLimit", unit: "USD" },
              { used: 9, unit: "USD" },
              { total: -1, used: 10, unit: "USD" },
              { isValid: false, invalidMessage: "Subscription expired" },
            ],
          },
        },
        {
          keyId: "key-backup",
          name: "Backup",
          result: { success: false, error: "provider error" },
        },
      ]);
    renderProvider({
      initialData: {
        ...initialData,
        meta: { apiKeyPool: { ...pool, quotaPriority: true } },
      },
    });
    fireEvent.click(
      await screen.findByRole("button", { name: "Refresh key quotas" }),
    );
    expect(await screen.findByText("Remaining: 23 USD")).toBeInTheDocument();
    expect(screen.getByText("quota.remainingLimit")).toBeInTheDocument();
    expect(screen.getByText("quota.usedAmount")).toBeInTheDocument();
    expect(screen.getByText("Unlimited quota")).toBeInTheDocument();
    expect(screen.getByText("Subscription expired")).toBeInTheDocument();
    expect(screen.queryByText("Remaining: -11 USD")).not.toBeInTheDocument();
    expect(
      screen.getByText("Quota unavailable; the fallback strategy applies."),
    ).toBeInTheDocument();
    expect(query).toHaveBeenCalledWith("relay", "claude");
    expect(screen.queryByText("primary-secret")).not.toBeInTheDocument();
    expect(screen.queryByText("extra-secret")).not.toBeInTheDocument();
    expect(screen.queryByText("provider error")).not.toBeInTheDocument();
  });

  it("shows the fallback and allows refreshing again when a quota query fails", async () => {
    vi.spyOn(providersApi, "queryApiKeyPoolUsage").mockRejectedValue(
      new Error("private upstream error"),
    );
    renderProvider({
      initialData: {
        ...initialData,
        meta: { apiKeyPool: { ...pool, quotaPriority: true } },
      },
    });
    const refresh = await screen.findByRole("button", {
      name: "Refresh key quotas",
    });
    fireEvent.click(refresh);
    expect(await screen.findByRole("status")).toHaveTextContent(
      "Quota unavailable; the fallback strategy applies.",
    );
    expect(refresh).toBeEnabled();
    expect(
      screen.queryByText("private upstream error"),
    ).not.toBeInTheDocument();
  });
});
