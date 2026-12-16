//! Loopback fixture for the TypeScript download tests.
use std::{io, time::Duration};

use axum::{body::Bytes, Router};
use futures_util::{stream, StreamExt};
use rspc_axum::download::{self, Download, Limits};
use serde::Serialize;
use specta::Type;
use tokio::net::TcpListener;

#[derive(Serialize, Type)]
enum PhotoError {
    NotFound,
}
#[derive(Serialize, Type)]
enum AccessError {
    Denied,
}

fn photo() -> download::Operation<String, PhotoError, AccessError> {
    download::operation(
        "/files/photo",
        Limits {
            max_bytes: 1024,
            concurrency: std::num::NonZeroUsize::MIN,
            timeout: Duration::from_secs(10),
            allowed_origin: None,
        },
    )
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let app = photo().mount(
        Router::new(),
        |headers| async move {
            if headers.get("authorization").is_some_and(|v| v == "test") {
                Ok(())
            } else {
                Err(AccessError::Denied)
            }
        },
        |_, id: String| async move {
            let first = stream::iter([Ok(Bytes::from_static(&[0, 255, 254]))]);
            let tail = match id.as_str() {
                "missing" => return Err(PhotoError::NotFound),
                "idle" => stream::pending().boxed(),
                "error" => stream::once(async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Err(io::Error::other("storage failure"))
                })
                .boxed(),
                _ => stream::iter([Ok(Bytes::from_static(&[137, 80, 78, 71]))]).boxed(),
            };
            Ok(Download {
                filename: "photo.png".into(),
                content_type: "image/png".into(),
                content_length: (id == "photo").then_some(7),
                stream: first.chain(tail).boxed(),
            })
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, app).await
}

#[cfg(all(test, feature = "file-typescript"))]
#[test]
fn generated_bindings_match_route() -> Result<(), Box<dyn std::error::Error>> {
    let source = rspc_axum::FileBindings::default()
        .download("photo", &photo())
        .export()?;
    let source = format!(
        "// biome-ignore-all format: Rust checks this generated fixture byte for byte.\n{source}"
    );
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/client/test/download.ts"
    );
    if std::env::var_os("RSPC_UPDATE_BINDINGS").is_some() {
        std::fs::write(path, &source)?;
    }
    assert_eq!(source, std::fs::read_to_string(path)?);
    Ok(())
}
