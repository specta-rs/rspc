#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::http::request::Parts;
use futures_core::Stream;
use futures_util::stream;
use rspc::{Error, Procedure, ProcedureError, ResolverError, Router};
use rspc_axum::Endpoint;
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::net::TcpListener;

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    EmptyName,
    MidStream { reason: String },
}

impl Error for AppError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::new(self, None::<std::io::Error>).into()
    }
}

#[derive(Deserialize, Serialize, Type)]
struct CreateInput {
    name: String,
}

#[derive(Serialize, Type)]
struct User {
    id: u32,
    name: String,
}

struct Ctx {
    auth: Option<String>,
}

struct IdleDropStream {
    drops: Arc<AtomicU32>,
}

impl Drop for IdleDropStream {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl Stream for IdleDropStream {
    type Item = Result<u32, AppError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Pending
    }
}

#[tokio::main]
async fn main() {
    let sub_drops = Arc::new(AtomicU32::new(0));
    let sub_drops_sub = Arc::clone(&sub_drops);
    let sub_drops_read = Arc::clone(&sub_drops);

    let users = Router::<Ctx>::new()
        .procedure(
            "get",
            Procedure::builder::<AppError>().query(|_, id: u32| async move {
                Ok(User {
                    id,
                    name: format!("user-{id}"),
                })
            }),
        )
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation(|_, input: CreateInput| async move {
                if input.name.is_empty() {
                    return Err(AppError::EmptyName);
                }
                Ok(User {
                    id: 7,
                    name: input.name,
                })
            }),
        );

    let events = Router::<Ctx>::new()
        .procedure(
            "ticks",
            Procedure::builder::<AppError>().subscription(|_, count: u32| async move {
                Ok(stream::iter((0..count).map(Ok::<_, AppError>)))
            }),
        )
        .procedure(
            "error",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::iter(vec![
                    Ok(1u32),
                    Err(AppError::MidStream {
                        reason: "boom".into(),
                    }),
                    Ok(2u32),
                ]))
            }),
        )
        .procedure(
            "panic",
            Procedure::builder::<AppError>().subscription(|_, _: ()| async move {
                Ok(stream::unfold(0u32, |n| async move {
                    if n == 0 {
                        Some((Ok(42u32), 1))
                    } else {
                        panic!("SECRET_E2E_PANIC");
                    }
                }))
            }),
        )
        .procedure(
            "idle",
            Procedure::builder::<AppError>().subscription(move |_, _: ()| {
                let drops = Arc::clone(&sub_drops_sub);
                async move { Ok(IdleDropStream { drops }) }
            }),
        )
        .procedure(
            "droppedCount",
            Procedure::builder::<AppError>().query(move |_, _: ()| {
                let drops = Arc::clone(&sub_drops_read);
                async move { Ok(drops.load(Ordering::SeqCst)) }
            }),
        );

    let router = Router::<Ctx>::new()
        .procedure(
            "whoami",
            Procedure::builder::<AppError>().query(|ctx: Ctx, _: ()| async move { Ok(ctx.auth) }),
        )
        .procedure(
            "space key",
            Procedure::builder::<AppError>().query(|_, _: ()| async move { Ok("spaced-ok") }),
        )
        .procedure(
            "panic",
            Procedure::builder::<AppError>().query(|_, _: ()| async move {
                panic!("SECRET_UNARY_PANIC");
                #[allow(unreachable_code)]
                Ok(())
            }),
        )
        .nest("users", users)
        .nest("events", events);

    let (procedures, _) = router.build().unwrap();
    let app = Endpoint::new(procedures, |parts: Parts| Ctx {
        auth: parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned),
    })
    .keep_alive(Duration::from_millis(80))
    .mount("/rspc");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    println!("http://{addr}/rspc");

    // Exit cleanly when the parent test runner closes stdin (even on SIGKILL),
    // preventing orphaned server processes.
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

    axum::serve(listener, app).await.unwrap();
}
