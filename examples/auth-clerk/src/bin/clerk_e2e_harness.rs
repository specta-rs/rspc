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
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::State,
    routing::{get, post},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use example_auth_clerk::{
    auth::ClerkVerifier,
    router::{build_router, export_bindings, AppCtx},
};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::{pkcs8::EncodePrivateKey, traits::PublicKeyParts, RsaPrivateKey};
use rspc_axum::Endpoint;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

const ISSUER: &str = "https://local.clerk.accounts.dev";
const AUTHORIZED_ORIGIN: &str = "http://localhost:3000";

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

fn sign_clerk_jwt(key: &KeyPair, claims: &ClerkJwtClaims<'_>) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(key.kid.clone());
    encode(&header, claims, &key.encoding_key).expect("sign Clerk RS256 JWT")
}

#[derive(Clone)]
struct JwksState {
    keys: Arc<RwLock<Vec<Value>>>,
    rotated_jwk: Value,
}

#[tokio::main]
async fn main() {
    let (key1, key2, rogue_key) = std::thread::scope(|s| {
        let h1 = s.spawn(|| generate_rsa_key("clerk-key-1"));
        let h2 = s.spawn(|| generate_rsa_key("clerk-key-2"));
        let h3 = s.spawn(|| generate_rsa_key("clerk-key-1"));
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

    let jwks_app = axum::Router::new()
        .route(
            "/.well-known/jwks.json",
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

    let (procedures, types) = build_router().build().expect("valid Clerk router");
    if std::env::var("RSPC_EXPORT_BINDINGS").as_deref() == Ok("1") {
        let bindings_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/bindings.ts");
        export_bindings(&bindings_path, &types).expect("export Clerk bindings");
    }

    let verifier = ClerkVerifier::new(
        format!("http://{jwks_addr}/.well-known/jwks.json"),
        ISSUER,
        vec![AUTHORIZED_ORIGIN.to_string()],
    );
    let ctx = AppCtx {
        verifier,
        bios: Default::default(),
    };

    let rpc_app = Endpoint::new(procedures, move || ctx.clone()).mount("/rspc");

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
                "alice": sign_clerk_jwt(&key1, &alice),
                "aliceRefreshed": sign_clerk_jwt(&key1, &refreshed),
                "aliceOrg": sign_clerk_jwt(&key1, &alice_org),
                "aliceRotated": sign_clerk_jwt(&key2, &rotated),
                "bob": sign_clerk_jwt(&key1, &bob),
                "expired": sign_clerk_jwt(&key1, &expired),
                "wrongAzp": sign_clerk_jwt(&key1, &wrong_azp),
                "wrongSig": sign_clerk_jwt(&rogue_key, &rogue),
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
