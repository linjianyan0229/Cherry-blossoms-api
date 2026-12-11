import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { SessionStatsTable } from "@/components/usage/SessionStatsTable";
import {
  buildActiveUsageSessions,
  findUsageSessionMeta,
  getUsageSessionPath,
} from "@/components/usage/sessionStats";
import type { SessionMeta } from "@/types";
import type { UpstreamRequestLog } from "@/types/usage";
import { createTestQueryClient } from "../utils/testQueryClient";

const api = vi.hoisted(() => ({ list: vi.fn(), revealPath: vi.fn() }));
const toast = vi.hoisted(() => ({ error: vi.fn() }));
vi.mock("@/lib/api/sessions", () => ({ sessionsApi: api }));
vi.mock("@/lib/toast", () => ({ toast }));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { count?: number }) =>
      values?.count == null ? key : key + ":" + values.count,
    i18n: { language: "en", resolvedLanguage: "en" },
  }),
}));

const request = (
  overrides: Partial<UpstreamRequestLog> = {},
): UpstreamRequestLog => ({
  id: "attempt-a",
  requestGroupId: "request-a",
  sessionId: "codex_s-1",
  batchId: "batch-a",
  appType: "codex",
  providerId: "p-1",
  providerName: "Provider A",
  model: "model-a",
  method: "POST",
  endpoint: "/responses",
  target: "https://upstream.example",
  replicaIndex: 1,
  replicaCount: 1,
  startedAt: 1_800_000_000_000,
  updatedAt: 1_800_000_000_500,
  finishedAt: null,
  status: "sending",
  statusCode: null,
  requestBytes: 20,
  responseBytes: 0,
  selected: false,
  error: null,
  ...overrides,
});
const meta = (overrides: Partial<SessionMeta> = {}): SessionMeta => ({
  providerId: "codex",
  sessionId: "s-1",
  title: "Fix a bug",
  projectDir: "/Users/test/project",
  sourcePath: "/Users/test/.codex/sessions/session.jsonl",
  ...overrides,
});

function renderTable(logs = [request()]) {
  const client = createTestQueryClient();
  const onReload = vi.fn();
  const table = (next: UpstreamRequestLog[]) => (
    <QueryClientProvider client={client}>
      <SessionStatsTable
        sessions={buildActiveUsageSessions(next)}
        isLoading={false}
        error={null}
        onReload={onReload}
        filterKey=""
      />
    </QueryClientProvider>
  );
  const view = render(table(logs));
  return {
    ...view,
    onReload,
    update: (next: UpstreamRequestLog[]) => view.rerender(table(next)),
  };
}

beforeEach(() => {
  api.list.mockReset().mockResolvedValue([meta()]);
  api.revealPath.mockReset().mockResolvedValue(true);
  toast.error.mockReset();
});

describe("active usage sessions", () => {
  it("groups multiple turns, providers and replicas while retaining finished attempts", () => {
    const logs = [
      request({ status: "success" }),
      request({
        id: "replica",
        replicaIndex: 2,
        replicaCount: 2,
        status: "failed",
      }),
      request({
        id: "next-turn",
        requestGroupId: "request-b",
        model: "model-b",
        providerName: "Provider B",
        status: "receiving",
      }),
      request({ id: "done", sessionId: "codex_done", status: "success" }),
    ];
    const rows = buildActiveUsageSessions(logs);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({
      requestCount: 2,
      activeCount: 1,
      modelCount: 2,
    });
    expect(rows[0].requests).toHaveLength(3);
    expect(
      buildActiveUsageSessions(
        logs.map((log) => ({ ...log, status: "success" })),
      ),
    ).toEqual([]);
  });

  it("separates apps and unidentified requests, and folds Claude Desktop into Claude", () => {
    const rows = buildActiveUsageSessions([
      request({ sessionId: "shared", appType: "claude" }),
      request({
        id: "desktop",
        sessionId: "shared",
        appType: "claude-desktop",
      }),
      request({ id: "codex", sessionId: "shared" }),
      request({ id: "unknown-a", sessionId: null }),
      request({ id: "unknown-replica", sessionId: null }),
      request({
        id: "unknown-b",
        sessionId: null,
        requestGroupId: "request-b",
      }),
    ]);
    expect(rows).toHaveLength(4);
    expect(rows.find((row) => row.appType === "claude")?.requests).toHaveLength(
      2,
    );
    expect(
      rows
        .filter((row) => row.sessionId === null)
        .map((row) => row.requestCount),
    ).toEqual([1, 1]);
  });

  it("applies app, provider and model filters and sorts by most recent activity", () => {
    const logs = [
      request({ apiKeyName: "work" }),
      request({
        id: "newer",
        sessionId: "codex_s-2",
        updatedAt: 1_800_000_001_000,
        model: "model-b",
        providerName: "Provider B",
      }),
      request({ id: "claude", sessionId: "s-3", appType: "claude-desktop" }),
    ];
    expect(buildActiveUsageSessions(logs)[0].sessionId).toBe("codex_s-2");
    expect(
      buildActiveUsageSessions(logs, {
        appType: "codex",
        providerName: "Provider A",
        model: "model-a",
      }),
    ).toHaveLength(1);
    expect(buildActiveUsageSessions(logs, { appType: "claude" })).toHaveLength(
      1,
    );
    expect(
      buildActiveUsageSessions(logs, { providerName: "Provider A-work" }),
    ).toEqual([]);
  });

  it.each(["codex", "grokbuild", "agy"])(
    "matches native %s disk identities without crossing apps",
    (appType) => {
      const session = buildActiveUsageSessions([
        request({ appType, sessionId: appType + "_s-1" }),
      ])[0];
      const correct = meta({ providerId: appType });
      expect(
        findUsageSessionMeta(session, [meta({ providerId: "other" }), correct]),
      ).toBe(correct);
      const exact = meta({ providerId: appType, sessionId: appType + "_s-1" });
      expect(findUsageSessionMeta(session, [correct, exact])).toBe(exact);
    },
  );

  it("uses the source file when no project directory exists and excludes virtual paths", () => {
    expect(getUsageSessionPath(meta())).toBe("/Users/test/project");
    expect(getUsageSessionPath(meta({ projectDir: null }))).toBe(
      "/Users/test/.codex/sessions/session.jsonl",
    );
    expect(
      getUsageSessionPath(
        meta({ projectDir: "", sourcePath: "C:\\Users\\test\\session.jsonl" }),
      ),
    ).toBe("C:\\Users\\test\\session.jsonl");
    expect(
      getUsageSessionPath(
        meta({
          projectDir: null,
          sourcePath: "\\\\server\\share\\session.jsonl",
        }),
      ),
    ).toBe("\\\\server\\share\\session.jsonl");
    expect(
      getUsageSessionPath(
        meta({ projectDir: null, sourcePath: "sqlite:session-1" }),
      ),
    ).toBeUndefined();
  });
});

