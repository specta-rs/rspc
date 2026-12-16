use super::*;
use rspc::{middleware::Layer, CallEvent, CallObserver, CallOutcome};
use std::sync::Mutex;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn block(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[derive(Default)]
struct Probe {
    reply: std::sync::OnceLock<rspc_axum::ResponseMeta>,
    middleware: Gate,
    resolver: Gate,
    item: Gate,
    dropped: Arc<AtomicBool>,
    events: Mutex<Vec<CallEvent>>,
    finished: Notify,
}

impl CallObserver for Probe {
    fn on_call(&self, event: CallEvent) {
        self.events.lock().unwrap().push(event);
        self.finished.notify_one();
    }
}

impl Probe {
    async fn open(self: &Arc<Self>, deadline: Duration) -> (TcpStream, rspc_axum::ShutdownHandle) {
        let middleware = Layer::<Arc<Probe>>::around(|ctx, _, _, next| async move {
            let guard = DropGuard(ctx.dropped.clone());
            ctx.middleware.block().await;
            ctx.reply
                .get()
                .unwrap()
                .append_cookie("session=ready")
                .unwrap();
            ctx.reply.get().unwrap().set("x-middle", "yes").unwrap();
            Ok(next.exec(ctx).await?.hold(guard))
        });
        let (procedures, _) = Router::new()
            .procedure(
                "events",
                Procedure::builder::<String>()
                    .with(middleware)
                    .subscription(|ctx: Arc<Probe>, _: ()| async move {
                        ctx.resolver.block().await;
                        ctx.reply.get().unwrap().set("x-setup", "yes").unwrap();
                        Ok(stream::once(async move {
                            assert!(ctx.reply.get().unwrap().set("x-late", "no").is_err());
                            ctx.item.block().await;
                            Ok(42)
                        }))
                    }),
            )
            .build()
            .unwrap();
        let ctx = self.clone();
        let (app, shutdown) = Endpoint::new(procedures, move |()| ctx.clone())
            .response_meta(|ctx, reply| ctx.reply.set(reply).unwrap())
            .subscription_setup_timeout(deadline)
            .observer(self.clone())
            .mount_with_shutdown("/rpc");
        let mut tcp = TcpStream::connect(serve(app).await).await.unwrap();
        tcp.write_all(b"GET /rpc/events HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        (tcp, shutdown)
    }

    async fn finish(&self, mut tcp: TcpStream, mut bytes: Vec<u8>) {
        self.item.release.notify_one();
        tcp.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(
            parse_raw_http(&bytes).body,
            b"data: {\"type\":\"ok\",\"data\":42}\n\ndata: {\"type\":\"done\"}\n\n"
        );
        self.assert_finished(CallOutcome::Ok, Some(200), 1).await;
    }

    async fn assert_finished(&self, outcome: CallOutcome, status: Option<u16>, items: u64) {
        timeout(WAIT, self.finished.notified()).await.unwrap();
        assert!(self.dropped.load(Ordering::SeqCst));
        let events = self.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].outcome, outcome);
        assert_eq!(events[0].http_status, status);
        assert_eq!(events[0].items_emitted, items);
    }
}

async fn read_head(tcp: &mut TcpStream) -> Vec<u8> {
    let mut bytes = vec![];
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(tcp.read_u8().await.unwrap());
    }
    assert!(bytes.starts_with(b"HTTP/1.1 200 OK"));
    assert!(String::from_utf8_lossy(&bytes).contains("text/event-stream"));
    bytes
}

