//! Per-download loopback capability server. Upstream URLs/credentials never
//! appear in FFmpeg arguments or the served playlists.
use crate::{MediaConfig, MediaError, MediaSessionAuth, manifest, network::NetworkTransport, network_url};
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    header,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::header::HeaderMap;
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;
use url::Url;

type Body = UnsyncBoxBody<Bytes, std::io::Error>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Manifest,
    Key,
    Media,
    /// A document produced by this process; it has no upstream address.
    Text,
}
#[derive(Clone)]
struct Resource {
    url: Url,
    key: String,
    kind: Kind,
    depth: usize,
    route: String,
    body: Option<Bytes>,
    template: Option<crate::dash_gateway::Template>,
    /// Variables a media playlist may IMPORT from its multivariant playlist.
    imports: Arc<manifest::Variables>,
    refresh: bool,
    pinned_once: bool,
    content_type: &'static str,
    /// Last time a manifest listed this resource or FFmpeg requested it.
    used: std::time::Instant,
}
pub(crate) struct Catalog {
    base: String,
    resources: Vec<Resource>,
    urls: HashMap<String, usize>,
    max_resources: usize,
    max_playlists: usize,
    max_manifest_bytes: usize,
    /// Distinct upstream URLs requested through DASH templates.
    expanded: HashMap<String, std::time::Instant>,
    /// Segments absent from every manifest and unrequested for this long have
    /// left the live window; the resource budget then counts the window, not
    /// the whole recording. `None` until the initial manifests are loaded.
    stale_after: Option<std::time::Duration>,
    pub(crate) dash_timelines: HashMap<String, crate::dash_gateway::LiveTimeline>,
    pub(crate) max_timeline_segments: usize,
    pub(crate) timeline_segments: usize,
}
const LIVE_WINDOW_GRACE: std::time::Duration = std::time::Duration::from_secs(120);
impl Catalog {
    fn new(base: String, max_resources: usize, max_playlists: usize, max_manifest_bytes: usize) -> Self {
        Self {
            base,
            resources: Vec::new(),
            urls: HashMap::new(),
            max_resources,
            max_playlists,
            max_manifest_bytes,
            expanded: HashMap::new(),
            stale_after: None,
            dash_timelines: HashMap::new(),
            max_timeline_segments: max_resources,
            timeline_segments: 0,
        }
    }
    pub(crate) fn register(&mut self, url: Url, kind: Kind, depth: usize) -> Result<String, MediaError> {
        self.register_inner(url, kind, depth, false, None)
    }
    pub(crate) fn register_dash(&mut self, url: Url) -> Result<String, MediaError> {
        self.register_inner(url, Kind::Media, 0, true, None)
    }
    fn full(&self) -> bool {
        self.resources.len().saturating_add(self.expanded.len()) >= self.max_resources
    }
    /// Forgets media and keys that slid out of the live window. Manifests and
    /// DASH templates are never dropped, so FFmpeg's inputs stay addressable.
    fn evict_stale(&mut self, now: std::time::Instant) {
        let Some(stale_after) = self.stale_after else {
            return;
        };
        self.expanded.retain(|_, used| now.saturating_duration_since(*used) < stale_after);
        let before = self.resources.len();
        self.resources.retain(|resource| {
            matches!(resource.kind, Kind::Manifest | Kind::Text)
                || resource.template.is_some()
                || now.saturating_duration_since(resource.used) < stale_after
        });
        if self.resources.len() != before {
            self.urls = self.resources.iter().enumerate().map(|(index, resource)| (resource.key.clone(), index)).collect();
        }
    }
    /// Counts one more distinct template expansion against the window budget.
    fn expand(&mut self, url: &Url) -> bool {
        if !self.expanded.contains_key(url.as_str()) && self.full() {
            self.evict_stale(std::time::Instant::now());
            if self.full() {
                return false;
            }
        }
        self.expanded.insert(url.to_string(), std::time::Instant::now());
        true
    }
    fn register_inner(
        &mut self,
        url: Url,
        kind: Kind,
        depth: usize,
        allow_template: bool,
        imports: Option<&Arc<manifest::Variables>>,
    ) -> Result<String, MediaError> {
        network_url(url.as_str())?;
        let key = format!("{allow_template}:{url}");
        if let Some(index) = self.urls.get(&key) {
            let resource = &mut self.resources[*index];
            if resource.kind != kind {
                return Err(MediaError::UnsupportedGatewayMedia);
            }
            resource.used = std::time::Instant::now();
            let suffix = if allow_template {
                crate::dash_gateway::Template::from_url(&url)?.map(|(_, suffix)| suffix).unwrap_or_default()
            } else {
                String::new()
            };
            return Ok(format!("{}{}{suffix}", self.base, resource.route));
        }
        if self.full() {
            self.evict_stale(std::time::Instant::now());
        }
        if self.full()
            || depth > 4
            || (kind == Kind::Manifest
                && self.resources.iter().filter(|resource| resource.kind == Kind::Manifest).count()
                    >= self.max_playlists)
        {
            return Err(MediaError::ManifestLimit);
        }
        let suffix = match kind {
            Kind::Manifest => {
                if url.path().ends_with(".mpd") {
                    "mpd"
                } else {
                    "m3u8"
                }
            }
            Kind::Key => "key",
            // Generated documents are added by `Gateway::serve_text` only.
            Kind::Text => return Err(MediaError::UnsupportedGatewayMedia),
            Kind::Media => url
                .path()
                .rsplit('.')
                .next()
                .filter(|extension| {
                    matches!(*extension, "ts" | "m4s" | "mp4" | "aac" | "ac3" | "ec3" | "mp3" | "vtt" | "webvtt")
                })
                .unwrap_or("ts"),
        };
        let route = format!("/{}/asset.{suffix}", uuid::Uuid::new_v4().simple());
        let (template, template_suffix) = if allow_template {
            match crate::dash_gateway::Template::from_url(&url)? {
                Some((template, suffix)) => (Some(template), suffix),
                None => (None, String::new()),
            }
        } else {
            (None, String::new())
        };
        let local = format!("{}{route}{template_suffix}", self.base);
        self.urls.insert(key.clone(), self.resources.len());
        self.resources.push(Resource {
            url,
            key,
            kind,
            depth,
            route,
            body: None,
            template,
            imports: imports.cloned().unwrap_or_default(),
            refresh: false,
            pinned_once: false,
            content_type: "application/vnd.apple.mpegurl",
            used: std::time::Instant::now(),
        });
        Ok(local)
    }
}

fn resolve(base: &Url, raw: &str) -> Result<Url, MediaError> {
    // Variables are substituted before rewriting; a leftover reference is not a URL.
    if raw.contains(['\r', '\n', '\0']) || raw.contains("{$") {
        return Err(MediaError::UnsupportedGatewayMedia);
    }
    let url = base.join(raw).map_err(|_| MediaError::InvalidUrl)?;
    network_url(url.as_str())
}

