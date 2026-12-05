import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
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
  models: [
    {
      keyId: "primary",
      keyName: "github",
      model: "model-a",
      success: true,
      status: "passed",
      responseTimeMs: 123,
      testedAt: 1_700_000_000_000,
      answer: "21",
    },
    {
      keyId: "second",
      keyName: "linuxdo",
      model: "model-a",
      success: false,
      status: "incorrect",
      responseTimeMs: 400,
      testedAt: 1_700_000_000_000,
      answer: "22",
      error: "Wrong answer",
    },
    {
      keyId: "second",
      keyName: "linuxdo",
      model: "model-b",
      success: true,
      status: "passed",
      responseTimeMs: 250,
      testedAt: 1_700_000_000_000,
      answer: "21",
    },
  ],
};

describe("ModelIntelligenceTestStatus", () => {
  it("summarizes results until opened and retains every key/model verdict and detail", () => {
    render(
      <ModelIntelligenceTestStatus
        providerName="Acme"
        config={config}
        result={result}
      />,
    );
    expect(screen.getByText("成功 2")).toHaveClass("text-success-text");
    expect(screen.getByText("失败 1")).toHaveClass("text-danger-text");
    expect(screen.queryByText("成功，123ms")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "查看模型测试结果" }));
    expect(
      screen.getByRole("dialog", { name: "查看模型测试结果" }),
    ).toBeInTheDocument();
    expect(screen.getByText("github")).toBeInTheDocument();
    expect(screen.getAllByText("linuxdo")).toHaveLength(2);
    expect(screen.getByText("成功，123ms").parentElement).toHaveClass(
      "text-success-text",
    );
    expect(screen.getByText("失败").parentElement).toHaveClass(
      "text-danger-text",
    );
    expect(screen.getByText("失败").parentElement?.title).toContain(
      "模型回答：22",
    );
    expect(screen.getByText("失败").parentElement?.title).toContain(
      "失败原因：Wrong answer",
    );
    expect(screen.getByText("失败").parentElement?.title).toContain(
      "Acme-linuxdo · model-a",
    );
    expect(screen.getByText("成功，250ms")).toBeInTheDocument();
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
    expect(screen.queryByText("成功，123ms")).not.toBeInTheDocument();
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
    expect(screen.getByText("成功 2")).toBeInTheDocument();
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
    expect(screen.getByText("待完成 1")).toHaveClass("text-fg-3");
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
          models: [{ ...result.models[0], responseTimeMs: undefined }],
        }}
      />,
    );
    expect(screen.getByText("成功 1")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "查看模型测试结果" }));
    expect(screen.getByText("成功").parentElement).toHaveClass(
      "text-success-text",
    );
    expect(screen.queryByText(/NaN/)).not.toBeInTheDocument();
  });
});
