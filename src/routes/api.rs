//! JSON API. Every route requires a valid session of an allow-listed user (the
//! `AuthUser` extractor).

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::archive;
use crate::avatars;
use crate::error::AppError;
use crate::ids::{SignalRowId, TgRowId};
use crate::link_fetch;
use crate::notify;
use crate::outbox::{Outcome, Queued};
use crate::session::AuthUser;
use crate::state::AppState;
use crate::{signal_send, telegram_send};

// ts-rs copies `///` on exported types into `generated/`, where it is the
// frontend's only documentation; Rust-only notes go in `//`.
/// The signed-in user, as the UI's login gate reads it.
#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct Me {
    user_id: String,
    display_name: String,
}

/// GET /api/me → the current session's user.
pub async fn me(AuthUser(user): AuthUser) -> Json<Me> {
    Json(Me {
        user_id: user.user_id,
        display_name: user.display_name,
    })
}

/// GET /api/conversations → all conversations across all origins.
pub async fn conversations(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
) -> Result<Json<Vec<archive::Conversation>>, AppError> {
    let mut list = archive::list_conversations(&app.pool).await?;
    avatars::attach(&app.cfg, &mut list);
    Ok(Json(list))
}

/// GET /api/conversations/{origin}/{id}/avatar → its picture, where the origin
/// keeps one. The list's `avatar` version goes on the URL, so the picture is
/// kept like any held file and a new one is a new URL.
pub async fn avatar(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path((origin, id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let origin = archive::Origin::parse(&origin).ok_or(AppError::NotFound)?;
    let (path, _) = avatars::find(&app.cfg, origin, &id).ok_or(AppError::NotFound)?;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(AppError::NotFound);
    };
    // The type from the first bytes: the names carry no extension to trust.
    let mut head = [0u8; 12];
    let read = async {
        let mut file = tokio::fs::File::open(&path).await?;
        file.read(&mut head).await
    };
    let n = read.await.map_err(|_| AppError::NotFound)?;
    let ct = avatars::image_type(&head[..n]).to_string();
    let what = format!("{id}'s picture");
    serve_held(
        &what,
        &dir.to_string_lossy(),
        &name.to_string_lossy(),
        Some(ct),
        asked,
    )
    .await
}

#[derive(Deserialize)]
pub struct MessagesQuery {
    /// Opaque cursor from a previous page: its `next_cursor` to continue
    /// backwards, its `prev_cursor` to continue forwards. Absent: the newest page.
    cursor: Option<String>,
    limit: Option<i64>,
    /// `older` (the default), `newer`, or `at`. `newer` is strictly after the
    /// cursor, for scrolling; `at` includes it, for landing. Anything else is
    /// `older`, since absent and misspelled look the same in a query string.
    dir: Option<String>,
    /// Land on the first message of this day: epoch milliseconds for the
    /// reader's local midnight, converted to the origin's unit. Overrides
    /// `cursor`, and leaves `dir` alone so the caller composes a landing from
    /// `older` + `at`.
    on: Option<i64>,
}

/// GET /api/conversations/{origin}/{id}/messages → one page, oldest→newest.
pub async fn messages(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Path((origin, id)): Path<(String, String)>,
    Query(q): Query<MessagesQuery>,
) -> Result<Json<archive::MessagesPage>, AppError> {
    let origin = archive::Origin::parse(&origin).ok_or(AppError::NotFound)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    // A day overrides the cursor; a malformed cursor counts as absent.
    let cursor = match q.on {
        Some(ms) => archive::parse_cursor(&archive::cursor_for_day(origin, ms)),
        None => q.cursor.as_deref().and_then(archive::parse_cursor),
    };
    let dir = match q.dir.as_deref() {
        Some("newer") => archive::PageDir::Newer,
        Some("at") => archive::PageDir::AtAndNewer,
        _ => archive::PageDir::Older,
    };
    let page = archive::messages_page(&app.pool, origin, &id, cursor, limit, dir).await?;
    Ok(Json(page))
}

#[derive(Deserialize)]
pub struct SearchQuery {
    q: String,
    limit: Option<i64>,
    /// Narrow to one conversation; both or neither.
    origin: Option<String>,
    id: Option<String>,
}

/// What became of a link, and the picture's type when there is one.
#[derive(serde::Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct LinkImageState {
    pub state: link_fetch::Outcome,
    pub content_type: Option<String>,
}