/// Rewrites a validated, variable-free playlist. `variables` are the ones this
/// playlist defines; child playlists registered here may import them.
fn rewrite(
    text: &str,
    base: &Url,
    depth: usize,
    variables: &Arc<manifest::Variables>,
    catalog: &mut Catalog,
) -> Result<Bytes, MediaError> {
    let mut output = String::new();
    let mut variant_next = false;
    for line in text.lines().map(str::trim) {
        let rewritten = if line.starts_with("#EXT-X-") {
            let (tag, raw) = line.split_once(':').unwrap_or((line, ""));
            match tag {
                "#EXT-X-KEY" | "#EXT-X-SESSION-KEY" | "#EXT-X-MAP" | "#EXT-X-MEDIA" | "#EXT-X-I-FRAME-STREAM-INF" => {
                    let attributes = manifest::attributes(raw)?;
                    if let Some((_, uri)) = attributes.iter().find(|(name, _)| *name == "URI") {
                        let kind = match tag {
                            "#EXT-X-KEY" | "#EXT-X-SESSION-KEY" => Kind::Key,
                            "#EXT-X-MAP" => Kind::Media,
                            _ => Kind::Manifest,
                        };
                        let local = catalog.register_inner(
                            resolve(base, uri)?,
                            kind,
                            depth + usize::from(kind == Kind::Manifest),
                            false,
                            Some(variables),
                        )?;
                        // Preserve every non-URI attribute exactly, including
                        // quoting and commas in names/codecs.
                        let mut quoted = false;
                        let mut start = 0;
                        let mut fields = Vec::new();
                        for (index, character) in raw.char_indices().chain(std::iter::once((raw.len(), ','))) {
                            if character == '"' {
                                quoted = !quoted;
                            }
                            if character == ',' && !quoted {
                                let field = raw[start..index].trim();
                                fields.push(if field.split_once('=').is_some_and(|(name, _)| name.trim() == "URI") {
                                    format!("URI=\"{local}\"")
                                } else {
                                    field.to_owned()
                                });
                                start = index + 1;
                            }
                        }
                        format!("{tag}:{}", fields.join(","))
                    } else {
                        line.to_owned()
                    }
                }
                "#EXT-X-STREAM-INF" => {
                    variant_next = true;
                    line.to_owned()
                }
                "#EXT-X-VERSION"
                | "#EXT-X-TARGETDURATION"
                | "#EXT-X-MEDIA-SEQUENCE"
                | "#EXT-X-DISCONTINUITY-SEQUENCE"
                | "#EXT-X-ENDLIST"
                | "#EXT-X-PLAYLIST-TYPE"
                | "#EXT-X-BYTERANGE"
                | "#EXT-X-DISCONTINUITY"
                | "#EXT-X-PROGRAM-DATE-TIME"
                | "#EXT-X-INDEPENDENT-SEGMENTS"
                | "#EXT-X-START"
                | "#EXT-X-I-FRAMES-ONLY" => line.to_owned(),
                // Everything else is withheld from FFmpeg, as HLS clients must
                // ignore tags they do not implement: informational tags (date
                // ranges, session data, ad cues, bitrate hints), content
                // steering and the low-latency extensions (parts, preload
                // hints, rendition reports, server control). Their URIs are
                // never fetched; full segments are recorded instead.
                _ => continue,
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            let kind = if variant_next { Kind::Manifest } else { Kind::Media };
            variant_next = false;
            catalog.register_inner(
                resolve(base, line)?,
                kind,
                depth + usize::from(kind == Kind::Manifest),
                false,
                Some(variables),
            )?
        } else {
            line.to_owned()
        };
        output.push_str(&rewritten);
        output.push('\n');
    }
    Ok(Bytes::from(output))
}

/// `finalize` closes a live HLS media playlist so FFmpeg stops reloading it.
fn rewrite_manifest(
    text: &str,
    base: &Url,
    depth: usize,
    imports: &manifest::Variables,
    finalize: bool,
    catalog: &mut Catalog,
) -> Result<(Bytes, bool, &'static str), MediaError> {
    if text.starts_with("#EXTM3U") {
        let (mut text, variables) = manifest::substitute_variables(text, base, imports, catalog.max_manifest_bytes)?;
        let (info, _) = manifest::parse_hls(&text, base)?;
        if finalize && info.is_live {
            text.push_str("#EXT-X-ENDLIST\n");
        }
        let body = rewrite(&text, base, depth, &Arc::new(variables), catalog)?;
        Ok((body, info.is_live, "application/vnd.apple.mpegurl"))
    } else {
        let text = crate::subtitle::filter_dash_for_ffmpeg(text)?;
        let (bytes, live) = crate::dash_gateway::rewrite(&text, base, catalog)?;
        Ok((Bytes::from(bytes), live, "application/dash+xml"))
    }
}

struct Shared {
    transport: NetworkTransport,
    headers: HeaderMap,
    auth: MediaSessionAuth,
    catalog: Mutex<Catalog>,
    config: Arc<MediaConfig>,
    prefix: String,
    live_deadline: Option<std::time::Instant>,
    host: String,
    cancel: CancellationToken,
    failed: AtomicBool,
    requests: Arc<Semaphore>,
    /// Accepted connections still waiting for a request permit.
    queued: AtomicUsize,
    next_manifest_refresh: Mutex<HashMap<String, tokio::time::Instant>>,
}
impl Shared {
    /// Records an upstream failure. Requests interrupted by shutdown or user
    /// cancellation are not failures of the media: FFmpeg has already exited
    /// or is being stopped, and its own outcome decides the result.
    fn fail(&self) {
        if !self.cancel.is_cancelled() {
            self.failed.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct Gateway {
    shared: Arc<Shared>,
    server: Option<tokio::task::JoinHandle<()>>,
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.shared.cancel.cancel();
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }
}

impl Gateway {
    /// Serve this verified live window once before normal refreshes resume.
    /// Used to align independently collected text subtitles with FFmpeg's
    /// first video segment. The source text remains only in memory.
    #[allow(dead_code)] // 转换字幕目前只支持点播，直播对齐尚未使用；只有测试调用
    pub fn pin_hls_manifest(&mut self, upstream: &str, text: &str) -> Result<(), MediaError> {
        if !text.trim_start().starts_with("#EXTM3U") {
            return Err(MediaError::InvalidManifest);
        }
        let url = network_url(upstream)?;
        let mut catalog = self.shared.catalog.lock().unwrap();
        let index = catalog
            .resources
            .iter()
            .position(|resource| resource.kind == Kind::Manifest && resource.url == url)
            .ok_or(MediaError::InvalidManifest)?;
        let depth = catalog.resources[index].depth;
        let imports = catalog.resources[index].imports.clone();
        let (body, refresh, content_type) = rewrite_manifest(text.trim(), &url, depth, &imports, false, &mut catalog)?;
        let resource = &mut catalog.resources[index];
        resource.body = Some(body);
        resource.refresh = refresh;
        resource.content_type = content_type;
        resource.pinned_once = true;
        Ok(())
    }
    /// `imports` are the variables of the multivariant playlist the inputs were
    /// selected from; media playlists opened directly may reference them.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        transport: NetworkTransport,
        config: Arc<MediaConfig>,
        headers: HeaderMap,
        auth: MediaSessionAuth,
        inputs: &mut [String],
        imports: manifest::Variables,
        recording_duration: Option<std::time::Duration>,
        cancel: CancellationToken,
    ) -> Result<Self, MediaError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let host = listener.local_addr()?.to_string();
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut catalog = Catalog::new(
            format!("http://{host}/{token}"),
            transport.max_resources,
            config.max_playlists,
            config.max_manifest_bytes,
        );
        let imports = Arc::new(imports);
        for input in inputs {
            *input = catalog.register_inner(network_url(input)?, Kind::Manifest, 0, false, Some(&imports))?;
        }
        let mut index = 0;
        let mut playlists = 0;
        while index < catalog.resources.len() {
            let resource = &catalog.resources[index];
            if resource.kind == Kind::Manifest {
                playlists += 1;
                if playlists > config.max_playlists {
                    return Err(MediaError::ManifestLimit);
                }
                let mut response = transport.get(resource.url.clone(), &headers, &auth, &cancel).await?;
                if !response.status().is_success() {
                    return Err(MediaError::HttpStatus(response.status().as_u16()));
                }
                let final_url = network_url(response.url().as_str())?;
                let bytes = bounded_body(&mut response, config.max_manifest_bytes, &cancel).await?;
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| MediaError::InvalidManifest)?
                    .trim_start_matches('\u{feff}')
                    .trim();
                let depth = resource.depth;
                let imports = resource.imports.clone();
                let (body, refresh, content_type) =
                    rewrite_manifest(text, &final_url, depth, &imports, false, &mut catalog)?;
                catalog.resources[index].body = Some(body);
                catalog.resources[index].refresh = refresh;
                catalog.resources[index].content_type = content_type;
            }
            index += 1;
        }
        catalog.stale_after = Some(LIVE_WINDOW_GRACE);
        let live_deadline = recording_duration.map(|duration| {
            std::time::Instant::now() + duration + std::time::Duration::from_secs(config.live_finalize_grace_secs)
        });
        let shared = Arc::new(Shared {
            requests: Arc::new(Semaphore::new(transport.max_concurrent_requests)),
            queued: AtomicUsize::new(0),
            next_manifest_refresh: Mutex::new(HashMap::new()),
            transport,
            headers,
            auth,
            host,
            cancel,
            failed: AtomicBool::new(false),
            live_deadline,
            catalog: Mutex::new(catalog),
            config,
            prefix: format!("/{token}"),
        });
        let server_state = shared.clone();
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            // FFmpeg opens one connection per playlist, key and segment and can
            // briefly exceed the upstream concurrency. Those connections wait
            // for a permit; only an implausible backlog is refused, with a
            // proper HTTP status instead of a reset.
            let queue_limit = server_state.transport.max_concurrent_requests.saturating_mul(4);
            loop {
                tokio::select! {
                    biased;
                    _ = server_state.cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, peer)) = accepted else { break; };
                        if !peer.ip().is_loopback() { continue; }
                        let state = server_state.clone();
                        let busy = state.queued.load(Ordering::Acquire) >= queue_limit;
                        if !busy {
                            state.queued.fetch_add(1, Ordering::AcqRel);
                        }
                        connections.spawn(async move {
                            let _permit = if busy {
                                None
                            } else {
                                let permit = tokio::select! {
                                    _ = state.cancel.cancelled() => None,
                                    permit = state.requests.clone().acquire_owned() => permit.ok(),
                                };
                                state.queued.fetch_sub(1, Ordering::AcqRel);
                                if permit.is_none() { return; }
                                permit
                            };
                            let service_state = state.clone();
                            let connection = hyper::server::conn::http1::Builder::new()
                                .timer(TokioTimer::new())
                                .header_read_timeout(std::time::Duration::from_secs(10))
                                .keep_alive(false).max_buf_size(16 * 1024)
                                .serve_connection(TokioIo::new(stream), hyper::service::service_fn(move |request| {
                                    let state = service_state.clone();
                                    async move {
                                        if busy {
                                            let mut response = full(StatusCode::SERVICE_UNAVAILABLE, Bytes::new());
                                            response.headers_mut().insert(header::RETRY_AFTER, 1.into());
                                            return Ok(response);
                                        }
                                        serve(request, state).await
                                    }
                                }));
                            tokio::select! { _ = state.cancel.cancelled() => {}, _ = connection => {} }
                        });
                    },
                    _ = connections.join_next(), if !connections.is_empty() => {},
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Ok(Self { shared, server: Some(server) })
    }
    pub async fn shutdown(&mut self) {
        self.shared.cancel.cancel();
        if let Some(server) = self.server.take() {
            let _ = server.await;
        }
    }
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }
    /// Publishes a converted WebVTT document under its own capability URL, so
    /// FFmpeg reads it like every other input: over loopback HTTP, never from
    /// a file. The text stays in memory and is not fetched from anywhere.
    pub fn serve_text(&self, text: String) -> String {
        let mut catalog = self.shared.catalog.lock().unwrap();
        let route = format!("/{}/asset.vtt", uuid::Uuid::new_v4().simple());
        let local = format!("{}{route}", catalog.base);
        let url = Url::parse(&local).expect("gateway base is a valid URL");
        let key = format!("text:{route}");
        let index = catalog.resources.len();
        catalog.urls.insert(key.clone(), index);
        catalog.resources.push(Resource {
            url,
            key,
            kind: Kind::Text,
            depth: 0,
            route,
            body: Some(Bytes::from(text)),
            template: None,
            imports: Default::default(),
            refresh: false,
            pinned_once: false,
            content_type: "text/vtt",
            used: std::time::Instant::now(),
        });
        local
    }
}

