//! `/api/v1` handlers: registration, contacts, tracker, plus the relay access hook.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, OriginalUri, Path, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use iroh_base::PublicKey;
use serde::{Serialize, de::DeserializeOwned};
use swarmshare_proto::{
    ShareId, Ticket,
    api::{
        AUTH_HEADER, AddContactRequest, AnnounceRequest, ContactsResponse, DeviceInfo, ErrorBody,
        MAX_OFFER_RECIPIENTS, MAX_TICKET_LEN, OffersResponse, PeersResponse, PresenceRequest,
        RegisterRequest, SendOfferRequest, SendOfferResponse, ServerInfo, normalize_device_id,
        validate_device_name, verify_request,
    },
    validate_file_name,
};
use tracing::warn;

use crate::{
    AppState,
    db::{self, AddContact},
};

pub struct Config {
    /// If set, registration requires this token (private deployments).
    pub registration_token: Option<String>,
    /// If true, anyone may use the relay; otherwise only registered devices.
    pub relay_access_open: bool,
    pub relay_url: Option<String>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/info", get(info))
        .route("/register", post(register))
        .route("/me", get(me))
        .route("/presence", post(set_presence))
        .route("/contacts", get(list_contacts).post(add_contact))
        .route("/contacts/{device_id}", delete(remove_contact))
        .route("/announce", post(announce))
        .route("/peers/{share}", get(peers))
        .route("/offers", get(list_offers).post(send_offer))
        .route("/offers/{id}", delete(delete_offer))
        .layer(DefaultBodyLimit::max(64 * 1024))
}

// ---------- errors ----------

pub struct ApiError(StatusCode, String);

impl ApiError {
    fn new(status: StatusCode, msg: impl Into<String>) -> Self {
        Self(status, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorBody { error: self.1 })).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        warn!("internal error: {e:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---------- auth ----------

/// A request whose signature has been verified.
struct Signed {
    key: PublicKey,
    body: Bytes,
}

fn authenticate(
    method: &Method,
    uri: &OriginalUri,
    headers: &HeaderMap,
    body: Bytes,
) -> ApiResult<Signed> {
    let header = headers
        .get(AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "missing auth header"))?;
    let path = uri.0.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let key = verify_request(header, method.as_str(), path, &body, db::now()).map_err(|e| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            format!("authentication failed: {e}"),
        )
    })?;
    Ok(Signed { key, body })
}

/// Authenticates and requires the device to be registered and active.
async fn device(
    state: &AppState,
    method: &Method,
    uri: &OriginalUri,
    headers: &HeaderMap,
    body: Bytes,
) -> ApiResult<(DeviceInfo, Bytes)> {
    let signed = authenticate(method, uri, headers, body)?;
    let key = signed.key;
    match state.db.call(move |c| db::active_device(c, &key)).await? {
        Some(info) => Ok((info, signed.body)),
        None => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "device is not registered",
        )),
    }
}

fn json_body<T: DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

fn ok<T: Serialize>(value: T) -> ApiResult<Response> {
    Ok(Json(value).into_response())
}

// ---------- rate limiting ----------

/// Fixed-window counter per key. Good enough for a single coordinator instance.
pub struct RateLimiter {
    limit: u32,
    window_secs: u64,
    hits: Mutex<HashMap<String, (u64, u32)>>,
}

impl RateLimiter {
    pub fn new(limit: u32, window_secs: u64) -> Self {
        Self {
            limit,
            window_secs,
            hits: Mutex::default(),
        }
    }

    pub fn check(&self, key: &str) -> bool {
        let window = db::now() / self.window_secs;
        let mut hits = self.hits.lock().unwrap();
        if hits.len() > 100_000 {
            hits.retain(|_, (w, _)| *w == window);
        }
        let entry = hits.entry(key.to_owned()).or_insert((window, 0));
        if entry.0 != window {
            *entry = (window, 0);
        }
        entry.1 += 1;
        entry.1 <= self.limit
    }
}

pub struct Limits {
    pub register: RateLimiter,
    pub add_contact: RateLimiter,
    pub offers: RateLimiter,
}

impl Default for Limits {
    fn default() -> Self {
        Self::new(20, 60)
    }
}

impl Limits {
    /// `register_per_hour` is per client IP; `contacts_per_hour` is per device.
    pub fn new(register_per_hour: u32, contacts_per_hour: u32) -> Self {
        Self {
            register: RateLimiter::new(register_per_hour, 3600),
            add_contact: RateLimiter::new(contacts_per_hour, 3600),
            // Per device; each offer reaches at most MAX_OFFER_RECIPIENTS contacts.
            offers: RateLimiter::new(240, 3600),
        }
    }
}

/// Client IP as reported by the reverse proxy (Caddy sets X-Forwarded-For).
fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "direct".into())
}

fn too_many() -> ApiError {
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too many requests, try again later",
    )
}

// ---------- handlers ----------

async fn info(State(state): State<AppState>) -> Json<ServerInfo> {
    Json(ServerInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        relay_url: state.config.relay_url.clone(),
        registration_token_required: state.config.registration_token.is_some(),
    })
}

async fn register(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if !state.limits.register.check(&client_ip(&headers)) {
        return Err(too_many());
    }
    let signed = authenticate(&method, &uri, &headers, body)?;
    let req: RegisterRequest = json_body(&signed.body)?;
    if let Some(expected) = &state.config.registration_token
        && req.token.as_deref() != Some(expected.as_str())
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "invalid registration token",
        ));
    }
    validate_device_name(&req.name)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
    let name = req.name.trim().to_owned();
    let key = signed.key;
    let info = state.db.call(move |c| db::register(c, &key, &name)).await?;
    ok(info)
}

