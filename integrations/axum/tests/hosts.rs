//! Hosts of the HTTP endpoint that are not an Axum server, and two-way messaging over it.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    body::{Body, Bytes},
    http::{Request, Response},
};
use futures_util::{Stream, StreamExt, stream};
use http_body_util::{BodyExt, Full};
use rspc::{LastEventId, Router, Tracked};
use rspc_axum::Endpoint;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::{Service, ServiceExt};

/// What any host needs: hyper, a Lambda or worker runtime, or another framework's fallback. Nothing
/// here names Axum.
async fn call<S>(host: &S, request: Request<Full<Bytes>>) -> Value
where
    S: Service<Request<Full<Bytes>>, Response = Response<Body>> + Clone,
    S::Error: std::fmt::Debug,
{
    let response = host.clone().oneshot(request).await.unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    serde_json::from_str(text.trim_start_matches("data: ").lines().next().unwrap()).unwrap()
}

#[tokio::test]
async fn an_endpoint_is_a_tower_service_for_any_request_body() {
    let (procedures, _) = Router::<u32>::new()
        .query("add", |base: u32, n: u32| async move {
            Ok::<_, String>(base + n)
        })
        .subscription("once", |base: u32| async move {
            Ok::<_, String>(stream::iter([Ok::<_, String>(base)]))
        })
        .build()
        .unwrap();
    let host = Endpoint::new(procedures, |()| 40u32).into_service::<Full<Bytes>>("/rpc");
    let post = Request::post("/rpc/add")
        .header("content-type", "application/json")
        .body(Full::from(r#"{"input":2}"#))
        .unwrap();
    assert_eq!(call(&host, post).await, json!({"type":"ok","data":42}));
    let sse = Request::get("/rpc/once").body(Full::default()).unwrap();
    assert_eq!(call(&host, sse).await, json!({"type":"ok","data":40}));
}

/// Accept connections with hyper alone: no `axum::serve` and no `axum::Router`.
#[tokio::test]
async fn hyper_serves_the_endpoint_over_a_socket() {
    use hyper::{body::Incoming, server::conn::http1};
    use hyper_util::{rt::TokioIo, service::TowerToHyperService};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (procedures, _) = Router::<u32>::new()
        .query("add", |base: u32, n: u32| async move {
            Ok::<_, String>(base + n)
        })
        .subscription("twice", |base: u32| async move {
            Ok::<_, String>(stream::iter([Ok::<_, String>(base), Ok(base + 1)]))
        })
        .build()
        .unwrap();
    let service = Endpoint::new(procedures, |()| 40u32).into_service::<Incoming>("/rpc");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let service = TowerToHyperService::new(service.clone());
            tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(socket), service));
        }
    });
    let request = async |head: &str, body: &str| {
        let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let length = body.len();
        let text = format!(
            "{head} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n{body}"
        );
        socket.write_all(text.as_bytes()).await.unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).await.unwrap();
        reply
    };
    let reply = request("POST /rpc/add", r#"{"input":2}"#).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.ends_with(r#"{"type":"ok","data":42}"#), "{reply}");
    let missing = request("GET /rpc/missing", "").await;
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let stream = request("GET /rpc/twice", "").await;
    assert!(stream.contains("text/event-stream"), "{stream}");
    for frame in [r#""data":40"#, r#""data":41"#, r#"{"type":"done"}"#] {
        assert!(stream.contains(frame), "{stream}");
    }
}

/// A collaborative room: the server pushes on a subscription and the client sends with mutations.
#[derive(Clone, Default)]
struct Rooms(Arc<Mutex<HashMap<String, Room>>>);

#[derive(Default)]
struct Room {
    log: Vec<String>,
    members: Vec<mpsc::UnboundedSender<(usize, String)>>,
}

async fn join(
    rooms: Rooms,
    room: String,
    last: LastEventId,
) -> Result<impl Stream<Item = Result<Tracked<String>, String>>, String> {
    let seen = last.parse::<usize>().map_err(|e| e.to_string())?;
    let mut rooms = rooms.0.lock().unwrap();
    let room = rooms.entry(room).or_default();
    let missed: Vec<_> = room.log.iter().cloned().enumerate().collect();
    let (tx, mut rx) = mpsc::unbounded_channel();
    room.members.push(tx);
    Ok(stream::iter(missed)
        .chain(stream::poll_fn(move |cx| rx.poll_recv(cx)))
        .map(|(index, text)| (index + 1, text))
        .filter(move |(id, _)| std::future::ready(Some(*id) > seen))
        .map(|(id, text)| Ok(Tracked::new(id, text))))
}

async fn say(rooms: Rooms, (room, text): (String, String)) -> Result<usize, String> {
    let mut rooms = rooms.0.lock().unwrap();
    let room = rooms.entry(room).or_default();
    room.log.push(text.clone());
    let index = room.log.len() - 1;
    room.members
        .retain(|member| member.send((index, text.clone())).is_ok());
    Ok(index + 1)
}

/// Two-way messaging with what the endpoint has today. Each message is a mutation, so it is
/// authorized, limited and acknowledged on its own, and a dropped stream resumes where it left off.
#[tokio::test]
async fn mutations_and_a_resumable_subscription_make_a_duplex_channel() {
    let (procedures, _) = Router::<Rooms>::new()
        .subscription("join", join)
        .mutation("say", say)
        .build()
        .unwrap();
    let rooms = Rooms::default();
    let app = Endpoint::new(procedures, move |()| rooms.clone()).mount("/rpc");
    let say = async |text: &str| {
        let request = Request::post("/rpc/say")
            .header("content-type", "application/json")
            .body(Body::from(json!({"input": ["lobby", text]}).to_string()))
            .unwrap();
        let reply = app.clone().oneshot(request).await.unwrap();
        let bytes = reply.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()["data"].take()
    };
    let join = async |last: Option<&str>| {
        let mut request = Request::get("/rpc/join?input=%22lobby%22");
        if let Some(id) = last {
            request = request.header("last-event-id", id);
        }
        let reply = app.clone().oneshot(request.body(Body::empty()).unwrap());
        reply.await.unwrap().into_body().into_data_stream()
    };
    let frame = |id: u32, text: &str| {
        format!("id: {id}\ndata: {{\"type\":\"ok\",\"data\":\"{text}\"}}\n\n")
    };

    let mut stream = join(None).await;
    assert_eq!(say("one").await, 1);
    assert_eq!(stream.next().await.unwrap().unwrap(), frame(1, "one"));
    drop(stream);
    // Sent while the listener was away.
    assert_eq!(say("two").await, 2);
    let mut stream = join(Some("1")).await;
    assert_eq!(stream.next().await.unwrap().unwrap(), frame(2, "two"));
    assert_eq!(say("three").await, 3);
    assert_eq!(stream.next().await.unwrap().unwrap(), frame(3, "three"));
}
