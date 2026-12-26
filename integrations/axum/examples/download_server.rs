//! Loopback fixture for the TypeScript download tests.
use std::{io, time::Duration};

use axum::{Router, body::Bytes};
use futures_util::{StreamExt, stream};
use rspc::CallContext;
use rspc_axum::{
    HttpContext, HttpMapping,
    download::{self, Download, Limits},
};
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

impl rspc::Error for AccessError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        403
    }
}

struct SessionToken(String);

impl CallContext for SessionToken {
    const KEY: &'static str = "session";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

fn photo() -> download::Operation<String, PhotoError, AccessError, SessionToken> {
    download::operation(
        "/files/photo",
        Limits {
            max_bytes: 1024,
            concurrency: std::num::NonZeroUsize::MIN,
            timeout: Duration::from_secs(10),
            allowed_origin: None,
        },
    )
    .context::<SessionToken>()
}

fn http_mapping() -> HttpMapping {
    HttpContext::new()
        .include_context::<SessionToken>()
        .bearer::<SessionToken>()
        .build_mapping()
        .expect("download HTTP context mapping must be valid")
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let mapping = http_mapping();
    let app = photo().mount_with(
        Router::new(),
        &mapping,
        |token: SessionToken, _headers| async move {
            match token.0.as_str() {
                "test" => Ok(()),
                _ => Err(AccessError::Denied),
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
    let mapping = http_mapping();
    let source = rspc_axum::FileBindings::default()
        .download("photo", &photo())
        .export_with(&mapping)?;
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
