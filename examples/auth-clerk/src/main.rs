use std::{net::SocketAddr, path::PathBuf};

use axum::{http::Method, routing::get};
use example_auth_clerk::{
    auth::ClerkVerifier,
    router::{AppCtx, export_bindings, http_plan},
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

    let plan = http_plan();
    let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
    export_bindings(&bindings_path, &plan).expect("export TypeScript bindings");

    let verifier = ClerkVerifier::new(jwks_url, issuer, authorized_parties);
    let ctx = AppCtx {
        verifier,
        bios: Default::default(),
    };

    // `request_headers` lists what the plan accepts, so CORS cannot drift from the router.
    // Restrict `allow_origin` to your frontend origin in production!
    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(plan.request_headers())
        .allow_origin(Any);

    let (routes, _) = plan.bind();
    let app = axum::Router::new()
        .route("/", get(|| async { "rspc + Clerk CallContext example" }))
        .merge(Endpoint::new(routes, move |()| ctx.clone()).mount("/rspc"))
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