async fn bounded_body(
    response: &mut crate::network::NetworkResponse,
    max: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, MediaError> {
    if response.content_length().is_some_and(|size| size > max as u64) {
        return Err(MediaError::ManifestLimit);
    }
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(MediaError::Cancelled),
            result = response.chunk() => result.map_err(|_| MediaError::Network)?,
        };
        let Some(chunk) = chunk else {
            return Ok(bytes);
        };
        if bytes.len().saturating_add(chunk.len()) > max {
            return Err(MediaError::ManifestLimit);
        }
        bytes.extend_from_slice(&chunk);
    }
}

fn full(status: StatusCode, bytes: Bytes) -> Response<Body> {
    let mut response = Response::new(Full::new(bytes.clone()).map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response.headers_mut().insert(header::CONTENT_LENGTH, bytes.len().into());
    response
}

async fn serve(request: Request<Incoming>, shared: Arc<Shared>) -> Result<Response<Body>, Infallible> {
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        || request.uri().authority().is_some()
        || request.uri().query().is_some()
        || request.headers().get(header::HOST).and_then(|value| value.to_str().ok()) != Some(&shared.host)
        || request.headers().contains_key(header::ORIGIN)
        || request.headers().contains_key(header::TRANSFER_ENCODING)
        || request.headers().get(header::CONTENT_LENGTH).is_some_and(|value| value != "0")
    {
        return Ok(full(StatusCode::FORBIDDEN, Bytes::new()));
    }
    let resource = {
        let mut catalog = shared.catalog.lock().unwrap();
        let found = request.uri().path().strip_prefix(&shared.prefix).and_then(|path| {
            catalog.resources.iter().enumerate().find_map(|(index, resource)| {
                if path == resource.route && resource.template.is_none() {
                    return Some((index, resource.clone()));
                }
                let suffix = path.strip_prefix(&resource.route)?.strip_prefix('/')?;
                let mut found = resource.clone();
                found.url = resource.template.as_ref()?.resolve(suffix).ok()?;
                Some((index, found))
            })
        });
        if let Some((index, resource)) = &found {
            let stored = &mut catalog.resources[*index];
            stored.used = std::time::Instant::now();
            if resource.pinned_once && request.method() == Method::GET {
                stored.pinned_once = false;
            }
            if resource.template.is_some() && !catalog.expand(&resource.url) {
                shared.failed.store(true, Ordering::Release);
                return Ok(full(StatusCode::SERVICE_UNAVAILABLE, Bytes::new()));
            }
        }
        found.map(|(_, resource)| resource)
    };
    let Some(resource) = resource else {
        return Ok(full(StatusCode::NOT_FOUND, Bytes::new()));
    };
    let result = respond(&request, &resource, shared.clone()).await;
    Ok(match result {
        Ok(response) => response,
        Err(_) => {
            shared.fail();
            full(StatusCode::BAD_GATEWAY, Bytes::new())
        }
    })
}

async fn respond(
    request: &Request<Incoming>,
    resource: &Resource,
    shared: Arc<Shared>,
) -> Result<Response<Body>, MediaError> {
    if resource.kind == Kind::Text {
        let bytes = resource.body.clone().unwrap_or_default();
        let mut response =
            full(StatusCode::OK, if request.method() == Method::HEAD { Bytes::new() } else { bytes.clone() });
        response.headers_mut().insert(header::CONTENT_LENGTH, bytes.len().into());
        response.headers_mut().insert(header::CONTENT_TYPE, resource.content_type.parse().unwrap());
        return Ok(response);
    }
    if resource.kind == Kind::Manifest {
        let empty = Bytes::new();
        let bytes = resource.body.as_ref().unwrap_or(&empty);
        let refreshed;
        let bytes = if !resource.pinned_once && (resource.refresh || resource.body.is_none()) {
            if resource.refresh {
                // FFmpeg's SegmentList reader otherwise busy-polls an unchanged
                // MPD and exhausts max_reload before the next segment exists.
                // Pace each live source without hiding any network errors.
                // Each source reserves its own next slot; the lock is released
                // before waiting so other tracks' playlists refresh in parallel.
                let slot = {
                    let mut refreshes = shared.next_manifest_refresh.lock().unwrap();
                    let now = tokio::time::Instant::now();
                    let slot = refreshes.get(&resource.route).copied().filter(|next| *next > now).unwrap_or(now);
                    refreshes.insert(resource.route.clone(), slot + shared.transport.live_manifest_refresh);
                    slot
                };
                tokio::select! { biased;
                    _ = shared.cancel.cancelled() => return Err(MediaError::Cancelled),
                    _ = tokio::time::sleep_until(slot) => {},
                }
            }
            let mut upstream =
                shared.transport.get(resource.url.clone(), &shared.headers, &shared.auth, &shared.cancel).await?;
            if !upstream.status().is_success() {
                return Err(MediaError::HttpStatus(upstream.status().as_u16()));
            }
            let base = network_url(upstream.url().as_str())?;
            let body = bounded_body(&mut upstream, shared.config.max_manifest_bytes, &shared.cancel).await?;
            let text = std::str::from_utf8(&body)
                .map_err(|_| MediaError::InvalidManifest)?
                .trim_start_matches('\u{feff}')
                .trim();
            let finalize = shared.live_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline);
            let mut catalog = shared.catalog.lock().unwrap();
            refreshed = rewrite_manifest(text, &base, resource.depth, &resource.imports, finalize, &mut catalog)?.0;
            &refreshed
        } else {
            bytes
        };
        let mut response =
            full(StatusCode::OK, if request.method() == Method::HEAD { Bytes::new() } else { bytes.clone() });
        response.headers_mut().insert(header::CONTENT_LENGTH, bytes.len().into());
        response.headers_mut().insert(header::CONTENT_TYPE, resource.content_type.parse().unwrap());
        return Ok(response);
    }
    let mut headers = shared.headers.clone();
    if let Some(range) = request.headers().get(header::RANGE) {
        let range_text = range.to_str().map_err(|_| MediaError::GatewayFailed)?;
        let range_body = range_text.strip_prefix("bytes=").ok_or(MediaError::GatewayFailed)?;
        let (start, end) = range_body.split_once('-').ok_or(MediaError::GatewayFailed)?;
        if (start.is_empty() && end.is_empty())
            || (!start.is_empty() && start.parse::<u64>().is_err())
            || (!end.is_empty() && end.parse::<u64>().is_err())
        {
            return Err(MediaError::GatewayFailed);
        }
        headers.insert(header::RANGE, range.clone());
    }
    let cache =
        shared.transport.cache.as_ref().filter(|_| resource.kind == Kind::Media && request.method() == Method::GET);
    let cache_key = cache
        .map(|_| crate::cache::Cache::key_scoped(&resource.url, &headers, &shared.transport.cache_scope(&shared.auth)));
    // A file lock covers lookup, network validation and publication across
    // downloader instances and processes. Checkpoint jobs retain this lease
    // even when cancellation drops the surrounding request future.
    let lease = if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) {
        match cache.lease(key, &shared.cancel).await {
            Ok(lease) => Some(lease),
            Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
            Err(error) => {
                // The cache is an optimisation: an unusable directory must
                // not fail a download the network can still serve.
                tracing::warn!(%error, "media cache unavailable; resource served without it");
                None
            }
        }
    } else {
        None
    };
    let (cache, cache_key) = if lease.is_some() { (cache, cache_key) } else { (None, None) };
    let cached =
        if let (Some(cache), Some(key)) = (cache, cache_key.as_ref()) { cache.read(key.clone()).await } else { None };
    let original_headers = headers.clone();
    let mut partial = if cached.is_none() && shared.transport.resume_partial_segments {
        if let (Some(cache), Some(key), Some(lease)) = (cache, cache_key.as_ref(), lease.as_ref()) {
            cache.read_partial(key.clone(), lease.clone()).await
        } else {
            None
        }
    } else {
        None
    };
    if let Some(prefix) = &partial {
        headers.insert(header::RANGE, prefix.range().parse().map_err(|_| MediaError::GatewayFailed)?);
        headers.insert(header::IF_RANGE, prefix.etag.parse().map_err(|_| MediaError::GatewayFailed)?);
    }
    if let Some(entry) = &cached {
        headers.insert(header::IF_NONE_MATCH, entry.etag.parse().map_err(|_| MediaError::GatewayFailed)?);
    }
    let mut upstream = shared.transport.get(resource.url.clone(), &headers, &shared.auth, &shared.cancel).await?;
    if partial.as_ref().is_some_and(|prefix| !prefix.accepts(upstream.url(), upstream.status(), upstream.headers())) {
        // Includes ignored Range (200), unsatisfied Range (416), validator,
        // total-length, Content-Range and final redirect changes. Never join
        // unverified suffixes; repeat the original request exactly once.
        drop(upstream);
        if let (Some(cache), Some(key), Some(lease)) = (cache, cache_key.as_ref(), lease.as_ref()) {
            cache.discard_partial(key.clone(), lease.clone()).await;
        }
        partial = None;
        headers = original_headers;
        upstream = shared.transport.get(resource.url.clone(), &headers, &shared.auth, &shared.cancel).await?;
    }
    // A live segment can be announced shortly before its upload is complete.
    // Wait only inside the recording deadline; VOD missing resources still fail.
    while upstream.status() == StatusCode::NOT_FOUND
        && shared.live_deadline.is_some_and(|deadline| std::time::Instant::now() < deadline)
    {
        drop(upstream);
        tokio::select! { biased; _ = shared.cancel.cancelled() => return Err(MediaError::Cancelled), _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {} }
        upstream = shared.transport.get(resource.url.clone(), &headers, &shared.auth, &shared.cancel).await?;
    }
    if upstream.status() == StatusCode::NOT_MODIFIED
        && cached.as_ref().is_some_and(|entry| !entry.matches_url(upstream.url()))
    {
        headers.remove(header::IF_NONE_MATCH);
        upstream = shared.transport.get(resource.url.clone(), &headers, &shared.auth, &shared.cancel).await?;
    }
    if upstream.status() == StatusCode::NOT_MODIFIED {
        let entry = cached.ok_or(MediaError::GatewayFailed)?;
        if upstream.headers().get(header::ETAG).is_some_and(|tag| tag.as_bytes() != entry.etag.as_bytes()) {
            return Err(MediaError::GatewayFailed);
        }
        let mut response =
            full(StatusCode::from_u16(entry.status).map_err(|_| MediaError::GatewayFailed)?, Bytes::from(entry.bytes));
        for (name, value) in [(header::CONTENT_TYPE, entry.content_type), (header::CONTENT_RANGE, entry.content_range)]
        {
            if let Some(value) = value {
                response.headers_mut().insert(name, value.parse().map_err(|_| MediaError::GatewayFailed)?);
            }
        }
        return Ok(response);
    }
    if !upstream.status().is_success() {
        return Err(MediaError::HttpStatus(upstream.status().as_u16()));
    }
    if resource.kind == Kind::Key {
        let key = bounded_body(&mut upstream, 16, &shared.cancel).await?;
        if key.len() != 16 {
            return Err(MediaError::GatewayFailed);
        }
        let mut response =
            full(StatusCode::OK, if request.method() == Method::HEAD { Bytes::new() } else { Bytes::from(key) });
        response.headers_mut().insert(header::CONTENT_LENGTH, 16.into());
        return Ok(response);
    }
    let status = upstream.status();
    let response_headers = upstream.headers().clone();
    if request.method() == Method::HEAD {
        let mut response = full(status, Bytes::new());
        response.headers_mut().remove(header::CONTENT_LENGTH);
        copy_response_headers(&response_headers, &mut response);
        return Ok(response);
    }
    if let (Some(cache), Some(key)) = (cache, cache_key.clone()) {
        let cacheable =
            response_headers.get(header::ETAG).and_then(|v| v.to_str().ok()).is_some_and(crate::cache::valid_etag)
                && upstream.content_length().is_some_and(|length| length <= cache.resource_limit as u64)
                && !response_headers
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|value| value.split(',').any(|part| part.trim().eq_ignore_ascii_case("no-store")))
                && !response_headers.get(header::VARY).is_some_and(|value| value == "*");
        if cacheable {
            let final_url = upstream.url().clone();
            if partial.is_none() && shared.transport.resume_partial_segments {
                partial = crate::cache::Partial::new(&final_url, status, &response_headers, cache.resource_limit);
                if partial.as_ref().is_some_and(|prefix| !prefix.matches_request(&headers)) {
                    return Err(MediaError::GatewayFailed);
                }
            }
            // The response head is known now. Forward the body while it is
            // copied into the cache, so a throttled or slow segment cannot
            // outlast FFmpeg's read timeout before the first byte arrives.
            let (status, response_headers, expected) = match &partial {
                Some(prefix) => (
                    StatusCode::from_u16(prefix.status).map_err(|_| MediaError::GatewayFailed)?,
                    prefix.headers(),
                    prefix.length(),
                ),
                None => {
                    let length = upstream.content_length().ok_or(MediaError::GatewayFailed)? as usize;
                    (status, response_headers, length)
                }
            };
            let replay = partial.as_ref().filter(|prefix| !prefix.bytes.is_empty()).map(|prefix| prefix.bytes.clone());
            let cache = cache.clone();
            let tee = Tee {
                received: replay.as_ref().map_or(0, Vec::len),
                replay: replay.map(Bytes::from),
                upstream,
                shared,
                cache,
                key,
                lease,
                final_url,
                status,
                headers: response_headers.clone(),
                partial,
                body: Vec::new(),
                expected,
                store: true,
                done: false,
            };
            let stream = futures_util::stream::unfold(tee, |tee| tee.next());
            let mut response = Response::new(StreamBody::new(stream).boxed_unsync());
            *response.status_mut() = status;
            copy_response_headers(&response_headers, &mut response);
            return Ok(response);
        }
    }
    if partial.is_some() {
        // The suffix answering a resume request can no longer be stored (for
        // example it now forbids caching). It is never forwarded as if it were
        // the whole resource; drop the prefix so the next attempt starts clean.
        if let (Some(cache), Some(key), Some(lease)) = (cache, cache_key, lease) {
            cache.discard_partial(key, lease).await;
        }
        return Err(MediaError::GatewayFailed);
    }
    // No detached pump: upstream ownership stays in Hyper's response body.
    // Disconnect/cancel drops the body and connection permit together, and
    // shutdown's connection JoinSet therefore also awaits all upstream work.
    let stream = upstream.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => Ok(Frame::data(bytes)),
        Err(_) => {
            shared.fail();
            Err(std::io::Error::other("media upstream failed"))
        }
    });
    let mut response = Response::new(StreamBody::new(stream).boxed_unsync());
    *response.status_mut() = status;
    copy_response_headers(&response_headers, &mut response);
    Ok(response)
}