/// Serve bytes the archive says it holds.
///
/// By the basename of the stored name under `dir`, so a stored path cannot
/// escape the mount. The row claims the bytes exist, so a missing file means the
/// mount and the archive disagree: logged, and a 404 for the client. Through
/// `ServeFile`, which streams and answers `Range`: a video player asks in parts.
pub(super) async fn serve_held(
    what: &str,
    dir: &str,
    stored: &str,
    content_type: Option<String>,
    asked: HeaderMap,
) -> Result<Response, AppError> {
    let Some(name) = std::path::Path::new(stored).file_name() else {
        tracing::warn!("{what:?}: the stored name names no file: {stored:?}");
        return Err(AppError::NotFound);
    };
    let path = std::path::Path::new(dir).join(name);
    let mut req = axum::http::Request::new(Body::empty());
    *req.headers_mut() = asked;
    let Ok(mut res) = ServeFile::new(&path).oneshot(req).await;
    if res.status() == StatusCode::NOT_FOUND {
        tracing::warn!(
            "{what:?}: recorded as held, but {} is missing",
            path.display()
        );
        return Err(AppError::NotFound);
    }
    // The archive's type, not one guessed from the stored name.
    let ct = content_type
        .and_then(|c| HeaderValue::from_str(&c).ok())
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let headers = res.headers_mut();
    // The type is the sender's word, and these bytes are served as this site:
    // opened, a page would run as the signed-in reader. So nothing is sniffed,
    // everything is sandboxed, and what a browser renders as a page downloads.
    if !shown_in_place(ct.to_str().unwrap_or_default()) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
    headers.insert(header::CONTENT_TYPE, ct);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    // Held bytes never change under their id, so the client keeps them: going
    // back to a thread must not fetch every picture again. Private: they are a
    // signed-in reader's alone.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    Ok(res.map(Body::new))
}

/// Whether a held file of this type opens in place: a picture, a video, a
/// sound or plain text, none of which runs. SVG is a document that can hold
/// script, and a PDF viewer refuses a sandboxed page, so both download.
fn shown_in_place(content_type: &str) -> bool {
    let t = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    (t.starts_with("image/") && !t.starts_with("image/svg"))
        || t.starts_with("video/")
        || t.starts_with("audio/")
        || t == "text/plain"
}

/// Serve what a blob lookup found, or 404 when it found nothing.
async fn serve_found(
    found: Option<(Option<String>, String)>,
    what: impl FnOnce() -> String,
    dir: &str,
    asked: HeaderMap,
) -> Result<Response, AppError> {
    let Some((content_type, stored)) = found else {
        return Err(AppError::NotFound);
    };
    serve_held(&what(), dir, &stored, content_type, asked).await
}

/// GET /api/gchat-attachments/{id} → a Google Chat picture from the PVC.
///
/// Each origin's attachment ids are independent, hence a route per origin.
pub async fn gchat_attachment(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path(id): Path<crate::ids::GchatAttachmentId>,
) -> Result<Response, AppError> {
    serve_found(
        archive::gchat::attachment_blob(&app.pool, id).await?,
        || format!("gchat attachment {id}"),
        &app.cfg.attachments_dir,
        asked,
    )
    .await
}

