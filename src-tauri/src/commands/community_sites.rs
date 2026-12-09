//! Public website checks originate on this computer, independently of provider
//! credentials and the application's upstream proxy configuration.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::proxy::error::{classify_reqwest_error, NetworkErrorKind};

#[derive(Deserialize)]
struct CommunitySite {
    id: String,
    url: String,
}

fn site_url(id: &str) -> Result<String, String> {
    // One catalog for the UI and backend: preserve the supplied registration
    // paths and referral parameters, and only accept IDs from this fixed list.
    let sites: Vec<CommunitySite> =
        serde_json::from_str(include_str!("../../../src/config/communitySites.json"))
            .map_err(|error| error.to_string())?;
    sites
        .into_iter()
        .find(|site| site.id == id)
        .map(|site| site.url)
        .ok_or_else(|| "Unknown community site".to_string())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommunitySiteCheck {
    site_id: String,
    latency_ms: Option<u64>,
    http_status: Option<u16>,
    error_kind: Option<NetworkErrorKind>,
    checked_at: i64,
}

fn direct_client() -> Result<Client, String> {
    Client::builder()
        .no_proxy()
        .https_only(true)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(concat!("CC-Switch/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error.to_string())
}

async fn probe(client: &Client, site_id: String, url: &str) -> CommunitySiteCheck {
    let started = Instant::now();
    // Measure the initial request through response headers (DNS/TLS/redirects
    // included). Drop the body immediately; this is not a bandwidth test.
    let response = client.get(url).send().await;
    let elapsed = started.elapsed().as_millis() as u64;
    let (latency_ms, http_status, error_kind) = match response {
        Ok(response) => (Some(elapsed), Some(response.status().as_u16()), None),
        Err(error) => (None, None, Some(classify_reqwest_error(&error))),
    };
    CommunitySiteCheck {
        site_id,
        latency_ms,
        http_status,
        error_kind,
        checked_at: chrono::Utc::now().timestamp_millis(),
    }
}

#[tauri::command]
pub async fn check_community_site(site_id: String) -> Result<CommunitySiteCheck, String> {
    let url = site_url(&site_id)?;
    static CHECKS: OnceLock<Semaphore> = OnceLock::new();
    let _permit = CHECKS
        .get_or_init(|| Semaphore::new(3))
        .acquire()
        .await
        .map_err(|error| error.to_string())?;
    // A fresh client keeps another site's connection pool and application
    // credentials out of the measurement. No saved or environment proxy is used.
    let client = direct_client()?;
    Ok(probe(&client, site_id, &url).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};

    #[test]
    fn catalog_preserves_registration_urls_and_rejects_unknown_targets() {
        assert_eq!(
            site_url("freegg").unwrap(),
            "https://freegg.app/sign-up?aff=cqr7"
        );
        assert_eq!(site_url("qiandao").unwrap(), "https://api666.zzzcoding.org");
        assert!(site_url("https://example.com").is_err());
        assert!(site_url("unknown").is_err());
        let sites: Vec<CommunitySite> =
            serde_json::from_str(include_str!("../../../src/config/communitySites.json")).unwrap();
        assert_eq!(sites.len(), 8);
        for site in sites {
            let url = reqwest::Url::parse(&site.url).unwrap();
            assert_eq!(url.scheme(), "https");
            assert!(!site.url.contains('，'));
        }
    }

    #[tokio::test]
    async fn preserves_http_restrictions_and_server_errors_as_reachable_responses() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/ok", get(|| async { StatusCode::OK }))
            .route("/blocked", get(|| async { StatusCode::FORBIDDEN }))
            .route("/limited", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route("/broken", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        for (path, status) in [
            ("ok", 200),
            ("blocked", 403),
            ("limited", 429),
            ("broken", 503),
        ] {
            let result = probe(&client, "test".into(), &format!("http://{address}/{path}")).await;
            assert_eq!(result.http_status, Some(status));
            assert!(result.latency_ms.is_some());
            assert!(result.error_kind.is_none());
        }
        task.abort();
    }

    #[tokio::test]
    async fn timeout_has_no_http_status_or_fake_success_latency() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let result = probe(&client, "test".into(), &format!("http://{address}")).await;
        assert_eq!(result.error_kind, Some(NetworkErrorKind::Timeout));
        assert!(result.http_status.is_none());
        assert!(result.latency_ms.is_none());
    }
}
