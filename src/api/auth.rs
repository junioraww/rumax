use crate::{errors::{ClientResult, Error}, MaxClient};
use crate::models::Response;
use crate::fingerprint::FingerprintGenerator;
use chrono::Utc;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

fn default_sync_ts() -> i64 {
    -1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    #[serde(default = "default_sync_ts")]
    pub chats_sync: i64,
    #[serde(default = "default_sync_ts")]
    pub contacts_sync: i64,
    #[serde(default = "default_sync_ts")]
    pub presence_sync: i64,
    #[serde(default = "default_sync_ts")]
    pub calls_sync: i64,
    #[serde(default = "default_sync_ts")]
    pub last_login: i64,
    #[serde(default = "default_sync_ts")]
    pub banners_sync: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_hash: Option<serde_json::Value>,
    #[serde(default)]
    pub aid_enabled: bool,
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            chats_sync: -1,
            contacts_sync: -1,
            presence_sync: -1,
            calls_sync: -1,
            last_login: -1,
            banners_sync: -1,
            config_hash: None,
            aid_enabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Login2Flags {
    #[serde(default)]
    pub config_enabled: bool,
    #[serde(default)]
    pub contact_enabled: bool,
    #[serde(default)]
    pub profile_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QrLoginSession {
    pub qr_link: String,
    pub track_id: String,
    #[serde(default = "default_qr_polling_interval", deserialize_with = "deserialize_null_polling_interval")]
    pub polling_interval: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub ttl: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub expires_at: i64,
}

fn default_qr_polling_interval() -> u64 {
    5000
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_null_polling_interval<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or_else(default_qr_polling_interval))
}

impl MaxClient {
    async fn generate_mobile_fingerprint(
        &self,
        identity: &crate::models::Identity,
        calls_seed: Option<i64>,
        version_provider: &crate::fingerprint::VersionDataProvider,
    ) -> ClientResult<Option<Vec<u8>>> {
        if identity.user_agent.device_type.eq_ignore_ascii_case("web") {
            return Ok(None);
        }

        let Some(seed) = calls_seed else {
            debug!("handshake_response.calls_seed is missing; skipping mobile fingerprint");
            return Ok(None);
        };

        let app_ver = if identity.user_agent.app_version.is_empty() {
            "26.42.0"
        } else {
            &identity.user_agent.app_version
        };

        let http_client = self.http_client().await;
        let version_data = version_provider
            .get_version(app_ver, &http_client)
            .await
            .ok_or_else(|| {
                error!("Version {} not found", app_ver);
                Error::ConnectionFailed(format!("Version {} not found", app_ver))
            })?;

        let arch = identity.user_agent.arch.as_deref().unwrap_or("arm64-v8a");
        debug!(
            "Fingerprint generation: device_id={}, arch={}, seed={}",
            identity.device_id, arch, seed
        );

        let fp = FingerprintGenerator::new(version_data)
            .generate_fingerprint(&identity.device_id, seed, Some(arch));

        if fp.is_none() {
            warn!("Failed to generate fingerprint for arch={}", arch);
        }

        Ok(fp)
    }

    async fn request_code_internal(
        &self,
        phone: String,
        auth_type: &str,
    ) -> ClientResult<Response> {
        let (identity, calls_seed, version_provider, is_connected, auth_epoch) = {
            let state = self.state.lock().await;
            (
                state.identity.clone(),
                state.calls_seed,
                state.version_provider.clone(),
                state.writer_tx.is_some() && !state.is_closed,
                state.auth_epoch,
            )
        };

        if !is_connected || identity.is_none() {
            error!("Auth request failed: no handshake response available");
            return Err(Error::ConnectionFailed(
                "No handshake response available for request_code".into(),
            ));
        }

        let identity = identity.unwrap();
        let mode = self.generate_mobile_fingerprint(&identity, calls_seed, &version_provider).await?;

        let mut payload = json!({
            "phone": phone,
            "type": auth_type,
        });

        if let Some(fp_bytes) = mode {
            payload["mode"] = json!(fp_bytes);
        }

        let resp = self.send_and_wait(17, payload, 0).await?;

        if let Some(map) = resp.payload.as_object() {
            debug!("Auth code request accepted: keys={:?}", map.keys().collect::<Vec<_>>());
        }

        if let Some(token) = resp.payload.get("token").and_then(|t| t.as_str()) {
            info!("Received temp token: {}", token);
            self.set_token_for_epoch(auth_epoch, true, token.to_string()).await?;
        }

        Ok(resp)
    }

    pub async fn start_auth(&self, phone: String) -> ClientResult<Response> {
        info!("Requesting auth code: phone_set={}", !phone.is_empty());
        self.request_code_internal(phone, "START_AUTH").await
    }

    pub async fn resend_auth(&self, phone: String) -> ClientResult<Response> {
        info!("Resending auth code: phone_set={}", !phone.is_empty());
        self.request_code_internal(phone, "RESEND").await
    }
    
    pub async fn check_code(&self, code: String) -> ClientResult<Response> {
        let state = self.state.lock().await;
        let token = state.temp_token.as_ref().ok_or("No temporary token found".to_string())?;
        let auth_epoch = state.auth_epoch;
        
        let payload = json!({ "token": token, "verifyCode": code, "authTokenType": "CHECK_CODE" });
        
        drop(state);
        
        let resp = self.send_and_wait(18, payload, 0).await?;
        
        log::debug!("check_code response {:?}", resp);
        self.update_tokens_from_payload_for_epoch(&resp.payload, auth_epoch).await?;
        Ok(resp)
    }

    pub async fn check_password(&self, password: String, track_id: String) -> ClientResult<Response> {
        let auth_epoch = self.state.lock().await.auth_epoch;
        let payload = json!({
            "password": password,
            "trackId": track_id,
        });

        let resp = self.send_and_wait(115, payload, 0).await?;

        log::debug!("check_password response {:?}", resp);
        self.update_tokens_from_payload_for_epoch(&resp.payload, auth_epoch).await?;
        Ok(resp)
    }

    pub async fn submit_register_with_avatar(
        &self,
        first_name: String,
        last_name: Option<String>,
        photo_id: Option<i64>,
        avatar_type: Option<String>,
    ) -> ClientResult<Response> {
        let (reg_token, auth_epoch) = {
            let state = self.state.lock().await;
            (state.temp_token.clone(), state.auth_epoch)
        };

        let mut payload = json!({
            "firstName": first_name,
            "tokenType": "REGISTER",
        });

        if let Some(pid) = photo_id {
            payload["photoId"] = json!(pid);
            payload["avatarType"] = json!(avatar_type.unwrap_or_else(|| "PRESET_AVATAR".to_string()));
        }

        if let Some(ref token) = reg_token {
            payload["token"] = json!(token);
        }

        if let Some(last) = last_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            payload["lastName"] = json!(last);
        }

        let resp = self.send_and_wait(23, payload, 0).await?;

        let Some(token) = Self::extract_login_token(&resp.payload) else {
            return Err(Error::ApiResponse(json!({
                "error": "register.missing_token",
                "message": "Missing login token in register response",
                "payload": resp.payload,
            })));
        };
        self.set_token_for_epoch(auth_epoch, false, token).await?;

        Ok(resp)
    }

    pub async fn submit_register(
        &self,
        first_name: String,
        last_name: Option<String>,
    ) -> ClientResult<Response> {
        self.submit_register_with_avatar(first_name, last_name, None, None).await
    }

    pub async fn check_call_status(&self, track_id: String) -> ClientResult<Response> {
        let auth_epoch = self.state.lock().await.auth_epoch;
        let resp = self.send_and_wait(294, json!({ "trackId": track_id }), 0).await?;
        self.update_tokens_from_payload_for_epoch(&resp.payload, auth_epoch).await?;
        Ok(resp)
    }

    pub async fn auth_by_track(&self, track_id: String) -> ClientResult<Response> {
        let auth_epoch = self.state.lock().await.auth_epoch;
        self.auth_by_track_for_epoch(track_id, auth_epoch).await
    }

    async fn auth_by_track_for_epoch(&self, track_id: String, auth_epoch: u64) -> ClientResult<Response> {
        let resp = self.send_and_wait(291, json!({ "trackId": track_id }), 0).await?;
        self.update_tokens_from_payload_for_epoch(&resp.payload, auth_epoch).await?;
        Ok(resp)
    }

    async fn set_token_for_epoch(&self, expected_epoch: u64, is_temp: bool, token: String) -> ClientResult<()> {
        let mut state = self.state.lock().await;
        if state.auth_epoch != expected_epoch {
            return Err(Error::Other("Auth state was reset".to_string()));
        }
        if is_temp {
            state.temp_token = Some(token);
        } else {
            state.token = Some(token);
        }
        Ok(())
    }

    async fn update_tokens_from_payload_for_epoch(&self, payload: &Value, expected_epoch: u64) -> ClientResult<()> {
        let Some(token_attrs) = payload.get("tokenAttrs").and_then(|t| t.as_object()) else {
            return Ok(());
        };
        let mut state = self.state.lock().await;
        if state.auth_epoch != expected_epoch {
            return Err(Error::Other("Auth state was reset".to_string()));
        }
        for (token_type, value) in token_attrs {
            if let Some(token) = value.get("token").and_then(|t| t.as_str()) {
                match token_type.as_str() {
                    "REGISTER" => {
                        state.temp_token = Some(token.to_string());
                    }
                    "LOGIN" => {
                        state.token = Some(token.to_string());
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    
    async fn build_login_payload(
        &self,
        sync_state: &SyncState,
        interactive_override: Option<bool>,
    ) -> ClientResult<(Value, bool, String, Option<u64>, u64)> {
        let (token, identity, calls_seed, version_provider, state_interactive, expected_generation, expected_auth_epoch) = {
            let state = self.state.lock().await;
            (
                state.token.clone().ok_or_else(|| Error::ConnectionFailed("No token set".into()))?,
                state.identity.clone().ok_or_else(|| Error::ConnectionFailed("No identity set".into()))?,
                state.calls_seed,
                state.version_provider.clone(),
                state.interactive,
                state.remote_call_hook.is_none().then_some(state.generation),
                state.auth_epoch,
            )
        };

        let interactive = interactive_override.unwrap_or(state_interactive);
        let is_web = identity.user_agent.device_type.eq_ignore_ascii_case("web");
        let chat_cache_fingerprint =
            self.generate_mobile_fingerprint(&identity, calls_seed, &version_provider).await?;

        let payload = if is_web {
            json!({
                "token": token,
                "chatsCount": 40,
                "interactive": interactive,
                "chatsSync": sync_state.chats_sync,
                "contactsSync": sync_state.contacts_sync,
                "presenceSync": -1,
            })
        } else {
            let mut p = json!({
                "interactive": interactive,
                "token": token,
                "presenceSync": -1,
                "exp": {
                    "chatsCountGroups": vec![0x0a, 0x32]
                }
            });

            if sync_state.chats_sync > 0 {
                p["chatsSync"] = json!(sync_state.chats_sync);
            }
            if sync_state.contacts_sync > 0 {
                p["contactsSync"] = json!(sync_state.contacts_sync);
            }
            if sync_state.calls_sync > 0 {
                p["callsSync"] = json!(sync_state.calls_sync);
            }
            if sync_state.last_login > 0 {
                p["lastLogin"] = json!(sync_state.last_login);
            }
            if sync_state.banners_sync > 0 {
                p["bannersSync"] = json!(sync_state.banners_sync);
            }

            if let Some(fp) = chat_cache_fingerprint {
                p["chatCacheFingerprint"] = json!(fp);
            }

            if let Some(hash) = &sync_state.config_hash {
                if hash.as_str().map_or(true, |s| !s.is_empty()) {
                    p["configHash"] = hash.clone();
                }
            }

            if sync_state.aid_enabled {
                if let Some(a_id) = &identity.a_id {
                    if !a_id.is_empty() {
                        p["aId"] = json!(a_id);
                    }
                }
            }

            p
        };

        Ok((payload, is_web, token, expected_generation, expected_auth_epoch))
    }

    async fn send_login_for_generation(
        &self,
        sync_state: &SyncState,
        interactive_override: Option<bool>,
    ) -> ClientResult<(Response, bool)> {
        let (payload, is_web, token, expected_generation, expected_auth_epoch) =
            self.build_login_payload(sync_state, interactive_override).await?;
        let login_response = self
            .send_and_wait_with_generation(19, payload, 0, expected_generation)
            .await?;

        let mut state = self.state.lock().await;
        if let Some(expected) = expected_generation {
            if state.is_closed || state.generation != expected {
                return Err(Error::ConnectionClosed("Сессия изменилась во время входа".to_string()));
            }
        }
        if state.auth_epoch != expected_auth_epoch {
            return Err(Error::ConnectionClosed("Сессия изменилась во время входа".to_string()));
        }
        state.is_synced = true;
        if let Some(new_token) = login_response.payload.get("token").and_then(|t| t.as_str()) {
            if new_token != token && state.token.as_deref() == Some(token.as_str()) {
                state.token = Some(new_token.to_string());
            }
        }
        drop(state);

        Ok((login_response, is_web))
    }

    pub async fn login_for_logout(&self) -> ClientResult<Response> {
        let (login_response, _is_web) = self
            .send_login_for_generation(&SyncState::default(), Some(false))
            .await?;
        Ok(login_response)
    }

    pub async fn sync(
        &self,
        sync_state: Option<SyncState>,
    ) -> ClientResult<(Response, Option<Response>, SyncState)> {
        let mut sync_state = sync_state.unwrap_or_default();
        let (login_response, is_web) = self.send_login_for_generation(&sync_state, None).await?;

        let has_more_chats = login_response
            .payload
            .get("chatMarker")
            .and_then(|m| m.as_i64())
            .unwrap_or(0)
            > 0;

        if let Some(time) = login_response.payload.get("time").and_then(|t| t.as_i64()) {
            if !has_more_chats {
                sync_state.chats_sync = time;
            }
            sync_state.contacts_sync = time;
            sync_state.calls_sync = time;
            sync_state.last_login = time;
            sync_state.banners_sync = time;
            sync_state.presence_sync = -1;
        }

        if let Some(config) = login_response.payload.get("config") {
            if let Some(hash) = config.get("hash") {
                sync_state.config_hash = Some(hash.clone());
            }
            if let Some(aid_flag) = config
                .pointer("/server/aid-enabled")
                .or_else(|| config.get("aid-enabled"))
                .and_then(|v| v.as_bool())
            {
                sync_state.aid_enabled = aid_flag;
            }
        }

        let mut login2_response_opt = None;

        if !is_web {
            if let Some(flags_val) = login_response.payload.get("login2Flags") {
                let flags: Login2Flags =
                    serde_json::from_value(flags_val.clone()).unwrap_or_default();

                if flags.config_enabled || flags.contact_enabled || flags.profile_enabled {
                    let mut login2_payload = json!({
                        "needProfile": flags.profile_enabled,
                        "contactsSync": if flags.contact_enabled { sync_state.contacts_sync } else { -1 },
                    });
                    if let Some(hash) = &sync_state.config_hash {
                        if hash.as_str().map_or(true, |s| !s.is_empty()) {
                            login2_payload["configHash"] = hash.clone();
                        }
                    }

                    match self.send_and_wait(8, login2_payload, 0).await {
                        Ok(login2_response) => {
                            if let Some(hash) = login2_response.payload.pointer("/config/hash") {
                                sync_state.config_hash = Some(hash.clone());
                            }
                            if let Some(aid_flag) = login2_response
                                .payload
                                .pointer("/config/server/aid-enabled")
                                .or_else(|| login2_response.payload.pointer("/config/aid-enabled"))
                                .and_then(|v| v.as_bool())
                            {
                                sync_state.aid_enabled = aid_flag;
                            }
                            login2_response_opt = Some(login2_response);
                        }
                        Err(Error::ApiResponse(ref payload))
                            if payload.get("error").and_then(|v| v.as_str()) == Some("proto.state") =>
                        {
                            return Err(Error::ConnectionClosed("proto.state".to_string()));
                        }
                        Err(error @ Error::ApiResponse(_)) => {
                            warn!("LOGIN2 rejected after successful LOGIN: {error}");
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }

        Ok((login_response, login2_response_opt, sync_state))
    }

    fn extract_login_token(payload: &Value) -> Option<String> {
        if let Some(token) = payload
            .get("tokenAttrs")
            .and_then(|attrs| attrs.get("LOGIN"))
            .and_then(|login| login.get("token"))
            .and_then(|t| t.as_str())
        {
            return Some(token.to_string());
        }
        payload
            .get("token")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
    }

    pub async fn qr_login_request(&self) -> ClientResult<QrLoginSession> {
        let resp = self.send_and_wait(288, json!({}), 0).await?;
        let session: QrLoginSession = serde_json::from_value(resp.payload.clone()).map_err(|e| {
            Error::Other(format!("qr_login_request: failed to parse response: {}", e))
        })?;
        info!(
            "QR: request ok (trackId={}, pollInterval={}ms, ttl={}ms, expiresAt={})",
            session.track_id, session.polling_interval, session.ttl, session.expires_at
        );
        Ok(session)
    }

    pub async fn qr_login_poll(&self, track_id: &str) -> ClientResult<Response> {
        self.send_and_wait(289, json!({ "trackId": track_id }), 0)
            .await
    }

    pub async fn qr_login_wait(&self, session: &QrLoginSession) -> ClientResult<String> {
        let interval_ms = if session.polling_interval == 0 {
            5000
        } else if session.polling_interval < 100 {
            session.polling_interval * 1000
        } else {
            session.polling_interval
        }
        .max(1000);

        let now_ms = Utc::now().timestamp_millis();
        let deadline_ms = if session.expires_at > 0 {
            if session.expires_at < 100_000_000_000 {
                session.expires_at * 1000
            } else {
                session.expires_at
            }
        } else if session.ttl > 0 {
            now_ms
                .checked_add(session.ttl)
                .ok_or_else(|| Error::Other("QR session ttl overflow".to_string()))?
        } else {
            now_ms + 120_000
        };
        let total_wait = (deadline_ms - now_ms).max(1000) as u64;
        let auth_epoch = self.state.lock().await.auth_epoch;

        let mut attempt: u64 = 0;
        info!(
            "QR: waiting for scan (trackId={}, pollInterval={}ms, expiresAt={})",
            session.track_id, interval_ms, deadline_ms
        );

        loop {
            let remaining_ms = deadline_ms - Utc::now().timestamp_millis();
            if remaining_ms <= 0 {
                warn!("QR: timed out after {}ms without confirmation", total_wait);
                return Err(Error::RequestTimeout(Duration::from_millis(total_wait)));
            }

            attempt += 1;
            let poll_res = match tokio::time::timeout(
                Duration::from_millis(remaining_ms as u64),
                self.qr_login_poll(&session.track_id),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    warn!("QR: timed out after {}ms without confirmation", total_wait);
                    return Err(Error::RequestTimeout(Duration::from_millis(total_wait)));
                }
            };

            match poll_res {
                Ok(resp) => {
                    debug!(
                        "QR poll #{}: cmd={} opcode={}",
                        attempt, resp.cmd, resp.opcode
                    );

                    if let Some(token) = Self::extract_login_token(&resp.payload) {
                        self.set_token_for_epoch(auth_epoch, false, token.clone()).await?;
                        info!(
                            "QR: authorization succeeded (token in poll response), poll #{}",
                            attempt
                        );
                        return Ok(token);
                    }

                    let login_available = resp
                        .payload
                        .get("status")
                        .and_then(|s| s.get("loginAvailable"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    if login_available {
                        info!(
                            "QR poll #{}: scan confirmed (loginAvailable=true), completing login via LOGIN_BY_QR (291)",
                            attempt
                        );
                        return self.qr_login_submit_for_epoch(&session.track_id, auth_epoch).await;
                    }

                    debug!("QR poll #{}: still pending", attempt);
                }
                Err(e @ Error::ConnectionClosed(_)) => {
                    warn!("QR poll #{}: connection closed", attempt);
                    return Err(e);
                }
                Err(Error::NotConnected) => {
                    warn!("QR poll #{}: not connected", attempt);
                    return Err(Error::NotConnected);
                }
                Err(Error::ApiResponse(value)) => {
                    warn!("QR poll #{}: api error: {}", attempt, value);
                    return Err(Error::ApiResponse(value));
                }
                Err(e) => {
                    warn!("QR poll #{}: request failed: {}", attempt, e);
                }
            }

            let remaining = deadline_ms - Utc::now().timestamp_millis();
            if remaining <= 0 {
                continue;
            }
            tokio::time::sleep(Duration::from_millis(interval_ms.min(remaining as u64))).await;
        }
    }

    pub async fn qr_login_submit(&self, track_id: &str) -> ClientResult<String> {
        let auth_epoch = self.state.lock().await.auth_epoch;
        self.qr_login_submit_for_epoch(track_id, auth_epoch).await
    }

    async fn qr_login_submit_for_epoch(&self, track_id: &str, auth_epoch: u64) -> ClientResult<String> {
        let resp = self.auth_by_track_for_epoch(track_id.to_string(), auth_epoch).await?;

        debug!("QR LOGIN_BY_QR: cmd={} opcode={}", resp.cmd, resp.opcode);

        if let Some(token) = Self::extract_login_token(&resp.payload) {
            self.set_token_for_epoch(auth_epoch, false, token.clone()).await?;
            info!("QR: authorization succeeded (LOGIN_BY_QR token)");
            return Ok(token);
        }

        if let Some(challenge) = resp.payload.get("passwordChallenge") {
            warn!(
                "QR: 2FA password required; call check_password with challenge trackId: {:?}",
                challenge.get("trackId")
            );
            return Err(Error::PasswordRequired(resp.payload));
        }

        warn!("QR: no login token in LOGIN_BY_QR response");
        Err(Error::ApiResponse(resp.payload))
    }

    pub async fn qr_login_confirm(
        &self,
        session: &QrLoginSession,
    ) -> ClientResult<(Response, SyncState)> {
        let _token = self.qr_login_wait(session).await?;
        let (login, _login2, state) = self.sync(None).await?;
        Ok((login, state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WriteCommand;
    use tokio::sync::mpsc;

    async fn mobile_client(close_on_login2: bool) -> MaxClient {
        let client = MaxClient::new();
        let (writer, mut commands) = mpsc::channel::<WriteCommand>(1);
        let pending = {
            let mut state = client.state.lock().await;
            state.token = Some("test".to_owned());
            state.identity = Some(serde_json::from_value(json!({
                "deviceId": "0123456789abcdef0123456789abcdef",
                "mtInstance": "test",
                "userAgent": {
                    "deviceType": "ANDROID",
                    "appVersion": "26.42.0",
                    "osVersion": "test",
                    "timezone": "UTC",
                    "screen": "",
                    "locale": "en",
                    "buildNumber": 0,
                    "deviceName": "test",
                    "deviceLocale": "en",
                },
            })).unwrap());
            state.calls_seed = Some(1);
            state.is_closed = false;
            state.writer_tx = Some(writer);
            state.pending.clone()
        };

        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                let request = command.request;
                let payload = match request.opcode {
                    19 => json!({"time": 42, "login2Flags": {"profileEnabled": true}}),
                    8 if close_on_login2 => {
                        command.done.send(Err(Error::ConnectionClosed("test disconnect".into()))).unwrap();
                        continue;
                    }
                    8 => json!({"error": "profile unavailable"}),
                    opcode => panic!("unexpected request opcode {opcode}"),
                };
                command.done.send(Ok(())).unwrap();
                pending.lock().unwrap().remove(&request.seq).unwrap().send(Ok(Response {
                    ver: request.ver,
                    cmd: request.cmd,
                    seq: request.seq,
                    opcode: request.opcode,
                    payload,
                })).unwrap();
            }
        });
        client
    }

    #[tokio::test]
    async fn sync_returns_successful_login_when_login2_is_rejected() {
        let client = mobile_client(false).await;
        let mut events = client.subscribe();
        let (login, login2, state) = client.sync(None).await.unwrap();

        assert_eq!(events.try_recv().unwrap()["request"]["opcode"], 19);
        assert_eq!(events.try_recv().unwrap()["request"]["opcode"], 8);
        assert_eq!(login.opcode, 19);
        assert_eq!(state.chats_sync, 42);
        assert!(login2.is_none());
    }

    #[tokio::test]
    async fn sync_propagates_disconnect_during_login2() {
        let client = mobile_client(true).await;
        assert!(matches!(client.sync(None).await, Err(Error::ConnectionClosed(_))));
    }

    #[test]
    fn sync_state_deserializes_legacy_json_without_new_fields() {
        let legacy: SyncState = serde_json::from_value(json!({
            "chatsSync": 100,
            "contactsSync": 200,
            "draftsSync": 300,
            "presenceSync": -1,
        }))
        .unwrap();
        assert_eq!(legacy.chats_sync, 100);
        assert_eq!(legacy.contacts_sync, 200);
        assert_eq!(legacy.presence_sync, -1);
        assert_eq!(legacy.calls_sync, -1);
        assert_eq!(legacy.last_login, -1);
        assert_eq!(legacy.banners_sync, -1);
        assert!(legacy.config_hash.is_none());
    }

    #[tokio::test]
    async fn sync_matches_mobile_login_payload_fields() {
        let client = mobile_client(false).await;
        let mut events = client.subscribe();

        let (_, _, state) = client.sync(None).await.unwrap();
        let first_login = events.try_recv().unwrap();
        let first_payload = &first_login["request"]["payload"];
        assert!(first_payload.get("userAgent").is_none());
        assert!(first_payload.get("chatsSync").is_none());
        assert!(first_payload.get("contactsSync").is_none());
        assert!(first_payload.get("callsSync").is_none());
        assert!(first_payload.get("lastLogin").is_none());
        assert!(first_payload.get("bannersSync").is_none());
        assert!(first_payload.get("configHash").is_none());
        assert_eq!(first_payload["presenceSync"], -1);
        assert_eq!(state.calls_sync, 42);
        assert_eq!(state.last_login, 42);
        assert_eq!(state.banners_sync, 42);

        let _ = events.try_recv().unwrap(); // LOGIN2

        client.sync(Some(state)).await.unwrap();
        let second_login = events.try_recv().unwrap();
        let second_payload = &second_login["request"]["payload"];
        assert_eq!(second_payload["chatsSync"], 42);
        assert_eq!(second_payload["contactsSync"], 42);
        assert_eq!(second_payload["callsSync"], 42);
        assert_eq!(second_payload["lastLogin"], 42);
        assert_eq!(second_payload["bannersSync"], 42);
        assert_eq!(second_payload["presenceSync"], -1);
    }

    #[tokio::test]
    async fn sync_gates_aid_on_server_flag() {
        let client = MaxClient::new();
        let (writer, mut commands) = mpsc::channel::<WriteCommand>(1);
        let pending = {
            let mut state = client.state.lock().await;
            state.token = Some("test".to_owned());
            state.identity = Some(crate::models::Identity::generate_mobile());
            state.calls_seed = Some(1);
            state.is_closed = false;
            state.writer_tx = Some(writer);
            state.pending.clone()
        };

        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                let request = command.request;
                let payload = json!({
                    "time": 42,
                    "config": {
                        "server": {
                            "aid-enabled": true
                        }
                    }
                });
                command.done.send(Ok(())).unwrap();
                pending.lock().unwrap().remove(&request.seq).unwrap().send(Ok(Response {
                    ver: request.ver,
                    cmd: request.cmd,
                    seq: request.seq,
                    opcode: request.opcode,
                    payload,
                })).unwrap();
            }
        });

        let mut events = client.subscribe();
        let (_, _, state) = client.sync(None).await.unwrap();
        let first_login = events.try_recv().unwrap();
        assert!(first_login["request"]["payload"].get("aId").is_none());
        assert!(state.aid_enabled);

        client.sync(Some(state)).await.unwrap();
        let second_login = events.try_recv().unwrap();
        assert!(second_login["request"]["payload"].get("aId").is_some());
    }

    #[tokio::test]
    async fn login_for_logout_marks_synced_and_skips_login2() {
        let client = mobile_client(false).await;
        let mut events = client.subscribe();

        let resp = client.login_for_logout().await.unwrap();
        assert_eq!(resp.opcode, 19);
        assert!(client.is_synced().await);

        let login_event = events.try_recv().unwrap();
        assert_eq!(login_event["request"]["opcode"], 19);
        assert_eq!(login_event["request"]["payload"]["interactive"], false);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn start_auth_returns_error_if_auth_state_cleared_midflight() {
        let client = MaxClient::new();
        let (writer, mut commands) = tokio::sync::mpsc::channel::<crate::WriteCommand>(4);
        {
            let mut state = client.state.lock().await;
            state.is_closed = false;
            state.writer_tx = Some(writer);
            state.identity = Some(serde_json::from_value(json!({
                "deviceId": "0123456789abcdef0123456789abcdef",
                "mtInstance": "test",
                "userAgent": {
                    "deviceType": "ANDROID",
                    "appVersion": "26.42.0",
                    "osVersion": "test",
                    "timezone": "UTC",
                    "screen": "",
                    "locale": "en",
                    "buildNumber": 0,
                    "deviceName": "test",
                    "deviceLocale": "en",
                },
            })).unwrap());
        }
        let pending = client.state.lock().await.pending.clone();
        let clear_client = client.clone();
        tokio::spawn(async move {
            if let Some(command) = commands.recv().await {
                let req = command.request;
                clear_client.clear_auth_state().await;
                command.done.send(Ok(())).unwrap();
                pending.lock().unwrap().remove(&req.seq).unwrap().send(Ok(Response {
                    ver: req.ver,
                    cmd: req.cmd,
                    seq: req.seq,
                    opcode: req.opcode,
                    payload: json!({ "token": "stale-temp-token" }),
                })).unwrap();
            }
        });

        let res = client.start_auth("+79990000000".to_string()).await;
        assert!(res.is_err());
        assert!(client.state.lock().await.temp_token.is_none());
    }

    #[tokio::test]
    async fn qr_login_wait_and_submit_ignore_stale_tokens_after_clear_auth_state() {
        let client = MaxClient::new();
        let (writer, mut commands) = tokio::sync::mpsc::channel::<crate::WriteCommand>(4);
        {
            let mut state = client.state.lock().await;
            state.is_closed = false;
            state.writer_tx = Some(writer);
        }
        let pending = client.state.lock().await.pending.clone();
        let clear_client = client.clone();
        tokio::spawn(async move {
            if let Some(command) = commands.recv().await {
                let req = command.request;
                clear_client.clear_auth_state().await;
                command.done.send(Ok(())).unwrap();
                pending.lock().unwrap().remove(&req.seq).unwrap().send(Ok(Response {
                    ver: req.ver,
                    cmd: req.cmd,
                    seq: req.seq,
                    opcode: req.opcode,
                    payload: json!({ "token": "stale-qr-token" }),
                })).unwrap();
            }
        });

        let session = QrLoginSession {
            track_id: "track-1".to_string(),
            qr_link: "https://example.com".to_string(),
            polling_interval: 1000,
            ttl: 10_000,
            expires_at: 0,
        };
        let wait_res = client.qr_login_wait(&session).await;
        assert!(wait_res.is_err());
        assert!(client.get_token().await.is_none());

        let (writer2, mut commands2) = tokio::sync::mpsc::channel::<crate::WriteCommand>(4);
        {
            let mut state = client.state.lock().await;
            state.is_closed = false;
            state.writer_tx = Some(writer2);
        }
        let pending2 = client.state.lock().await.pending.clone();
        let clear_client2 = client.clone();
        tokio::spawn(async move {
            if let Some(command) = commands2.recv().await {
                let req = command.request;
                clear_client2.clear_auth_state().await;
                command.done.send(Ok(())).unwrap();
                pending2.lock().unwrap().remove(&req.seq).unwrap().send(Ok(Response {
                    ver: req.ver,
                    cmd: req.cmd,
                    seq: req.seq,
                    opcode: req.opcode,
                    payload: json!({ "token": "stale-submit-token" }),
                })).unwrap();
            }
        });

        let submit_res = client.qr_login_submit("track-2").await;
        assert!(submit_res.is_err());
        assert!(client.get_token().await.is_none());
    }
}
