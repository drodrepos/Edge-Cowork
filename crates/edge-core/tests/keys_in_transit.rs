//! Integration: a request that carries a key is never sent on by a
//! redirect, so the key stays with the server it was meant for.

use std::time::Duration;

use edge_core::protocol::{ChatMessage, ChatRequest};
use edge_core::provider::openai_compat::OpenAiCompat;
use edge_core::provider::{Provider, ProviderError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "sk-test-key-ABC123";

async fn head_of(stream: &mut tokio::net::TcpStream) -> String {
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        seen.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&seen).into_owned()
}

/// A server that answers its one request with a 307 to `to`.
async fn redirecting(to: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        head_of(&mut stream).await;
        let reply = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
    });
    address
}

/// The server a redirect points at: the head of the first request it
/// gets, or `None` when nothing arrives.
async fn elsewhere() -> (String, tokio::task::JoinHandle<Option<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let arrived = tokio::spawn(async move {
        let accepted = tokio::time::timeout(Duration::from_secs(3), listener.accept()).await;
        match accepted {
            Ok(Ok((mut stream, _))) => {
                let head = head_of(&mut stream).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    )
                    .await;
                Some(head)
            }
            _ => None,
        }
    });
    (address, arrived)
}

async fn search_call(client: &reqwest::Client) -> (Option<u16>, Option<String>) {
    let (target, arrived) = elsewhere().await;
    let start = redirecting(format!("{target}/search")).await;
    let status = client
        .post(format!("{start}/search"))
        .header("x-api-key", KEY)
        .body("{}")
        .send()
        .await
        .ok()
        .map(|response| response.status().as_u16());
    (status, arrived.await.unwrap())
}

#[tokio::test]
async fn a_search_key_in_its_own_header_is_not_sent_on_by_a_redirect() {
    let (status, followed) = search_call(&reqwest::Client::new()).await;
    assert_eq!(status, Some(200));
    assert!(
        followed.is_some_and(|head| head.contains(KEY)),
        "a client that follows redirects sends the key on"
    );

    let client = edge_core::http::client(Duration::from_secs(5), Duration::from_secs(5));
    assert_eq!(search_call(&client).await, (Some(307), None));
}

#[tokio::test]
async fn a_model_key_is_not_sent_on_by_a_redirect() {
    let (target, arrived) = elsewhere().await;
    let start = redirecting(format!("{target}/v1/chat/completions")).await;
    let provider = OpenAiCompat::new(format!("{start}/v1"), Some(KEY.into()));
    let request = ChatRequest {
        model: "m".into(),
        messages: vec![ChatMessage::user("hello")],
        tools: Vec::new(),
        temperature: None,
        reasoning_effort: None,
        text_only: false,
    };
    match provider.chat_stream(&request).await {
        Err(ProviderError::Api { status: 307, .. }) => {}
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("the redirect was followed"),
    }
    assert_eq!(arrived.await.unwrap(), None);
}