#[tokio::test]
async fn headers_follow_middleware_and_resolver_but_precede_first_item() {
    timeout(WAIT, async {
        let probe = Arc::new(Probe::default());
        let (mut tcp, _shutdown) = probe.open(Duration::from_secs(1)).await;
        for gate in [&probe.middleware, &probe.resolver] {
            gate.entered.notified().await;
            assert!(timeout(Duration::from_millis(30), tcp.read_u8())
                .await
                .is_err());
            gate.release.notify_one();
        }
        let bytes = read_head(&mut tcp).await;
        for field in [
            "x-middle: yes",
            "x-setup: yes",
            "cache-control: private, no-store, no-transform",
            "set-cookie: session=ready",
        ] {
            assert!(String::from_utf8_lossy(&bytes).contains(field));
        }
        probe.item.entered.notified().await;
        assert!(!probe.dropped.load(Ordering::SeqCst));
        probe.finish(tcp, bytes).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn timeout_cancels_pending_middleware_or_resolver() {
    for resolver in [false, true] {
        let probe = Arc::new(Probe::default());
        if resolver {
            probe.middleware.release.notify_one();
        }
        let (mut tcp, _shutdown) = probe.open(Duration::from_millis(60)).await;
        let gate = if resolver {
            &probe.resolver
        } else {
            &probe.middleware
        };
        timeout(WAIT, gate.entered.notified()).await.unwrap();
        let mut bytes = vec![];
        timeout(WAIT, tcp.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let response = parse_raw_http(&bytes);
        assert_eq!(response.status, 504);
        assert_eq!(response.json()["code"], "Timeout");
        probe
            .assert_finished(CallOutcome::Timeout, Some(504), 0)
            .await;
    }
}

#[tokio::test]
async fn setup_deadline_expires_while_first_item_is_still_blocked() {
    timeout(WAIT, async {
        let probe = Arc::new(Probe::default());
        probe.middleware.release.notify_one();
        probe.resolver.release.notify_one();
        let deadline = Duration::from_millis(50);
        let (mut tcp, _shutdown) = probe.open(deadline).await;
        let bytes = read_head(&mut tcp).await;
        probe.item.entered.notified().await;
        tokio::time::sleep(deadline * 2).await;
        probe.finish(tcp, bytes).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn disconnect_and_shutdown_release_setup_and_open_streams_once() {
    for open in [false, true] {
        for disconnect in [true, false] {
            let probe = Arc::new(Probe::default());
            probe.middleware.release.notify_one();
            let (mut tcp, shutdown) = probe.open(Duration::from_secs(30)).await;
            timeout(WAIT, probe.resolver.entered.notified())
                .await
                .unwrap();
            let mut bytes = if open {
                probe.resolver.release.notify_one();
                timeout(WAIT, read_head(&mut tcp)).await.unwrap()
            } else {
                vec![]
            };
            if disconnect {
                drop(tcp);
                probe.assert_finished(CallOutcome::Cancelled, None, 0).await;
                continue;
            }
            shutdown.begin_shutdown();
            timeout(WAIT, tcp.read_to_end(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            let response = parse_raw_http(&bytes);
            if open {
                assert_eq!(response.status, 200);
                assert_eq!(response.body, b"data: {\"type\":\"failure\",\"code\":\"Unavailable\",\"message\":\"service unavailable\"}\n\n");
            } else {
                assert_eq!(response.status, 503);
                assert_eq!(response.json()["code"], "Unavailable");
            }
            probe
                .assert_finished(CallOutcome::Unavailable, Some(response.status), 0)
                .await;
        }
    }
}

#[tokio::test]
async fn resolver_rejection_is_json_but_ready_item_error_is_terminal_sse() {
    let (procedures, _) = Router::new()
        .subscription("events", |(): (), mode: u32| async move {
            match mode {
                0 => Err("rejected".to_owned()),
                1 => panic!("PRIVATE_SETUP_PANIC"),
                3 => Err("PRIVATE".repeat(100)),
                _ => Ok(stream::iter([Err("closed".to_owned()), Ok(99)])),
            }
        })
        .build()
        .unwrap();
    let default = serve(Endpoint::new(&procedures, |()| ()).mount("/rpc")).await;
    let addr = serve(
        Endpoint::new(&procedures, |()| ())
            .subscription_setup_timeout(WAIT)
            .response_limit(Some(128))
            .mount("/rpc"),
    )
    .await;
    let response = request(default, "GET /rpc/events?input=0").await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.body,
        b"data: {\"type\":\"error\",\"error\":\"rejected\"}\n\n"
    );
    let response = post_json(addr, "/rpc/events", "0").await;
    assert_eq!(response.status, 422);
    assert_eq!(response.json(), json!({"type":"error","error":"rejected"}));
    let response = request(addr, "GET /rpc/events?input=1").await;
    assert_eq!(response.status, 500);
    assert_eq!(response.json()["code"], "Internal");
    assert!(!String::from_utf8_lossy(&response.body).contains("PRIVATE"));
    let response = request(addr, "GET /rpc/events?input=3").await;
    assert_eq!(response.status, 500);
    assert_eq!(response.json()["code"], "Internal");
    assert!(!String::from_utf8_lossy(&response.body).contains("PRIVATE"));
    let response = request(addr, "GET /rpc/events?input=2").await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.body,
        b"data: {\"type\":\"error\",\"error\":\"closed\"}\n\n"
    );
}
