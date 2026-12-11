//! The fetch service: the one part of this app that reaches the open internet,
//! and it holds no credentials, database or disk, and fetches only from public
//! hosts ([`messages::link_fetch::public_host`]), so a hostile page finds
//! nothing behind it. A service rather than a job, because a reader taps and
//! waits.
//!
//!     POST /fetch   {"url": "https://…"}
//!       200 + image bytes   a picture, with its Content-Type
//!       204                 reached it; not a picture we may inline
//!       502                 could not reach it, or it broke the limits

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use messages::link_fetch::{Limits, fetch_picture};
use serde::Deserialize;
use tracing_subscriber::EnvFilter;
use url::Url;

#[derive(Clone)]
struct Svc {
    client: reqwest::Client,
    limits: Limits,
}

#[derive(Deserialize)]
struct FetchRequest {
    url: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // A user agent, since the other end sees it.
    let client = reqwest::Client::builder()
        // Each fetch also carries its own whole-request deadline (link_fetch).
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(120))
        .user_agent("xinutec-messages/1.0 (link preview; one fetch per link, on request)")
        // Three hops, each to a public host: a redirect is a stranger's word
        // too.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 {
                attempt.error("too many redirects")
            } else if !messages::link_fetch::public_host(attempt.url()) {
                attempt.error("a redirect to a host that is not public")
            } else {
                attempt.follow()
            }
        }))
        .build()?;

    let port: u16 = match std::env::var("PORT") {
        Ok(p) => p.parse().context("PORT must be a port number")?,
        Err(_) => 8080,
    };
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/fetch", post(fetch))
        .with_state(Svc {
            client,
            limits: Limits::default(),
        });

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("link fetcher listening on {port}; no database, no volume, no credentials");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn fetch(State(svc): State<Svc>, Json(req): Json<FetchRequest>) -> Response {
    let Ok(url) = Url::parse(&req.url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Its own rule, rather than trusting the caller: http(s) only.
    if !matches!(url.scheme(), "http" | "https") {
        return StatusCode::BAD_REQUEST.into_response();
    }

    match fetch_picture(&svc.client, &url, svc.limits).await {
        Ok(Some((bytes, content_type))) => {
            tracing::info!("fetched {} bytes of {content_type}", bytes.len());
            // A reply to the web pod, which stores and serves the bytes itself; no browser sees this one.
            // dev-lint: allow-bytes-uncached (above) dev-lint: allow-served-type-unsandboxed (above)
            ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
        }
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            // The reason travels back to be logged.
            tracing::info!("could not fetch: {e}");
            (StatusCode::BAD_GATEWAY, e.to_string()).into_response()
        }
    }
}

/// Resolves when the platform asks us to stop, so `serve` finishes the requests
/// already in flight instead of dropping them on every rollout. A handler that
/// fails to install is logged and never fires: losing a clean stop is no reason
/// to refuse to run.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let sigterm = async {
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!("cannot listen for SIGTERM, shutdown will not be graceful: {e:#}");
                std::future::pending::<()>().await;
            }
        }
    };
    let sigint = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::error!("cannot listen for ctrl-c: {e:#}");
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        () = sigterm => tracing::info!("SIGTERM — draining in-flight requests"),
        () = sigint => tracing::info!("interrupted — draining in-flight requests"),
    }
}
