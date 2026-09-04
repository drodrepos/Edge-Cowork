use std::time::Duration;

use futures_util::StreamExt;

pub fn client(connect: Duration, total: Duration) -> reqwest::Client {
    builder(connect, total)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub fn client_without_redirects(connect: Duration, total: Duration) -> reqwest::Client {
    builder(connect, total)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub fn client_pinned(
    connect: Duration,
    total: Duration,
    domain: &str,
    addrs: &[std::net::SocketAddr],
) -> reqwest::Client {
    builder(connect, total)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(domain, addrs)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn builder(connect: Duration, total: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(total)
}

pub struct Body {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

pub async fn read_capped(response: reqwest::Response, cap: usize) -> Result<Body, reqwest::Error> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let room = cap.saturating_sub(bytes.len());
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            return Ok(Body {
                bytes,
                truncated: true,
            });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Body {
        bytes,
        truncated: false,
    })
}
