//! Local JWKS fixture shared by the Clerk and WorkOS end-to-end harnesses.

use axum::{
    extract::State,
    routing::{get, post},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::{pkcs8::EncodePrivateKey, traits::PublicKeyParts, RsaPrivateKey};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{Arc, RwLock},
};
use tokio::net::TcpListener;

pub struct KeyPair {
    kid: String,
    encoding_key: EncodingKey,
    jwk: Value,
}

fn generate_rsa_key(kid: &str) -> KeyPair {
    let mut rng = rand::rng();
    let private = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA-2048 key");
    let pem = private
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .expect("encode PKCS8 PEM");
    // JWK integers are unsigned big-endian with no leading zero bytes (RFC 7518 §6.3.1).
    let n = URL_SAFE_NO_PAD.encode(private.n().to_be_bytes_trimmed_vartime());
    let e = URL_SAFE_NO_PAD.encode(private.e().to_be_bytes_trimmed_vartime());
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

impl KeyPair {
    pub fn sign(&self, claims: &impl Serialize) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(self.kid.clone());
        encode(&header, claims, &self.encoding_key).expect("sign RS256 JWT")
    }
}

#[derive(Clone)]
struct JwksState {
    keys: Arc<RwLock<Vec<Value>>>,
    rotated_jwk: Value,
}

/// Only the first key is published initially. The rogue key shares its ID but
/// is never published. POST /rotate publishes the second key.
pub async fn start(
    path: &str,
    first_id: &str,
    second_id: &str,
) -> (SocketAddr, KeyPair, KeyPair, KeyPair) {
    let (key1, key2, rogue_key) = std::thread::scope(|s| {
        let h1 = s.spawn(|| generate_rsa_key(first_id));
        let h2 = s.spawn(|| generate_rsa_key(second_id));
        let h3 = s.spawn(|| generate_rsa_key(first_id));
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
            path,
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

    (jwks_addr, key1, key2, rogue_key)
}
