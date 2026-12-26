use std::{net::SocketAddr, path::PathBuf};

use axum::{http::Method, routing::get};
use example_auth_workos::{
    auth::WorkOsVerifier,
    router::{AppCtx, export_bindings, http_plan},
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

    let plan = http_plan();
    let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
    export_bindings(&bindings_path, &plan).expect("export TypeScript bindings");

    let ctx = AppCtx {
        verifier,
        projects: Default::default(),
    };

    // `request_headers` lists what the plan accepts, so CORS cannot drift from the router.
    // Restrict `allow_origin` to your frontend origin in production!
    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(plan.request_headers())
        .allow_origin(Any);

    let (routes, _) = plan.bind();
    let app = axum::Router::new()
        .route(
            "/",
            get(|| async { "rspc + WorkOS AuthKit CallContext example" }),
        )
        .merge(Endpoint::new(routes, move |()| ctx.clone()).mount("/rspc"))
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
