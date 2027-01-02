import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import type { Settings } from "@/types";
import type { ProxyStackSubagentModel } from "@/types/proxy";
import {
  StackSettingsSheet,
  parseCompactThreshold,
  formatCompactThreshold,
} from "@/components/providers/mode/StackSettingsSheet";
import { server } from "../msw/server";
import { getSettings, setSettings } from "../msw/state";
import { createTestQueryClient } from "../utils/testQueryClient";

const TAURI_ENDPOINT = "http://tauri.local";

const MODELS: ProxyStackSubagentModel[] = [
  {
    id: "gpt-official",
    providerId: "official",
    displayName: "GPT Official（OpenAI Official）",
    efforts: ["low", "high"],
    defaultEffort: "high",
  },
  {
    id: "ccs-deepseek/deepseek-v4-flash",
    providerId: "deepseek",
    displayName: "DeepSeek V4 Flash（DeepSeek）",
    efforts: ["low", "high"],
    defaultEffort: "high",
  },
  {
    id: "ccs-kimi/kimi-k3",
    providerId: "kimi",
    displayName: "Kimi K3（Kimi）",
    efforts: ["medium"],
  },
];

const MODEL = "mode.stackSettings.subagentModel";
const EFFORT = "mode.stackSettings.subagentEffort";
const CLASSIC = "settings.codexStackClassicSubagents";
const AUTO_REVIEW = "mode.stackSettings.autoReviewModel";
const COMPACT = "mode.stackSettings.compactModel";
const THRESHOLD = "mode.stackSettings.compactThreshold";
const COMPACT_MODELS = [
  {
    id: "relay-mini",
    displayName: "Mini（Relay）",
    providerId: "relay",
    efforts: [],
  },
  ...MODELS.slice(1),
];

// 真实的 save_settings 整份反序列化：前端不带的键（undefined）就是没设。MSW 默认是合并
// 写入，这里按真实语义把两个子代理键整体替换，并记下每次保存的请求体。
let saved: Settings[] = [];

function renderSheet(
  settings: Partial<Settings> = {},
  { routeOfficial = false }: { routeOfficial?: boolean } = {},
) {
  setSettings(settings);
  saved = [];
  server.use(
    http.post(`${TAURI_ENDPOINT}/save_settings`, async ({ request }) => {
      const { settings: next } = (await request.json()) as {
        settings: Settings;
      };
      saved.push(next);
      setSettings({
        ...next,
        codexStackSubagentModel: next.codexStackSubagentModel,
        codexStackSubagentReasoningEffort:
          next.codexStackSubagentReasoningEffort,
        codexStackAutoReviewModel: next.codexStackAutoReviewModel,
        codexStackCompactModel: next.codexStackCompactModel,
        codexImageRoute: next.codexImageRoute,
        codexCompactTarget: next.codexCompactTarget,
        codexStackCompactThreshold: next.codexStackCompactThreshold,
      });
      return HttpResponse.json(true);
    }),
  );
  return render(
    <QueryClientProvider client={createTestQueryClient()}>
      <StackSettingsSheet
        open
        onOpenChange={vi.fn()}
        models={MODELS}
        providers={[
          {
            id: "relay",
            name: "Artwork",
            category: "third_party",
            settingsConfig: { config: 'model = "small"\n' },
          },
        ]}
        compactModels={COMPACT_MODELS}
        routeOfficial={routeOfficial}
      />
    </QueryClientProvider>,
  );
}

