import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ModelIntelligenceTestStatus } from "@/components/providers/ModelIntelligenceTestStatus";
import type {
  ModelIntelligenceTestConfig,
  ModelIntelligenceTestResult,
} from "@/types";

const config: ModelIntelligenceTestConfig = {
  enabled: true,
  models: ["model-a", "model-b"],
  intervalHours: 1,
};
const result: ModelIntelligenceTestResult = {
  providerId: "provider",
  appType: "codex",
  testedAt: 1_700_000_000_000,
  dailyHistory: [{ testedAt: Date.now(), matched: 2, total: 3 }],
  models: [
    {
      keyId: "primary",
      keyName: "github",
      model: "model-a",
      success: true,
      status: "scored",
      responseTimeMs: 123,
      testedAt: 1_700_000_000_000,
      fingerprint: {
        decision: "scored",
        referenceBuiltAt: "2026-12-25",
        usedSamples: 3,
        candidates: [
          {
            model: "model-a",
            displayName: "Model A",
            score: 1,
            probability: 0.9,
          },
        ],
        samples: [
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
        ],
      },
    },
    {
      keyId: "second",
      keyName: "linuxdo",
      model: "model-a",
      success: false,
      status: "unscorable",
      responseTimeMs: 400,
      testedAt: 1_700_000_000_000,
      error: "有效样本不足",
    },
    {
      keyId: "second",
      keyName: "linuxdo",
      model: "model-b",
      success: true,
      status: "scored",
      responseTimeMs: 250,
      testedAt: 1_700_000_000_000,
      fingerprint: {
        decision: "scored",
        referenceBuiltAt: "2026-12-25",
        usedSamples: 3,
        candidates: [
          {
            model: "model-b",
            displayName: "Model B",
            score: 1,
            probability: 0.8,
          },
        ],
        samples: [
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
          { expectedCount: 300, parsedCount: 300, accepted: true, error: null },
        ],
      },
    },
  ],
};

