import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import {
  filterUpstreamRequestLogs,
  formatTransportBytes,
  UpstreamRequestLogTable,
} from "@/components/usage/UpstreamRequestLogTable";
import type { UpstreamRequestLog, UpstreamRequestStatus } from "@/types/usage";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: Record<string, unknown>) =>
      values && "count" in values ? `${key}:${values.count}` : key,
    i18n: { language: "en", resolvedLanguage: "en" },
  }),
}));

const request = (
  overrides: Partial<UpstreamRequestLog> = {},
): UpstreamRequestLog => ({
  id: "attempt-a",
  requestGroupId: "group-a",
  batchId: "batch-abcdef",
  appType: "codex",
  providerId: "provider-a",
  providerName: "Provider A",
  model: "model-a",
  method: "POST",
  endpoint: "/responses",
  target: "https://upstream.example",
  replicaIndex: 1,
  replicaCount: 10,
  startedAt: 1_800_000_000_000,
  updatedAt: 1_800_000_000_500,
  finishedAt: null,
  status: "sending",
  statusCode: null,
  requestBytes: 2048,
  responseBytes: 0,
  selected: false,
  error: null,
  ...overrides,
});

function renderTable(
  logs: UpstreamRequestLog[],
  props: Record<string, unknown> = {},
) {
  return render(
    <UpstreamRequestLogTable
      snapshot={{ revision: 1, capacity: 1000, logs }}
      isLoading={false}
      error={null}
      onReload={vi.fn()}
      {...props}
    />,
  );
}

