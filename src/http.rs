//! The door for the programs of this host: REST and MCP over HTTP, with one check of the token before both.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::OnceCell;

use crate::config::Access;
use crate::error::without_secrets;
use crate::store::Store;
use crate::tools::{Tools, envelope, list};
use crate::{Error, Result, mcp};

/// The largest memory, even with every letter escaped.
const BODY_MAX: usize = 256 * 1024;

#[derive(Debug)]
struct Door {
    access: Access,
    /// Opened with the first request that needs it: the server may start before its database.
    store: OnceCell<Store>,
}

impl Door {
    async fn store(&self) -> Result<&Store> {
        self.store.get_or_try_init(|| self.access.open_with_model()).await
    }

    /// Nobody is the owner here: any program of this host can reach the port, also one of another user.
    async fn sign_in(&self, headers: &HeaderMap) -> Result<Tools> {
        let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
        let token = header(AUTHORIZATION.as_str()).and_then(|value| value.strip_prefix("Bearer "));
        let token = token.ok_or(Error::TokenRefused)?;
        let store = self.store().await?.clone().sign_in(token).await?;
        Ok(Tools::signed_in(self.access.clone(), store, header("lams-session").map(str::to_owned)))
    }
}

/// Until the process is asked to end; what has begun is finished.
pub async fn serve(address: SocketAddr, access: Access) -> Result<()> {
    if !address.ip().is_loopback() {
        return Err(Error::invalid("listen", "it is not a loopback address, and the tokens are sent in the clear"));
    }
    let failed = |error: std::io::Error| Error::invalid("listen", error.to_string());
    let listener = TcpListener::bind(address).await.map_err(failed)?;
    let mut terminated = signal(SignalKind::terminate()).map_err(failed)?;
    eprintln!("{}", json!({ "listening": listener.local_addr().map_err(failed)? }));
    let ended = async move {
        tokio::select! {
            _ = terminated.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    let door = Arc::new(Door { access, store: OnceCell::new() });
    axum::serve(listener, router(door)).with_graceful_shutdown(ended).await.map_err(failed)
}

fn router(door: Arc<Door>) -> Router {
    // Without sessions: a revoked token must stop working at once, not when its session ends.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(BODY_MAX)
        .enforce_origin_validation();
    let mcp =
        StreamableHttpService::new(|| Ok(mcp::Server::new(None)), Arc::new(NeverSessionManager::default()), config);
    Router::new()
        .route("/v1/tools", get(async || answer(&Ok(json!(list())))))
        .route("/v1/{tool}", post(call))
        .route_service("/mcp", mcp)
        .layer(from_fn_with_state(door.clone(), signed_in))
        .route("/health", get(health))
        .fallback(async || {
            let nothing = answer(&Err(Error::invalid("path", "there is nothing here")));
            (StatusCode::NOT_FOUND, nothing).into_response()
        })
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(door)
}

async fn signed_in(State(door): State<Arc<Door>>, mut request: Request, next: Next) -> Response {
    match door.sign_in(request.headers()).await {
        Ok(tools) => {
            request.extensions_mut().insert(Arc::new(tools));
            next.run(request).await
        }
        Err(error) => answer(&Err(error)),
    }
}

async fn call(Path(tool): Path<String>, Extension(tools): Extension<Arc<Tools>>, body: Bytes) -> Response {
    let body = if body.is_empty() { &b"{}"[..] } else { &body };
    let result = match serde_json::from_slice(body) {
        Ok(arguments) => tools.call(&tool, arguments).await,
        Err(error) => Err(Error::invalid("arguments", without_secrets(&error.to_string()))),
    };
    answer(&result)
}

async fn health(State(door): State<Arc<Door>>) -> Response {
    let alive = async { door.store().await?.ping().await };
    answer(&alive.await.map(|()| json!({ "database": "reachable" })))
}

/// The envelope tells the whole story; the status is for clients that look at nothing else.
fn answer(result: &Result<Value>) -> Response {
    let status = result.as_ref().map_or_else(status, |_| StatusCode::OK);
    let mut response = (status, [(CONTENT_TYPE, "application/json")], envelope(result).to_string()).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(WWW_AUTHENTICATE, axum::http::HeaderValue::from_static("Bearer"));
    }
    response
}

fn status(error: &Error) -> StatusCode {
    match error {
        Error::TokenRefused => StatusCode::UNAUTHORIZED,
        Error::Forbidden { .. } => StatusCode::FORBIDDEN,
        Error::NotFound(_) | Error::ProjectNotFound(_) => StatusCode::NOT_FOUND,
        Error::Forgotten(_) => StatusCode::GONE,
        Error::RevisionConflict { .. }
        | Error::TopicTaken { .. }
        | Error::ProjectAmbiguous { .. }
        | Error::ProjectUnresolved { .. } => StatusCode::CONFLICT,
        Error::NotEnglish { .. }
        | Error::SecretFound { .. }
        | Error::InjectionFound { .. }
        | Error::Invalid { .. }
        | Error::RepositoryUnreadable { .. } => StatusCode::BAD_REQUEST,
        Error::DatabaseUnavailable(_) | Error::NotInitialized => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