/// Forwards an upstream body to FFmpeg while copying it into the cache. The
/// stream is owned by Hyper's response body, like the uncached path.
struct Tee {
    upstream: crate::network::NetworkResponse,
    shared: Arc<Shared>,
    cache: Arc<crate::cache::Cache>,
    key: String,
    lease: Option<Arc<crate::cache::Lease>>,
    final_url: Url,
    status: StatusCode,
    headers: HeaderMap,
    /// Resumable prefix, checkpointed to disk as it grows.
    partial: Option<crate::cache::Partial>,
    /// In-memory copy of a response that cannot be resumed.
    body: Vec<u8>,
    /// Verified bytes restored from disk, sent before the upstream suffix.
    replay: Option<Bytes>,
    received: usize,
    expected: usize,
    /// Cleared when a cache write fails: the body keeps flowing, uncached.
    store: bool,
    done: bool,
}
impl Tee {
    async fn next(mut self) -> Option<(Result<Frame<Bytes>, std::io::Error>, Self)> {
        if self.done {
            return None;
        }
        if let Some(bytes) = self.replay.take() {
            return Some((Ok(Frame::data(bytes)), self));
        }
        match self.upstream.chunk().await {
            Ok(Some(bytes)) if self.received.saturating_add(bytes.len()) <= self.expected => {
                self.received += bytes.len();
                if self.store {
                    let flush = match &mut self.partial {
                        Some(prefix) => {
                            prefix.bytes.extend_from_slice(&bytes);
                            prefix.bytes.len() < prefix.length()
                                && (prefix.persisted() == 0
                                    || (prefix.bytes.len() - prefix.persisted()) as u64
                                        >= self.shared.transport.partial_flush_bytes)
                        }
                        None => {
                            self.body.extend_from_slice(&bytes);
                            false
                        }
                    };
                    if flush {
                        self.checkpoint().await;
                    }
                }
                if self.received == self.expected {
                    // Hyper stops polling once Content-Length is satisfied, so
                    // the entry is stored before the final bytes are released.
                    if self.store {
                        self.publish().await;
                    }
                    self.done = true;
                }
                Some((Ok(Frame::data(bytes)), self))
            }
            Ok(None) if self.received == self.expected => {
                if self.store {
                    self.publish().await;
                }
                None
            }
            result => {
                if result.is_ok_and(|chunk| chunk.is_some()) {
                    // More bytes than the validated length: the stored prefix
                    // no longer describes this resource.
                    if let Some(lease) = self.lease.clone().filter(|_| self.partial.is_some()) {
                        self.cache.discard_partial(self.key.clone(), lease).await;
                    }
                } else if self.store
                    && self
                        .partial
                        .as_ref()
                        .is_some_and(|prefix| prefix.bytes.len() > prefix.persisted() && prefix.bytes.len() < prefix.length())
                {
                    // Keep what arrived so the next attempt resumes inside the segment.
                    self.checkpoint().await;
                }
                self.shared.fail();
                self.done = true;
                Some((Err(std::io::Error::other("media upstream failed")), self))
            }
        }
    }
    async fn checkpoint(&mut self) {
        let (Some(prefix), Some(lease)) = (self.partial.as_mut(), self.lease.clone()) else {
            return;
        };
        if let Err(error) = self.cache.checkpoint(self.key.clone(), prefix, lease).await {
            // Full budget, locked or unwritable cache files: the last committed
            // prefix stays valid on disk and this response continues uncached.
            tracing::warn!(%error, "media cache checkpoint failed; resource continues without cache");
            self.store = false;
            self.partial = None;
        }
    }
    async fn publish(&mut self) {
        let bytes = match self.partial.take() {
            Some(prefix) => {
                if let Some(lease) = self.lease.clone() {
                    self.cache.discard_partial(self.key.clone(), lease).await;
                }
                prefix.bytes
            }
            None => std::mem::take(&mut self.body),
        };
        self.cache
            .put_leased(self.key.clone(), &self.final_url, self.status.as_u16(), &self.headers, bytes, self.lease.clone())
            .await;
    }
}