describe("StackSettingsSheet", () => {
  it("enables tool image previews by default and toggles them independently of summary routing", async () => {
    const user = userEvent.setup();
    const target = { providerId: "relay", model: "brief" };
    renderSheet({ codexCompactTarget: target });
    const toggle = await screen.findByRole("switch", {
      name: "codexTasks.compressToolImages",
    });
    expect(toggle).toBeChecked();
    await user.click(toggle);
    await waitFor(() => expect(toggle).not.toBeChecked());
    expect(saved.at(-1)).toMatchObject({
      codexCompressToolImages: false,
      codexCompactTarget: target,
    });
    await waitFor(() => expect(toggle).toBeEnabled());
    await user.click(toggle);
    await waitFor(() => expect(toggle).toBeChecked());
    expect(saved.at(-1)?.codexCompressToolImages).toBe(true);
  });

  it("sets and clears independent image and summary routes without changing the stack defaults", async () => {
    const user = userEvent.setup();
    renderSheet({ codexStackCompactModel: "relay-mini" });
    const select = async (name: string, option: string) => {
      await user.click(await screen.findByRole("combobox", { name }));
      await user.click(await screen.findByRole("option", { name: option }));
    };
    const save = async () => {
      const button = screen.getByRole("button", { name: "common.save" });
      await user.click(button);
      await waitFor(() => expect(button).not.toBeInTheDocument());
    };
    expect(
      screen.queryByText("codexTasks.imageToolHint"),
    ).not.toBeInTheDocument();
    await select("codexTasks.imageProvider", "Artwork");
    expect(screen.getByText("codexTasks.imageToolHint")).toBeInTheDocument();
    await user.type(
      screen.getByLabelText("codexTasks.imageModel"),
      "vendor/paint",
    );
    const timeout = screen.getByLabelText("codexTasks.timeout");
    await user.clear(timeout);
    expect(screen.getByRole("button", { name: "common.save" })).toBeDisabled();
    await user.type(timeout, "120");
    await select("codexTasks.size", "1536 × 1024");
    await save();
    expect(saved.at(-1)?.codexImageRoute).toEqual({
      providerId: "relay",
      model: "vendor/paint",
      size: "1536x1024",
      timeoutSeconds: 120,
      fallbackToDefault: false,
    });
    await select("codexTasks.compactProvider", "Artwork");
    expect(screen.getByRole("button", { name: "common.save" })).toBeDisabled();
    await user.type(
      screen.getByLabelText("codexTasks.summaryModel"),
      " brief ",
    );
    await save();
    expect(saved.at(-1)?.codexCompactTarget).toEqual({
      providerId: "relay",
      model: "brief",
    });
    expect(saved.at(-1)?.codexImageRoute?.model).toBe("vendor/paint");
    expect(
      screen.queryByRole("combobox", { name: COMPACT }),
    ).not.toBeInTheDocument();
    await select("codexTasks.imageProvider", "codexTasks.session");
    expect(
      screen.queryByText("codexTasks.imageToolHint"),
    ).not.toBeInTheDocument();
    await save();
    expect(saved.at(-1)?.codexImageRoute).not.toHaveProperty("providerId");
    await select("codexTasks.imageProvider", "codexTasks.defaultImage");
    await save();
    expect(saved.at(-1)).not.toHaveProperty("codexImageRoute");
    await select("codexTasks.compactProvider", "codexTasks.defaultCompact");
    await save();
    expect(saved.at(-1)).not.toHaveProperty("codexCompactTarget");
    expect(saved.at(-1)?.codexStackCompactModel).toBe("relay-mini");
    expect(screen.getByRole("combobox", { name: COMPACT })).toBeInTheDocument();
  });

  it("saves an official sub-agent and effort without adding it to reviewers", async () => {
    const user = userEvent.setup();
    renderSheet({}, { routeOfficial: true });
    await user.click(await screen.findByRole("combobox", { name: MODEL }));
    await user.click(
      await screen.findByRole("option", {
        name: "GPT Official（OpenAI Official）",
      }),
    );
    await waitFor(() =>
      expect(saved.at(-1)?.codexStackSubagentModel).toBe("gpt-official"),
    );
    await user.click(screen.getByRole("combobox", { name: EFFORT }));
    await user.click(await screen.findByRole("option", { name: "high" }));
    await waitFor(() =>
      expect(saved.at(-1)?.codexStackSubagentReasoningEffort).toBe("high"),
    );
    await user.click(screen.getByRole("combobox", { name: AUTO_REVIEW }));
    expect(
      screen.queryByRole("option", { name: "GPT Official（OpenAI Official）" }),
    ).not.toBeInTheDocument();
  });

  it("treats the classic tools as on when the setting was never saved", async () => {
    renderSheet();
    expect(await screen.findByRole("switch", { name: CLASSIC })).toBeChecked();
  });

  it("saves the picked sub-agent model and warns while classic tools are off", async () => {
    const user = userEvent.setup();
    renderSheet({ codexStackClassicTools: false });

    const model = await screen.findByRole("combobox", { name: MODEL });
    expect(model).toHaveTextContent("mode.stackSettings.followMain");
    // 跟随主模型时没有强度可选
    expect(screen.getByRole("combobox", { name: EFFORT })).toBeDisabled();

    await user.click(model);
    await user.click(
      await screen.findByRole("option", {
        name: "DeepSeek V4 Flash（DeepSeek）",
      }),
    );

    await waitFor(() =>
      expect(getSettings().codexStackSubagentModel).toBe(
        "ccs-deepseek/deepseek-v4-flash",
      ),
    );
    expect(getSettings().codexStackSubagentReasoningEffort).toBeUndefined();
    expect(
      await screen.findByTestId("stack-subagent-classic-off"),
    ).toBeInTheDocument();
  });

  it("offers only the picked model's efforts and drops one the next model lacks", async () => {
    const user = userEvent.setup();
    renderSheet({
      codexStackSubagentModel: "ccs-deepseek/deepseek-v4-flash",
      codexStackClassicTools: true,
    });

    const effort = await screen.findByRole("combobox", { name: EFFORT });
    await waitFor(() => expect(effort).not.toBeDisabled());
    expect(
      screen.queryByTestId("stack-subagent-classic-off"),
    ).not.toBeInTheDocument();
    await user.click(effort);
    const options = await screen.findAllByRole("option");
    expect(options.map((option) => option.textContent)).toEqual([
      "mode.stackSettings.effortModelDefaultNamed",
      "low",
      "high",
    ]);
    await user.click(screen.getByRole("option", { name: "low" }));
    await waitFor(() =>
      expect(getSettings().codexStackSubagentReasoningEffort).toBe("low"),
    );

    // Kimi 没有 low：换过去时清掉强度
    await user.click(screen.getByRole("combobox", { name: MODEL }));
    await user.click(
      await screen.findByRole("option", { name: "Kimi K3（Kimi）" }),
    );
    await waitFor(() =>
      expect(getSettings().codexStackSubagentModel).toBe("ccs-kimi/kimi-k3"),
    );
    expect(getSettings().codexStackSubagentReasoningEffort).toBeUndefined();
  });

  it("explains a saved model that is no longer aggregated", async () => {
    renderSheet({ codexStackSubagentModel: "ccs-gone/old-model" });

    expect(
      await screen.findByTestId("stack-subagent-unavailable"),
    ).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: MODEL })).toHaveTextContent(
      "mode.stackSettings.unavailableOption",
    );
  });

  it("goes back to following the main model", async () => {
    const user = userEvent.setup();
    renderSheet({
      codexStackSubagentModel: "ccs-kimi/kimi-k3",
      codexStackSubagentReasoningEffort: "medium",
    });

    const model = await screen.findByRole("combobox", { name: MODEL });
    await waitFor(() => expect(model).toHaveTextContent("Kimi K3（Kimi）"));
    await user.click(model);
    await user.click(
      await screen.findByRole("option", {
        name: "mode.stackSettings.followMain",
      }),
    );

    await waitFor(() =>
      expect(getSettings().codexStackSubagentModel).toBeUndefined(),
    );
    expect(getSettings().codexStackSubagentReasoningEffort).toBeUndefined();
    // 两个键都不带：后端按缺省（不设）处理
    const last = saved.at(-1)!;
    expect("codexStackSubagentModel" in last).toBe(false);
    expect("codexStackSubagentReasoningEffort" in last).toBe(false);
  });

  it("moves the classic sub-agent toggle here and warns when config.toml forces v2", async () => {
    const user = userEvent.setup();
    server.use(
      http.post(`${TAURI_ENDPOINT}/codex_forces_multi_agent_v2`, () =>
        HttpResponse.json(true),
      ),
    );
    renderSheet({ codexStackClassicTools: false });

    const toggle = await screen.findByRole("switch", { name: CLASSIC });
    // 设置读回来之前按默认（开）显示
    await waitFor(() =>
      expect(toggle).toHaveAttribute("aria-checked", "false"),
    );
    // 关着时不提示
    expect(
      screen.queryByText("settings.codexStackClassicSubagentsForcedV2"),
    ).not.toBeInTheDocument();

    await user.click(toggle);
    await waitFor(() =>
      expect(getSettings().codexStackClassicTools).toBe(true),
    );
    expect(
      await screen.findByText("settings.codexStackClassicSubagentsForcedV2"),
    ).toBeInTheDocument();
  });
  it("labels the default reviewer by the default provider", async () => {
    const { unmount } = renderSheet({}, { routeOfficial: true });
    expect(
      await screen.findByRole("combobox", { name: AUTO_REVIEW }),
    ).toHaveTextContent("mode.stackSettings.autoReviewDefaultOfficial");
    unmount();

    renderSheet();
    expect(
      await screen.findByRole("combobox", { name: AUTO_REVIEW }),
    ).toHaveTextContent("mode.stackSettings.autoReviewDefaultMain");
  });

  it("saves the picked Auto Review model and goes back to the default", async () => {
    const user = userEvent.setup();
    renderSheet({ codexStackSubagentModel: "ccs-kimi/kimi-k3" });

    const reviewer = await screen.findByRole("combobox", {
      name: AUTO_REVIEW,
    });
    await user.click(reviewer);
    await user.click(
      await screen.findByRole("option", {
        name: "DeepSeek V4 Flash（DeepSeek）",
      }),
    );
    await waitFor(() =>
      expect(getSettings().codexStackAutoReviewModel).toBe(
        "ccs-deepseek/deepseek-v4-flash",
      ),
    );
    // 子代理设置原样带着
    expect(getSettings().codexStackSubagentModel).toBe("ccs-kimi/kimi-k3");

    await user.click(screen.getByRole("combobox", { name: AUTO_REVIEW }));
    await user.click(
      await screen.findByRole("option", {
        name: "mode.stackSettings.autoReviewDefaultMain",
      }),
    );
    await waitFor(() =>
      expect(getSettings().codexStackAutoReviewModel).toBeUndefined(),
    );
    expect("codexStackAutoReviewModel" in saved.at(-1)!).toBe(false);
  });

  it("lets Auto Review follow the main model's provider", async () => {
    const user = userEvent.setup();
    renderSheet({}, { routeOfficial: true });

    await user.click(
      await screen.findByRole("combobox", { name: AUTO_REVIEW }),
    );
    await user.click(
      await screen.findByRole("option", {
        name: "mode.stackSettings.autoReviewFollowProvider",
      }),
    );

    await waitFor(() =>
      expect(saved.at(-1)?.codexStackAutoReviewModel).toBe(
        "follow-main-provider",
      ),
    );
    expect(
      await screen.findByText(
        "mode.stackSettings.autoReviewFollowProviderNote",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByTestId("stack-auto-review-unavailable"),
    ).not.toBeInTheDocument();
  });

  it("explains a saved Auto Review model that is no longer aggregated", async () => {
    renderSheet({ codexStackAutoReviewModel: "ccs-gone/old-model" });

    expect(
      await screen.findByTestId("stack-auto-review-unavailable"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("combobox", { name: AUTO_REVIEW }),
    ).toHaveTextContent("mode.stackSettings.unavailableOption");
    expect(
      screen.queryByTestId("stack-subagent-unavailable"),
    ).not.toBeInTheDocument();
  });
});

