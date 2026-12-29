/*
 * Copyright (C) 2026 Andika Wasisto
 *
 * This file is part of camentropy.
 *
 * camentropy is free software: you can redistribute it and/or modify it under
 * the terms of the GNU Affero General Public License as published by the Free
 * Software Foundation, either version 3 of the License, or (at your option)
 * any later version.
 *
 * camentropy is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
 * FITNESS FOR A PARTICULAR PURPOSE.  See the GNU Affero General Public
 * License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with camentropy.  If not, see <https://www.gnu.org/licenses/>.
 */

use std::borrow::Cow;
use std::collections::HashSet;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut, Bytes, BytesMut};
use http_body_util::{BodyExt, Empty, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, broadcast::error::RecvError};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use crate::alloc::{AllocError, SessionId};
use crate::app::{App, EXPECTED_FRAME_RATE, FrameValues, PRIVILEGED_CLASS, PUBLIC_CLASSES};
use crate::pixels::parse_id;

type Body = UnsyncBoxBody<Bytes, Infallible>;

const MAX_CONNECTIONS: usize = 8192;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const KEEPALIVE: Duration = Duration::from_secs(20);
const MAX_CHUNK_BYTES: usize = 16 << 20;

pub async fn bind(addr: &str) -> io::Result<TcpListener> {
    if !addr.starts_with(':') {
        return TcpListener::bind(addr).await;
    }
    match TcpListener::bind(format!("[::]{addr}")).await {
        Ok(l) => Ok(l),
        Err(_) => TcpListener::bind(format!("0.0.0.0{addr}")).await,
    }
}

pub async fn serve(app: Arc<App>, listener: TcpListener, tls: Option<TlsAcceptor>) {
    let scheme = if tls.is_some() { "https" } else { "http" };
    log::info!("listening for {scheme} on {}", listener.local_addr().map_or_else(|e| e.to_string(), |a| a.to_string()));
    let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = limit.clone().acquire_owned().await.expect("semaphore never closed");
        let (stream, peer) = match listener.accept().await {
            Ok(c) => c,
            Err(e) => {
                log::warn!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if tls.is_none() {
            let from_local_network = stream.local_addr().is_ok_and(|own| {
                match (peer.ip().to_canonical(), own.ip().to_canonical()) {
                    (IpAddr::V4(p), _) => p.is_loopback() || p.is_private() || p.is_link_local(),
                    (IpAddr::V6(p), own) => {
                        let same_slash_64 = matches!(own, IpAddr::V6(o) if p.segments()[..4] == o.segments()[..4]);
                        p.is_loopback() || p.is_unique_local() || p.is_unicast_link_local() || same_slash_64
                    }
                }
            });
            if !from_local_network {
                log::debug!("{peer}: refused HTTP from outside the local network");
                continue;
            }
        }
        let _ = stream.set_nodelay(true);
        let socket = SockRef::from(&stream);
        let keepalive = TcpKeepalive::new().with_time(KEEPALIVE).with_interval(Duration::from_secs(5));
        let _ = socket.set_tcp_keepalive(&keepalive);
        let _ = socket.set_tcp_user_timeout(Some(Duration::from_secs(45)));
        let app = app.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Some(tls) = tls else {
                return serve_connection(app, stream, peer).await;
            };
            let stream = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return log::debug!("{peer}: TLS handshake failed: {e}"),
                Err(_) => return log::debug!("{peer}: TLS handshake timed out"),
            };
            serve_connection(app, stream, peer).await;
        });
    }
}

async fn serve_connection<S>(app: Arc<App>, stream: S, peer: SocketAddr)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .keep_alive(true);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(KEEPALIVE)
        .keep_alive_timeout(KEEPALIVE)
        .max_concurrent_streams(256);
    let svc = service_fn(move |req| std::future::ready(Ok::<_, Infallible>(handle(&app, req))));
    if let Err(e) = builder.serve_connection(TokioIo::new(stream), svc).await {
        log::debug!("{peer}: connection closed: {e}");
    }
}

