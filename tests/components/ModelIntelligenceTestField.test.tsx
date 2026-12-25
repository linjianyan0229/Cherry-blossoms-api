import { useState } from "react";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../msw/server";
import { renderWithQueryClient as render } from "../utils/testQueryClient";
import {
  ModelIntelligenceTestField,
  validateModelIntelligenceTestConfig,
} from "@/components/providers/forms/ModelIntelligenceTestField";
import type { ModelIntelligenceTestConfig } from "@/types";

const settingsConfig = {
  auth: { OPENAI_API_KEY: "test-only-key" },
  config:
    'model_provider = "test"\n[model_providers.test]\nbase_url = "https://example.test/v1"',
};
const initial: ModelIntelligenceTestConfig = {
  enabled: true,
  models: ["existing-model"],
  intervalHours: 1,
};

describe("ModelIntelligenceTestField", () => {
  it("selects multiple fetched models while retaining an existing model", async () => {
    const Shell = () => {
      const [config, setConfig] = useState(initial);
      return (
        <ModelIntelligenceTestField
          config={config}
          onChange={setConfig}
          appId="codex"
          settingsConfig={settingsConfig}
          fetchedModels={[
            { id: "new-a", ownedBy: null },
            { id: "new-b", ownedBy: null },
          ]}
        />
      );
    };
    render(<Shell />);
    fireEvent.click(
      await screen.findByRole("button", {
        name: "providerForm.modelPicker.title",
      }),
    );
    const dialog = screen.getByRole("dialog");
    expect(
      within(dialog).getByRole("checkbox", { name: "existing-model" }),
    ).toBeChecked();
    fireEvent.click(within(dialog).getByRole("checkbox", { name: "new-a" }));
    fireEvent.click(within(dialog).getByRole("checkbox", { name: "new-b" }));
    fireEvent.click(
      within(dialog).getByRole("button", {
        name: "providerForm.modelPicker.apply",
      }),
    );
    expect(screen.getByText("existing-model")).toBeInTheDocument();
    expect(screen.getByText("new-a")).toBeInTheDocument();
    expect(screen.getByText("new-b")).toBeInTheDocument();
    expect(screen.getByLabelText("测试间隔（小时）")).toHaveValue(1);
  });

  it("fetches from current edited credentials without starting a fingerprint test", async () => {
    const requests: unknown[] = [];
    server.use(
      http.post(
        "http://tauri.local/fetch_models_for_config",
        async ({ request }) => {
          requests.push(await request.json());
          return HttpResponse.json([
            { id: "from-edited-endpoint", ownedBy: null },
          ]);
        },
      ),
    );
    render(
      <ModelIntelligenceTestField
        config={initial}
        onChange={() => {}}
        appId="codex"
        settingsConfig={settingsConfig}
        meta={{
          customUserAgent: "test-agent",
          localProxyRequestOverrides: { headers: { "X-Test": "metadata" } },
        }}
      />,
    );
    fireEvent.click(
      screen.getByRole("button", { name: "providerForm.fetchModels" }),
    );
    expect(
      await screen.findByRole("checkbox", { name: "from-edited-endpoint" }),
    ).toBeInTheDocument();
    await waitFor(() => expect(requests).toHaveLength(1));
    expect(requests[0]).toMatchObject({
      baseUrl: "https://example.test/v1",
      apiKey: "test-only-key",
      customUserAgent: "test-agent",
      requestHeaders: { "X-Test": "metadata" },
    });
  });

  it.each([
    {
      source: "env.OPENAI_API_KEY",
      settings: {
        baseUrl: "https://example.test/v1",
        env: { OPENAI_API_KEY: "  test-env-key  " },
        auth: { OPENAI_API_KEY: "ignored-auth-key" },
      },
      expectedKey: "test-env-key",
    },
    {
      source: "top-level apiKey",
      settings: {
        baseUrl: "https://example.test/v1",
        apiKey: "test-top-level-key",
      },
      expectedKey: "test-top-level-key",
    },
    {
      source: "object config.api_key",
      settings: {
        baseUrl: "https://example.test/v1",
        config: { api_key: "test-object-config-key" },
      },
      expectedKey: "test-object-config-key",
    },
  ])(
    "fetches models using the supported $source credential",
    async ({ settings, expectedKey }) => {
      const requests: unknown[] = [];
      server.use(
        http.post(
          "http://tauri.local/fetch_models_for_config",
          async ({ request }) => {
            requests.push(await request.json());
            return HttpResponse.json([
              { id: "compatible-model", ownedBy: null },
            ]);
          },
        ),
      );
      render(
        <ModelIntelligenceTestField
          config={initial}
          onChange={() => {}}
          appId="codex"
          settingsConfig={settings}
        />,
      );
      fireEvent.click(
        screen.getByRole("button", { name: "providerForm.fetchModels" }),
      );
      expect(
        await screen.findByRole("checkbox", { name: "compatible-model" }),
      ).toBeInTheDocument();
      expect(requests).toHaveLength(1);
      expect(requests[0]).toMatchObject({
        baseUrl: "https://example.test/v1",
        apiKey: expectedKey,
      });
    },
  );

  it("explains direct provider requests and usage before opt-in", () => {
    render(
      <ModelIntelligenceTestField
        config={{ ...initial, enabled: false }}
        onChange={() => {}}
        appId="codex"
        settingsConfig={settingsConfig}
      />,
    );
    const notice = screen.getByText(/由本机/);
    expect(notice).toHaveTextContent("Codex App 请求头与 Responses 格式");
    expect(notice).toHaveTextContent("供应商的 /responses 接口");
    expect(notice).toHaveTextContent("沿用供应商的网络和请求头配置");
    expect(notice).toHaveTextContent("消耗上游额度");
    expect(notice).toHaveTextContent("分别测试全部 Key");
    expect(
      screen.queryByRole("button", { name: "providerForm.fetchModels" }),
    ).not.toBeInTheDocument();
  });

  it("does not expose a field for non-Codex providers", () => {
    render(
      <ModelIntelligenceTestField
        config={initial}
        onChange={() => {}}
        appId="claude"
        settingsConfig={settingsConfig}
      />,
    );
    expect(screen.queryByText("模型指纹检测")).not.toBeInTheDocument();
  });

  it("validates the enabled configuration and allows fractional intervals", () => {
    expect(
      validateModelIntelligenceTestConfig({ ...initial, intervalHours: 0.25 }),
    ).toBe(true);
    expect(
      validateModelIntelligenceTestConfig({ ...initial, models: [] }),
    ).toBe(false);
    expect(
      validateModelIntelligenceTestConfig({ ...initial, intervalHours: 0 }),
    ).toBe(false);
    expect(
      validateModelIntelligenceTestConfig({ ...initial, intervalHours: 8761 }),
    ).toBe(false);
    expect(
      validateModelIntelligenceTestConfig({
        ...initial,
        intervalHours: Number.NaN,
      }),
    ).toBe(false);
    expect(
      validateModelIntelligenceTestConfig({
        enabled: false,
        models: [],
        intervalHours: 1,
      }),
    ).toBe(true);
  });

  it.each([
    { intervalHours: 0.099, valid: false },
    { intervalHours: 0.1, valid: true },
    { intervalHours: 8760, valid: true },
    { intervalHours: 8760.001, valid: false },
  ])(
    "validates the $intervalHours-hour boundary as $valid",
    ({ intervalHours, valid }) => {
      expect(
        validateModelIntelligenceTestConfig({ ...initial, intervalHours }),
      ).toBe(valid);
    },
  );

  it.each([
    { count: 0, valid: false },
    { count: 1, valid: true },
    { count: 32, valid: true },
    { count: 33, valid: false },
  ])("validates the $count-model boundary as $valid", ({ count, valid }) => {
    const models = Array.from(
      { length: count },
      (_, index) => `model-${index}`,
    );
    expect(validateModelIntelligenceTestConfig({ ...initial, models })).toBe(
      valid,
    );
  });
});
