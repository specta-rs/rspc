use std::{net::SocketAddr, path::PathBuf};

use axum::{
    http::{header, HeaderName, Method},
    routing::get,
};
use example_auth_workos::{
    auth::WorkOsVerifier,
    router::{build_router, export_bindings, AppCtx},
};
use rspc_axum::Endpoint;
use tower_http::cors::{Any, CorsLayer};

#[tokio::main]
async fn main() {
    let client_id = std::env::var("WORKOS_CLIENT_ID")
        .unwrap_or_else(|_| "client_01EXAMPLEWORKOSCLIENT".to_string());
    let verifier = match (
        std::env::var("WORKOS_JWKS_URL").ok(),
        std::env::var("WORKOS_ISSUER").ok(),
    ) {
        (Some(jwks), Some(issuer)) => WorkOsVerifier::new(jwks, issuer),
        _ => WorkOsVerifier::for_client_id(&client_id),
    };
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4002);

    let (procedures, types) = build_router().build().expect("valid WorkOS example router");
    let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
    export_bindings(&bindings_path, &types).expect("export TypeScript bindings");

    let ctx = AppCtx {
        verifier,
        projects: Default::default(),
    };

    // Allow `authorization`, `x-organization-id`, and `content-type` for browser calls.
    // Restrict `allow_origin` to your frontend origin in production!
    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("x-organization-id"),
        ])
        .allow_origin(Any);

    let app = axum::Router::new()
        .route(
            "/",
            get(|| async { "rspc + WorkOS AuthKit ContextHeader example" }),
        )
        .merge(Endpoint::new(procedures, move |()| ctx.clone()).mount("/rspc"))
        .layer(cors);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    println!("WorkOS example listening on http://{addr}/rspc");
    axum::serve(
        tokio::net::TcpListener::bind(addr)
            .await
            .expect("bind TCP listener"),
        app,
    )
    .await
    .expect("serve axum");
}
