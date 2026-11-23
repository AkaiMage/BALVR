use crate::{
    ConnectionContext, FILESYSTEM_LAYOUT, SESSION_MANAGER, ServerCoreEvent,
    logging_backend::{self, EVENTS_SENDER},
};
use axum::{
    Json, Router,
    extract::{Request, State, WebSocketUpgrade, ws::Message},
    http::{
        HeaderValue, Method, StatusCode,
        header::{CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN},
    },
    middleware,
    response::Response,
    routing,
};
use balvr_common::{ConnectionState, LogEntry, anyhow::Result, error, info, log, warn};
use balvr_events::{ButtonEvent, EventType};
use balvr_packets::{ButtonEntry, ClientConnectionsAction, FirewallRulesAction, PathValuePair};
use balvr_session::SessionConfig;
use serde_json as json;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::broadcast::error::RecvError};
use tower_http::{
    cors::{self, CorsLayer},
    set_header::SetResponseHeaderLayer,
};

const X_BALVR: &str = "X-BALVR";

/// Whether `authority` (`host[:port]`) names the loopback interface.
fn is_loopback_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _port)| host)
    };

    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

// This is the actual core part of cors
// We require the X-BALVR header, but the browser forces a cors preflight
// if the site tries to send a request with it set since it's not-whitelisted
//
// The dashboard can just set the header and be allowed through without the preflight
// thus not getting blocked by allow_untrusted_http being disabled
//
// Unless remote access is allowed, the Host header must name localhost, so a page that rebinds
// its own DNS name to 127.0.0.1 is not treated as this server. A browser Origin must be local too
// unless untrusted HTTP is allowed.
async fn ensure_preflight(
    request: Request,
    next: middleware::Next,
    allow_remote_dashboard: bool,
    allow_untrusted_http: bool,
) -> Response {
    let headers = request.headers();
    let host_allowed = allow_remote_dashboard
        || headers
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .or_else(|| {
                request
                    .uri()
                    .authority()
                    .map(|authority| authority.as_str())
            })
            .is_some_and(is_loopback_authority);
    let origin_allowed = allow_untrusted_http
        || headers.get(ORIGIN).is_none_or(|origin| {
            origin
                .to_str()
                .ok()
                .and_then(|origin| origin.split_once("://"))
                .is_some_and(|(_scheme, authority)| is_loopback_authority(authority))
        });
    if !host_allowed || !origin_allowed {
        return Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body("host or origin not allowed".into())
            .unwrap();
    }

    if headers.contains_key(X_BALVR) || request.method() == Method::OPTIONS {
        next.run(request).await
    } else {
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(format!("missing {X_BALVR} header").into())
            .unwrap()
    }
}

