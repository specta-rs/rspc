#![cfg(all(feature = "upload", feature = "download", feature = "file-typescript"))]

use rspc::CallContext;
use rspc_axum::{FileBindings, HttpContext, download, upload};
use specta::Type;
use std::{num::NonZeroUsize, time::Duration};

struct Auth(#[allow(dead_code)] String);
impl CallContext for Auth {
    const KEY: &'static str = "auth";
    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

#[derive(serde::Serialize, Type)]
struct AccessErr;
impl rspc::Error for AccessErr {
    fn into_procedure_error(self) -> rspc::ProcedureError {
        rspc::ResolverError::from_value(self).into()
    }
    fn http_status(&self) -> u16 {
        401
    }
}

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
    let save = upload::operation::<Photo, Photo, String>("/save", upload::Config::default())
        .context::<Auth, AccessErr>();
    let load =
        download::operation::<Photo, String, AccessErr>("/load", limits(500)).context::<Auth>();
    let bindings = FileBindings::default()
        .upload("save", &save)
        .download("load", &load);
    let mapping = HttpContext::new()
        .include_entries(&bindings.context_entries())
        .bearer::<Auth>()
        .build_mapping()
        .unwrap();
    let ts = bindings.export_with(&mapping).unwrap();
    assert!(ts.contains("input: Photo_Deserialize; output: Photo_Serialize"));
    assert!(ts.contains("input: Photo_Deserialize; error: string; middlewareError: AccessErr"));
    assert!(ts.contains("Photo_Deserialize = {\n\tdraft: string,\n}"));
    assert!(ts.contains("Photo_Serialize = {\n\tid: number,\n}"));
    assert!(ts.contains(
        r#"{"auth":{"bearer":true,"header":"authorization","required":true,"secret":true}}"#
    ));
    assert!(ts.contains(r#"context: { auth: "secret"; }"#));
}

#[test]
#[allow(clippy::unwrap_used)]
fn sensitive_file_context_requires_explicit_http_mapping() {
    let save = upload::operation::<Photo, Photo, String>("/save", upload::Config::default())
        .context::<Auth, AccessErr>();
    assert!(
        FileBindings::default()
            .upload("save", &save)
            .export()
            .is_err()
    );
}

#[test]
#[should_panic(expected = "duplicate file operation path")]
fn duplicate_paths_are_rejected_across_kinds() {
    let save = upload::operation::<String, (), String>("/photo", upload::Config::default());
    let load = download::operation::<String, String, AccessErr>("/photo", limits(1));
    FileBindings::default()
        .upload("save", &save)
        .download("load", &load);
}

#[test]
#[should_panic(expected = "static absolute file path")]
fn dynamic_path_is_not_a_literal_url() {
    download::operation::<String, String, AccessErr>("/photo/{id}", limits(1));
}

#[test]
#[should_panic(expected = "MAX_SAFE_INTEGER")]
fn oversized_limits_cannot_be_rounded_by_javascript() {
    let load = download::operation::<String, String, AccessErr>("/photo", limits(1 << 53));
    FileBindings::default().download("load", &load);
}