fn handle(app: &Arc<App>, req: Request<Incoming>) -> Response<Body> {
    let mut resp = if req.method() == Method::OPTIONS {
        respond(StatusCode::NO_CONTENT, Empty::new().boxed_unsync())
    } else {
        match req.uri().path() {
            "/stream.pcm" => stream(app, &req).unwrap_or_else(|e| e),
            "/status.json" => {
                let mut r = respond(StatusCode::OK, Full::new(app.status_json()).boxed_unsync());
                r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                r
            }
            _ => text(StatusCode::NOT_FOUND, "404 page not found"),
        }
    };
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, OPTIONS"));
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("Authorization, Content-Type"));
    h.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static("X-Channel-IDs, X-Channel-Offsets"));
    resp
}

fn respond(status: StatusCode, body: Body) -> Response<Body> {
    let mut r = Response::new(body);
    *r.status_mut() = status;
    r
}

fn text(status: StatusCode, msg: impl Into<String>) -> Response<Body> {
    let mut msg = msg.into();
    msg.push('\n');
    let mut r = respond(status, Full::new(Bytes::from(msg)).boxed_unsync());
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

#[allow(clippy::result_large_err)]
fn stream(app: &Arc<App>, req: &Request<Incoming>) -> Result<Response<Body>, Response<Body>> {
    let bad = |m: &str| text(StatusCode::BAD_REQUEST, m);
    let q = req.uri().query().unwrap_or("");

    let keyed = match req.headers().get(header::AUTHORIZATION) {
        Some(v) if !app.api_keys.is_empty() => {
            let key = v.to_str().ok().and_then(|s| s.strip_prefix("Bearer "));
            if !key.is_some_and(|k| app.api_keys.contains(k)) {
                return Err(text(StatusCode::UNAUTHORIZED, "invalid API key"));
            }
            true
        }
        _ => false,
    };

    let frames_per_chunk: usize = query_get(q, "frames_per_chunk")
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .ok_or_else(|| bad("frames_per_chunk must be a positive integer"))?;

    let mut requested: Vec<u32> = Vec::new();
    if let Some(ids) = query_get(q, "ids").filter(|s| !s.is_empty()) {
        let mut seen = HashSet::new();
        for id in ids.split(',') {
            let idx = parse_id(id)
                .and_then(|rc| app.index.get(&rc).copied())
                .ok_or_else(|| bad(&format!("unknown channel id {id:?}")))?;
            if !seen.insert(idx) {
                return Err(bad(&format!("duplicate channel id {id:?}")));
            }
            requested.push(idx);
        }
    }

    let class: Option<u8> = match query_get(q, "class") {
        None => None,
        Some(v) => Some(
            v.parse()
                .ok()
                .filter(|c| PUBLIC_CLASSES.contains(c))
                .ok_or_else(|| bad("class must be 1 or 2"))?,
        ),
    };
    let channels: usize = match query_get(q, "channels") {
        None if !requested.is_empty() => requested.len(),
        None => return Err(bad("channels or ids is required")),
        Some(v) => v
            .parse()
            .ok()
            .filter(|&n| n > 0 && n >= requested.len())
            .ok_or_else(|| bad("channels must be a positive integer, at least the number of ids"))?,
    };
    if channels > app.pixels.len() {
        return Err(text(StatusCode::SERVICE_UNAVAILABLE, "not enough channels"));
    }
    if channels.saturating_mul(frames_per_chunk).saturating_mul(2) > MAX_CHUNK_BYTES {
        return Err(bad("channels * frames_per_chunk is too large"));
    }
    let random_count = channels - requested.len();
    let random_class = match class {
        Some(c) => c,
        None if random_count == 0 => 0,
        None => return Err(bad("class is required when channels exceeds the number of ids")),
    };
    if let Some(c) = class
        && let Some(&i) = requested.iter().find(|&&i| app.pixels[i as usize].class != c)
    {
        return Err(bad(&format!("channel {} is not class {c}", app.ids[i as usize])));
    }

    let privileged = (random_count > 0 && random_class == PRIVILEGED_CLASS)
        || requested.iter().any(|&i| app.pixels[i as usize].class == PRIVILEGED_CLASS);
    if privileged && !keyed && !app.api_keys.is_empty() {
        return Err(text(StatusCode::UNAUTHORIZED, "class 1 channels require an API key"));
    }

    let rx = app.frames.subscribe();
    let grant = app
        .alloc
        .lock()
        .allocate(&requested, random_class, random_count, keyed)
        .map_err(|e| match e {
            AllocError::Busy(chs) => {
                let ids: Vec<&str> = chs.iter().map(|&i| app.ids[i as usize].as_str()).collect();
                text(StatusCode::CONFLICT, format!("channels in use: {}", ids.join(",")))
            }
            AllocError::Exhausted { class, free } => text(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("not enough available class {class} channels ({free} free)"),
            ),
        })?;
    for (sid, n) in &grant.preempted {
        log::info!("session {sid}: preempted ({n} channels) by keyed session {}", grant.id);
    }
    log::info!(
        "session {}: allocated {} channels ({})",
        grant.id,
        channels,
        if keyed { "keyed" } else { "anonymous" }
    );

    let medians = app.medians.load();
    let mut ids_hdr = String::with_capacity(channels * 8);
    let mut offs_hdr = String::with_capacity(channels * 5);
    for (k, &i) in grant.channels.iter().enumerate() {
        if k > 0 {
            ids_hdr.push(',');
            offs_hdr.push(',');
        }
        ids_hdr.push_str(&app.ids[i as usize]);
        offs_hdr.push_str(&medians[i as usize].to_string());
    }

    let st = StreamState {
        lease: Lease { app: app.clone(), id: grant.id },
        cancel: grant.cancel,
        rx,
        channels: grant.channels.into(),
        frames_per_chunk,
        buf: BytesMut::new(),
        pending: 0,
    };
    let body = StreamBody::new(futures_util::stream::unfold(st, StreamState::next_chunk)).boxed_unsync();

    let mut r = respond(StatusCode::OK, body);
    let h = r.headers_mut();
    let ct = format!("audio/L16; rate={EXPECTED_FRAME_RATE}; channels={channels}");
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&ct).expect("ascii"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert("x-channel-ids", HeaderValue::from_str(&ids_hdr).expect("ascii"));
    h.insert("x-channel-offsets", HeaderValue::from_str(&offs_hdr).expect("ascii"));
    Ok(r)
}

struct Lease {
    app: Arc<App>,
    id: SessionId,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.app.alloc.lock().release(self.id, false) {
            log::info!("session {}: released", self.id);
        }
    }
}

