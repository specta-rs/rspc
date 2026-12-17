use std::{net::SocketAddr, path::PathBuf};

use axum::{
    http::{Method, header},
    routing::get,
};
use example_auth_clerk::{
    auth::ClerkVerifier,
    router::{AppCtx, build_router, export_bindings},
};
use rspc_axum::Endpoint;
use tower_http::cors::{Any, CorsLayer};

#[tokio::main]
async fn main() {
    let jwks_url = std::env::var("CLERK_JWKS_URL")
        .unwrap_or_else(|_| "https://example.clerk.accounts.dev/.well-known/jwks.json".to_string());
    let issuer = std::env::var("CLERK_ISSUER")
        .unwrap_or_else(|_| "https://example.clerk.accounts.dev".to_string());
    let authorized_parties: Vec<String> = std::env::var("CLERK_AUTHORIZED_PARTIES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4001);

    let (procedures, types) = build_router().build().expect("valid Clerk example router");
    let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
    export_bindings(&bindings_path, &types).expect("export TypeScript bindings");

    let verifier = ClerkVerifier::new(jwks_url, issuer, authorized_parties);
    let ctx = AppCtx {
        verifier,
        bios: Default::default(),
    };

    // Allow `authorization` and `content-type` for browser cross-origin calls.
    // Restrict `allow_origin` to your frontend origin in production!
    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .allow_origin(Any);

    let app = axum::Router::new()
        .route("/", get(|| async { "rspc + Clerk ContextHeader example" }))
        .merge(Endpoint::new(procedures, move |()| ctx.clone()).mount("/rspc"))
        .layer(cors);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    println!("Clerk example listening on http://{addr}/rspc");
    axum::serve(
        tokio::net::TcpListener::bind(addr)
            .await
            .expect("bind TCP listener"),
        app,
    )
    .await
    .expect("serve axum");
}