/// GET /api/attachments/{id} → a Signal attachment from the PVC.
pub async fn attachment(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path(id): Path<crate::ids::SignalAttachmentId>,
) -> Result<Response, AppError> {
    serve_found(
        archive::signal::attachment_blob(&app.pool, id).await?,
        || format!("attachment {id}"),
        &app.cfg.attachments_dir,
        asked,
    )
    .await
}

/// GET /api/link-previews/{id}/image → the picture a Signal link preview carried.
pub async fn link_preview_image(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path(id): Path<crate::ids::SignalPreviewId>,
) -> Result<Response, AppError> {
    serve_found(
        archive::signal::preview_image_blob(&app.pool, id).await?,
        || format!("link preview {id}'s picture"),
        &app.cfg.attachments_dir,
        asked,
    )
    .await
}

/// GET /api/telegram-media/{id} → bytes the archive holds for a Telegram message.
///
/// `{id}` is the message's API id. The join keeps the lookup inside that
/// message's conversation.
pub async fn telegram_media(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path(id): Path<crate::ids::TgRowId>,
) -> Result<Response, AppError> {
    serve_found(
        archive::telegram::media_blob(&app.pool, id).await?,
        || format!("telegram media {id}"),
        &app.cfg.telegram_media_dir,
        asked,
    )
    .await
}

/// GET /api/telegram-media/{id}/state → has it arrived yet?
///
/// Polled by a reader waiting on a requested file; the fetch happens later, in
/// another process.
pub async fn telegram_media_state(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Path(id): Path<crate::ids::TgRowId>,
) -> Result<Json<archive::MediaState>, AppError> {
    match archive::telegram::media_state(&app.pool, id).await? {
        Some(state) => Ok(Json(state)),
        None => Err(AppError::NotFound),
    }
}