describe("ModelIntelligenceTestStatus", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("shows one block per finished round, in order, using exact match fractions", () => {
    const now = new Date(2026, 11, 30, 12).getTime();
    vi.useFakeTimers();
    vi.setSystemTime(now);
    const dailyHistory = [
      { testedAt: now - 86400000, matched: 1, total: 1 },
      { testedAt: now - 5000, matched: 5, total: 5 },
      { testedAt: now - 4000, matched: 4, total: 5 },
      { testedAt: now - 3000, matched: 9, total: 10 },
      { testedAt: now - 2000, matched: 3, total: 4 },
      { testedAt: now - 1000, matched: 0, total: 2 },
      { testedAt: now, matched: 0, total: 0 },
    ];
    const props = {
      providerName: "Acme",
      config,
      result: { ...result, dailyHistory },
    };
    const { rerender } = render(<ModelIntelligenceTestStatus {...props} />);
    rerender(<ModelIntelligenceTestStatus {...props} />);
    const blocks = screen.getAllByRole("img");
    expect(blocks).toHaveLength(5);
    expect(blocks[0]).toHaveClass("bg-success");
    expect(blocks[1]).toHaveClass("bg-yellow-400");
    expect(blocks[1]).toHaveAccessibleName(/第 2 轮.*4\/5.*80%/);
    expect(blocks[2]).toHaveClass("bg-yellow-400");
    expect(blocks[3]).toHaveClass("bg-danger");
    expect(blocks[4]).toHaveClass("bg-danger");
    expect(screen.getByText("0%")).toBeInTheDocument();
  });

  it("resets at local midnight while mounted and starts over at round one", () => {
    vi.useFakeTimers();
    const testedAt = new Date(2026, 11, 31, 23, 59, 59).getTime();
    vi.setSystemTime(testedAt);
    const old = { testedAt, matched: 1, total: 1 };
    const props = { providerName: "Acme", config };
    const { rerender } = render(
      <ModelIntelligenceTestStatus
        {...props}
        result={{ ...result, dailyHistory: [old] }}
      />,
    );
    expect(screen.getByRole("img")).toHaveClass("bg-success");
    act(() => vi.advanceTimersByTime(1000));
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    expect(screen.getByText("待测试")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "查看模型测试结果" }),
    ).toBeInTheDocument();
    rerender(
      <ModelIntelligenceTestStatus
        {...props}
        result={{
          ...result,
          dailyHistory: [old, { testedAt: Date.now(), matched: 0, total: 1 }],
        }}
      />,
    );
    expect(screen.getByRole("img")).toHaveAccessibleName(/第 1 轮.*0\/1/);
  });

  it("summarizes results until opened and retains every key/model verdict and detail", () => {
    render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={result}
      />,
    );
    expect(screen.getByRole("img")).toHaveClass("bg-danger");
    expect(screen.getByText("66.7%")).toBeInTheDocument();
    expect(screen.queryByText("github")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "查看模型测试结果" }));
    expect(
      screen.getByRole("dialog", { name: "查看模型测试结果" }),
    ).toBeInTheDocument();
    expect(screen.getByText("github")).toBeInTheDocument();
    expect(screen.getAllByText("linuxdo")).toHaveLength(2);
    expect(screen.getAllByText("已排名")).toHaveLength(2);
    expect(screen.getAllByText("已排名")[0].parentElement).toHaveClass(
      "text-fg-1",
    );
    expect(screen.getAllByText("有效样本不足")[0].parentElement).toHaveClass(
      "text-danger-text",
    );
    expect(
      screen.getAllByText("有效样本不足")[0].getAttribute("title"),
    ).toContain("测试时间");
    expect(screen.getByText(/Model A/)).toBeInTheDocument();
    expect(screen.getByText(/Model B/)).toBeInTheDocument();
  });

  it("hides previous green verdicts and manual execution when disabled", () => {
    render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={{ ...config, enabled: false }}
        result={result}
        onTest={vi.fn()}
      />,
    );
    expect(screen.getByText("未启用")).toBeInTheDocument();
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "查看模型测试结果" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "立即测试" }),
    ).not.toBeInTheDocument();
  });

  it("prevents overlapping manual tests while still displaying completed rows", () => {
    const onTest = vi.fn();
    const { rerender } = render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={result}
        isTesting
        onTest={onTest}
      />,
    );
    expect(screen.getByText("测试中")).toBeInTheDocument();
    expect(screen.getByRole("img")).toHaveAccessibleName(/2\/3/);
    const run = screen.getByRole("button", { name: "立即测试" });
    expect(run).toBeDisabled();
    fireEvent.click(run);
    expect(onTest).not.toHaveBeenCalled();
    rerender(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={result}
        onTest={onTest}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "立即测试" }));
    expect(onTest).toHaveBeenCalledOnce();
  });

  it("keeps pending key/model rows neutral instead of reporting failure", () => {
    render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={{
          ...result,
          running: true,
          dailyHistory: [],
          models: [
            {
              model: "model-a",
              keyId: "primary",
              status: "running",
              success: false,
              testedAt: result.testedAt,
            },
          ],
        }}
      />,
    );
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
    expect(screen.queryByText("失败 1")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "查看模型测试结果" }));
    expect(screen.getAllByText("测试中")).toHaveLength(2);
    expect(screen.queryByText("失败")).not.toBeInTheDocument();
    expect(screen.getByText("主 Key").parentElement).toHaveClass("text-fg-3");
  });

  it("renders a passed result without a reported duration as success", () => {
    render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={{
          ...result,
          dailyHistory: [{ testedAt: Date.now(), matched: 1, total: 1 }],
          models: [{ ...result.models[0], responseTimeMs: undefined }],
        }}
      />,
    );
    expect(screen.getByText("100%")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "查看模型测试结果" }));
    expect(screen.getByText("已排名").parentElement).toHaveClass("text-fg-1");
    expect(screen.queryByText(/NaN/)).not.toBeInTheDocument();
  });
});
