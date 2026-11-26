//! A stand-in for the release page, for update checks in dev builds and the
//! update test: serves the files in one folder on 127.0.0.1, and answers
//! 404 for anything else.
//!
//!   `cargo run -p edge-mockoai --bin update-server -- <folder> [port]`

use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

async fn serve(State(root): State<PathBuf>, UrlPath(path): UrlPath<String>) -> Response {
    let relative = Path::new(&path);
    if relative
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(root.join(relative)).await {
        Ok(bytes) => {
            let kind = if path.ends_with(".json") {
                "application/json"
            } else {
                "application/octet-stream"
            };
            println!("200 {path}");
            ([(header::CONTENT_TYPE, kind)], bytes).into_response()
        }
        Err(_) => {
            println!("404 {path}");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let Some(root) = args.next().map(PathBuf::from) else {
        eprintln!("usage: update-server <folder> [port]");
        std::process::exit(2);
    };
    let port: u16 = args.next().and_then(|a| a.parse().ok()).unwrap_or(8766);
    let app = Router::new()
        .route("/{*path}", get(serve))
        .with_state(root.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("port free");
    println!(
        "update server for {} on http://127.0.0.1:{port}/",
        root.display()
    );
    axum::serve(listener, app).await.expect("server runs");
}
