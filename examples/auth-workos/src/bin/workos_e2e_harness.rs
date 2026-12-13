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
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::State,
    routing::{get, post},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use example_auth_workos::{
    auth::WorkOsVerifier,
    router::{build_router, export_bindings, AppCtx},
};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::{pkcs8::EncodePrivateKey, traits::PublicKeyParts, RsaPrivateKey};
use rspc_axum::Endpoint;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const CLIENT_ID: &str = "client_01LOCALWORKOSE2E";
const ISSUER: &str = "https://api.workos.com/user_management/client_01LOCALWORKOSE2E";

struct KeyPair {
    kid: String,
    encoding_key: EncodingKey,
    jwk: Value,
}

fn generate_rsa_key(kid: &str) -> KeyPair {
    let mut rng = rand::thread_rng();
    let private = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA-2048 key");
    let pem = private
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .expect("encode PKCS8 PEM");
    let n = URL_SAFE_NO_PAD.encode(private.n().to_bytes_be());
    let e = URL_SAFE_NO_PAD.encode(private.e().to_bytes_be());
    KeyPair {
        kid: kid.to_string(),
        encoding_key: EncodingKey::from_rsa_pem(pem.as_bytes()).expect("build EncodingKey"),
        jwk: json!({
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": kid,
            "n": n,
            "e": e,
        }),
    }
}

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

fn sign_workos_jwt(key: &KeyPair, claims: &WorkOsJwtClaims<'_>) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(key.kid.clone());
    encode(&header, claims, &key.encoding_key).expect("sign WorkOS RS256 JWT")
}

#[derive(Clone)]
struct JwksState {
    keys: Arc<RwLock<Vec<Value>>>,
    rotated_jwk: Value,
}

#[tokio::main]
async fn main() {
    let (key1, key2, rogue_key) = std::thread::scope(|s| {
        let h1 = s.spawn(|| generate_rsa_key("workos-key-1"));
        let h2 = s.spawn(|| generate_rsa_key("workos-key-2"));
        let h3 = s.spawn(|| generate_rsa_key("workos-key-1"));
        (
            h1.join().expect("key1"),
            h2.join().expect("key2"),
            h3.join().expect("rogue_key"),
        )
    });

    let jwks_state = JwksState {
        keys: Arc::new(RwLock::new(vec![key1.jwk.clone()])),
        rotated_jwk: key2.jwk.clone(),
    };

    let jwks_path = format!("/sso/jwks/{CLIENT_ID}");
    let jwks_app = axum::Router::new()
        .route(
            &jwks_path,
            get(|State(state): State<JwksState>| async move {
                let keys = state.keys.read().expect("read jwks").clone();
                Json(json!({ "keys": keys }))
            }),
        )
        .route(
            "/rotate",
            post(|State(state): State<JwksState>| async move {
                let mut keys = state.keys.write().expect("write jwks");
                keys.push(state.rotated_jwk.clone());
                Json(json!({ "rotated": true }))
            }),
        )
        .with_state(jwks_state);

    let jwks_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind jwks");
    let jwks_addr = jwks_listener.local_addr().expect("jwks addr");
    tokio::spawn(async move {
        axum::serve(jwks_listener, jwks_app)
            .await
            .expect("serve jwks");
    });

    let (procedures, types) = build_router().build().expect("valid WorkOS router");
    if std::env::var("RSPC_EXPORT_BINDINGS").as_deref() == Ok("1") {
        let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
        export_bindings(&bindings_path, &types).expect("export WorkOS bindings");
    }

    let verifier = WorkOsVerifier::new(format!("http://{jwks_addr}{jwks_path}"), ISSUER);
    let ctx = AppCtx {
        verifier,
        projects: Default::default(),
    };

    let rpc_app = Endpoint::new(procedures, move || ctx.clone()).mount("/rspc");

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
                "aliceAdminOrgA": sign_workos_jwt(&key1, &alice),
                "aliceAdminOrgARefreshed": sign_workos_jwt(&key1, &refreshed),
                "aliceAdminOrgB": sign_workos_jwt(&key1, &beta),
                "aliceRotated": sign_workos_jwt(&key2, &rotated),
                "bobReadonlyOrgA": sign_workos_jwt(&key1, &bob),
                "expired": sign_workos_jwt(&key1, &expired),
                "wrongSig": sign_workos_jwt(&rogue_key, &rogue),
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
