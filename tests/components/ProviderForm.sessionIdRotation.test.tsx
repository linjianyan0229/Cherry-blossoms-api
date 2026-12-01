import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormProps,
} from "@/components/providers/forms/ProviderForm";
import { GrokBuildProviderForm } from "@/components/providers/forms/GrokBuildProviderForm";
import { ClaudeDesktopProviderForm } from "@/components/providers/forms/ClaudeDesktopProviderForm";
import { isValidSessionRotationLimit } from "@/components/providers/forms/SessionIdRotationField";
import { createTestQueryClient } from "../utils/testQueryClient";
import { providersApi } from "@/lib/api/providers";

vi.mock("@/components/JsonEditor", () => ({
  default: ({ value }: { value: string }) => (
    <textarea readOnly value={value} />
  ),
}));

const initialData = {
  name: "Test relay",
  settingsConfig: {
    env: {
      ANTHROPIC_AUTH_TOKEN: "test",
      ANTHROPIC_BASE_URL: "https://example.com",
    },
  },
  meta: { isPartner: true, customUserAgent: "test-agent" },
};

function form(props: Partial<ProviderFormProps> = {}) {
  const submit = vi.fn();
  const client = createTestQueryClient();
  const view = render(
    <QueryClientProvider client={client}>
      <ProviderForm
        appId="claude"
        providerId="relay"
        initialData={initialData}
        submitLabel="save-provider"
        onSubmit={submit}
        onCancel={vi.fn()}
        {...props}
      />
    </QueryClientProvider>,
  );
  return { ...view, submit };
}

const switchName = "Rotate upstream session ID";
const limitName = "Model steps per session ID";

describe("provider upstream session ID rotation", () => {
  it.each([
    "",
    "0",
    "-1",
    "1.5",
    "1e2",
    "NaN",
    "Infinity",
    "4294967296",
    "2oops",
  ])("rejects invalid threshold %s", (raw) => {
    expect(isValidSessionRotationLimit(raw)).toBe(false);
  });
  it.each(["1", "2", "10", "4294967295", " 3 "])(
    "accepts positive threshold %s",
    (raw) => {
      expect(isValidSessionRotationLimit(raw)).toBe(true);
    },
  );

  it("defaults off and saves no opt-in configuration", async () => {
    const { submit } = form();
    expect(
      await screen.findByRole("switch", { name: switchName }),
    ).not.toBeChecked();
    expect(screen.queryByLabelText(limitName)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toBeUndefined();
  });

  it("saves an enabled per-provider threshold and retains unrelated metadata", async () => {
    const { submit } = form();
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    const input = screen.getByLabelText(limitName);
    expect(input).toHaveValue("10");
    fireEvent.change(input, { target: { value: "2" } });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: true,
      maxCalls: 2,
    });
    expect(submit.mock.calls[0][0].meta.isPartner).toBe(true);
    expect(submit.mock.calls[0][0].meta.customUserAgent).toBe("test-agent");
  });

  it("blocks an invalid enabled threshold and accepts threshold one", async () => {
    const { submit } = form();
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    const input = screen.getByLabelText(limitName);
    fireEvent.change(input, { target: { value: "1.5" } });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Enter an integer",
    );
    expect(submit).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "1" } });
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: true,
      maxCalls: 1,
    });
  });

  it("loads persisted settings and saves disabling with the threshold retained", async () => {
    const { submit } = form({
      initialData: {
        ...initialData,
        meta: {
          ...initialData.meta,
          sessionIdRotation: { enabled: true, maxCalls: 7 },
        },
      },
    });
    const toggle = await screen.findByRole("switch", { name: switchName });
    expect(toggle).toBeChecked();
    expect(screen.getByLabelText(limitName)).toHaveValue("7");
    fireEvent.click(toggle);
    fireEvent.click(screen.getByRole("button", { name: "save-provider" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: false,
      maxCalls: 7,
    });
  });

  it.each(["codex", "gemini", "agy"] as const)(
    "exposes the setting for %s local routing",
    async (appId) => {
      form({ appId });
      expect(
        await screen.findByRole("switch", { name: switchName }),
      ).not.toBeChecked();
    },
  );

  it("saves the setting through the Grok Build form", async () => {
    const submit = vi.fn();
    const { container } = render(
      <QueryClientProvider client={createTestQueryClient()}>
        <GrokBuildProviderForm
          submitLabel="save-grok"
          onSubmit={submit}
          onCancel={vi.fn()}
        />
      </QueryClientProvider>,
    );
    fireEvent.change(container.querySelector('input[name="name"]')!, {
      target: { value: "Test relay" },
    });
    fireEvent.change(container.querySelector("#codexBaseUrl")!, {
      target: { value: "https://example.com/v1" },
    });
    fireEvent.change(screen.getByLabelText("API Key"), {
      target: { value: "test" },
    });
    fireEvent.click(await screen.findByRole("switch", { name: switchName }));
    fireEvent.change(screen.getByLabelText(limitName), {
      target: { value: "3" },
    });
    fireEvent.click(screen.getByRole("button", { name: "save-grok" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].meta.sessionIdRotation).toEqual({
      enabled: true,
      maxCalls: 3,
    });
  });

  it("loads the setting in Claude Desktop model mapping", async () => {
    const routes = vi
      .spyOn(providersApi, "getClaudeDesktopDefaultRoutes")
      .mockResolvedValue([]);
    render(
      <QueryClientProvider client={createTestQueryClient()}>
        <ClaudeDesktopProviderForm
          initialData={{
            ...initialData,
            meta: {
              claudeDesktopMode: "proxy",
              sessionIdRotation: { enabled: true, maxCalls: 5 },
            },
          }}
          submitLabel="save-desktop"
          onSubmit={vi.fn()}
          onCancel={vi.fn()}
        />
      </QueryClientProvider>,
    );
    expect(
      await screen.findByRole("switch", { name: switchName }),
    ).toBeChecked();
    expect(screen.getByLabelText(limitName)).toHaveValue("5");
    routes.mockRestore();
  });
});