fn copy_response_headers(response_headers: &HeaderMap, response: &mut Response<Body>) {
    for name in [header::CONTENT_LENGTH, header::CONTENT_RANGE, header::CONTENT_TYPE, header::ACCEPT_RANGES] {
        if let Some(value) = response_headers.get(&name) {
            response.headers_mut().insert(name, value.clone());
        }
    }
}

#[cfg(test)]
#[path = "partial_http_tests.rs"]
mod partial_http_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn origin(truncated: bool) -> (String, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            loop {
                let socket = tokio::select! {
                    _ = token.cancelled() => break,
                    accepted = listener.accept() => accepted.unwrap().0,
                };
                tokio::spawn(async move {
                    let mut socket = socket;
                    let mut bytes = [0; 4096];
                    let count = socket.read(&mut bytes).await.unwrap();
                    let request = String::from_utf8_lossy(&bytes[..count]);
                    let body = if request.contains("vod.m3u8") {
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment.ts?secret=not-for-ffmpeg\n#EXT-X-ENDLIST\n"
                    } else {
                        "media bytes"
                    };
                    let length = if truncated && !request.contains("vod.m3u8") { 100 } else { body.len() };
                    let response =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}");
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (url, cancel)
    }

    #[tokio::test]
    async fn disconnected_consumers_release_stalled_upstreams_and_shutdown_joins_all_streams() {
        use std::sync::atomic::AtomicUsize;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let origin_cancel = CancellationToken::new();
        let token = origin_cancel.clone();
        let active_tasks = active.clone();
        let peak_tasks = peak.clone();
        let origin_task = tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = token.cancelled() => break,
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let active = active_tasks.clone();
                        let peak = peak_tasks.clone();
                        tasks.spawn(async move {
                            let mut request = Vec::new();
                            let mut byte = [0; 1];
                            while !request.ends_with(b"\r\n\r\n") {
                                if socket.read(&mut byte).await.unwrap() == 0 { return; }
                                request.push(byte[0]);
                            }
                            if String::from_utf8_lossy(&request).contains("vod.m3u8") {
                                let body = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n";
                                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                            } else {
                                let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(count, Ordering::SeqCst);
                                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\nConnection: close\r\n\r\nx").await;
                                // Never finish the body. The gateway must close
                                // this socket when its consumer disconnects.
                                let _ = socket.read(&mut byte).await;
                                active.fetch_sub(1, Ordering::SeqCst);
                            }
                        });
                    }
                }
            }
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        });
        let config = Arc::new(MediaConfig::default());
        let network = crate::MediaNetworkConfig { max_concurrent_requests: 1, ..Default::default() };
        let transport = NetworkTransport::new(&network, config.network_timeout).unwrap();
        let cancel = CancellationToken::new();
        let mut inputs = vec![format!("{origin}/vod.m3u8")];
        let mut gateway =
            Gateway::start(transport, config, HeaderMap::new(), Default::default(), &mut inputs, Default::default(), None, cancel.clone())
                .await
                .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let manifest = client.get(&inputs[0]).send().await.unwrap().text().await.unwrap();
        let media = Url::parse(manifest.lines().find(|line| line.starts_with("http:")).unwrap()).unwrap();
        async fn connect(media: &Url) -> tokio::net::TcpStream {
            let host = format!("127.0.0.1:{}", media.port().unwrap());
            let mut socket = tokio::net::TcpStream::connect(&host).await.unwrap();
            socket
                .write_all(
                    format!("GET {} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n", media.path()).as_bytes(),
                )
                .await
                .unwrap();
            let mut bytes = Vec::new();
            let mut byte = [0; 1];
            while !bytes.ends_with(b"\r\n\r\n") {
                assert_eq!(socket.read(&mut byte).await.unwrap(), 1);
                bytes.push(byte[0]);
            }
            socket
        }
        for _ in 0..12 {
            let socket = tokio::time::timeout(std::time::Duration::from_secs(2), connect(&media)).await.unwrap();
            assert_eq!(active.load(Ordering::SeqCst), 1);
            drop(socket);
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while active.load(Ordering::SeqCst) != 0 || gateway.shared.requests.available_permits() != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("disconnected downstream must release stalled upstream and permit");
        }
        let socket = connect(&media).await;
        assert_eq!(active.load(Ordering::SeqCst), 1);
        gateway.shutdown().await;
        assert_eq!(gateway.shared.requests.available_permits(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown must drop all upstream response bodies");
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert!(!gateway.failed());
        drop(socket);
        origin_cancel.cancel();
        origin_task.await.unwrap();
    }

    #[tokio::test]
    async fn gateway_serves_only_capability_ids_and_shuts_down_after_cancel() {
        let (origin, origin_cancel) = origin(false).await;
        let config = Arc::new(MediaConfig::default());
        let transport = NetworkTransport::new(&Default::default(), config.network_timeout).unwrap();
        let cancel = CancellationToken::new();
        let mut inputs = vec![format!("{origin}/vod.m3u8")];
        let mut gateway = Gateway::start(
            transport,
            config,
            HeaderMap::new(),
            MediaSessionAuth::default(),
            &mut inputs,
            Default::default(),
            None,
            cancel.clone(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let playlist = client.get(&inputs[0]).send().await.unwrap().text().await.unwrap();
        let head = client.head(&inputs[0]).send().await.unwrap();
        assert_eq!(
            head.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap().parse::<usize>().unwrap(),
            playlist.len()
        );
        assert!(!playlist.contains(&origin));
        assert!(!playlist.contains("secret="));
        let media = playlist.lines().find(|line| line.starts_with("http:")).unwrap();
        assert_eq!(client.get(media).send().await.unwrap().text().await.unwrap(), "media bytes");
        let head = client.head(media).send().await.unwrap();
        assert_eq!(head.headers().get(header::CONTENT_LENGTH).unwrap(), "11");
        assert_eq!(
            client.get(&inputs[0]).header("Host", "evil.example").send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client.get(&inputs[0]).header("Origin", "https://evil.example").send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let unknown = inputs[0].replace("/asset.m3u8", "/missing.m3u8");
        assert_eq!(client.get(unknown).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        cancel.cancel();
        gateway.shutdown().await;
        assert!(client.get(&inputs[0]).send().await.is_err());
        assert!(!gateway.failed());
        origin_cancel.cancel();
    }

    #[tokio::test]
    async fn truncated_upstream_marks_session_failed_even_if_ffmpeg_might_recover() {
        let (origin, origin_cancel) = origin(true).await;
        let config = Arc::new(MediaConfig::default());
        let transport = NetworkTransport::new(&Default::default(), config.network_timeout).unwrap();
        let mut inputs = vec![format!("{origin}/vod.m3u8")];
        let mut gateway = Gateway::start(
            transport,
            config,
            HeaderMap::new(),
            MediaSessionAuth::default(),
            &mut inputs,
            Default::default(),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let playlist = client.get(&inputs[0]).send().await.unwrap().text().await.unwrap();
        let media = playlist.lines().find(|line| line.starts_with("http:")).unwrap();
        let response = client.get(media).send().await;
        if let Ok(response) = response {
            assert!(response.bytes().await.is_err());
        }
        assert!(gateway.failed());
        gateway.shutdown().await;
        origin_cancel.cancel();
    }

    fn catalog(max_resources: usize) -> Catalog {
        Catalog::new("http://127.0.0.1:1234/cap".into(), max_resources, 4, 1024 * 1024)
    }
    fn hls(text: &str, base: &Url, imports: &manifest::Variables, catalog: &mut Catalog) -> Result<String, MediaError> {
        let (body, ..) = rewrite_manifest(text, base, 0, imports, false, catalog)?;
        Ok(String::from_utf8(body.to_vec()).unwrap())
    }
    fn upstream_urls(catalog: &Catalog) -> Vec<&str> {
        catalog.resources.iter().map(|resource| resource.url.as_str()).collect()
    }

    #[test]
    fn rewriting_withholds_unimplemented_tags_and_preserves_range_identity() {
        let base = Url::parse("https://origin.example/live/video.m3u8").unwrap();
        let mut catalog = catalog(16);
        // Passive tags of ordinary public streams plus the low-latency
        // extensions: none is forwarded and none of their URIs is fetched.
        let text = concat!(
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:4\n#EXT-X-ALLOW-CACHE:YES\n",
            "#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=1.0,CAN-SKIP-UNTIL=24\n",
            "#EXT-X-PART-INF:PART-TARGET=0.5\n",
            "#EXT-X-CONTENT-STEERING:SERVER-URI=\"https://steer.example/manifest\"\n",
            "#EXT-X-SESSION-DATA:DATA-ID=\"com.example.title\",URI=\"https://data.example/title.json\"\n",
            "#EXT-X-DATERANGE:ID=\"ad\",START-DATE=\"2026-01-01T00:00:00Z\",X-AD-URL=\"https://ads.example/1\"\n",
            "#EXT-X-CUE-OUT:30\n#EXT-X-BITRATE:1200\n",
            "#EXTINF:4,\nfull-1.ts\n#EXT-X-CUE-IN\n",
            "#EXT-X-PART:DURATION=0.5,URI=\"part-2.0.ts\",INDEPENDENT=YES\n",
            "#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part-2.1.ts\"\n",
            "#EXT-X-RENDITION-REPORT:URI=\"../audio/live.m3u8\",LAST-MSN=1,LAST-PART=1\n",
        );
        let (body, live, _) = rewrite_manifest(text, &base, 0, &Default::default(), true, &mut catalog).unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(live);
        assert_eq!(upstream_urls(&catalog), ["https://origin.example/live/full-1.ts"]);
        assert!(body.contains("#EXTINF:4,\nhttp://127.0.0.1:1234/cap/"));
        assert!(body.trim_end().ends_with("#EXT-X-ENDLIST"), "an expired recording closes the live playlist");
        for withheld in [
            "ALLOW-CACHE", "SERVER-CONTROL", "PART", "CONTENT-STEERING", "SESSION-DATA", "DATERANGE", "CUE-", "BITRATE",
            "PRELOAD-HINT", "RENDITION-REPORT", ".example",
        ] {
            assert!(!body.contains(withheld), "{withheld}");
        }
        // A delta update omits segments; it is only sent on request and never asked for.
        assert!(matches!(
            hls("#EXTM3U\n#EXT-X-SKIP:SKIPPED-SEGMENTS=3\n#EXTINF:4,\na.ts\n", &base, &Default::default(), &mut catalog),
            Err(MediaError::UnsupportedGatewayMedia)
        ));
        let text = "#EXTM3U\n#EXT-X-BYTERANGE:10@0\n#EXTINF:1,\nall.ts?token=x\n#EXT-X-BYTERANGE:10\n#EXTINF:1,\nall.ts?token=x\n#EXT-X-ENDLIST\n";
        let result = hls(text, &base, &Default::default(), &mut catalog).unwrap();
        let urls: Vec<_> = result.lines().filter(|line| line.starts_with("http:")).collect();
        assert_eq!(urls[0], urls[1]);
        assert!(result.contains("#EXT-X-BYTERANGE:10\n"));
        assert!(!result.contains("token=x"));
    }

    #[test]
    fn hls_variables_are_substituted_before_urls_are_validated_and_rewritten() {
        let base = Url::parse("https://origin.example/master.m3u8").unwrap();
        let mut catalog = catalog(16);
        let master = concat!(
            "#EXTM3U\n#EXT-X-DEFINE:NAME=\"cdn\",VALUE=\"https://cdn.example/v1\"\n",
            "#EXT-X-DEFINE:NAME=\"audio\",VALUE=\"{$cdn}/audio\"\n",
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"{$audio}/en.m3u8\"\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=100,AUDIO=\"a\"\n{$cdn}/video.m3u8?token=abc%2F1\n",
        );
        let body = hls(master, &base, &Default::default(), &mut catalog).unwrap();
        assert!(!body.contains("DEFINE") && !body.contains("{$") && !body.contains("cdn.example"));
        assert_eq!(
            upstream_urls(&catalog),
            ["https://cdn.example/v1/audio/en.m3u8", "https://cdn.example/v1/video.m3u8?token=abc%2F1"]
        );
        // The variant inherits the multivariant playlist's variables for IMPORT
        // and reads QUERYPARAM from its own URI.
        let variant = catalog.resources[1].clone();
        let media = concat!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DEFINE:IMPORT=\"cdn\"\n#EXT-X-DEFINE:QUERYPARAM=\"token\"\n",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"{$cdn}/key?auth={$token}\"\n",
            "#EXTINF:4,\n{$cdn}/seg-1.ts?auth={$token}\n#EXT-X-ENDLIST\n",
        );
        let body = hls(media, &variant.url, &variant.imports, &mut catalog).unwrap();
        assert!(!body.contains("{$") && !body.contains("abc%2F1"));
        assert_eq!(
            upstream_urls(&catalog)[2..],
            ["https://cdn.example/v1/key?auth=abc%2F1", "https://cdn.example/v1/seg-1.ts?auth=abc%2F1"]
        );
        let registered = catalog.resources.len();
        for (invalid, imports) in [
            // Undefined reference, IMPORT without a multivariant definition,
            // missing query parameter and a redefinition.
            ("#EXTINF:4,\n{$missing}/a.ts\n", &*variant.imports),
            ("#EXT-X-DEFINE:IMPORT=\"cdn\"\n#EXTINF:4,\na.ts\n", &manifest::Variables::new()),
            ("#EXT-X-DEFINE:QUERYPARAM=\"absent\"\n#EXTINF:4,\na.ts\n", &*variant.imports),
            ("#EXT-X-DEFINE:NAME=\"a\",VALUE=\"1\"\n#EXT-X-DEFINE:NAME=\"a\",VALUE=\"2\"\n#EXTINF:4,\na.ts\n", &*variant.imports),
        ] {
            let text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n{invalid}#EXT-X-ENDLIST\n");
            assert!(matches!(hls(&text, &variant.url, imports, &mut catalog), Err(MediaError::InvalidManifest)), "{invalid}");
        }
        // Substitution cannot smuggle a scheme or credentials past URL validation.
        for value in ["file:///private", "https://user:secret@cdn.example", "ftp://cdn.example"] {
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-DEFINE:NAME=\"root\",VALUE=\"{value}\"\n#EXTINF:4,\n{{$root}}/a.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(hls(&text, &variant.url, &variant.imports, &mut catalog).is_err(), "{value}");
        }
        assert_eq!(catalog.resources.len(), registered);
    }

    #[test]
    fn segments_that_left_the_live_window_free_their_resource_budget() {
        let base = Url::parse("https://origin.example/live.m3u8").unwrap();
        let segment = |index: usize| Url::parse(&format!("https://origin.example/s{index}.ts")).unwrap();
        let mut catalog = catalog(4);
        let playlist = catalog.register(base.clone(), Kind::Manifest, 0).unwrap();
        let key = catalog.register(Url::parse("https://origin.example/key").unwrap(), Kind::Key, 0).unwrap();
        for index in 0..2 {
            catalog.register(segment(index), Kind::Media, 0).unwrap();
        }
        // While the initial manifests load, the budget is a hard limit.
        assert!(catalog.register(segment(2), Kind::Media, 0).is_err());
        catalog.stale_after = Some(LIVE_WINDOW_GRACE);
        assert!(catalog.register(segment(2), Kind::Media, 0).is_err(), "a window larger than the budget still fails");
        let listed = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        // The next refresh still lists the key and the newest segment.
        assert_eq!(catalog.register(Url::parse("https://origin.example/key").unwrap(), Kind::Key, 0).unwrap(), key);
        let kept = catalog.register(segment(1), Kind::Media, 0).unwrap();
        catalog.evict_stale(listed + LIVE_WINDOW_GRACE + std::time::Duration::from_millis(1));
        assert_eq!(
            upstream_urls(&catalog),
            ["https://origin.example/live.m3u8", "https://origin.example/key", "https://origin.example/s1.ts"]
        );
        assert_eq!(catalog.register(base, Kind::Manifest, 0).unwrap(), playlist);
        assert_eq!(catalog.register(segment(1), Kind::Media, 0).unwrap(), kept);
        catalog.register(segment(2), Kind::Media, 0).unwrap();
        assert!(catalog.register(segment(3), Kind::Media, 0).is_err());
    }

    #[tokio::test]
    async fn connections_beyond_the_upstream_concurrency_wait_and_only_a_backlog_is_refused() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let gate = Arc::new(Semaphore::new(0));
        let release = gate.clone();
        let origin_task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let gate = gate.clone();
                tokio::spawn(async move {
                    let mut bytes = [0; 4096];
                    let count = socket.read(&mut bytes).await.unwrap();
                    if String::from_utf8_lossy(&bytes[..count]).contains("vod.m3u8") {
                        let body = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsegment.ts\n#EXT-X-ENDLIST\n";
                        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
                    } else {
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nx").await;
                        gate.acquire().await.unwrap().forget();
                        let _ = socket.write_all(b"y").await;
                    }
                });
            }
        });
        let config = Arc::new(MediaConfig::default());
        let network = crate::MediaNetworkConfig { max_concurrent_requests: 1, ..Default::default() };
        let transport = NetworkTransport::new(&network, config.network_timeout).unwrap();
        let mut inputs = vec![format!("{origin}/vod.m3u8")];
        let mut gateway = Gateway::start(
            transport,
            config,
            HeaderMap::new(),
            Default::default(),
            &mut inputs,
            Default::default(),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let manifest = client.get(&inputs[0]).send().await.unwrap().text().await.unwrap();
        let media = manifest.lines().find(|line| line.starts_with("http:")).unwrap().to_owned();
        let wait = std::time::Duration::from_secs(5);
        let request = |client: &reqwest::Client| {
            let (client, media) = (client.clone(), media.clone());
            tokio::spawn(async move { client.get(media).send().await.unwrap().text().await.unwrap() })
        };
        // One request holds the only permit on a stalled body; four more queue.
        let mut accepted = vec![request(&client)];
        let shared = gateway.shared.clone();
        tokio::time::timeout(wait, async {
            while shared.requests.available_permits() != 0 || shared.queued.load(Ordering::Acquire) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        accepted.extend((0..4).map(|_| request(&client)));
        tokio::time::timeout(wait, async {
            while shared.queued.load(Ordering::Acquire) != 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("connections over the concurrency limit must wait instead of being reset");
        let refused = tokio::time::timeout(wait, client.get(&media).send()).await.unwrap().unwrap();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "1");
        release.add_permits(5);
        for response in accepted {
            assert_eq!(tokio::time::timeout(wait, response).await.unwrap().unwrap(), "xy");
        }
        assert!(!gateway.failed());
        gateway.shutdown().await;
        origin_task.abort();
    }

    #[test]
    fn dash_templates_are_origin_bound_and_unhandled_external_fetches_fail() {
        let mut catalog = catalog(32);
        let base = Url::parse("https://origin.example/private/stream.mpd?token=secret").unwrap();
        let xml = r#"<MPD type="dynamic"><BaseURL>../assets/</BaseURL><Period><AdaptationSet><SegmentTemplate media="$RepresentationID$/$Time$.m4s?token=hidden" initialization="$RepresentationID$/init.mp4"/><Representation id="video-1" bandwidth="500"/></AdaptationSet></Period></MPD>"#;
        let (body, live) = crate::dash_gateway::rewrite(xml, &base, &mut catalog).unwrap();
        let body = String::from_utf8(body).unwrap();
        assert!(live);
        assert!(!body.contains("hidden"));
        assert!(!body.contains("origin.example"));
        let template =
            catalog.resources.iter().find(|resource| resource.template.is_some()).unwrap().template.as_ref().unwrap();
        assert_eq!(
            template.resolve("1234").unwrap().as_str(),
            "https://origin.example/assets/video-1/1234.m4s?token=hidden"
        );
        for suffix in ["../other", "https:%2f%2fevil", "1/2", "-1", "18446744073709551616"] {
            assert!(template.resolve(suffix).is_err());
        }
        // Unified Streaming names Representations `video=400000`; separators
        // that could restructure the segment URL stay rejected.
        let unified = |id: &str| {
            let xml = format!(
                r#"<MPD><Period><AdaptationSet><SegmentTemplate media="stream-$RepresentationID$-$Number$.m4s" initialization="stream-$RepresentationID$.dash"/><Representation id="{id}" bandwidth="400000"/></AdaptationSet></Period></MPD>"#
            );
            let mut fresh = Catalog::new("http://127.0.0.1:1234/cap".into(), 32, 4, 1024 * 1024);
            crate::dash_gateway::rewrite(&xml, &base, &mut fresh).map(|_| {
                let template = fresh.resources.iter().find_map(|resource| resource.template.clone()).unwrap();
                template.resolve("7").unwrap().to_string()
            })
        };
        assert_eq!(
            unified("video=400000").unwrap(),
            "https://origin.example/private/stream-video=400000-7.m4s"
        );
        assert_eq!(
            unified("audio_eng=128000").unwrap(),
            "https://origin.example/private/stream-audio_eng=128000-7.m4s"
        );
        for id in ["a/b", "a?b", "a#b", "a$b", "a:b", "a b", "a&amp;b", "a%2fb"] {
            assert!(matches!(unified(id), Err(MediaError::UnsupportedGatewayMedia)), "{id}");
        }
        for xml in [
            r#"<MPD><Period xlink:href="https://evil.example"/></MPD>"#,
            r#"<MPD><UTCTiming value="https://evil.example"/></MPD>"#,
            r#"<!DOCTYPE MPD [<!ENTITY x SYSTEM "file:///tmp/x">]><MPD/>"#,
        ] {
            assert!(crate::dash_gateway::rewrite(xml, &base, &mut catalog).is_err());
        }
        // Dollar signs in an HLS segment query remain literal, not DASH variables.
        let uri = catalog
            .register(Url::parse("https://origin.example/a.ts?token=$literal$").unwrap(), Kind::Media, 0)
            .unwrap();
        assert!(!uri.contains('$'));
    }

    #[test]
    fn live_dash_timeline_keeps_fractional_boundaries_and_window_identity_with_budgets() {
        let create = || {
            let mut catalog = catalog(32);
            catalog.max_timeline_segments = 8;
            catalog
        };
        let base = Url::parse("https://origin.example/live.mpd").unwrap();
        let xml = |start: u64, timeline: &str| {
            format!(
                r#"<MPD type="dynamic"><Period><AdaptationSet><Representation id="audio"><SegmentTemplate timescale="44100" startNumber="{start}" media="a-$Number%05d$-$Time%05d$.m4s" initialization="init.mp4"><SegmentTimeline>{timeline}</SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#
            )
        };
        let mut catalog = create();
        let (first, _) =
            crate::dash_gateway::rewrite(&xml(42, r#"<S t="1024" d="44032" r="1"/>"#), &base, &mut catalog).unwrap();
        let first = String::from_utf8(first).unwrap();
        assert!(first.contains("SegmentList"));
        assert!(!first.contains("SegmentTimeline"));
        assert!(first.contains("/00042/01024"));
        assert!(first.contains("/00043/45056"));
        assert!(first.contains("startNumber=\"0\""));
        let (next, _) =
            crate::dash_gateway::rewrite(&xml(43, r#"<S t="45056" d="44032" r="1"/>"#), &base, &mut catalog).unwrap();
        let next = String::from_utf8(next).unwrap();
        assert_eq!(next.matches("<SegmentURL ").count(), 3);
        assert!(next.contains("/00042/01024"), "sliding origin window must not renumber already seen media");
        assert!(next.contains("/00044/89088"));
        assert_eq!(catalog.timeline_segments, 3);
        for invalid in [xml(43, r#"<S t="45055" d="44032"/>"#), xml(46, r#"<S t="177152" d="44032"/>"#)] {
            assert!(matches!(
                crate::dash_gateway::rewrite(&invalid, &base, &mut catalog),
                Err(MediaError::InvalidManifest)
            ));
        }
        for invalid in [xml(1, r#"<S d="1024" r="18446744073709551615"/>"#), xml(1, r#"<S d="1024" r="8"/>"#)] {
            assert!(matches!(
                crate::dash_gateway::rewrite(&invalid, &base, &mut create()),
                Err(MediaError::ManifestLimit)
            ));
        }
        assert!(matches!(
            crate::dash_gateway::rewrite(&xml(1, r#"<S d="1024" r="-1"/>"#), &base, &mut create()),
            Err(MediaError::UnsupportedGatewayMedia)
        ));
        let bounded = xml(1, r#"<S t="0" d="1000" r="-1"/><S t="2000" d="1000"/>"#);
        let (body, _) = crate::dash_gateway::rewrite(&bounded, &base, &mut create()).unwrap();
        assert_eq!(String::from_utf8(body).unwrap().matches("<SegmentURL ").count(), 3);
    }
}
