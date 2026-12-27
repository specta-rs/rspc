//! Loopback fixture for the TypeScript upload consumer.
use axum::{Router, body::Bytes};
use rspc::{CallContext, Deps, Tag};
use rspc_axum::{
    HttpContext, HttpMapping,
    upload::{self, Config, Error, Stage},
};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Serialize, Type)]
enum PhotoError {
    UnknownAlbum,
}

#[derive(Serialize, Type)]
enum AccessError {
    Expired,
}

impl rspc::Error for AccessError {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        401
    }
}

struct SessionToken(String);

impl CallContext for SessionToken {
    const KEY: &'static str = "session";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

#[derive(Tag)]
enum PhotoTag {
    List,
}

#[derive(Deserialize, Type)]
struct Metadata {
    #[serde(rename(deserialize = "album", serialize = "album_id"))]
    album: u32,
}

// A small, bounded echo for byte-for-byte assertions. A storage implementation
// would write to a private temporary file and atomically rename on commit.
struct Echo(Vec<u8>);

impl Stage for Echo {
    type Output = Vec<u8>;
    type Error = PhotoError;

    async fn write(&mut self, bytes: Bytes) -> Result<(), Error<PhotoError>> {
        self.0.extend_from_slice(&bytes);
        Ok(())
    }

    async fn commit(self, _: Deps) -> Result<Vec<u8>, Error<PhotoError>> {
        Ok(self.0)
    }
}

fn photos() -> upload::Operation<Metadata, Vec<u8>, PhotoError, SessionToken, AccessError> {
    upload::operation(
        "/files/photos",
        Config {
            file_bytes: 128 * 1024,
            ..Config::default()
        },
    )
    .context::<SessionToken, AccessError>()
    .writes([PhotoTag::List])
}

fn http_mapping() -> HttpMapping {
    HttpContext::new()
        .include_context::<SessionToken>()
        .bearer::<SessionToken>()
        .include_uploads(true)
        .build_mapping()
        .expect("upload HTTP context mapping must be valid")
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mapping = http_mapping();
    let app = photos().mount_with(
        Router::new(),
        &mapping,
        |token: SessionToken, _headers| async move {
            match token.0.as_str() {
                "test" => Ok(()),
                _ => Err(AccessError::Expired),
            }
        },
        |(), meta: Metadata| async move {
            if meta.album == 0 {
                return Err(Error::public(PhotoError::UnknownAlbum));
            }
            Ok(Echo(Vec::new()))
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, app).await
}

#[cfg(all(test, feature = "file-typescript"))]
#[test]
fn generated_bindings_match_route() -> Result<(), Box<dyn std::error::Error>> {
    let mapping = http_mapping();
    let source = rspc_axum::FileBindings::default()
        .upload("photos", &photos())
        .export_with(&mapping)?;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packages/client/test/upload.ts"
    );
    if std::env::var_os("RSPC_UPDATE_BINDINGS").is_some() {
        std::fs::write(path, &source)?;
    }
    assert_eq!(source, std::fs::read_to_string(path)?);
    Ok(())
}
