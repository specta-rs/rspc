#![cfg(all(feature = "upload", feature = "download", feature = "file-typescript"))]

use rspc_axum::{download, upload, FileBindings};
use specta::Type;
use std::{num::NonZeroUsize, time::Duration};

#[allow(dead_code)]
#[derive(serde::Serialize, serde::Deserialize, Type)]
struct Photo {
    #[serde(skip_serializing)]
    draft: String,
    #[serde(skip_deserializing)]
    id: u32,
}

fn limits(max_bytes: u64) -> download::Limits {
    download::Limits {
        max_bytes,
        concurrency: NonZeroUsize::MIN,
        timeout: Duration::from_secs(5),
        allowed_origin: None,
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn shared_types_follow_the_wire_direction() {
    let save = upload::operation::<Photo, Photo, String>("/save", upload::Config::default());
    let load = download::operation::<Photo, String, String>("/load", limits(500));
    let ts = FileBindings::default()
        .upload("save", &save)
        .download("load", &load)
        .export()
        .unwrap();
    assert!(ts.contains("input: Photo_Deserialize; output: Photo_Serialize"));
    assert!(ts.contains("input: Photo_Deserialize; error: string; middlewareError: string"));
    assert!(ts.contains("Photo_Deserialize = {\n\tdraft: string,\n}"));
    assert!(ts.contains("Photo_Serialize = {\n\tid: number,\n}"));
}

#[test]
#[should_panic(expected = "duplicate file operation path")]
fn duplicate_paths_are_rejected_across_kinds() {
    let save = upload::operation::<String, (), String>("/photo", upload::Config::default());
    let load = download::operation::<String, String, String>("/photo", limits(1));
    FileBindings::default()
        .upload("save", &save)
        .download("load", &load);
}

#[test]
#[should_panic(expected = "static absolute file path")]
fn dynamic_path_is_not_a_literal_url() {
    download::operation::<String, String, String>("/photo/{id}", limits(1));
}

#[test]
#[should_panic(expected = "MAX_SAFE_INTEGER")]
fn oversized_limits_cannot_be_rounded_by_javascript() {
    let load = download::operation::<String, String, String>("/photo", limits(1 << 53));
    FileBindings::default().download("load", &load);
}