/// POST /api/telegram-media/{id}/request → a reader asked for these bytes.
///
/// Queues a row for the Telegram feed, the only process holding a session, and
/// returns. The feed accepts no connections, so it polls. 204 whether or not
/// anything was queued.
pub async fn request_telegram_media(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Path(id): Path<crate::ids::TgRowId>,
) -> Result<StatusCode, AppError> {
    if archive::telegram::request_media(&app.pool, id).await? {
        tracing::info!("telegram media {id} requested");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/link-images/{id} → the picture we hold for a link in a message.
///
/// The reader never contacts the linked server: the bytes come from us or not
/// at all. `id` is the URL's SHA-256, which is also the file name.
pub async fn link_image(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    asked: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let found = archive::links::blob(&app.pool, &id)
        .await?
        .map(|(content_type, stored)| (Some(content_type), stored));
    serve_found(
        found,
        || format!("link image {id}"),
        &app.cfg.link_images_dir,
        asked,
    )
    .await
}

/// POST /api/link-images/{id}/request → a reader tapped "show this picture".
///
/// The browser names a hash, never an address, so this cannot be used as a
/// fetch-anything proxy. 404 when the link was never offered, or its picture is
/// already held.
pub async fn request_link_image(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<LinkImageState>, AppError> {
    let Some(url) = archive::links::offered_url(&app.pool, &id).await? else {
        return Err(AppError::NotFound);
    };
    let url = url::Url::parse(&url).map_err(|_| AppError::NotFound)?;

    // Synchronous: the reader is waiting. The fetch runs in the link-fetch pod.
    let (state, content_type) = link_fetch::resolve_one(
        &app.pool,
        &app.http,
        &app.cfg.link_fetcher_url,
        std::path::Path::new(&app.cfg.link_images_dir),
        &url,
    )
    .await?;
    Ok(Json(LinkImageState {
        state,
        content_type,
    }))
}

/// GET /api/search?q= → substring search across all origins, or inside one
/// conversation with `&origin=&id=`. A partial or unknown scope is a 404 rather
/// than a silent global search.
pub async fn search(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Query(sq): Query<SearchQuery>,
) -> Result<Json<Vec<archive::SearchHit>>, AppError> {
    let limit = sq.limit.unwrap_or(50).clamp(1, 200);
    let q = sq.q.trim();
    if q.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let scope = match (sq.origin.as_deref(), sq.id.as_deref()) {
        (None, None) => archive::SearchScope::Everywhere,
        (Some(o), Some(id)) if !id.is_empty() => {
            let Some(origin) = archive::Origin::parse(o) else {
                return Err(AppError::NotFound);
            };
            archive::SearchScope::Conversation { origin, id }
        }
        _ => return Err(AppError::NotFound),
    };
    Ok(Json(archive::search(&app.pool, q, limit, scope).await?))
}

/// A message to put on IRC or Telegram, as the user.
#[derive(Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SendRequest {
    /// The body only. The recipient comes from the conversation in the URL, so
    /// a request cannot address anyone the archive has not seen.
    pub text: String,
    /// The message this answers, by its `Message.id`, in the same conversation.
    /// Telegram and Signal: IRC has no replies.
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reply_to: Option<String>,
}

/// What happened, in the words of irssi, the Telegram feed or the Signal
/// ingester.
#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(export))]
pub struct SendResult {
    /// True only when the message went: irssi put it on the wire, or Telegram or
    /// Signal took it.
    pub sent: bool,
    /// Why not, or why the outcome is not known yet.
    pub error: Option<String>,
    /// Whether the message is already archived, visible without waiting for the
    /// import. A send can succeed with this false.
    pub archived: bool,
    /// What the reader should still know about a send that went, such as the
    /// members of a Signal group it did not reach.
    pub note: Option<String>,
}

impl SendResult {
    fn sent(archived: bool, note: Option<String>) -> Self {
        SendResult {
            sent: true,
            error: None,
            archived,
            note,
        }
    }

    fn not_sent(why: impl Into<String>) -> Self {
        SendResult {
            sent: false,
            error: Some(why.into()),
            archived: false,
            note: None,
        }
    }
}

/// POST /api/conversations/{irc,telegram,signal}/{id}/send → say something.
///
/// The app's one outward write. Bounded by the allow-listed session; the
/// recipient is always a conversation the archive holds. A Signal send is
/// archived from Signal's receipt, as the linked device never receives its own
/// (`signal_send`); Google Chat is an import and has no sender.
pub async fn send(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Path((origin, id)): Path<(String, String)>,
    Json(req): Json<SendRequest>,
) -> Result<Json<SendResult>, AppError> {
    match archive::Origin::parse(&origin) {
        Some(archive::Origin::Irc) => send_irc(&app, &id, &req).await,
        Some(archive::Origin::Telegram) => {
            let reply_to = reply_to(&req)?.map(TgRowId);
            let queued = telegram_send::queue(&app.pool, &id, &req.text, reply_to).await?;
            answered(&app, &id, queued.map(Queued::Telegram)).await
        }
        Some(archive::Origin::Signal) => {
            let reply_to = reply_to(&req)?.map(SignalRowId);
            let queued = signal_send::queue(&app.pool, &id, &req.text, reply_to).await?;
            answered(&app, &id, queued.map(Queued::Signal)).await
        }
        _ => Err(AppError::NotFound),
    }
}

/// The archive row a send answers.
fn reply_to(req: &SendRequest) -> Result<Option<i64>, AppError> {
    let row = req.reply_to.as_deref().map(str::parse::<i64>).transpose();
    row.map_err(|_| AppError::BadRequest("reply_to is not a message id".into()))
}

/// Waited for: the process that holds the account sends it and answers.
async fn answered(
    app: &AppState,
    id: &str,
    queued: Option<Queued>,
) -> Result<Json<SendResult>, AppError> {
    let Some(send) = queued else {
        return Err(AppError::NotFound);
    };
    let outcome = crate::outbox::wait(&app.pool, send).await?;
    // Logged by conversation and row, never the message.
    tracing::info!("{send:?} to {id:?}: {outcome:?}");
    Ok(Json(match outcome {
        Outcome::Sent { archived, note } => SendResult::sent(archived, note),
        Outcome::Refused(why) => SendResult::not_sent(why),
        Outcome::Unanswered => SendResult::not_sent(match send {
            Queued::Telegram(_) => {
                "Telegram has not answered yet: it may still go. Check before sending again."
            }
            Queued::Signal(_) => {
                "Signal has not answered yet: it may still go. Check before sending again."
            }
        }),
    }))
}

/// Through irssi.
async fn send_irc(
    app: &AppState,
    id: &str,
    req: &SendRequest,
) -> Result<Json<SendResult>, AppError> {
    if req.reply_to.is_some() {
        return Err(AppError::BadRequest("IRC has no replies".into()));
    }
    let Some(sender) = app.irc.clone() else {
        // No key mounted: sending is not configured.
        return Ok(Json(SendResult::not_sent("sending is not configured")));
    };

    let Some(target) = archive::irc::target(&app.pool, id).await? else {
        return Err(AppError::NotFound);
    };
    // irssi's server-notice window is named after the user's nick.
    if target.is_status {
        return Err(AppError::NotFound);
    }

    // Parsed here, so every caller gets the same slash handling.
    let (text, is_action) = crate::irc_send::parse_slash(&req.text);
    match sender
        .send(&target.network, &target.target, text, is_action)
        .await?
    {
        // Both outcomes are 200, so both are logged: target, never the message.
        crate::irc_send::Outcome::Refused(why) => {
            tracing::info!(
                "irc send refused by irssi: {}/{} — {why}",
                target.network,
                target.target
            );
            Ok(Json(SendResult::not_sent(why)))
        }
        crate::irc_send::Outcome::Sent(sent) => {
            // The message has gone, so a failed echo is logged, not returned.
            let archived = match crate::irc_send::record_echo(&app.pool, id, &sent).await {
                Ok(written) => written,
                Err(e) => {
                    tracing::error!("sent, but could not record the echo: {e:#}");
                    false
                }
            };
            tracing::info!(
                "irc send ok: {}/{} as {} — {}",
                sent.tag,
                target.target,
                sent.nick,
                if archived {
                    "echo archived, visible now"
                } else {
                    "echo not archived, waits for the next import"
                }
            );
            Ok(Json(SendResult::sent(archived, None)))
        }
    }
}

#[derive(Deserialize)]
pub struct NotificationsQuery {
    since: Option<String>,
}

/// GET /api/notifications?since=<cursor> → what arrived since that a switch
/// asks for, and the cursor to ask with next. Without `since`, only a cursor.
pub async fn notifications(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Query(q): Query<NotificationsQuery>,
) -> Result<Json<notify::Notifications>, AppError> {
    let cursor = match q.since.as_deref() {
        None => None,
        Some(s) => Some(
            notify::Cursor::parse(s)
                .ok_or_else(|| AppError::BadRequest("not a cursor this server gave".into()))?,
        ),
    };
    Ok(Json(notify::since(&app.pool, cursor).await?))
}

/// GET /api/notifications/rules → every switch, as set or by default.
pub async fn notify_rules(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
) -> Result<Json<Vec<notify::NotifyRule>>, AppError> {
    Ok(Json(notify::rules(&app.pool).await?))
}

/// PUT /api/notifications/rules → set the switches given; answers with all of
/// them.
pub async fn set_notify_rules(
    State(app): State<AppState>,
    AuthUser(_user): AuthUser,
    Json(changed): Json<Vec<notify::NotifyRule>>,
) -> Result<Json<Vec<notify::NotifyRule>>, AppError> {
    if let Some(why) = notify::unknown(&changed) {
        return Err(AppError::BadRequest(why));
    }
    notify::set_rules(&app.pool, &changed).await?;
    Ok(Json(notify::rules(&app.pool).await?))
}
