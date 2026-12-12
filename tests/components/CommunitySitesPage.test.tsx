import {
  act,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { CommunitySitesPage } from "@/components/community/CommunitySitesPage";
import {
  COMMUNITY_SITES,
  type CommunitySiteCheck,
} from "@/lib/api/communitySites";
import { renderWithQueryClient } from "../utils/testQueryClient";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  openExternal: vi.fn(),
  toastError: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@/lib/api/settings", () => ({
  settingsApi: { openExternal: mocks.openExternal },
}));
vi.mock("@/lib/toast", () => ({ toast: { error: mocks.toastError } }));

const result = (
  siteId: string,
  overrides: Partial<CommunitySiteCheck> = {},
): CommunitySiteCheck => ({
  siteId,
  latencyMs: 123,
  httpStatus: 200,
  errorKind: null,
  checkedAt: 1_700_000_000_000,
  ...overrides,
});

const card = (name: string) => within(screen.getByRole("article", { name }));
const waitForChecks = () =>
  waitFor(() =>
    expect(
      screen.getByRole("button", { name: "communitySites.checkAll" }),
    ).toBeEnabled(),
  );

describe("community sites", () => {
  beforeEach(() => {
    mocks.invoke
      .mockReset()
      .mockImplementation((_command, { siteId }) =>
        Promise.resolve(result(siteId)),
      );
    mocks.openExternal.mockReset().mockResolvedValue(undefined);
    mocks.toastError.mockReset();
  });

  it("displays all supplied sites and starts local checks with fixed site IDs", async () => {
    renderWithQueryClient(<CommunitySitesPage />);
    await waitForChecks();

    expect(screen.getAllByRole("article")).toHaveLength(9);
    expect(mocks.invoke).toHaveBeenCalledTimes(9);
    for (const site of COMMUNITY_SITES) {
      const content = card(site.name);
      expect(content.getByRole("link")).toHaveAttribute("href", site.url);
      expect(
        content.getByText(`communitySites.requirements.${site.requirement}`),
      ).toBeInTheDocument();
      expect(content.getByRole("status")).toHaveTextContent(
        "communitySites.states.available",
      );
      expect(content.getByText("123 ms")).toBeInTheDocument();
      expect(mocks.invoke).toHaveBeenCalledWith("check_community_site", {
        siteId: site.id,
      });
    }
    expect(card("千刀").getByRole("link")).toHaveAttribute(
      "href",
      "https://api666.zzzcoding.org",
    );
    expect(card("freeGG").getByRole("link")).toHaveAttribute(
      "href",
      "https://freegg.app/sign-up?aff=cqr7",
    );
    expect(card("大肥鱼").getByRole("link")).toHaveAttribute(
      "href",
      "https://apikey.casa/dashboard",
    );
    expect(
      card("大肥鱼").getByText(
        "communitySites.requirements.telegramRedemption",
      ),
    ).toBeInTheDocument();
  });

  it("distinguishes restricted responses, server errors, timeouts and command failures", async () => {
    const responses: Record<string, Partial<CommunitySiteCheck>> = {
      anyrouter: { httpStatus: 403 },
      xingchi: { httpStatus: 429 },
      tokenfuture: { httpStatus: 503 },
      qiandao: { httpStatus: 404 },
      cfai: { httpStatus: null, latencyMs: null, errorKind: "timeout" },
    };
    mocks.invoke.mockImplementation((_command, { siteId }) =>
      siteId === "freegg"
        ? Promise.reject(new Error("command unavailable"))
        : Promise.resolve(result(siteId, responses[siteId])),
    );
    renderWithQueryClient(<CommunitySitesPage />);
    await waitForChecks();

    for (const [name, state] of [
      ["anyrouter", "restricted"],
      ["星驰", "restricted"],
      ["tokenfuture", "serverError"],
      ["千刀", "httpError"],
      ["cfAI", "unreachable"],
      ["freeGG", "checkFailed"],
      ["openminds", "available"],
    ]) {
      expect(card(name).getByRole("status")).toHaveTextContent(
        `communitySites.states.${state}`,
      );
    }
    expect(card("anyrouter").getByText("HTTP 403")).toBeInTheDocument();
    expect(
      card("cfAI").getByText("communitySites.errors.timeout"),
    ).toBeInTheDocument();
    expect(card("cfAI").queryByText("123 ms")).not.toBeInTheDocument();
  });

  it("rechecks one site or all sites and disables duplicate checks while pending", async () => {
    renderWithQueryClient(<CommunitySitesPage />);
    await waitForChecks();
    mocks.invoke.mockClear();
    let finish!: (value: CommunitySiteCheck) => void;
    mocks.invoke.mockImplementationOnce(
      () => new Promise<CommunitySiteCheck>((resolve) => (finish = resolve)),
    );
    const recheck = card("anyrouter").getByRole("button");
    fireEvent.click(recheck);
    await waitFor(() => expect(recheck).toBeDisabled());
    expect(
      screen.getByRole("button", { name: "communitySites.checking" }),
    ).toBeDisabled();
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
    expect(mocks.invoke).toHaveBeenCalledWith("check_community_site", {
      siteId: "anyrouter",
    });

    await act(async () => finish(result("anyrouter", { latencyMs: 456 })));
    expect(await card("anyrouter").findByText("456 ms")).toBeInTheDocument();
    await waitForChecks();
    mocks.invoke.mockClear();
    fireEvent.click(
      screen.getByRole("button", { name: "communitySites.checkAll" }),
    );
    await waitForChecks();
    expect(mocks.invoke).toHaveBeenCalledTimes(9);
  });

  it("replaces a failed result after retry and opens the exact registration link", async () => {
    mocks.invoke.mockRejectedValueOnce(new Error("command unavailable"));
    renderWithQueryClient(<CommunitySitesPage />);
    await waitForChecks();
    expect(card("anyrouter").getByRole("status")).toHaveTextContent(
      "checkFailed",
    );
    fireEvent.click(card("anyrouter").getByRole("button"));
    await waitFor(() =>
      expect(card("anyrouter").getByRole("status")).toHaveTextContent(
        "available",
      ),
    );

    fireEvent.click(card("anyrouter").getByRole("link"));
    expect(mocks.openExternal).toHaveBeenCalledWith(
      "https://anyrouter.top/sign-up?aff=nhkq",
    );
    mocks.openExternal.mockRejectedValueOnce(new Error("opener unavailable"));
    fireEvent.click(card("星驰").getByRole("link"));
    await waitFor(() =>
      expect(mocks.toastError).toHaveBeenCalledWith(
        "communitySites.openFailed",
      ),
    );
  });
});
