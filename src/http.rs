//! The door for the programs of this host: REST and MCP over HTTP, with one check of the token before both.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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

use crate::config::{Access, LazyStore};
use crate::error::without_secrets;
use crate::peer::{self, Identity};
use crate::tools::{Tools, envelope, list};
use crate::{Error, Result, mcp, sync};

/// The largest memory, even with every letter escaped.
const BODY_MAX: usize = 256 * 1024;

/// How long requests may take after the process was asked to end.
const LAST_REQUESTS: Duration = Duration::from_secs(5);

/// Nobody is the owner here: any program of this host can reach the port, also one of another user.
async fn sign_in(store: &LazyStore, headers: &HeaderMap) -> Result<Tools> {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (scheme, token) =
        header(AUTHORIZATION.as_str()).and_then(|value| value.split_once(' ')).ok_or(Error::TokenRefused)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(Error::TokenRefused);
    }
    let signed_in = store.get().await?.clone().sign_in(token.trim()).await?;
    let own = LazyStore::opened(signed_in, store.access().clone());
    Ok(Tools::new(own, None, header("lams-session").map(str::to_owned)))
}

/// How this host keeps up with the others.
#[derive(Debug, Clone)]
pub struct Syncing {
    /// Where the others can call; without it only this host calls them.
    pub listen: Option<SocketAddr>,
    pub every: Duration,
    /// Holds the key of this host.
    pub directory: PathBuf,
}

/// Until the process is asked to end; what has begun may finish.
pub async fn serve(address: SocketAddr, access: Access, syncing: Syncing) -> Result<()> {
    if !address.ip().is_loopback() {
        return Err(Error::invalid("listen", "it is not a loopback address, and the tokens are sent in the clear"));
    }
    let failed = |error: std::io::Error| Error::invalid("listen", error.to_string());
    let listener = TcpListener::bind(address).await.map_err(failed)?;
    let mut terminated = signal(SignalKind::terminate()).map_err(failed)?;
    let store = Arc::new(LazyStore::new(access));
    let (arrived, arrivals) = tokio::sync::mpsc::channel(1);
    let mut said = json!({ "listening": listener.local_addr().map_err(failed)? });
    if let Some(address) = syncing.listen {
        let acceptor = peer::acceptor(&Identity::of(&syncing.directory)?)?;
        let router = sync::router(store.clone(), arrived.clone());
        let listener = peer::listen(address).await;
        match &listener {
            Ok(listener) => said["peers"] = json!(listener.local_addr().map_err(failed)?),
            // The private network may come up later. The agents of this host do not wait for it.
            Err(error) => said["peers_error"] = json!(format!("{error}; it is tried again until it works")),
        }
        tokio::spawn(async move { peer::serve(peer::listen_at_last(address, listener).await, acceptor, router).await });
    }
    eprintln!("{said}");
    tokio::spawn(sync::keep_up(store.clone(), syncing.directory, syncing.every, arrived));
    tokio::spawn(sync::understand(store.clone(), arrivals));
    let (end, ended) = tokio::sync::oneshot::channel::<()>();
    let router = router(address, store);
    let serving = axum::serve(listener, router).with_graceful_shutdown(async { _ = ended.await });
    let asked_to_end = async move {
        tokio::select! {
            _ = terminated.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        _ = end.send(());
        // A client that never finishes its request must not keep the process alive.
        tokio::time::sleep(LAST_REQUESTS).await;
    };
    tokio::select! {
        served = serving => served.map_err(failed),
        () = asked_to_end => Ok(()),
    }
}

fn router(address: SocketAddr, store: Arc<LazyStore>) -> Router {
    // Without sessions: a revoked token must stop working at once, not when its session ends.
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(BODY_MAX)
        .with_allowed_hosts(["localhost".to_owned(), address.ip().to_string()])
        .enforce_origin_validation();
    let mcp =
        StreamableHttpService::new(|| Ok(mcp::Server::new(None)), Arc::new(NeverSessionManager::default()), config);
    Router::new()
        .route("/v1/tools", get(async || answer(&Ok(json!(list())))))
        .route("/v1/{tool}", post(call))
        .route_service("/mcp", mcp)
        .layer(from_fn_with_state(store.clone(), signed_in))
        .route("/health", get(health))
        .fallback(async || {
            let nothing = answer(&Err(Error::invalid("path", "there is nothing here")));
            (StatusCode::NOT_FOUND, nothing).into_response()
        })
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(store)
}

async fn signed_in(State(store): State<Arc<LazyStore>>, mut request: Request, next: Next) -> Response {
    match sign_in(&store, request.headers()).await {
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

async fn health(State(store): State<Arc<LazyStore>>) -> Response {
    let alive = async { store.get().await?.ping().await };
    answer(&alive.await.map(|()| json!({ "database": "reachable" })))
}

/// The envelope tells the whole story; the status is for clients that look at nothing else.
pub(crate) fn answer(result: &Result<Value>) -> Response {
    let status = result.as_ref().map_or_else(status, |_| StatusCode::OK);
    let mut response = (status, [(CONTENT_TYPE, "application/json")], envelope(result).to_string()).into_response();
    if matches!(result, Err(Error::TokenRefused)) {
        response.headers_mut().insert(WWW_AUTHENTICATE, axum::http::HeaderValue::from_static("Bearer"));
    }
    response
}

fn status(error: &Error) -> StatusCode {
    match error {
        Error::TokenRefused | Error::PeerUnknown | Error::PairingRefused => StatusCode::UNAUTHORIZED,
        Error::Forbidden { .. } => StatusCode::FORBIDDEN,
        Error::NotFound(_) | Error::ProjectNotFound(_) => StatusCode::NOT_FOUND,
        Error::Forgotten(_) => StatusCode::GONE,
        Error::RevisionConflict { .. }
        | Error::TopicTaken { .. }
        | Error::ProjectAmbiguous { .. }
        | Error::ProjectUnresolved { .. }
        | Error::ProtocolMismatch { .. }
        | Error::RevisionDiffers(_) => StatusCode::CONFLICT,
        Error::NotEnglish { .. }
        | Error::SecretFound { .. }
        | Error::InjectionFound { .. }
        | Error::Invalid { .. }
        | Error::RepositoryUnreadable { .. } => StatusCode::BAD_REQUEST,
        Error::DatabaseUnavailable(_) | Error::DatabaseMissing { .. } | Error::NotInitialized | Error::Busy => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
