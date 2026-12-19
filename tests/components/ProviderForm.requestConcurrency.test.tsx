import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormProps,
} from "@/components/providers/forms/ProviderForm";
import { isValidRequestConcurrencyCount } from "@/components/providers/forms/RequestConcurrencyField";
import { apiKeyPoolPrimaryKey } from "@/components/providers/forms/ApiKeyPoolField";
import { buildGrokBuildConfig } from "@/utils/grokBuildConfig";
import { providersApi } from "@/lib/api/providers";
import type { ApiKeyPool } from "@/types";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/JsonEditor", () => ({
  default: ({ value }: { value: string }) => (
    <textarea readOnly value={value} aria-label="Configuration JSON" />
  ),
}));

const apps = [
  "claude",
  "codex",
  "gemini",
  "agy",
  "grokbuild",
  "claude-desktop",
] as const;
type App = (typeof apps)[number];
const switchName = "Concurrent requests";
const countName = "Concurrent request count";
const pool: ApiKeyPool = {
  enabled: true,
  strategy: "roundRobin",
  quotaPriority: false,
  primarySteps: 2,
  keys: [{ id: "backup", apiKey: "extra-secret", steps: 3 }],
};
const rotation = { enabled: true, maxCalls: 10 };

beforeEach(() => {
  vi.spyOn(providersApi, "getClaudeDesktopDefaultRoutes").mockResolvedValue([]);
});
afterEach(() => vi.restoreAllMocks());

function initialData(appId: App): ProviderFormProps["initialData"] {
  const settingsConfig =
    appId === "codex"
      ? {
          auth: {},
          config:
            'model_provider = "custom"\nmodel = "model-a"\n[model_providers.custom]\nname = "custom"\nbase_url = "https://example.com/v1"\nexperimental_bearer_token = "primary-secret"\n',
        }
      : appId === "grokbuild"
        ? {
            config: buildGrokBuildConfig({
              model: "grok-test",
              baseUrl: "https://example.com/v1",
              name: "Test relay",
              apiKey: "primary-secret",
              apiBackend: "responses",
              contextWindow: 500000,
            }),
          }
        : appId === "gemini" || appId === "agy"
          ? {
              env: {
                GEMINI_API_KEY: "primary-secret",
                GOOGLE_GEMINI_BASE_URL: "https://example.com/v1",
              },
              config: {},
            }
          : {
              env: {
                ANTHROPIC_AUTH_TOKEN: "primary-secret",
                ANTHROPIC_BASE_URL: "https://example.com/v1",
                ANTHROPIC_MODEL: "model-a",
              },
            };
  return {
    name: "Test relay",
    category: "third_party",
    settingsConfig,
    meta: {
      apiKeyPool: pool,
      sessionIdRotation: rotation,
      ...(appId === "claude-desktop"
        ? {
            claudeDesktopMode: "proxy" as const,
            apiFormat: "openai_chat" as const,
            claudeDesktopModelRoutes: {
              "claude-sonnet-4-6": { model: "model-a" },
            },
          }
        : {}),
    },
  };
}

function renderForm(
  appId: App = "claude",
  props: Partial<ProviderFormProps> = {},
) {
  const submit = vi.fn();
  const view = render(
    <QueryClientProvider client={createTestQueryClient()}>
      <ProviderForm
        appId={appId}
        providerId="relay"
        submitLabel="save-provider"
        onSubmit={submit}
        onCancel={vi.fn()}
        initialData={initialData(appId)}
        {...props}
      />
    </QueryClientProvider>,
  );
  return { ...view, submit };
}

async function save(submit: ReturnType<typeof vi.fn>) {
  fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
  await waitFor(() => expect(submit).toHaveBeenCalledOnce());
  return submit.mock.calls[0][0];
}

describe("Codex HTTP 429 retries", () => {
  const name = "Retries for temporary rate limits (429)";
  beforeEach(() => {
    if ("scrollIntoView" in HTMLElement.prototype) return;
    Object.defineProperty(HTMLElement.prototype, "scrollIntoView", {
      configurable: true,
      value: vi.fn(),
    });
    return () => {
      Reflect.deleteProperty(HTMLElement.prototype, "scrollIntoView");
    };
  });
  it("defaults to two and persists zero without changing key scheduling", async () => {
    const user = userEvent.setup();
    const view = renderForm("codex");
    const field = await screen.findByRole("combobox", { name });
    expect(field).toHaveTextContent("2");
    await user.click(field);
    await user.click(screen.getByRole("option", { name: "0" }));
    const saved = await save(view.submit);
    expect(saved.meta.rateLimitRetries).toBe(0);
    expect(saved.meta.apiKeyPool).toEqual(pool);
    expect(saved.meta.requestConcurrency).toBeUndefined();
    expect(saved.settingsConfig).not.toContain("rateLimitRetries");
    view.unmount();
    const reopened = renderForm("codex", {
      initialData: { ...initialData("codex"), meta: saved.meta },
    });
    const updated = await screen.findByRole("combobox", { name });
    expect(updated).toHaveTextContent("0");
    await user.click(updated);
    await user.click(screen.getByRole("option", { name: "5" }));
    expect((await save(reopened.submit)).meta.rateLimitRetries).toBe(5);
  });

  it("leaves non-Codex providers untouched", async () => {
    const view = renderForm("claude");
    expect(screen.queryByRole("combobox", { name })).not.toBeInTheDocument();
    expect((await save(view.submit)).meta.rateLimitRetries).toBeUndefined();
  });
});

