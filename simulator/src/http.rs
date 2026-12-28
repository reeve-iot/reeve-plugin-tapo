// Adapted from the tests of the crate tapo 0.13.0, Copyright (c) 2022-2025 Mihai Dinculescu, under the MIT licence.
// See THIRD-PARTY-NOTICES.md.

use std::sync::Arc;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{COOKIE, SET_COOKIE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::device::Device;

pub struct NoAnswer;

impl std::fmt::Debug for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the device drops the connection")
    }
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for NoAnswer {}

pub async fn serve(listener: TcpListener, device: Arc<Device>) {
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        while connections.try_join_next().is_some() {}
        let device = device.clone();
        connections.spawn(async move {
            let service = service_fn(|request| {
                let device = device.clone();
                async move { answer(&device, request).await.ok_or(NoAnswer) }
            });
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

async fn answer(device: &Device, request: Request<Incoming>) -> Option<Response<Full<Bytes>>> {
    let path = request.uri().path().to_owned();
    let seq = request.uri().query().and_then(|query| query.strip_prefix("seq=")?.parse().ok());
    let cookie = request.headers().get(COOKIE).and_then(|cookie| cookie.to_str().ok());
    let cookie = cookie.and_then(|cookie| cookie.strip_prefix("TP_SESSIONID=")).unwrap_or_default().to_owned();
    let body = request.into_body().collect().await.ok()?.to_bytes();

    device.think_about(&path, &body).await;
    let token = path.strip_prefix("/stok=").and_then(|rest| rest.strip_suffix("/ds"));
    let response = match (path.as_str(), token) {
        ("/", _) => ok(device.login(&body)?),
        ("/app/handshake1", _) => match device.handshake1(&body) {
            Some((cookie, body)) => {
                let cookie = format!("TP_SESSIONID={cookie};TIMEOUT=1440");
                Response::builder().header(SET_COOKIE, cookie).body(Full::new(Bytes::from(body))).ok()?
            }
            None => status(StatusCode::FORBIDDEN),
        },
        ("/app/handshake2", _) if device.handshake2(&cookie, &body) => ok(Vec::new()),
        ("/app/request", _) => match device.klap_request(&cookie, seq?, &body) {
            Some(answer) => ok(answer?),
            None => status(StatusCode::FORBIDDEN),
        },
        (_, Some(token)) => match device.tpap_request(token, &body) {
            Some(answer) => ok(answer?),
            None => status(StatusCode::FORBIDDEN),
        },
        _ => status(StatusCode::FORBIDDEN),
    };
    Some(response)
}

fn ok(body: Vec<u8>) -> Response<Full<Bytes>> {
    Response::new(Full::new(Bytes::from(body)))
}

fn status(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::default());
    *response.status_mut() = status;
    response
}
