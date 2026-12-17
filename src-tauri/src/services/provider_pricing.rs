//! Provider prices live in provider metadata, independently of the public catalog/file.
//! Update only this metadata field, under the database lock, preserving all other settings.

use super::model_pricing::{normalize_pricing, ModelPricingInfo};
use crate::database::{lock_conn, Database};
use crate::error::AppError;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPricing {
    pub app_type: String,
    pub provider_id: String,
    pub provider_name: String,
    pub models: Vec<ModelPricingInfo>,
}

fn read_meta(raw: &str) -> Result<Value, AppError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|e| AppError::Config(format!("Invalid provider metadata: {e}")))?;
    if !value.is_object() {
        return Err(AppError::Config(
            "Provider metadata must be an object".into(),
        ));
    }
    Ok(value)
}

fn entries(meta: &Value) -> Result<Vec<ModelPricingInfo>, AppError> {
    meta.get("modelPricing")
        .map(|value| {
            serde_json::from_value(value.clone())
                .map_err(|e| AppError::Config(format!("Invalid provider pricing: {e}")))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

pub fn list(db: &Database) -> Result<Vec<ProviderPricing>, AppError> {
    let conn = lock_conn!(db.conn);
    let mut stmt = conn.prepare(
        "SELECT app_type, id, name, COALESCE(meta, '{}') FROM providers ORDER BY app_type, sort_index, name, id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (app_type, provider_id, provider_name, meta) = row?;
        Ok(ProviderPricing {
            app_type,
            provider_id,
            provider_name,
            models: entries(&read_meta(&meta)?)?,
        })
    })
    .collect()
}

pub(crate) fn load_on_conn(
    conn: &Connection,
    app_type: &str,
    provider_id: &str,
) -> Result<Vec<ModelPricingInfo>, AppError> {
    let meta: Option<String> = conn
        .query_row(
            "SELECT COALESCE(meta, '{}') FROM providers WHERE app_type = ?1 AND id = ?2",
            params![app_type, provider_id],
            |row| row.get(0),
        )
        .optional()?;
    match meta {
        Some(meta) => entries(&read_meta(&meta)?),
        None => Ok(Vec::new()),
    }
}

pub fn update(
    db: &Database,
    app_type: &str,
    provider_id: &str,
    entry: ModelPricingInfo,
) -> Result<(), AppError> {
    let entry = normalize_pricing(entry)?;
    mutate(db, app_type, provider_id, |models| {
        models.retain(|row| !row.model_id.eq_ignore_ascii_case(&entry.model_id));
        models.push(entry);
    })
}

pub fn delete(
    db: &Database,
    app_type: &str,
    provider_id: &str,
    model_id: &str,
) -> Result<(), AppError> {
    mutate(db, app_type, provider_id, |models| {
        models.retain(|row| !row.model_id.eq_ignore_ascii_case(model_id.trim()));
    })
}

fn mutate(
    db: &Database,
    app_type: &str,
    provider_id: &str,
    change: impl FnOnce(&mut Vec<ModelPricingInfo>),
) -> Result<(), AppError> {
    let conn = lock_conn!(db.conn);
    let tx = conn.unchecked_transaction()?;
    let raw: String = tx
        .query_row(
            "SELECT COALESCE(meta, '{}') FROM providers WHERE app_type = ?1 AND id = ?2",
            params![app_type, provider_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| AppError::InvalidInput("Provider no longer exists".into()))?;
    let mut meta = read_meta(&raw)?;
    let mut models = entries(&meta)?;
    change(&mut models);
    models.sort_by(|a, b| a.model_id.cmp(&b.model_id));
    if models.is_empty() {
        meta.as_object_mut()
            .expect("validated object")
            .remove("modelPricing");
    } else {
        meta["modelPricing"] =
            serde_json::to_value(models).map_err(|e| AppError::Config(e.to_string()))?;
    }
    tx.execute(
        "UPDATE providers SET meta = ?1 WHERE app_type = ?2 AND id = ?3",
        params![meta.to_string(), app_type, provider_id],
    )?;
    tx.commit()?;
    // Existing nonzero costs remain historical snapshots. Only this provider
    // can gain newly calculable costs; another provider must never borrow its price.
    if let Err(error) =
        Database::backfill_missing_usage_costs_for_provider_on_conn(&conn, app_type, provider_id)
    {
        log::warn!("Provider pricing saved, but missing usage cost backfill failed: {error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_config::AppType;
    use crate::proxy::usage::{logger::UsageLogger, parser::TokenUsage};
    use crate::services::model_pricing::{self, model_pricing_file_path};
    use rust_decimal::Decimal;

    fn fixture() -> Database {
        let db = Database::memory().unwrap();
        db.conn
            .lock()
            .unwrap()
            .execute_batch(
                r#"
            INSERT INTO providers (id, app_type, name, settings_config, meta) VALUES
              ('a', 'claude', 'A', '{}', '{"billingMultiplier":"0.5","testUnknown":{"keep":true}}'),
              ('b', 'claude', 'B', '{}', '{}'),
              ('a', 'codex', 'Other app A', '{}', '{}');
        "#,
            )
            .unwrap();
        db
    }

    fn price(model: &str, input: &str) -> ModelPricingInfo {
        ModelPricingInfo {
            model_id: model.into(),
            display_name: model.into(),
            input_cost_per_million: input.into(),
            output_cost_per_million: "0".into(),
            cache_read_cost_per_million: "0".into(),
            cache_creation_cost_per_million: "0".into(),
        }
    }

    fn input(db: &Database, app: &str, provider: &str, model: &str) -> Decimal {
        db.cached_provider_model_pricing(app, provider, model)
            .unwrap()
            .unwrap()
            .input_cost_per_million
    }

    #[test]
    #[serial_test::serial]
    fn provider_pricing_survives_public_sync_and_provider_roundtrip() {
        let _home = crate::test_support::TestHome::new();
        let db = fixture();
        model_pricing::update_model_pricing(&db, price("private-test", "10")).unwrap();
        let file_before = std::fs::read(model_pricing_file_path()).unwrap();
        // Warm both public and scoped caches before adding an override.
        assert_eq!(input(&db, "claude", "a", "private-test"), Decimal::TEN);
        update(&db, "claude", "a", price("private-test", "2")).unwrap();
        assert_eq!(
            std::fs::read(model_pricing_file_path()).unwrap(),
            file_before
        );
        assert_eq!(input(&db, "claude", "a", "private-test"), Decimal::from(2));
        assert_eq!(input(&db, "claude", "b", "private-test"), Decimal::TEN);
        assert_eq!(input(&db, "codex", "a", "private-test"), Decimal::TEN);
        assert_eq!(
            db.cached_provider_model_pricing("claude", "cached", "private-test")
                .unwrap()
                .unwrap()
                .input_cost_per_million,
            Decimal::TEN
        );
        let meta: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT meta FROM providers WHERE id='a' AND app_type='claude'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(read_meta(&meta).unwrap()["testUnknown"]["keep"], true);
        let mut provider = db
            .get_provider_by_id("a", &AppType::Claude)
            .unwrap()
            .unwrap();
        provider.name = "Renamed".into();
        db.save_provider(&AppType::Claude, &provider).unwrap();
        assert_eq!(
            list(&db)
                .unwrap()
                .iter()
                .find(|p| p.app_type == "claude" && p.provider_id == "a")
                .unwrap()
                .models,
            vec![price("private-test", "2")]
        );

        model_pricing::record_models_dev_sync_result(
            &db,
            model_pricing::ModelCatalogSource::ModelsDev,
            true,
            model_pricing::ModelsDevSyncResult::Success {
                synced_at: 0,
                entries: vec![price("private-test", "20")],
            },
        )
        .unwrap();
        model_pricing::sync_local_model_pricing(&db).unwrap();
        db.ensure_model_pricing_seeded().unwrap();
        assert_eq!(input(&db, "claude", "a", "private-test"), Decimal::from(2));
        assert_eq!(input(&db, "claude", "b", "private-test"), Decimal::from(20));
        assert_eq!(input(&db, "codex", "a", "private-test"), Decimal::from(20));
        delete(&db, "claude", "a", "private-test").unwrap();
        assert_eq!(input(&db, "claude", "a", "private-test"), Decimal::from(20));
    }

    #[test]
    fn provider_pricing_validates_and_never_recreates_deleted_provider() {
        let db = fixture();
        for invalid in ["-1", "NaN", "Infinity", "", "1e999"] {
            assert!(update(&db, "claude", "a", price("model", invalid)).is_err());
        }
        assert!(update(&db, "claude", "a", price(" ", "1")).is_err());
        assert!(update(&db, "claude", "missing", price("model", "1")).is_err());
        update(&db, "claude", "a", price(" Model ", "0.0028")).unwrap();
        update(&db, "claude", "a", price("MODEL", "0")).unwrap();
        let rows = list(&db).unwrap();
        let provider = rows
            .iter()
            .find(|p| p.provider_id == "a" && p.app_type == "claude")
            .unwrap();
        assert_eq!(provider.models.len(), 1);
        assert_eq!(provider.models[0].input_cost_per_million, "0");
        db.delete_provider(&AppType::Claude, "a").unwrap();
        assert!(update(&db, "claude", "a", price("model", "1")).is_err());
        assert!(db
            .get_provider_by_id("a", &AppType::Claude)
            .unwrap()
            .is_none());
    }

    #[test]
    fn provider_pricing_normalizes_requests_without_borrowing_neighbor_overrides() {
        let db = fixture();
        update(&db, "claude", "a", price("gpt-5", "2")).unwrap();
        assert_eq!(
            input(&db, "claude", "a", "OpenAI/GPT-5@high"),
            Decimal::from(2)
        );
        update(&db, "claude", "a", price("gpt-5-high", "3")).unwrap();
        assert_eq!(input(&db, "claude", "a", "gpt-5-high"), Decimal::from(3));
        update(&db, "claude", "a", price("OpenAI/GPT-5@high", "4")).unwrap();
        assert_eq!(
            input(&db, "claude", "a", "OpenAI/GPT-5@high"),
            Decimal::from(4)
        );
        update(&db, "claude", "a", price("unknown-private-neighbor", "100")).unwrap();
        assert!(db
            .cached_provider_model_pricing("claude", "a", "unknown-private")
            .unwrap()
            .is_none());
    }

    fn log(db: &Database, id: &str, provider: &str, app: &str, model: &str) {
        UsageLogger::new(db)
            .log_with_calculation(
                id.into(),
                provider.into(),
                Decimal::new(5, 1),
                app.into(),
                model.into(),
                "client-alias".into(),
                model.into(),
                TokenUsage {
                    input_tokens: 1_000_000,
                    ..Default::default()
                },
                1,
                None,
                200,
                None,
                None,
                false,
                None,
            )
            .unwrap();
    }

    fn total(db: &Database, id: &str) -> Decimal {
        let raw: String = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT total_cost_usd FROM proxy_request_logs WHERE request_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        raw.parse().unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn provider_pricing_drives_live_costs_scoped_backfill_and_zero_prices() {
        let _home = crate::test_support::TestHome::new();
        let db = fixture();
        for (id, provider, app) in [
            ("a", "a", "claude"),
            ("b", "b", "claude"),
            ("other-app", "a", "codex"),
        ] {
            log(&db, id, provider, app, "unpriced-private");
        }
        update(&db, "claude", "a", price("unpriced-private", "4")).unwrap();
        assert_eq!(total(&db, "a"), Decimal::from(2));
        assert_eq!(total(&db, "b"), Decimal::ZERO);
        assert_eq!(total(&db, "other-app"), Decimal::ZERO);
        log(&db, "live", "a", "claude", "unpriced-private");
        assert_eq!(total(&db, "live"), Decimal::from(2));

        update(&db, "claude", "a", price("unpriced-private", "0")).unwrap();
        log(&db, "free", "a", "claude", "unpriced-private");
        model_pricing::record_models_dev_sync_result(
            &db,
            model_pricing::ModelCatalogSource::ModelsDev,
            true,
            model_pricing::ModelsDevSyncResult::Success {
                synced_at: 0,
                entries: vec![price("unpriced-private", "10")],
            },
        )
        .unwrap();
        assert_eq!(total(&db, "free"), Decimal::ZERO);
        assert_eq!(total(&db, "a"), Decimal::from(2));
        assert_eq!(total(&db, "live"), Decimal::from(2));
        assert_eq!(total(&db, "b"), Decimal::from(5));
        assert_eq!(total(&db, "other-app"), Decimal::from(5));
        // A shared backfill cache must distinguish providers with the same model.
        update(&db, "claude", "b", price("other-unpriced", "6")).unwrap();
        update(&db, "claude", "a", price("other-unpriced", "2")).unwrap();
        log(&db, "scoped-a", "a", "claude", "other-unpriced");
        log(&db, "scoped-b", "b", "claude", "other-unpriced");
        db.conn
            .lock()
            .unwrap()
            .execute(
                "UPDATE proxy_request_logs SET total_cost_usd='0' WHERE request_id LIKE 'scoped-%'",
                [],
            )
            .unwrap();
        db.backfill_missing_usage_costs().unwrap();
        assert_eq!(total(&db, "scoped-a"), Decimal::ONE);
        assert_eq!(total(&db, "scoped-b"), Decimal::from(3));
    }
}
