import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormProps,
} from "@/components/providers/forms/ProviderForm";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/JsonEditor", () => ({
  default: ({ value }: { value: string }) => (
    <textarea readOnly value={value} aria-label="Configuration JSON" />
  ),
}));

const pool = {
  enabled: true,
  strategy: "roundRobin" as const,
  quotaPriority: false,
  primarySteps: 1,
  primaryName: "github",
  keys: [{ id: "backup", name: "linuxdo", apiKey: "backup-secret", steps: 1 }],
};

function renderForm(props: Partial<ProviderFormProps> = {}) {
  const submit = vi.fn();
  render(
    <QueryClientProvider client={createTestQueryClient()}>
      <ProviderForm
        appId="codex"
        providerId="relay"
        submitLabel="save-provider"
        onSubmit={submit}
        onCancel={vi.fn()}
        initialData={{
          name: "Test relay",
          category: "third_party",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "primary-secret" },
            config:
              'model_provider = "custom"\nmodel = "model-a"\n[model_providers.custom]\nname = "custom"\nbase_url = "https://example.com/v1"\nwire_api = "responses"\n',
          },
          meta: {
            apiKeyPool: pool,
            sessionIdRotation: { enabled: true, maxCalls: 100 },
            modelIntelligenceTest: {
              enabled: true,
              models: ["model-a", "model-b"],
              intervalHours: 1,
              reasoningEffort: "high",
            },
          },
        }}
        {...props}
      />
    </QueryClientProvider>,
  );
  return submit;
}

describe("Codex provider intelligence-test configuration", () => {
  it("saves multiple selected models and the interval without changing the key pool", async () => {
    const submit = renderForm();
    fireEvent.change(await screen.findByLabelText("测试间隔（小时）"), {
      target: { value: "2.5" },
    });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.modelIntelligenceTest).toEqual({
      enabled: true,
      models: ["model-a", "model-b"],
      intervalHours: 2.5,
      reasoningEffort: "high",
    });
    expect(submit.mock.calls[0][0].meta.apiKeyPool).toMatchObject(pool);
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: true,
      maxCalls: 100,
    });
  });

  it("disables scheduled tests while retaining the selected models", async () => {
    const submit = renderForm();
    fireEvent.click(
      await screen.findByRole("switch", { name: "模型智商测试" }),
    );
    expect(screen.queryByLabelText("测试间隔（小时）")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.modelIntelligenceTest).toMatchObject({
      enabled: false,
      models: ["model-a", "model-b"],
    });
  });

  it("excludes the feature from other applications", async () => {
    renderForm({
      appId: "claude",
      initialData: {
        name: "Claude relay",
        category: "third_party",
        settingsConfig: {
          env: {
            ANTHROPIC_AUTH_TOKEN: "primary-secret",
            ANTHROPIC_BASE_URL: "https://example.com",
          },
        },
      },
    });
    await screen.findByRole("button", { name: "save-provider" });
    expect(
      screen.queryByRole("switch", { name: "模型智商测试" }),
    ).not.toBeInTheDocument();
  });
});