describe("StackSettingsSheet compaction", () => {
  it("offers native third-party and member models and clears back to the session", async () => {
    const user = userEvent.setup();
    renderSheet();
    const model = await screen.findByRole("combobox", { name: COMPACT });
    await user.click(model);
    expect(
      await screen.findByRole("option", { name: "Kimi K3（Kimi）" }),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("option", { name: "Mini（Relay）" }));
    await waitFor(() =>
      expect(saved.at(-1)?.codexStackCompactModel).toBe("relay-mini"),
    );
    await waitFor(() => expect(model).toBeEnabled());
    await user.click(model);
    await user.click(
      await screen.findByRole("option", { name: "Kimi K3（Kimi）" }),
    );
    await waitFor(() =>
      expect(getSettings().codexStackCompactModel).toBe("ccs-kimi/kimi-k3"),
    );
    await waitFor(() => expect(model).toBeEnabled());
    await user.click(model);
    await user.click(
      await screen.findByRole("option", {
        name: "mode.stackSettings.compactModelFollowCurrent",
      }),
    );
    await waitFor(() => expect(saved).toHaveLength(3));
    expect(saved.at(-1)).not.toHaveProperty("codexStackCompactModel");
  });

  it("keeps an unavailable selection and warns about a manual limit", async () => {
    server.use(
      http.post("http://tauri.local/codex_has_top_level_compact_limit", () =>
        HttpResponse.json(true),
      ),
    );
    renderSheet({
      codexStackCompactModel: "ccs-gone/removed",
      codexStackCompactThreshold: 500000,
    });
    expect(
      await screen.findByTestId("stack-compact-model-unavailable"),
    ).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: COMPACT })).toHaveTextContent(
      "mode.stackSettings.unavailableOption",
    );
    expect(
      await screen.findByTestId("stack-compact-threshold-override"),
    ).toBeInTheDocument();
    expect(saved).toHaveLength(0);
  });

  it.each([
    ["500k", 500000],
    ["500K", 500000],
    ["1m", 1000000],
    [" 0.5M ", 500000],
    ["500000", 500000],
    ["10K", 10000],
    ["10.001K", 10001],
    ["", undefined],
    ["abc", null],
    ["500", null],
    ["0", null],
    ["500000.5", null],
    ["9007199254740992", null],
  ] as const)("parses %s safely", (text, expected) => {
    expect(parseCompactThreshold(text)).toBe(expected);
    if (expected !== null)
      expect(parseCompactThreshold(formatCompactThreshold(expected))).toBe(
        expected,
      );
  });

  it.each([
    ["500k", 500000, "{Enter}"],
    ["1m", 1000000, "{Tab}"],
    ["500000", 500000, "{Tab}"],
  ] as const)("saves %s on %s", async (raw, expected, key) => {
    const user = userEvent.setup();
    renderSheet();
    const input = await screen.findByRole("textbox", { name: THRESHOLD });
    await user.type(input, raw + key);
    await waitFor(() =>
      expect(getSettings().codexStackCompactThreshold).toBe(expected),
    );
    expect(saved).toHaveLength(1);
  });

  it("restores invalid edits, cancels with Escape, and skips unchanged saves", async () => {
    const user = userEvent.setup();
    renderSheet({ codexStackCompactThreshold: 200000 });
    const input = await screen.findByDisplayValue("200K");
    for (const bad of ["abc", "500"]) {
      await user.clear(input);
      await user.type(input, bad + "{Enter}");
      expect(screen.getByRole("alert")).toHaveTextContent(
        "mode.stackSettings.compactThresholdInvalid",
      );
      expect(input).toHaveValue("200K");
    }
    await user.clear(input);
    await user.type(input, "500k{Escape}");
    expect(input).toHaveValue("200K");
    await user.clear(input);
    await user.type(input, "200000{Enter}");
    expect(saved).toHaveLength(0);
    await user.clear(input);
    await user.tab();
    await waitFor(() => expect(saved).toHaveLength(1));
    expect(saved[0]).not.toHaveProperty("codexStackCompactThreshold");
  });

  it("selects presets directly even with a pending edit, highlights the value and restores defaults", async () => {
    const user = userEvent.setup();
    renderSheet();
    const input = await screen.findByRole("textbox", { name: THRESHOLD });
    const preset = screen.getByRole("button", { name: "500K" });
    await user.type(input, "128k");
    await user.click(preset);
    await waitFor(() => expect(preset).toHaveAttribute("aria-pressed", "true"));
    expect(saved.map((s) => s.codexStackCompactThreshold)).toEqual([500000]);
    await waitFor(() => expect(preset).toBeEnabled());
    await user.click(
      screen.getByRole("button", {
        name: "mode.stackSettings.compactThresholdDefault",
      }),
    );
    await waitFor(() => expect(saved).toHaveLength(2));
    expect(saved.at(-1)).not.toHaveProperty("codexStackCompactThreshold");
    await waitFor(() => expect(input).toHaveValue(""));
  });
});
