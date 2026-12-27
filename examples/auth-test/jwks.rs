//! Local JWKS fixture shared by the Clerk and WorkOS end-to-end harnesses.

use axum::{
    Json,
    extract::State,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::{PrivateKey, pkcs8::EncodePrivateKey, traits::PublicKeyParts};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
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
    let private = PrivateKey::new(&mut rng, 2048).expect("generate RSA-2048 key");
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
    pending_rotations: Arc<RwLock<VecDeque<Value>>>,
}

/// Only the first key is published initially. The rogue key shares its ID but
/// is never published. Each `POST /rotate` publishes the next queued rotation key.
#[allow(dead_code)]
pub async fn start_with_rotations(
    path: &str,
    first_id: &str,
    rotation_ids: &[&str],
) -> (SocketAddr, KeyPair, Vec<KeyPair>, KeyPair) {
    let (key1, rotated_keys, rogue_key) = std::thread::scope(|s| {
        let h1 = s.spawn(|| generate_rsa_key(first_id));
        let rot: Vec<_> = rotation_ids
            .iter()
            .map(|id| s.spawn(move || generate_rsa_key(id)))
            .collect();
        let h_rogue = s.spawn(|| generate_rsa_key(first_id));
        (
            h1.join().expect("key1"),
            rot.into_iter()
                .map(|h| h.join().expect("rotated_key"))
                .collect::<Vec<_>>(),
            h_rogue.join().expect("rogue_key"),
        )
    });

    let jwks_state = JwksState {
        keys: Arc::new(RwLock::new(vec![key1.jwk.clone()])),
        pending_rotations: Arc::new(RwLock::new(
            rotated_keys.iter().map(|k| k.jwk.clone()).collect(),
        )),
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
                let next = state
                    .pending_rotations
                    .write()
                    .expect("write pending rotations")
                    .pop_front();
                if let Some(jwk) = next {
                    state.keys.write().expect("write jwks").push(jwk);
                    Json(json!({ "rotated": true }))
                } else {
                    Json(json!({ "rotated": false }))
                }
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

    (jwks_addr, key1, rotated_keys, rogue_key)
}

/// Only the first key is published initially. The rogue key shares its ID but
/// is never published. POST /rotate publishes the second key.
#[allow(dead_code)]
pub async fn start(
    path: &str,
    first_id: &str,
    second_id: &str,
) -> (SocketAddr, KeyPair, KeyPair, KeyPair) {
    let (addr, key1, mut rotated, rogue) = start_with_rotations(path, first_id, &[second_id]).await;
    (addr, key1, rotated.remove(0), rogue)
}