describe("UpstreamRequestLogTable", () => {
  it.each(["sending", "failed", "cancelled"] as const)(
    "shows the dispatched key remark for %s attempts and their details",
    async (status) => {
      const user = userEvent.setup();
      renderTable([request({ status, apiKeyName: "github" })]);
      const provider = within(screen.getByRole("table")).getByText(
        "Provider A-github",
      );
      expect(provider).toHaveAttribute("title", "Provider A-github");
      await user.click(
        screen.getByRole("button", { name: "usage.upstream.inspect" }),
      );
      const detail = screen.getByLabelText("usage.upstream.detailTitle");
      expect(within(detail).getByText("Provider A-github")).toHaveAttribute(
        "title",
        "Provider A-github",
      );
    },
  );

  it("filters on the base provider while showing each key's saved remark", () => {
    const github = request({ apiKeyName: "github" });
    const linuxdo = request({ id: "attempt-b", apiKeyName: "linuxdo" });
    const other = request({ id: "other", providerName: "Other provider" });
    const logs = [github, linuxdo, other];
    expect(
      filterUpstreamRequestLogs(logs, { providerName: "Provider A" }),
    ).toEqual([github, linuxdo]);
    expect(
      filterUpstreamRequestLogs(logs, { providerName: "Provider A-github" }),
    ).toEqual([]);
    renderTable(logs, { providerName: "Provider A" });
    expect(screen.getByText("Provider A-github")).toBeInTheDocument();
    expect(screen.getByText("Provider A-linuxdo")).toBeInTheDocument();
    expect(screen.queryByText("Other provider")).not.toBeInTheDocument();
  });

  it.each([undefined, null, " "])(
    "keeps legacy or unnamed attempts unsuffixed (%j)",
    (apiKeyName) => {
      renderTable([request({ apiKeyName })]);
      expect(screen.getByTitle("Provider A")).toHaveTextContent("Provider A");
    },
  );

  it("shows pending attempts before HTTP headers or token usage exist", () => {
    renderTable([request()]);
    const row = within(screen.getByRole("table")).getAllByRole("row")[1];
    expect(within(row).getByText("Provider A")).toBeInTheDocument();
    expect(
      within(row).getByText("usage.upstream.status.sending"),
    ).toBeInTheDocument();
    expect(within(row).getByText("1/10")).toBeInTheDocument();
    expect(within(row).getByText("2.0 KiB")).toBeInTheDocument();
    expect(screen.getByText("usage.upstream.active:1")).toBeInTheDocument();
  });

  it("renders all lifecycle states and identifies the selected response", () => {
    const statuses: UpstreamRequestStatus[] = [
      "sending",
      "receiving",
      "success",
      "failed",
      "cancelled",
    ];
    renderTable(
      statuses.map((status, index) =>
        request({
          id: String(index),
          status,
          replicaIndex: index + 1,
          selected: status === "success",
          statusCode: status === "sending" ? null : 200,
          finishedAt: index >= 2 ? 1_800_000_002_000 : null,
        }),
      ),
    );
    const table = screen.getByRole("table");
    statuses.forEach((status) =>
      expect(
        within(table).getByText(`usage.upstream.status.${status}`),
      ).toBeInTheDocument(),
    );
    expect(
      within(table).getByText("usage.upstream.selected"),
    ).toBeInTheDocument();
    expect(screen.getByText("usage.upstream.active:2")).toBeInTheDocument();
  });

  it("updates receiving byte counts without waiting for a settled request", () => {
    const { rerender } = renderTable([
      request({ status: "receiving", responseBytes: 1024 }),
    ]);
    expect(screen.getByText("1.0 KiB")).toBeInTheDocument();
    rerender(
      <UpstreamRequestLogTable
        snapshot={{
          revision: 2,
          capacity: 1000,
          logs: [request({ status: "receiving", responseBytes: 4096 })],
        }}
        isLoading={false}
        error={null}
        onReload={vi.fn()}
      />,
    );
    expect(screen.getByText("4.0 KiB")).toBeInTheDocument();
    expect(screen.getByText("usage.upstream.active:1")).toBeInTheDocument();
  });

  it("filters lifecycle states and distinguishes empty filters from an empty store", async () => {
    const user = userEvent.setup();
    renderTable([
      request(),
      request({
        id: "failed",
        status: "failed",
        providerName: "Failed provider",
      }),
    ]);
    await user.selectOptions(
      screen.getByRole("combobox", { name: "usage.upstream.statusFilter" }),
      "failed",
    );
    const table = screen.getByRole("table");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
    expect(within(table).getByText("Failed provider")).toBeInTheDocument();
    expect(within(table).queryByText("Provider A")).not.toBeInTheDocument();
    await user.selectOptions(screen.getByRole("combobox"), "cancelled");
    expect(screen.getByText("usage.upstream.noMatches")).toBeInTheDocument();
  });

  it("exposes canonical endpoint and correlation IDs in request details", async () => {
    const user = userEvent.setup();
    renderTable([request({ status: "failed", error: "Upstream timeout" })]);
    await user.click(
      screen.getByRole("button", { name: "usage.upstream.inspect" }),
    );
    expect(screen.getByText("POST /responses")).toBeInTheDocument();
    expect(screen.getByText("https://upstream.example")).toBeInTheDocument();
    expect(screen.getByText("group-a")).toBeInTheDocument();
    expect(screen.getByText("attempt-a")).toBeInTheDocument();
    expect(screen.getByText("Upstream timeout")).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "usage.upstream.closeDetails" }),
    );
    expect(screen.queryByText("POST /responses")).not.toBeInTheDocument();
  });

  it("keeps load errors generic and lets the user retry", async () => {
    const user = userEvent.setup();
    const retry = vi.fn();
    renderTable([], { error: "internal raw failure", onReload: retry });
    expect(screen.getByRole("alert")).toHaveTextContent(
      "usage.upstream.loadFailed",
    );
    expect(screen.queryByText("internal raw failure")).not.toBeInTheDocument();
    expect(screen.getByText("usage.upstream.empty")).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "usage.upstream.refresh" }),
    );
    expect(retry).toHaveBeenCalledTimes(1);
  });

  it("updates elapsed time while an attempt is waiting", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_800_000_001_000);
    const { unmount } = renderTable([request()]);
    expect(screen.getByText("1.0 s")).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(1000));
    expect(screen.getByText("2.0 s")).toBeInTheDocument();
    unmount();
    vi.useRealTimers();
  });

  it("folds Claude Desktop into Claude and matches the outbound model", () => {
    const desktop = request({ appType: "claude-desktop" });
    const other = request({
      id: "other",
      appType: "codex",
      model: "other-model",
    });
    expect(
      filterUpstreamRequestLogs([desktop, other], { appType: "claude" }),
    ).toEqual([desktop]);
    expect(
      filterUpstreamRequestLogs([desktop, other], {
        providerName: "Provider A",
        model: "model-a",
      }),
    ).toEqual([desktop]);
    expect(
      filterUpstreamRequestLogs([desktop, other], { status: "success" }),
    ).toEqual([]);
    expect(formatTransportBytes(0)).toBe("0 B");
    expect(formatTransportBytes(1024)).toBe("1.0 KiB");
    expect(formatTransportBytes(1024 * 1024)).toBe("1.0 MiB");
  });
});
