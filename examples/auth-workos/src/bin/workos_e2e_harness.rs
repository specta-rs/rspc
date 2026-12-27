//! Self-contained E2E harness for `example-auth-workos`.
//!
//! Spins up:
//! 1. A real local RS256 JWKS server (`/sso/jwks/{client_id}`) backed by a fresh RSA-2048 keypair
//!    (plus a `/rotate` endpoint to verify unknown-`kid` JWKS refresh).
//! 2. The real `example-auth-workos` `rspc-axum` endpoint configured against that JWKS server.
//! 3. Prints one JSON line to stdout containing `{ url, rotateUrl, tokens }` with real RS256-signed
//!    WorkOS AuthKit access tokens, then runs until stdin closes.

use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use example_auth_workos::{
    auth::WorkOsVerifier,
    router::{AppCtx, export_bindings, http_plan},
};
use rspc_axum::Endpoint;
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;

#[path = "../../../auth-test/jwks.rs"]
mod jwks;

const CLIENT_ID: &str = "client_01LOCALWORKOSE2E";
const ISSUER: &str = "https://api.workos.com/user_management/client_01LOCALWORKOSE2E";

#[derive(Serialize)]
struct WorkOsJwtClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    sid: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    org_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'a str>,
    permissions: &'a [&'a str],
    exp: u64,
    iat: u64,
}

#[tokio::main]
async fn main() {
    let jwks_path = format!("/sso/jwks/{CLIENT_ID}");
    let (jwks_addr, key1, mut rotated_keys, rogue_key) = jwks::start_with_rotations(
        &jwks_path,
        "workos-key-1",
        &["workos-key-2", "workos-key-3"],
    )
    .await;
    let key3 = rotated_keys.pop().expect("key3");
    let key2 = rotated_keys.pop().expect("key2");

    let plan = http_plan();
    if std::env::var("RSPC_EXPORT_BINDINGS").as_deref() == Ok("1") {
        let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
        export_bindings(&bindings_path, &plan).expect("export WorkOS bindings");
    }

    let verifier = WorkOsVerifier::new(format!("http://{jwks_addr}{jwks_path}"), ISSUER);
    let ctx = AppCtx {
        verifier,
        projects: Default::default(),
    };

    let rpc_app = Endpoint::new(plan.bind().0, move |()| ctx.clone()).mount("/rspc");

    let rpc_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rpc");
    let rpc_addr = rpc_listener.local_addr().expect("rpc addr");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix time")
        .as_secs();

    let alice = WorkOsJwtClaims {
        iss: ISSUER,
        sub: "user_01ALICE",
        sid: "session_01ALICE_A",
        org_id: Some("org_01ACME"),
        role: Some("admin"),
        permissions: &["projects:read", "projects:write"],
        exp: now + 600,
        iat: now.saturating_sub(5),
    };
    let refreshed = WorkOsJwtClaims {
        sid: "session_01ALICE_A_REFRESH",
        exp: now + 1200,
        iat: now,
        ..alice
    };
    let beta = WorkOsJwtClaims {
        sid: "session_01ALICE_B",
        org_id: Some("org_01BETA"),
        ..alice
    };
    let rotated = WorkOsJwtClaims {
        sid: "session_01ALICE_ROT",
        ..alice
    };
    let overlap_rotated = WorkOsJwtClaims {
        sid: "session_01ALICE_OVERLAP_ROT",
        ..alice
    };
    let bob = WorkOsJwtClaims {
        sub: "user_01BOB",
        sid: "session_01BOB_A",
        role: Some("viewer"),
        permissions: &["projects:read"],
        ..alice
    };
    let expired = WorkOsJwtClaims {
        sid: "session_01EXPIRED",
        exp: now.saturating_sub(120),
        iat: now.saturating_sub(300),
        ..alice
    };
    let rogue = WorkOsJwtClaims {
        sid: "session_01ROGUE",
        ..alice
    };

    println!(
        "{}",
        json!({
            "url": format!("http://{rpc_addr}/rspc"),
            "rotateUrl": format!("http://{jwks_addr}/rotate"),
            "tokens": {
                "aliceAdminOrgA": key1.sign(&alice),
                "aliceAdminOrgARefreshed": key1.sign(&refreshed),
                "aliceAdminOrgB": key1.sign(&beta),
                "aliceRotated": key2.sign(&rotated),
                "aliceOverlapRotated": key3.sign(&overlap_rotated),
                "bobReadonlyOrgA": key1.sign(&bob),
                "expired": key1.sign(&expired),
                "wrongSig": rogue_key.sign(&rogue),
            }
        })
    );

    std::thread::spawn(|| {
        let mut buf = [0u8; 16];
        let mut stdin = std::io::stdin();
        while let Ok(n) = std::io::Read::read(&mut stdin, &mut buf) {
            if n == 0 {
                break;
            }
        }
        std::process::exit(0);
    });

    axum::serve(rpc_listener, rpc_app).await.expect("serve rpc");
}