async fn me(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (info, _) = device(&state, &method, &uri, &headers, body).await?;
    ok(info)
}

async fn set_presence(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, body) = device(&state, &method, &uri, &headers, body).await?;
    let req: PresenceRequest = json_body(&body)?;
    state
        .db
        .call(move |c| db::set_presence(c, &me.endpoint_id, req.visible))
        .await?;
    ok(serde_json::json!({}))
}

async fn list_contacts(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, _) = device(&state, &method, &uri, &headers, body).await?;
    let contacts = state
        .db
        .call(move |c| db::list_contacts(c, &me.endpoint_id))
        .await?;
    ok(ContactsResponse { contacts })
}

async fn add_contact(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, body) = device(&state, &method, &uri, &headers, body).await?;
    if !state.limits.add_contact.check(&me.device_id) {
        return Err(too_many());
    }
    let req: AddContactRequest = json_body(&body)?;
    let device_id = normalize_device_id(&req.device_id).ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "that doesn't look like a Device ID (e.g. K7Q2-9XMA-3FDP)",
        )
    })?;
    match state
        .db
        .call(move |c| db::add_contact(c, &me.endpoint_id, &device_id))
        .await?
    {
        AddContact::Added(contact) => ok(contact),
        AddContact::UnknownDevice => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "no device with that ID",
        )),
        AddContact::IsSelf => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "that's this device's own ID",
        )),
    }
}

async fn remove_contact(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, _) = device(&state, &method, &uri, &headers, body).await?;
    let device_id = normalize_device_id(&device_id)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid Device ID"))?;
    if state
        .db
        .call(move |c| db::remove_contact(c, &me.endpoint_id, &device_id))
        .await?
    {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "not a contact"))
    }
}

async fn announce(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, body) = device(&state, &method, &uri, &headers, body).await?;
    let req: AnnounceRequest = json_body(&body)?;
    state
        .db
        .call(move |c| db::announce(c, &me.endpoint_id, &req.share, req.complete))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn peers(
    State(state): State<AppState>,
    Path(share): Path<String>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, _) = device(&state, &method, &uri, &headers, body).await?;
    let share: ShareId = share
        .parse()
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid share id"))?;
    let peers = state
        .db
        .call(move |c| db::peers(c, &me.endpoint_id, &share))
        .await?;
    ok(PeersResponse { peers })
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, msg)
}

async fn send_offer(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, body) = device(&state, &method, &uri, &headers, body).await?;
    if !state.limits.offers.check(&me.device_id) {
        return Err(too_many());
    }
    let req: SendOfferRequest = json_body(&body)?;
    if req.to.is_empty() || req.to.len() > MAX_OFFER_RECIPIENTS {
        return Err(bad_request(format!(
            "an offer needs 1 to {MAX_OFFER_RECIPIENTS} recipients"
        )));
    }
    let mut to = Vec::with_capacity(req.to.len());
    for id in &req.to {
        let id = normalize_device_id(id)
            .ok_or_else(|| bad_request(format!("{id:?} is not a Device ID")))?;
        if !to.contains(&id) {
            to.push(id);
        }
    }
    if req.ticket.len() > MAX_TICKET_LEN {
        return Err(bad_request("ticket is too long"));
    }
    let ticket: Ticket = req
        .ticket
        .parse()
        .map_err(|_| bad_request("invalid ticket"))?;
    if ticket.provider.id != me.endpoint_id {
        return Err(bad_request(
            "you can only offer files you are sharing yourself",
        ));
    }
    validate_file_name(&req.name).map_err(|e| bad_request(format!("invalid file name: {e}")))?;
    let (delivered, not_delivered) = state
        .db
        .call(move |c| {
            db::send_offer(
                c,
                &me.endpoint_id,
                &to,
                &db::NewOffer {
                    share: &ticket.share,
                    ticket: &req.ticket,
                    name: &req.name,
                    size: req.size,
                    files: req.files,
                },
            )
        })
        .await?;
    ok(SendOfferResponse {
        delivered,
        not_delivered,
    })
}

async fn list_offers(
    State(state): State<AppState>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, _) = device(&state, &method, &uri, &headers, body).await?;
    let offers = state
        .db
        .call(move |c| db::list_offers(c, &me.endpoint_id))
        .await?;
    ok(OffersResponse { offers })
}

async fn delete_offer(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: Method,
    uri: OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let (me, _) = device(&state, &method, &uri, &headers, body).await?;
    if id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_request("invalid offer id"));
    }
    if state
        .db
        .call(move |c| db::delete_offer(c, &me.endpoint_id, &id))
        .await?
    {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "no such offer"))
    }
}

/// Access hook for iroh-relay. The relay sends the connecting device's id in
/// `X-Iroh-Endpoint-Id` and allows the connection only if we answer `true`.
pub async fn relay_access(State(state): State<AppState>, headers: HeaderMap) -> &'static str {
    if state.config.relay_access_open {
        return "true";
    }
    let Some(key) = headers
        .get("x-iroh-endpoint-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<PublicKey>().ok())
    else {
        return "false";
    };
    let id = key.to_string();
    match state.db.call(move |c| db::is_active(c, &id)).await {
        Ok(true) => "true",
        Ok(false) => "false",
        Err(e) => {
            warn!("relay access check failed: {e:#}");
            "false"
        }
    }
}

pub type SharedLimits = Arc<Limits>;