pub async fn web_server(connection_context: Arc<ConnectionContext>) -> Result<()> {
    let allow_untrusted_http;
    let allow_remote_dashboard;
    let web_server_port;

    {
        let session_manager = SESSION_MANAGER.read();
        allow_untrusted_http = session_manager.settings().connection.allow_untrusted_http;
        allow_remote_dashboard = session_manager.settings().connection.allow_remote_dashboard;
        web_server_port = session_manager.settings().connection.web_server_port;
    }

    let bind_address = if allow_remote_dashboard {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };

    let mut cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([CONTENT_TYPE, X_BALVR.parse().unwrap()]);
    if allow_untrusted_http {
        cors = cors.allow_origin(cors::Any);
    }

    let router = Router::new()
        .nest(
            "/api",
            Router::new()
                .route("/events", routing::get(events_websocket))
                .route("/log", routing::post(set_log))
                .nest(
                    "/session",
                    Router::new()
                        .route("/", routing::get(get_session).post(update_session))
                        .route("/values", routing::post(set_session_values))
                        .route(
                            "/client-connections",
                            routing::post(update_client_connections),
                        ),
                )
                .route("/buttons", routing::post(set_buttons))
                .route("/insert-idr", routing::post(insert_idr))
                .route("/desktop/open-video", routing::post(open_desktop_video))
                .nest(
                    "/recording",
                    Router::new()
                        .route("/start", routing::post(start_recording))
                        .route("/stop", routing::post(stop_recording)),
                )
                .nest(
                    "/firewall-rules",
                    Router::new()
                        .route("/add", routing::post(add_firewall_rules))
                        .route("/remove", routing::post(remove_firewall_rules)),
                )
                .nest(
                    "/drivers",
                    Router::new()
                        .route("/", routing::get(get_driver_list))
                        .route("/register-balvr", routing::post(register_balvr_driver))
                        .route("/unregister", routing::post(unregister_driver)),
                )
                .nest(
                    "/steamvr",
                    Router::new()
                        .route("/restart", routing::post(restart_steamvr))
                        .route("/shutdown", routing::post(shutdown_steamvr)),
                )
                .route(
                    "/version",
                    routing::get(async || balvr_common::BALVR_VERSION.to_string()),
                )
                .route(
                    "/streamer",
                    routing::get(async || match crate::streamer_kind() {
                        crate::StreamerKind::Desktop => "desktop",
                        crate::StreamerKind::SteamVr => "steamvr",
                    }),
                )
                .route("/ping", routing::get(async || ())),
        )
        .layer(cors)
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        ))
        .layer(middleware::from_fn(
            move |request: Request, next: middleware::Next| {
                ensure_preflight(request, next, allow_remote_dashboard, allow_untrusted_http)
            },
        ))
        .with_state(connection_context);

    // SteamVR's driver and the OpenXR compositor both start a server. The one that loses the
    // port waits until the other releases it instead of panicking the process.
    let mut announced = false;
    let listener = loop {
        match TcpListener::bind(SocketAddr::new(bind_address.into(), web_server_port)).await {
            Ok(listener) => break listener,
            Err(error) => {
                if !announced {
                    warn!("Web server port {web_server_port} is in use ({error}). Waiting for it.");
                    announced = true;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    };

    axum::serve(listener, router).await?;

    Ok(())
}

async fn events_websocket(
    State(ctx): State<Arc<ConnectionContext>>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(async move |mut ws| {
        let mut events_receiver = EVENTS_SENDER.subscribe();

        // Status events are only sent on change; bring a dashboard that connects mid-session
        // up to date.
        let snapshot = ctx.dashboard_status.lock().snapshot();
        for event_type in snapshot {
            let event = logging_backend::timestamped_event(event_type);
            if let Err(e) = ws
                .send(Message::Text(json::to_string(&event).unwrap().into()))
                .await
            {
                info!("Failed to send event with websocket: {e}");
                return;
            }
        }

        loop {
            match events_receiver.recv().await {
                Ok(event) => {
                    if let Err(e) = ws
                        .send(Message::Text(json::to_string(&event).unwrap().into()))
                        .await
                    {
                        info!("Failed to send event with websocket: {e}");
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => (),
                Err(RecvError::Closed) => break,
            }
        }
    })
}

async fn set_log(Json(entry): Json<LogEntry>) {
    let level = entry.severity.into_log_level();
    log::log!(level, "{}", entry.content);
}

async fn get_session() {
    balvr_events::send_event(EventType::Session(Box::new(
        crate::SESSION_MANAGER.read().session().clone(),
    )));
}

async fn update_session(
    State(ctx): State<Arc<ConnectionContext>>,
    Json(config): Json<SessionConfig>,
) {
    *SESSION_MANAGER.write().session_mut() = config;
    crate::sync_hot_settings();
    crate::apply_changed_stream_settings(&ctx);
}

async fn set_session_values(
    State(ctx): State<Arc<ConnectionContext>>,
    Json(descs): Json<Vec<PathValuePair>>,
) {
    // Validate under read lock and persist to disk outside any SESSION_MANAGER lock so hot
    // video/tracking/audio readers never stall on disk I/O or Windows rename retries.
    let prepared = SESSION_MANAGER.read().prepare_session_values(descs);
    let (updated_config, session_path) = match prepared {
        Ok(res) => res,
        Err(e) => {
            error!("Failed to set session values: {e}");
            return;
        }
    };
    if let Some(path) = session_path
        && let Err(e) = balvr_server_io::save_session_to_disk(&updated_config, &path)
    {
        error!("Failed to set session values: {e}");
        return;
    }
    SESSION_MANAGER
        .write()
        .apply_prepared_session(updated_config);
    crate::sync_hot_settings();
    crate::apply_changed_stream_settings(&ctx);
}

async fn update_client_connections(
    State(ctx): State<Arc<ConnectionContext>>,
    Json((hostname, mut action)): Json<(String, ClientConnectionsAction)>,
) {
    let mut session_manager = SESSION_MANAGER.write();
    if matches!(action, ClientConnectionsAction::RemoveEntry)
        && let Some(entry) = session_manager.client_list().get(&hostname)
        && entry.connection_state != ConnectionState::Disconnected
    {
        ctx.clients_to_be_removed.lock().insert(hostname.clone());

        action = ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting);
    }

    session_manager.update_client_connections(hostname, action);
}

async fn insert_idr(State(ctx): State<Arc<ConnectionContext>>) {
    ctx.events_sender.send(ServerCoreEvent::RequestIDR).ok();
}

/// Body: the video file's path, as a JSON string. The desktop streamer plays it on a new panel.
async fn open_desktop_video(
    State(ctx): State<Arc<ConnectionContext>>,
    Json(path): Json<PathBuf>,
) -> StatusCode {
    if !matches!(crate::streamer_kind(), crate::StreamerKind::Desktop) {
        return StatusCode::CONFLICT;
    }
    if !path.is_file() {
        return StatusCode::BAD_REQUEST;
    }
    ctx.events_sender
        .send(ServerCoreEvent::DesktopOpenVideo(path))
        .ok();
    StatusCode::OK
}

async fn start_recording(State(ctx): State<Arc<ConnectionContext>>) {
    crate::create_recording_file(
        &ctx,
        crate::SESSION_MANAGER
            .read()
            .settings()
            .video
            .preferred_codec,
    )
}

async fn stop_recording(State(ctx): State<Arc<ConnectionContext>>) {
    *ctx.video_recording_file.lock() = None;
    ctx.has_video_recording
        .store(false, std::sync::atomic::Ordering::Release);
}

async fn add_firewall_rules() {
    if let Err(e) =
        balvr_server_io::firewall_rules(FirewallRulesAction::Add, FILESYSTEM_LAYOUT.get().unwrap())
    {
        error!("Failed to add firewall rules! code: {e}");
    } else {
        info!("Successfully added firewall rules!");
    }
}

async fn remove_firewall_rules() {
    if let Err(e) = balvr_server_io::firewall_rules(
        FirewallRulesAction::Remove,
        FILESYSTEM_LAYOUT.get().unwrap(),
    ) {
        error!("Failed to remove firewall rules! code: {e}");
    } else {
        info!("Successfully removed firewall rules!");
    }
}

async fn get_driver_list() {
    if let Ok(list) = balvr_server_io::get_registered_drivers() {
        balvr_events::send_event(EventType::DriversList(list));
    }
}

async fn register_balvr_driver() {
    balvr_server_io::driver_registration(
        &[FILESYSTEM_LAYOUT
            .get()
            .unwrap()
            .openvr_driver_root_dir
            .clone()],
        true,
    )
    .ok();

    if let Ok(list) = balvr_server_io::get_registered_drivers() {
        balvr_events::send_event(EventType::DriversList(list));
    }
}

async fn unregister_driver(Json(path): Json<PathBuf>) {
    balvr_server_io::driver_registration(&[path], false).ok();

    if let Ok(list) = balvr_server_io::get_registered_drivers() {
        balvr_events::send_event(EventType::DriversList(list));
    }
}

async fn restart_steamvr(State(ctx): State<Arc<ConnectionContext>>) {
    ctx.events_sender.send(ServerCoreEvent::RestartPending).ok();
}

async fn shutdown_steamvr(State(ctx): State<Arc<ConnectionContext>>) {
    ctx.events_sender
        .send(ServerCoreEvent::ShutdownPending)
        .ok();
}

async fn set_buttons(
    State(ctx): State<Arc<ConnectionContext>>,
    Json(button_events): Json<Vec<ButtonEvent>>,
) {
    let button_entries = button_events
        .iter()
        .map(|b| ButtonEntry {
            path_id: balvr_common::hash_string(&b.path),
            value: b.value,
        })
        .collect();

    ctx.events_sender
        .send(ServerCoreEvent::Buttons(button_entries))
        .ok();
}
