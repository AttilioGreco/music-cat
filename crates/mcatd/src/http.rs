use std::{
    ffi::OsStr,
    io,
    net::{IpAddr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Router,
    extract::{Path as UrlPath, Request, State, rejection::PathRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use mcat_core::Track;
use subtle::ConstantTimeEq;
use tokio::{fs, net::TcpListener, task::JoinHandle};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::mpd::Server;

/// Hands out the URLs a speaker uses to download tracks from us.
///
/// The token is the only access control: the server listens on the LAN, so
/// without it anyone there could download the library. It lives in memory
/// only, since URLs are re-sent to the speaker on every play.
pub struct Media {
    token: String,
    port: u16,
}

impl Media {
    pub fn new(port: u16) -> io::Result<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        Ok(Self {
            token: format!("{:032x}", u128::from_be_bytes(bytes)),
            port,
        })
    }

    /// `host` is the address the speaker can reach us on, see [`local_ip_towards`].
    pub fn track_url(&self, host: IpAddr, track: &Track) -> String {
        format!(
            "http://{}/{}/track/{}.{}",
            SocketAddr::new(host, self.port),
            self.token,
            track.id,
            extension(&track.path),
        )
    }
}

/// Local address the OS would use to reach `peer`. Connecting a UDP socket
/// only selects a route, nothing is sent.
pub fn local_ip_towards(peer: SocketAddr) -> io::Result<IpAddr> {
    let bind: SocketAddr = match peer {
        SocketAddr::V4(_) => ([0, 0, 0, 0], 0).into(),
        SocketAddr::V6(_) => ([0; 16], 0).into(),
    };
    let socket = UdpSocket::bind(bind)?;
    socket.connect(peer)?;
    Ok(socket.local_addr()?.ip())
}

/// Stops the HTTP server when dropped, so it does not outlive `mpd::serve`.
pub(crate) struct Running(JoinHandle<()>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
struct HttpState {
    server: Arc<Server>,
    media: Arc<Media>,
    root: PathBuf,
}

pub(crate) fn spawn(
    listener: TcpListener,
    media: Arc<Media>,
    server: Arc<Server>,
    root: PathBuf,
) -> Running {
    let app = Router::new()
        .route("/{token}/track/{file}", get(track))
        // Anything but GET/HEAD must not reveal that the route exists.
        .method_not_allowed_fallback(not_found)
        .with_state(HttpState {
            server,
            media,
            root,
        });
    Running(tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "HTTP server stopped");
        }
    }))
}

async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

// The path extractor result is matched by hand: its rejection would be a 400
// and reveal the route. Request URIs are never logged because they hold the token.
async fn track(
    State(state): State<HttpState>,
    params: Result<UrlPath<(String, String)>, PathRejection>,
    request: Request,
) -> Response {
    let Ok(UrlPath((token, file))) = params else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(path) = state.resolve(&token, &file).await else {
        tracing::debug!("HTTP track request rejected");
        return StatusCode::NOT_FOUND.into_response();
    };
    tracing::debug!(file, method = %request.method(), "serving track");
    // ServeFile handles HEAD, Range and If-Modified-Since, which speakers use to seek.
    ServeFile::new(path).oneshot(request).await.into_response()
}

impl HttpState {
    /// The file is chosen by track id only; the request never supplies a path.
    async fn resolve(&self, token: &str, file: &str) -> Option<PathBuf> {
        if !bool::from(token.as_bytes().ct_eq(self.media.token.as_bytes())) {
            return None;
        }
        let (id, ext) = file.rsplit_once('.')?;
        // i64::from_str would also accept a leading '+'.
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // The state lock is released here, before any file is opened.
        let track = self.server.track(id.parse().ok()?)?;
        if !extension(&track.path).eq_ignore_ascii_case(ext) {
            return None;
        }
        let (root, file) = tokio::try_join!(
            fs::canonicalize(&self.root),
            fs::canonicalize(self.root.join(&track.path))
        )
        .ok()?;
        // The scan follows symlinks, so a link may lead outside the library.
        // Refusing those is stricter than the scan but keeps the root a hard boundary.
        file.starts_with(root).then_some(file)
    }
}

pub(crate) fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
}