describe("SessionStatsTable", () => {
  it("expands model, provider, key remark and lifecycle details, and collapses from the keyboard", async () => {
    const user = userEvent.setup();
    renderTable([request({ apiKeyName: "work", status: "receiving" })]);
    const toggle = await screen.findByRole("button", { name: /Fix a bug/ });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("table", { hidden: true }),
    ).not.toBeInTheDocument();
    await user.click(toggle);
    const details = screen.getByRole("table", {
      name: "usage.sessions.requests",
    });
    expect(within(details).getByText("model-a")).toBeInTheDocument();
    expect(within(details).getByText("Provider A-work")).toBeInTheDocument();
    expect(
      within(details).getByText("usage.upstream.status.receiving"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("region", { name: "usage.sessions.requests" }),
    ).toHaveClass("h-[240px]", "overflow-auto", "overscroll-contain");
    await user.keyboard("{Enter}");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(
      screen.queryByRole("table", { hidden: true }),
    ).not.toBeInTheDocument();
  });

  it.each(["/Users/test/My Project", "C:\\Users\\test\\My Project"])(
    "opens %s without toggling the session",
    async (projectDir) => {
      api.list.mockResolvedValue([meta({ projectDir })]);
      const user = userEvent.setup();
      renderTable();
      const toggle = await screen.findByRole("button", { name: /Fix a bug/ });
      await user.click(
        screen.getByRole("button", { name: "usage.sessions.openFolder" }),
      );
      expect(api.revealPath).toHaveBeenCalledWith(projectDir);
      expect(toggle).toHaveAttribute("aria-expanded", "false");
    },
  );

  it("keeps the session expanded during live updates and removes it after the last request settles", async () => {
    const user = userEvent.setup();
    const view = renderTable();
    await user.click(await screen.findByRole("button", { name: /Fix a bug/ }));
    view.update([
      request({ status: "receiving", updatedAt: 1_800_000_001_000 }),
    ]);
    expect(screen.getByRole("button", { name: /Fix a bug/ })).toHaveAttribute(
      "aria-expanded",
      "true",
    );
    expect(screen.getByText("usage.upstream.status.receiving")).toBeVisible();
    view.update([request({ status: "success" })]);
    expect(screen.getByText("usage.sessions.empty")).toBeInTheDocument();
  });

  it("shows an unidentified session with its directory action disabled", async () => {
    renderTable([request({ sessionId: null })]);
    expect(
      screen.getByRole("button", { name: "usage.sessions.openFolder" }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /usage.sessions.unidentified/ }),
    ).toHaveAttribute("aria-expanded", "false");
  });

  it.each([false, new Error("Missing directory")])(
    "reports opening failures (%s)",
    async (result) => {
      if (result instanceof Error) api.revealPath.mockRejectedValue(result);
      else api.revealPath.mockResolvedValue(result);
      const user = userEvent.setup();
      renderTable();
      await screen.findByRole("button", { name: /Fix a bug/ });
      const folder = screen.getByRole("button", {
        name: "usage.sessions.openFolder",
      });
      await user.click(folder);
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith("usage.sessions.openFailed"),
      );
      expect(folder).toBeEnabled();
    },
  );

  it("refreshes transport activity and session locations together", async () => {
    const user = userEvent.setup();
    const view = renderTable();
    await screen.findByRole("button", { name: /Fix a bug/ });
    await user.click(
      screen.getByRole("button", { name: "usage.sessions.refresh" }),
    );
    expect(view.onReload).toHaveBeenCalledOnce();
    expect(api.list).toHaveBeenCalledTimes(2);
  });
});
