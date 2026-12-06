//! The API surface, through the real router.
//!
//! That a request reaches the handlers, and that `routes::mod` puts the auth
//! extractor in front of every route that needs one.
//!
//! Only `sessions` is used, and every case is decided before the handler reads
//! the archive; the `is_status` guard is tested in `tests/archive.rs`, which
//! empties this same database when it seeds. Skipped without
//! `MESSAGES_TEST_DATABASE_URL`, except in CI.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use messages::session::{self, UserSession};
use messages::state::AppState;
use sqlx::MySqlPool;
use sqlx::mysql::MySqlPoolOptions;
use tower::ServiceExt;

#[path = "support/database.rs"]
mod database;
#[path = "support/config.rs"]
mod support;

/// The secret `support::config` signs with.
const SECRET: &str = "test session secret";

async fn pool() -> Option<MySqlPool> {
    let url = database::database_url()?;
    let pool = MySqlPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect to MESSAGES_TEST_DATABASE_URL");
    messages::db::ensure_schema(&pool)
        .await
        .expect("sessions table");
    Some(pool)
}

fn app(pool: MySqlPool) -> axum::Router {
    messages::routes::router(AppState::new(
        pool,
        support::config(),
        reqwest::Client::new(),
        None,
    ))
}

async fn go(pool: &MySqlPool, method: &str, uri: &str, cookie: Option<&str>) -> StatusCode {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(c) = cookie {
        req = req.header("cookie", format!("{}={c}", session::COOKIE_NAME));
    }
    let body = if method == "POST" {
        Body::from(r#"{"text":"hello"}"#)
    } else {
        Body::empty()
    };
    let req = req
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    app(pool.clone()).oneshot(req).await.unwrap().status()
}

async fn signed_in(pool: &MySqlPool) -> String {
    session::create_session(
        pool,
        SECRET,
        &UserSession {
            user_id: "user".to_string(),
            display_name: "User".to_string(),
        },
    )
    .await
    .expect("create session")
}

/// The 200 half of `/healthz/deep`, which needs a database;
/// `tests/deep_health.rs` has the 503.
#[tokio::test]
async fn a_reachable_archive_reports_itself_healthy() {
    let Some(pool) = pool().await else { return };
    assert_eq!(
        go(&pool, "GET", "/healthz/deep", None).await,
        StatusCode::OK
    );
}

/// Every API route requires a session.
#[tokio::test]
async fn every_api_route_refuses_a_request_with_no_cookie() {
    let Some(pool) = pool().await else { return };
    for (method, uri) in [
        ("GET", "/api/me"),
        ("GET", "/api/conversations"),
        ("GET", "/api/conversations/irc/7/messages"),
        ("GET", "/api/search?q=hello"),
        ("GET", "/api/attachments/1"),
        ("GET", "/api/link-previews/1/image"),
        ("POST", "/api/conversations/irc/7/send"),
        ("GET", "/api/notifications"),
        ("GET", "/api/notifications/rules"),
        ("PUT", "/api/notifications/rules"),
    ] {
        assert_eq!(
            go(&pool, method, uri, None).await,
            StatusCode::UNAUTHORIZED,
            "{method} {uri} did not require a session"
        );
    }
}

#[tokio::test]
async fn a_forged_cookie_is_refused_like_no_cookie_at_all() {
    let Some(pool) = pool().await else { return };
    // A plausible id with a signature this secret never produced.
    let forged = format!("{}.{}", "a".repeat(64), "0".repeat(64));
    assert_eq!(
        go(&pool, "GET", "/api/me", Some(&forged)).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_real_session_gets_in() {
    let Some(pool) = pool().await else { return };
    let cookie = signed_in(&pool).await;
    assert_eq!(
        go(&pool, "GET", "/api/me", Some(&cookie)).await,
        StatusCode::OK
    );
}

/// The allow-list is the app's boundary on every request, not only at sign-in:
/// someone taken off it is out at once, though their session has not expired.
#[tokio::test]
async fn a_session_ends_when_its_user_leaves_the_allow_list() {
    let Some(pool) = pool().await else { return };
    let cookie = session::create_session(
        &pool,
        SECRET,
        &UserSession {
            user_id: "removed".to_string(),
            display_name: "Removed".to_string(),
        },
    )
    .await
    .expect("create session");
    assert_eq!(
        go(&pool, "GET", "/api/me", Some(&cookie)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        go(&pool, "GET", "/api/conversations", Some(&cookie)).await,
        StatusCode::FORBIDDEN
    );
}

/// A cursor this server did not give, and a switch that does not exist, are
/// refused rather than read as something else.
#[tokio::test]
async fn notifications_refuse_what_they_cannot_read() {
    let Some(pool) = pool().await else { return };
    let cookie = signed_in(&pool).await;
    assert_eq!(
        go(
            &pool,
            "GET",
            "/api/notifications?since=garbage",
            Some(&cookie)
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    let put = |body: &'static str| {
        Request::builder()
            .method("PUT")
            .uri("/api/notifications/rules")
            .header("cookie", format!("{}={cookie}", session::COOKIE_NAME))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let refused = app(pool.clone())
        .oneshot(put(
            r#"[{"origin":"telegram","kind":"mention","enabled":true}]"#,
        ))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let taken = app(pool.clone())
        .oneshot(put(r#"[{"origin":"irc","kind":"mention","enabled":true}]"#))
        .await
        .unwrap();
    assert_eq!(taken.status(), StatusCode::OK);
}

/// An unknown origin is a 404. Signed in, so it cannot pass as a 401. The name
/// must never become a real origin.
#[tokio::test]
async fn an_unknown_origin_is_not_found() {
    let Some(pool) = pool().await else { return };
    let cookie = signed_in(&pool).await;
    assert_eq!(
        go(
            &pool,
            "GET",
            "/api/conversations/carrier-pigeon/7/messages",
            Some(&cookie)
        )
        .await,
        StatusCode::NOT_FOUND
    );
}

/// Google Chat cannot be sent to: it is an import. Telegram and Signal refuse an
/// id that names no conversation. These are real origins: the claim is that a
/// known origin refuses, not that the route is missing.
#[tokio::test]
async fn sending_is_refused_for_gchat_and_for_no_conversation() {
    let Some(pool) = pool().await else { return };
    let cookie = signed_in(&pool).await;
    for origin in ["gchat", "telegram", "signal"] {
        assert_eq!(
            go(
                &pool,
                "POST",
                &format!("/api/conversations/{origin}/x/send"),
                Some(&cookie)
            )
            .await,
            StatusCode::NOT_FOUND,
            "{origin} was allowed to send"
        );
    }
}

/// Health needs no session; a probe has no cookie.
#[tokio::test]
async fn healthz_needs_no_session() {
    let Some(pool) = pool().await else { return };
    assert_eq!(go(&pool, "GET", "/healthz", None).await, StatusCode::OK);
}

/// A picture the archive holds never changes under its id, so the client keeps
/// it: going back to a thread must not fetch every picture again. Private, since
/// only a signed-in reader may see it. Served in parts too, for video.
#[tokio::test]
async fn a_held_file_is_kept_by_the_client_and_served_in_parts() {
    let Some(pool) = pool().await else { return };
    let dir = std::env::temp_dir().join(format!("messages-held-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("held.png"), b"not really a png").unwrap();
    let hash = format!("{:064}", std::process::id());
    sqlx::query(
        "INSERT INTO link_images (url_hash, url, state, content_type, stored_name)
         VALUES (?, 'https://example.org/p.png', 'ok', 'image/png', 'held.png')
         ON DUPLICATE KEY UPDATE state = 'ok', stored_name = 'held.png'",
    )
    .bind(&hash)
    .execute(&pool)
    .await
    .unwrap();
    let cookie = signed_in(&pool).await;
    let app = messages::routes::router(AppState::new(
        pool,
        messages::config::Config {
            link_images_dir: dir.to_string_lossy().into_owned(),
            ..support::config()
        },
        reqwest::Client::new(),
        None,
    ));
    let get = |range: Option<&str>| {
        let mut req = Request::get(format!("/api/link-images/{hash}"))
            .header("cookie", format!("{}={cookie}", session::COOKIE_NAME));
        if let Some(range) = range {
            req = req.header("range", range);
        }
        app.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let res = get(None).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=31536000, immutable")
    );
    assert_eq!(
        res.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    // A part, as a video player asks for one: without it a video cannot seek,
    // and Safari will not play it at all.
    let res = get(Some("bytes=4-9")).await.unwrap();
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
    assert_eq!(&body[..], b"really");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A held file's type is the sender's word, so nothing held may run as this
/// site: every one is sandboxed and never sniffed, and any type a browser could
/// execute or render as a page is a download rather than a page.
#[tokio::test]
async fn a_held_file_cannot_run_as_this_site() {
    let Some(pool) = pool().await else { return };
    let dir = std::env::temp_dir().join(format!("messages-hostile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("held"), b"<script>fetch('/api/me')</script>").unwrap();
    let cookie = signed_in(&pool).await;
    let app = messages::routes::router(AppState::new(
        pool.clone(),
        messages::config::Config {
            link_images_dir: dir.to_string_lossy().into_owned(),
            ..support::config()
        },
        reqwest::Client::new(),
        None,
    ));
    for (i, (content_type, inline)) in [
        ("text/html", false),
        ("image/svg+xml", false),
        ("application/xhtml+xml", false),
        ("application/pdf", false),
        ("image/png", true),
        ("video/mp4", true),
        ("audio/aac", true),
        ("text/plain", true),
    ]
    .into_iter()
    .enumerate()
    {
        let hash = format!("{:060}{i:04}", std::process::id());
        sqlx::query(
            "INSERT INTO link_images (url_hash, url, state, content_type, stored_name)
             VALUES (?, 'https://example.org/x', 'ok', ?, 'held')
             ON DUPLICATE KEY UPDATE state = 'ok', content_type = VALUES(content_type),
                                     stored_name = 'held'",
        )
        .bind(&hash)
        .bind(content_type)
        .execute(&pool)
        .await
        .unwrap();
        let req = Request::get(format!("/api/link-images/{hash}"))
            .header("cookie", format!("{}={cookie}", session::COOKIE_NAME))
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{content_type}");
        let header = |name: &str| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            header("x-content-type-options").as_deref(),
            Some("nosniff"),
            "{content_type}"
        );
        assert_eq!(
            header("content-security-policy").as_deref(),
            Some("sandbox"),
            "{content_type}"
        );
        assert_eq!(
            header("content-disposition").as_deref(),
            (!inline).then_some("attachment"),
            "{content_type}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A group's picture is the file the ingester keeps for it, typed by its bytes;
/// a name that would leave the directory finds nothing.
#[tokio::test]
async fn a_conversation_shows_the_picture_its_origin_keeps() {
    let Some(pool) = pool().await else { return };
    let dir = std::env::temp_dir().join(format!("messages-avatars-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("avatars")).unwrap();
    std::fs::write(
        dir.join("avatars").join("group:ab_cd="),
        b"\x89PNG\r\n\x1a\nnot really",
    )
    .unwrap();
    let cookie = signed_in(&pool).await;
    let app = messages::routes::router(AppState::new(
        pool,
        messages::config::Config {
            attachments_dir: dir.to_string_lossy().into_owned(),
            ..support::config()
        },
        reqwest::Client::new(),
        None,
    ));
    let get = |id: &str| {
        let req = Request::get(format!("/api/conversations/signal/{id}/avatar"))
            .header("cookie", format!("{}={cookie}", session::COOKIE_NAME))
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(req)
    };
    let res = get("group%3Aab%2Fcd%3D").await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        get("group%3Anobody").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(get("..").await.unwrap().status(), StatusCode::NOT_FOUND);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Recall's transcriber reaches its routes with its token alone; unconfigured,
/// they do not exist.
#[tokio::test]
async fn the_transcriber_routes_take_its_token_and_nothing_else() {
    let Some(pool) = pool().await else { return };
    let ask = |app: axum::Router, token: Option<&str>| {
        let mut req = Request::get("/sync/vocabulary/prompt");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        app.oneshot(req.body(Body::empty()).unwrap())
    };
    let unconfigured = app(pool.clone());
    assert_eq!(
        ask(unconfigured, Some("anything")).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let configured = messages::routes::router(AppState::new(
        pool.clone(),
        messages::config::Config {
            transcriber_token: Some("the-right-token".into()),
            ..support::config()
        },
        reqwest::Client::new(),
        None,
    ));
    assert_eq!(
        ask(configured.clone(), None).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        ask(configured.clone(), Some("the-wrong-token"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // A reader's session is no transcriber.
    let cookie = signed_in(&pool).await;
    let as_reader = Request::get("/sync/vocabulary/prompt")
        .header("cookie", format!("{}={cookie}", session::COOKIE_NAME))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        configured
            .clone()
            .oneshot(as_reader)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // A prefix of the token is not the token.
    assert_eq!(
        ask(configured.clone(), Some("the-right-toke"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let res = ask(configured.clone(), Some("the-right-token"))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 64).await.unwrap();
    assert_eq!(&body[..], br#"{"prompt":null}"#);

    // An outcome that does not read is the runner's mistake, not the server's.
    // Plain text, as the runner sends it.
    let garbled = Request::put("/work/v1/jobs/1/done")
        .header("authorization", "Bearer the-right-token")
        .header("content-type", "text/plain")
        .body(Body::from("not json"))
        .unwrap();
    assert_eq!(
        configured.oneshot(garbled).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
}

/// A used session slides: one a day from expiry, read, lasts a month from now.
#[tokio::test]
async fn a_used_session_lasts_a_month_from_its_last_use() {
    let Some(pool) = pool().await else { return };
    let signed = signed_in(&pool).await;
    let id = session::verify_value(SECRET, &signed).expect("signed cookie");
    let nearly_up = chrono::Utc::now().naive_utc() + chrono::Duration::days(1);
    sqlx::query("UPDATE sessions SET expires_at = ? WHERE id = ?")
        .bind(nearly_up)
        .bind(&id)
        .execute(&pool)
        .await
        .expect("moving the expiry");

    assert!(
        session::renew(&pool, SECRET, &signed)
            .await
            .expect("renewing"),
        "a used session renews"
    );
    assert!(
        !session::renew(&pool, SECRET, &signed)
            .await
            .expect("renewing"),
        "at most hourly"
    );
    let got = session::get_session(&pool, SECRET, &signed)
        .await
        .expect("reading");
    assert_eq!(got.map(|u| u.user_id).as_deref(), Some("user"));
    let (slid,): (chrono::NaiveDateTime,) =
        sqlx::query_as("SELECT expires_at FROM sessions WHERE id = ?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("the session row");
    assert!(
        slid > chrono::Utc::now().naive_utc() + chrono::Duration::days(29),
        "used, the session must last a month from now: {slid}"
    );
}