describe("provider concurrent requests", () => {
  it.each(["", "0", "-1", "1.5", "1e1", "NaN", "Infinity", "33", "2oops"])(
    "rejects invalid concurrent count %s",
    (count) => expect(isValidRequestConcurrencyCount(count)).toBe(false),
  );

  it.each(["1", "10", "32", " 3 "])(
    "accepts supported integer count %s",
    (count) => expect(isValidRequestConcurrencyCount(count)).toBe(true),
  );

  it("defaults off without adding opt-in metadata", async () => {
    const { submit } = renderForm();
    expect(
      await screen.findByRole("switch", { name: switchName }),
    ).not.toBeChecked();
    expect(screen.queryByLabelText(countName)).not.toBeInTheDocument();
    const value = await save(submit);
    expect(value.meta.requestConcurrency).toBeUndefined();
    expect(value.meta.apiKeyPool).toEqual(pool);
    expect(value.meta.sessionIdRotation).toEqual(rotation);
  });

  it("retains a newly edited count when switched off before the first save", async () => {
    const view = renderForm();
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    fireEvent.change(screen.getByLabelText(countName), {
      target: { value: "7" },
    });
    fireEvent.click(screen.getByRole("switch", { name: switchName }));
    const saved = await save(view.submit);
    expect(saved.meta.requestConcurrency).toEqual({ enabled: false, count: 7 });
    view.unmount();
    renderForm("claude", {
      initialData: { ...initialData("claude"), meta: saved.meta },
    });
    const toggle = await screen.findByRole("switch", { name: switchName });
    expect(toggle).not.toBeChecked();
    fireEvent.click(toggle);
    expect(screen.getByLabelText(countName)).toHaveValue("7");
  });

  it.each(apps)(
    "saves, reopens and disables %s concurrency without changing key or ID settings",
    async (appId) => {
      const view = renderForm(appId);
      fireEvent.click(await screen.findByRole("switch", { name: switchName }));
      expect(screen.getByLabelText(countName)).toHaveValue("10");
      fireEvent.change(screen.getByLabelText(countName), {
        target: { value: "4" },
      });
      const saved = await save(view.submit);
      expect(saved.meta.requestConcurrency).toEqual({
        enabled: true,
        count: 4,
      });
      expect(saved.meta.apiKeyPool).toEqual(pool);
      expect(saved.meta.sessionIdRotation).toEqual(rotation);
      expect(
        apiKeyPoolPrimaryKey(appId, JSON.parse(saved.settingsConfig)),
      ).toBe("primary-secret");

      view.unmount();
      const reopened = renderForm(appId, {
        initialData: {
          name: saved.name,
          category: "third_party",
          settingsConfig: JSON.parse(saved.settingsConfig),
          meta: saved.meta,
        },
      });
      const toggle = await screen.findByRole("switch", { name: switchName });
      expect(toggle).toBeChecked();
      expect(screen.getByLabelText(countName)).toHaveValue("4");
      fireEvent.click(toggle);
      expect(screen.queryByLabelText(countName)).not.toBeInTheDocument();
      const disabled = await save(reopened.submit);
      expect(disabled.meta.requestConcurrency).toEqual({
        enabled: false,
        count: 4,
      });
      expect(disabled.meta.apiKeyPool).toEqual(pool);
      expect(disabled.meta.sessionIdRotation).toEqual(rotation);
      fireEvent.click(screen.getByRole("switch", { name: switchName }));
      expect(screen.getByLabelText(countName)).toHaveValue("4");
    },
  );

  it.each(apps)(
    "blocks invalid enabled counts in %s and accepts a single copy",
    async (appId) => {
      const { submit } = renderForm(appId);
      fireEvent.click(await screen.findByRole("switch", { name: switchName }));
      const input = screen.getByLabelText(countName);
      fireEvent.change(input, { target: { value: "33" } });
      expect(input).toHaveAttribute("aria-invalid", "true");
      fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "Enter an integer from 1 to 32.",
      );
      expect(submit).not.toHaveBeenCalled();
      fireEvent.change(input, { target: { value: "1" } });
      const value = await save(submit);
      expect(value.meta.requestConcurrency).toEqual({
        enabled: true,
        count: 1,
      });
    },
  );

  it.each(["claude", "codex"] as const)(
    "exposes and saves concurrency in %s aggregation layout",
    async (appId) => {
      const { submit } = renderForm(appId, {
        modeView: "stack",
        initialData: {
          ...initialData(appId),
          meta: {
            ...initialData(appId)?.meta,
            stackModels: [{ model: "model-a" }],
          },
        },
      });
      fireEvent.click(await screen.findByRole("switch", { name: switchName }));
      const value = await save(submit);
      expect(value.meta.requestConcurrency).toEqual({
        enabled: true,
        count: 10,
      });
      expect(value.meta.apiKeyPool).toEqual(pool);
      expect(value.meta.sessionIdRotation).toEqual(rotation);
    },
  );

  it("keeps concurrency hidden in Claude Desktop direct mode", async () => {
    renderForm("claude-desktop", {
      initialData: {
        ...initialData("claude-desktop"),
        meta: {
          claudeDesktopMode: "direct",
          requestConcurrency: { enabled: false, count: 7 },
        },
      },
    });
    await screen.findByRole("button", { name: "save-provider" });
    expect(
      screen.queryByRole("switch", { name: switchName }),
    ).not.toBeInTheDocument();
  });
});
