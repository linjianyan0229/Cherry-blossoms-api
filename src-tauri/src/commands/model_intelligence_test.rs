use std::collections::HashMap;
use tauri::State;

use crate::app_config::AppType;
use crate::services::model_intelligence_test::ModelIntelligenceTestResult;
use crate::store::AppState;

fn require_codex(app_type: &str) -> Result<(), String> {
    if app_type.parse::<AppType>().map_err(|e| e.to_string())? != AppType::Codex {
        return Err("模型智商测试仅支持 Codex 供应商".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn get_model_intelligence_results(
    state: State<'_, AppState>,
    app_type: String,
) -> Result<HashMap<String, ModelIntelligenceTestResult>, String> {
    require_codex(&app_type)?;
    let service = state.model_intelligence_test.clone();
    tauri::async_runtime::spawn_blocking(move || service.get_results())
        .await
        .map_err(|_| "读取模型智商测试结果失败".to_string())?
}

#[tauri::command]
pub async fn test_provider_model_intelligence(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    app_type: String,
    provider_id: String,
) -> Result<ModelIntelligenceTestResult, String> {
    require_codex(&app_type)?;
    state
        .model_intelligence_test
        .start_test(provider_id, Some(app_handle), false)
        .await
}
