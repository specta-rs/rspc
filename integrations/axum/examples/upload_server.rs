//! Loopback fixture for the TypeScript upload consumer.
use axum::{Router, body::Bytes};
use rspc_axum::upload::{self, Config, ContextHeaderParseError, Error, Stage};
use serde::{Deserialize, Serialize};
use specta::Type;

#[derive(Serialize, Type)]
enum PhotoError {
    UnknownAlbum,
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

    async fn commit(self) -> Result<Vec<u8>, Error<PhotoError>> {
        Ok(self.0)
    }
}

fn photos() -> upload::Operation<Metadata, Vec<u8>, PhotoError> {
    upload::operation(
        "/files/photos",
        Config {
            file_bytes: 128 * 1024,
            ..Config::default()
        },
    )
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = photos().mount(
        Router::new(),
        |headers| async move {
            if headers
                .get("authorization")
                .is_some_and(|v| v == "Bearer test")
            {
                Ok(())
            } else {
                Err(ContextHeaderParseError::unauthorized(
                    "missing authentication",
                ))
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
    let source = rspc_axum::FileBindings::default()
        .upload("photos", &photos())
        .export()?;
    let source = format!(
        "// biome-ignore-all format: Rust checks this generated fixture byte for byte.\n{source}"
    );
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
