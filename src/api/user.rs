use crate::{errors::{ClientResult, Error}, MaxClient};
use crate::models::Response;
use serde_json::{json, Map, Value};
use std::time::Duration;
use tokio::time::timeout;

const LOGOUT_TIMEOUT: Duration = Duration::from_secs(5);

impl MaxClient {
    pub async fn logout(&self) -> ClientResult<Response> {
        self.logout_with_push_token(None).await
    }

    pub async fn logout_with_push_token(&self, push_token: Option<&str>) -> ClientResult<Response> {
        let (has_hook, is_connected, is_synced, expected_generation) = {
            let state = self.state.lock().await;
            (
                state.remote_call_hook.is_some(),
                state.writer_tx.is_some() && !state.is_closed,
                state.is_synced,
                state.generation,
            )
        };

        if !has_hook && (!is_connected || !is_synced) {
            self.disconnect_if_generation(Some(expected_generation)).await;
            return Err(Error::NotConnected);
        }

        let mut payload = Map::new();
        if let Some(pt) = push_token.filter(|s| !s.is_empty()) {
            payload.insert("pushToken".into(), json!(pt));
        }

        struct LogoutGuard {
            client: MaxClient,
            expected_generation: Option<u64>,
            active: bool,
        }

        impl Drop for LogoutGuard {
            fn drop(&mut self) {
                if self.active {
                    let client = self.client.clone();
                    let expected_generation = self.expected_generation;
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            client.disconnect_if_generation(expected_generation).await;
                        });
                    }
                }
            }
        }

        let expected_gen_opt = (!has_hook).then_some(expected_generation);
        let mut logout_guard = LogoutGuard {
            client: self.clone(),
            expected_generation: expected_gen_opt,
            active: true,
        };

        let resp = match timeout(
            LOGOUT_TIMEOUT,
            self.send_and_wait_with_generation(20, Value::Object(payload), 0, expected_gen_opt),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(Error::RequestTimeout(LOGOUT_TIMEOUT)),
        };

        logout_guard.active = false;
        self.disconnect_if_generation(expected_gen_opt).await;
        resp
    }

    pub async fn get_sessions(&self) -> ClientResult<Response> {
        self.send_and_wait(96, json!({}), 0).await
    }

    pub async fn close_all_sessions(&self) -> ClientResult<Response> {
        self.send_and_wait(97, json!({}), 0).await
    }

    pub async fn update_profile(
        &self,
        first_name: String,
        last_name: String,
        description: Option<String>,
        avatar_token: Option<String>,
    ) -> ClientResult<Response> {
        let mut payload = Map::new();

        payload.insert("firstName".into(), json!(first_name));
        payload.insert("lastName".into(), json!(last_name));

        if let Some(d) = description {
            payload.insert("description".into(), json!(d));
        }

        if let Some(t) = avatar_token {
            payload.insert("photoToken".into(), json!(t));
            payload.insert("avatarType".into(), json!("USER_AVATAR"));
        }

        self.send_and_wait(16, Value::Object(payload), 0).await
    }

    pub async fn set_profile_photo(
        &self,
        photo_token: String,
    ) -> ClientResult<Response> {
        let payload = json!({
            "photoToken": photo_token,
            "avatarType": "USER_AVATAR",
        });
        self.send_and_wait(16, payload, 0).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WriteCommand;
    use tokio::sync::mpsc;

    async fn mock_client(synced: bool) -> (MaxClient, mpsc::Receiver<WriteCommand>) {
        let client = MaxClient::new();
        let (writer, commands) = mpsc::channel::<WriteCommand>(4);
        let mut state = client.state.lock().await;
        state.is_closed = false;
        state.is_synced = synced;
        state.writer_tx = Some(writer);
        drop(state);
        (client, commands)
    }

    #[tokio::test]
    async fn logout_requires_synced_session() {
        let (client, mut commands) = mock_client(false).await;
        let res = client.logout().await;
        assert!(matches!(res, Err(Error::NotConnected)));
        assert!(commands.try_recv().is_err());
        assert!(!client.is_connected().await);
    }

    #[tokio::test]
    async fn logout_with_push_token_sends_opcode_20_and_disconnects() {
        let (client, mut commands) = mock_client(true).await;
        let pending = client.state.lock().await.pending.clone();
        tokio::spawn(async move {
            if let Some(command) = commands.recv().await {
                let req = command.request;
                assert_eq!(req.opcode, 20);
                assert_eq!(req.payload["pushToken"], "push-abc");
                command.done.send(Ok(())).unwrap();
                pending.lock().unwrap().remove(&req.seq).unwrap().send(Ok(Response {
                    ver: req.ver,
                    cmd: req.cmd,
                    seq: req.seq,
                    opcode: req.opcode,
                    payload: json!({}),
                })).unwrap();
            }
        });

        let resp = client.logout_with_push_token(Some("push-abc")).await.unwrap();
        assert_eq!(resp.opcode, 20);
        assert!(!client.is_connected().await);
        assert!(!client.is_synced().await);
    }
}
