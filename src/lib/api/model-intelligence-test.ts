import { invoke } from "@tauri-apps/api/core";
import type { AppId } from "./types";
import type { ModelIntelligenceTestResult } from "@/types";

export function getModelIntelligenceResults(
  appType: AppId,
): Promise<Record<string, ModelIntelligenceTestResult>> {
  return invoke("get_model_intelligence_results", { appType });
}

/** Uses the saved provider configuration, including its explicit opt-in. */
export function testProviderModelIntelligence(
  appType: AppId,
  providerId: string,
): Promise<ModelIntelligenceTestResult> {
  return invoke("test_provider_model_intelligence", { appType, providerId });
}

export interface ModelIntelligenceUpdatedEvent {
  appType: AppId;
  providerId: string;
  result: ModelIntelligenceTestResult;
}