struct StreamState {
    lease: Lease,
    cancel: CancellationToken,
    rx: tokio::sync::broadcast::Receiver<FrameValues>,
    channels: Box<[u32]>,
    frames_per_chunk: usize,
    buf: BytesMut,
    pending: usize,
}

impl StreamState {
    async fn next_chunk(mut self) -> Option<(Result<Frame<Bytes>, Infallible>, Self)> {
        let chunk_len = self.frames_per_chunk * self.channels.len() * 2;
        loop {
            let frame = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    log::info!("session {}: disconnected (preempted)", self.lease.id);
                    return None;
                }
                r = self.rx.recv() => match r {
                    Ok(f) => f,
                    Err(RecvError::Lagged(n)) => {
                        log::warn!("session {}: client too slow, dropped {n} frames", self.lease.id);
                        continue;
                    }
                    Err(RecvError::Closed) => return None,
                },
            };
            if self.buf.capacity() < chunk_len {
                self.buf.reserve(chunk_len);
            }
            for &i in &self.channels {
                self.buf.put_i16(frame[i as usize]);
            }
            self.pending += 1;
            if self.pending == self.frames_per_chunk {
                self.pending = 0;
                let chunk = self.buf.split().freeze();
                return Some((Ok(Frame::data(chunk)), self));
            }
        }
    }
}

fn query_get<'a>(q: &'a str, key: &str) -> Option<Cow<'a, str>> {
    form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v)
}
