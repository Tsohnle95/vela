//! Authenticated HTTP/WebSocket connection to one DSH web process.
//!
//! Authentication is a signed API cookie minted by `GET /connect`; there is no
//! `Authorization` header. The cookie is held in memory only and re-minted
//! whenever the peer is gone (`401`).

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;

use crate::error::{DshError, RemoteError};
use crate::process::DshEndpoint;

const SET_COOKIE_PREFIX: &str = "dsh-auth-";

/// One authenticated DSH connection.
///
/// Cheap to clone; all clones share the in-memory cookie jar. A single
/// [`crate::Mux`] should own the `/api/remote.mux` socket for this connection,
/// because a peer owns exactly one socket.
#[derive(Clone)]
pub struct DshConnection {
    base: Url,
    token: Arc<str>,
    interactions: Arc<str>,
    http: Client,
    cookie: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for DshConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DshConnection")
            .field("base", &self.base)
            .field(
                "authenticated",
                &self.cookie.try_lock().map(|c| c.is_some()),
            )
            .finish_non_exhaustive()
    }
}

impl DshConnection {
    /// Build a connection for a process endpoint.
    pub fn from_endpoint(endpoint: &DshEndpoint) -> Result<Self, DshError> {
        Self::new(endpoint.base_url(), endpoint.token.clone())
    }

    /// Build a connection from an origin and launch token. Any query or
    /// fragment on `base` is dropped so the launch token never becomes part of
    /// an API URL.
    pub fn new(mut base: Url, token: impl Into<String>) -> Result<Self, DshError> {
        base.set_query(None);
        base.set_fragment(None);
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| {
                DshError::transport(format!("building HTTP client failed: {error}"))
            })?;
        Ok(Self {
            base,
            token: Arc::from(token.into()),
            interactions: Arc::from("answer"),
            http,
            cookie: Arc::new(Mutex::new(None)),
        })
    }

    /// Override the `/connect` `interactions` declaration. DSH requires
    /// `answer` for forwarded approval/question waterfalls; the default is
    /// already `answer`.
    pub fn with_interactions(mut self, interactions: impl Into<String>) -> Self {
        self.interactions = Arc::from(interactions.into());
        self
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// The mux WebSocket URL for this connection (`/api/remote.mux`).
    pub fn ws_mux_url(&self) -> Result<Url, DshError> {
        let mut url = self.base.clone();
        let scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            other => {
                return Err(DshError::protocol(format!(
                    "connection base has unsupported scheme {other:?}"
                )));
            }
        };
        url.set_scheme(scheme)
            .map_err(|_| DshError::protocol("could not build the mux WebSocket URL"))?;
        url.set_path("/api/remote.mux");
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    async fn auth_cookie(&self) -> Option<String> {
        self.cookie.lock().await.clone()
    }

    /// The currently cached `Cookie` header value, if any.
    pub async fn cached_cookie(&self) -> Option<String> {
        self.auth_cookie().await
    }

    /// Forget the cached cookie. The next call to [`Self::ensure_authenticated`]
    /// or [`Self::rpc`] will mint a new one.
    pub async fn invalidate_auth(&self) {
        *self.cookie.lock().await = None;
    }

    /// Force a fresh `/connect` exchange and return its `Cookie` header value.
    ///
    /// The mux calls this for every socket (re)open because closing a socket
    /// deletes its peer.
    pub async fn authenticate(&self) -> Result<String, DshError> {
        let mut slot = self.cookie.lock().await;
        let cookie = self.fetch_cookie().await?;
        *slot = Some(cookie.clone());
        Ok(cookie)
    }

    /// Return the cached cookie, minting one on first use.
    pub async fn ensure_authenticated(&self) -> Result<String, DshError> {
        let mut slot = self.cookie.lock().await;
        if let Some(cookie) = slot.as_ref() {
            return Ok(cookie.clone());
        }
        let cookie = self.fetch_cookie().await?;
        *slot = Some(cookie.clone());
        Ok(cookie)
    }

    async fn fetch_cookie(&self) -> Result<String, DshError> {
        let mut url = self.base.join("connect").map_err(|error| {
            DshError::protocol(format!("building /connect URL failed: {error}"))
        })?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("token", &self.token);
            query.append_pair("interactions", &self.interactions);
        }
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|error| DshError::transport(format!("GET /connect failed: {error}")))?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(DshError::unauthenticated(
                "the launch token was rejected by /connect",
            ));
        }
        if status == StatusCode::FORBIDDEN {
            return Err(DshError::fence(
                "the /connect request was rejected by the browser-trust fence",
            ));
        }
        if !status.is_redirection() && !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(DshError::from_http_status(
                status.as_u16(),
                "/connect",
                &body,
            ));
        }
        let cookie = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|value| {
                let pair = value.split(';').next()?.trim();
                let (name, value) = pair.split_once('=')?;
                if name.starts_with(SET_COOKIE_PREFIX) && !value.is_empty() {
                    Some(format!("{name}={value}"))
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                DshError::protocol("/connect did not return a dsh-auth Set-Cookie header")
            })?;
        Ok(cookie)
    }

    /// POST one `client-request` envelope and return `result.value`.
    pub async fn rpc_value(&self, endpoint: &str, args: Value) -> Result<Value, DshError> {
        self.rpc_value_with_retry(endpoint, args, true).await
    }

    async fn rpc_value_with_retry(
        &self,
        endpoint: &str,
        args: Value,
        allow_reauth: bool,
    ) -> Result<Value, DshError> {
        let cookie = self.ensure_authenticated().await?;
        match self.post_rpc(endpoint, &args, &cookie).await {
            Err(DshError::Unauthenticated { .. }) if allow_reauth => {
                self.invalidate_auth().await;
                let cookie = self.authenticate().await?;
                self.post_rpc(endpoint, &args, &cookie).await
            }
            other => other,
        }
    }

    /// Typed unary RPC. `args` is the Remote method's named-argument object
    /// (DSH wraps it in `payload.args`).
    pub async fn rpc<A, R>(&self, endpoint: &str, args: &A) -> Result<R, DshError>
    where
        A: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let args = serde_json::to_value(args).map_err(|error| {
            DshError::protocol(format!("serializing {endpoint} arguments failed: {error}"))
        })?;
        let value = self.rpc_value(endpoint, args).await?;
        serde_json::from_value(value).map_err(|error| {
            DshError::protocol(format!(
                "{endpoint} returned a value that does not match its typed response: {error}"
            ))
        })
    }

    async fn post_rpc(
        &self,
        endpoint: &str,
        args: &Value,
        cookie: &str,
    ) -> Result<Value, DshError> {
        let url = self
            .base
            .join(&format!("api/{endpoint}"))
            .map_err(|error| {
                DshError::protocol(format!("building /api/{endpoint} failed: {error}"))
            })?;
        let rpc_id = uuid::Uuid::new_v4().to_string();
        let request = json!({
            "type": "client-request",
            "rpcId": rpc_id,
            "method": endpoint,
            "payload": { "args": args },
        });
        let response = self
            .http
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .header(COOKIE, cookie)
            .json(&request)
            .send()
            .await
            .map_err(|error| {
                DshError::transport(format!("POST /api/{endpoint} failed: {error}"))
            })?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            let body = response.text().await.unwrap_or_default();
            return Err(DshError::from_http_status(401, endpoint, &body));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(DshError::from_http_status(status.as_u16(), endpoint, &body));
        }
        let body = response.bytes().await.map_err(|error| {
            DshError::transport(format!("reading /api/{endpoint} failed: {error}"))
        })?;
        let envelope: Value = serde_json::from_slice(&body).map_err(|error| {
            DshError::protocol(format!("{endpoint} returned invalid JSON: {error}"))
        })?;
        parse_server_response(endpoint, &rpc_id, envelope)
    }
}

