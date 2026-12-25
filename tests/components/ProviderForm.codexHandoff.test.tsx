import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormProps,
} from "@/components/providers/forms/ProviderForm";
import type { CodexHandoff } from "@/types";
import { createTestQueryClient } from "../utils/testQueryClient";

vi.mock("@/components/JsonEditor", () => ({
  default: ({ value }: { value: string }) => (
    <textarea readOnly value={value} />
  ),
}));

const switchName = "providerForm.handoff.title";
const custom: CodexHandoff = {
  enabled: true,
  calls: [5, 8, 10],
  inputTokens: [1000, 2000, 3000],
};

function form(
  codexHandoff?: CodexHandoff,
  props: Partial<ProviderFormProps> = {},
) {
  const submit = vi.fn();
  render(
    <QueryClientProvider client={createTestQueryClient()}>
      <ProviderForm
        appId="codex"
        providerId="codex-relay"
        initialData={{
          name: "Codex relay",
          meta: {
            codexHandoff,
            sessionIdRotation: { enabled: true, maxCalls: 5 },
          },
          settingsConfig: {
            auth: { OPENAI_API_KEY: "test" },
            config:
              'model_provider = "custom"\n[model_providers.custom]\nname = "custom"\nbase_url = "https://example.com/v1"\n',
          },
        }}
        submitLabel="save"
        onSubmit={submit}
        onCancel={vi.fn()}
        {...props}
      />
    </QueryClientProvider>,
  );

  return {
    submit,
    save: () => fireEvent.click(screen.getByRole("button", { name: "save" })),
  };
}

describe("Codex automatic handoff settings", () => {
  it("keeps existing providers opted out", async () => {
    const { submit, save } = form();
    expect(screen.getByRole("switch", { name: switchName })).not.toBeChecked();
    save();
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.codexHandoff).toBeUndefined();
  });

  it("is opt-in and persists the default two-axis thresholds", async () => {
    const { submit, save } = form();
    const toggle = screen.getByRole("switch", { name: switchName });
    expect(toggle).not.toBeChecked();
    fireEvent.click(toggle);
    save();

    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.codexHandoff).toEqual({
      enabled: true,
      calls: [70, 78, 80],
      inputTokens: [160000, 180000, 200000],
    });
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: true,
      maxCalls: 5,
    });
  });

  it("validates each column and allows coincident thresholds", async () => {
    const { submit, save } = form(custom);
    const calls = screen.getByLabelText(
      "providerForm.handoff.start · providerForm.handoff.calls",
    );
    const tokens = screen.getByLabelText(
      "providerForm.handoff.stop · providerForm.handoff.inputTokens",
    );
    expect(calls).toHaveValue("8");
    fireEvent.change(calls, { target: { value: "4" } });
    fireEvent.change(tokens, { target: { value: "0" } });
    save();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "providerForm.handoff.invalid",
    );
    expect(submit).not.toHaveBeenCalled();
    fireEvent.change(calls, { target: { value: "10" } });
    expect(tokens).toHaveAttribute("aria-invalid", "true");
    fireEvent.change(tokens, { target: { value: "4000" } });
    save();
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.codexHandoff).toEqual({
      enabled: true,
      calls: [5, 10, 10],
      inputTokens: [1000, 2000, 4000],
    });
  });

  it("retains custom settings when disabled", async () => {
    const { submit, save } = form(custom);
    fireEvent.click(screen.getByRole("switch", { name: switchName }));
    save();
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.codexHandoff).toEqual({
      ...custom,
      enabled: false,
    });
  });

  it("does not offer handoff on another app", () => {
    form(undefined, {
      appId: "claude",
      initialData: {
        name: "Claude",
        settingsConfig: { env: { ANTHROPIC_AUTH_TOKEN: "test" } },
      },
    });
    expect(
      screen.queryByRole("switch", { name: switchName }),
    ).not.toBeInTheDocument();
  });
});
