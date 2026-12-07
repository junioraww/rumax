use crate::fingerprint::ApkBuildFingerprint;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::fs;
use tokio::sync::RwLock;

type VersionsMap = HashMap<String, ApkBuildFingerprint>;

#[derive(Clone)]
pub struct VersionDataProvider {
    cache: Arc<RwLock<VersionsMap>>,
    local_path: String,
}

const EMBEDDED_VERSIONS_RAW: &str = include_str!("../../assets/mobile_versions.json");

fn parse_version(v: &str) -> (u32, u32, u32) {
    let mut parts = v.split('.').filter_map(|p| p.parse::<u32>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

impl VersionDataProvider {
    pub fn new() -> Self {
        let initial_cache: VersionsMap = serde_json::from_str(EMBEDDED_VERSIONS_RAW)
            .unwrap_or_default();
        Self {
            cache: Arc::new(RwLock::new(initial_cache)),
            local_path: "./assets/mobile_versions.json".to_string(),
        }
    }

    async fn fetch_remote(&self, url: &str, http_client: &reqwest::Client) -> Option<VersionsMap> {
        let resp = http_client
            .get(url)
            .timeout(std::time::Duration::from_secs(5))
            .header(
                reqwest::header::USER_AGENT,
                crate::constants::Constants::OKHTTP_USER_AGENT,
            )
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<VersionsMap>().await.ok()
    }

    async fn fetch_local(&self, path: &str) -> Option<VersionsMap> {
        let data = fs::read(path).await.ok()?;
        serde_json::from_slice::<VersionsMap>(&data).ok()
    }

    async fn merge_into_cache(&self, incoming: VersionsMap) {
        let mut cache = self.cache.write().await;
        for (ver, data) in incoming {
            cache.entry(ver).or_insert(data);
        }
    }

    pub async fn get_version(
        &self,
        version: &str,
        http_client: &reqwest::Client,
    ) -> Option<ApkBuildFingerprint> {
        {
            let cache = self.cache.read().await;
            if let Some(data) = cache.get(version) {
                return Some(data.clone());
            }
        }

        if let Some(map) = self.fetch_local(&self.local_path).await {
            let found = map.get(version).cloned();
            self.merge_into_cache(map).await;
            if let Some(data) = found {
                return Some(data);
            }
        }

        const GITHUB_URL: &str = "https://raw.githubusercontent.com/junioraww/rumax/refs/heads/main/assets/mobile_versions.json";
        if let Some(map) = self.fetch_remote(GITHUB_URL, http_client).await {
            let found = map.get(version).cloned();
            self.merge_into_cache(map).await;
            if let Some(data) = found {
                return Some(data);
            }
        }

        const PYMAX_URL: &str = "https://hashes.pymax.org/versions.json";
        if let Some(map) = self.fetch_remote(PYMAX_URL, http_client).await {
            let found = map.get(version).cloned();
            self.merge_into_cache(map).await;
            if let Some(data) = found {
                return Some(data);
            }
        }

        {
            let cache = self.cache.read().await;
            if let Some((fallback_ver, fallback)) = cache
                .iter()
                .max_by_key(|(k, v)| (parse_version(k), v.build_number))
            {
                log::warn!(
                    "Requested app version '{}' not found; falling back to '{}' (build {})",
                    version,
                    fallback_ver,
                    fallback.build_number
                );
                return Some(fallback.clone());
            }
        }

        None
    }
}