fn parse_server_response(
    endpoint: &str,
    expected_rpc_id: &str,
    envelope: Value,
) -> Result<Value, DshError> {
    let object = envelope
        .as_object()
        .ok_or_else(|| DshError::protocol(format!("{endpoint} response was not a JSON object")))?;
    if object.get("type").and_then(Value::as_str) != Some("server-response") {
        return Err(DshError::protocol(format!(
            "{endpoint} response was not a server-response envelope"
        )));
    }
    let rpc_id = object
        .get("rpcId")
        .and_then(Value::as_str)
        .ok_or_else(|| DshError::protocol(format!("{endpoint} response had no rpcId")))?;
    if rpc_id != expected_rpc_id {
        return Err(DshError::protocol(format!(
            "{endpoint} response rpcId {rpc_id:?} did not match the request"
        )));
    }
    let result = object
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| DshError::protocol(format!("{endpoint} response had no result object")))?;
    match result.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(result.get("value").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let error: RemoteError =
                serde_json::from_value(result.get("error").cloned().ok_or_else(|| {
                    DshError::protocol(format!("{endpoint} failure had no error"))
                })?)
                .map_err(|error| {
                    DshError::protocol(format!("{endpoint} failure had an invalid error: {error}"))
                })?;
            Err(DshError::Gateway {
                code: error.code,
                message: error.message,
                details: error.details,
            })
        }
        None => Err(DshError::protocol(format!(
            "{endpoint} result had no boolean ok field"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_response_requires_matching_rpc_id() {
        let envelope = json!({
            "type": "server-response",
            "rpcId": "other",
            "result": { "ok": true, "value": 1 }
        });
        assert!(matches!(
            parse_server_response("session/list", "expected", envelope),
            Err(DshError::Protocol(_))
        ));
    }

    #[test]
    fn server_response_maps_remote_failure_to_gateway() {
        let envelope = json!({
            "type": "server-response",
            "rpcId": "r",
            "result": { "ok": false, "error": {
                "code": "session/not-found",
                "message": "nope",
                "details": {}
            }}
        });
        match parse_server_response("session/state", "r", envelope) {
            Err(DshError::Gateway { code, message, .. }) => {
                assert_eq!(code, "session/not-found");
                assert_eq!(message, "nope");
            }
            other => panic!("expected Gateway, got {other:?}"),
        }
    }
}
