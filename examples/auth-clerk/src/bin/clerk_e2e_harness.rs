//! Self-contained E2E harness for `example-auth-clerk`.
//!
//! Spins up:
//! 1. A real local RS256 JWKS server (`/.well-known/jwks.json`) backed by a fresh RSA-2048 keypair
//!    (plus a key-rotation endpoint so tests can exercise unknown-`kid` JWKS refresh).
//! 2. The real `example-auth-clerk` `rspc-axum` endpoint configured against that JWKS server.
//! 3. Prints one JSON line to stdout containing `{ url, rotateUrl, tokens }` with real RS256-signed
//!    Clerk session JWTs, then runs until stdin closes.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use example_auth_clerk::{
    auth::ClerkVerifier,
    router::{AppCtx, build_router, export_bindings},
};
use rspc_axum::Endpoint;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[path = "../../../auth-test/jwks.rs"]
mod jwks;

const ISSUER: &str = "https://local.clerk.accounts.dev";
const AUTHORIZED_ORIGIN: &str = "http://localhost:3000";

#[derive(Serialize)]
struct ClerkJwtClaims<'a> {
    iss: &'a str,
    sub: &'a str,
    sid: &'a str,
    azp: &'a str,
    exp: u64,
    nbf: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    o: Option<&'a Value>,
}

// Keep only call names and correlation IDs. Never retain input or token data.
#[derive(Default)]
struct Calls(Mutex<Vec<(String, u64, Option<u64>)>>);

impl rspc::CallObserver for Calls {
    fn on_call(&self, event: rspc::CallEvent) {
        self.0.lock().unwrap().push((
            event.key.into_owned(),
            event.trace_id,
            event.parent_trace_id,
        ));
    }
}

#[tokio::main]
async fn main() {
    let jwks_path = "/.well-known/jwks.json";
    let (jwks_addr, key1, key2, rogue_key) =
        jwks::start(jwks_path, "clerk-key-1", "clerk-key-2").await;

    let (procedures, types) = build_router().build().expect("valid Clerk router");
    if std::env::var("RSPC_EXPORT_BINDINGS").as_deref() == Ok("1") {
        let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
        export_bindings(&bindings_path, &types).expect("export Clerk bindings");
    }

    let verifier = ClerkVerifier::new(
        format!("http://{jwks_addr}{jwks_path}"),
        ISSUER,
        vec![AUTHORIZED_ORIGIN.to_string()],
    );
    let ctx = AppCtx {
        verifier,
        bios: Default::default(),
    };

    let calls = Arc::new(Calls::default());
    let rpc_app = Endpoint::new(procedures, move |()| ctx.clone())
        .observer(calls.clone())
        .mount("/rspc")
        .route(
            "/calls",
            axum::routing::get(move || async move {
                axum::Json(std::mem::take(&mut *calls.0.lock().unwrap()))
            }),
        );

    let rpc_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind rpc");
    let rpc_addr = rpc_listener.local_addr().expect("rpc addr");

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("unix time")
        .as_secs();

    let alice = ClerkJwtClaims {
        iss: ISSUER,
        sub: "user_clerk_alice",
        sid: "sess_alice_1",
        azp: AUTHORIZED_ORIGIN,
        exp: now + 600,
        nbf: now.saturating_sub(10),
        o: None,
    };
    let org = json!({ "id": "org_clerk_acme", "rol": "org:admin", "slg": "acme" });
    let alice_org = ClerkJwtClaims {
        sid: "sess_alice_org",
        o: Some(&org),
        ..alice
    };
    let refreshed = ClerkJwtClaims {
        sid: "sess_alice_2",
        exp: now + 1200,
        ..alice
    };
    let rotated = ClerkJwtClaims {
        sid: "sess_alice_rot",
        ..alice_org
    };
    let bob = ClerkJwtClaims {
        sub: "user_clerk_bob",
        sid: "sess_bob_1",
        ..alice
    };
    let expired = ClerkJwtClaims {
        sid: "sess_expired",
        exp: now.saturating_sub(120),
        nbf: now.saturating_sub(240),
        ..alice
    };
    let wrong_azp = ClerkJwtClaims {
        sid: "sess_azp",
        azp: "https://evil.example.com",
        ..alice
    };
    let rogue = ClerkJwtClaims {
        sid: "sess_rogue",
        ..alice
    };

    println!(
        "{}",
        json!({
            "url": format!("http://{rpc_addr}/rspc"),
            "rotateUrl": format!("http://{jwks_addr}/rotate"),
            "tokens": {
                "alice": key1.sign(&alice),
                "aliceRefreshed": key1.sign(&refreshed),
                "aliceOrg": key1.sign(&alice_org),
                "aliceRotated": key2.sign(&rotated),
                "bob": key1.sign(&bob),
                "expired": key1.sign(&expired),
                "wrongAzp": key1.sign(&wrong_azp),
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
