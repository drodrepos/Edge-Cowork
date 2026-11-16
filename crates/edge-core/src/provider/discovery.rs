//! Local model discovery: probe well-known ports on this Mac via
//! `GET {base}/models`, OpenAI list format.

use std::time::Duration;

use serde::Deserialize;

use crate::provider::ProviderError;

/// The ports local model servers listen on by default. A server on any
/// other port is added by hand in Settings.
pub const KNOWN_LOCAL_BASES: [&str; 5] = [
    "http://127.0.0.1:11434/v1",
    "http://127.0.0.1:1234/v1",
    "http://127.0.0.1:8000/v1",
    "http://127.0.0.1:8080/v1",
    "http://127.0.0.1:1337/v1",
];

pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    #[serde(default)]
    data: Vec<ModelEntry>,
}

#[derive(Debug, Deserialize)]
struct ModelEntry {
    id: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize, ts_rs::TS)]
#[ts(export, export_to = "../../../src/ipc/generated/")]
pub struct DiscoveredEndpoint {
    pub base_url: String,
    pub model_ids: Vec<String>,
}

/// List models at one endpoint. `base_url` includes the version segment
/// (`.../v1`).
pub async fn list_models(base_url: &str) -> Result<Vec<String>, ProviderError> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .build()?;
    let base = base_url.trim_end_matches('/');
    let response = client
        .get(format!("{base}/models"))
        .send()
        .await
        .map_err(|e| ProviderError::sending(e, base))?;
    let status = response.status();
    if !status.is_success() {
        return Err(ProviderError::Api {
            status: status.as_u16(),
            body: response.text().await.unwrap_or_default(),
        });
    }
    let parsed: ModelsResponse = response.json().await?;
    Ok(parsed.data.into_iter().map(|m| m.id).collect())
}

/// Probe a set of base URLs in parallel; unreachable endpoints are simply
/// absent from the result (that's the normal case, not an error).
pub async fn probe(bases: &[String]) -> Vec<DiscoveredEndpoint> {
    let futures = bases.iter().map(|base| async move {
        match list_models(base).await {
            Ok(model_ids) if !model_ids.is_empty() => Some(DiscoveredEndpoint {
                base_url: base.clone(),
                model_ids,
            }),
            _ => None,
        }
    });
    futures_util::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .collect()
}
