#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::http::request::Parts;
use futures_core::Stream;
use futures_util::stream;
use rspc::{
    ContextHeader, ContextHeaderError, Error, LastEventId, Procedure, ProcedureError,
    ResolverError, Router, Tag, Tracked, middleware::Layer,
};
use rspc_axum::Endpoint;
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::net::TcpListener;

struct AuthContext(String);

impl ContextHeader for AuthContext {
    const KEY: &'static str = "auth";
    const HEADER: &'static str = "authorization";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        let Some(token) = raw.strip_prefix("Bearer ") else {
            return Err(ContextHeaderError::unauthorized("expected Bearer token"));
        };
        if token.is_empty() {
            return Err(ContextHeaderError::unauthorized("empty Bearer token"));
        }
        Ok(Self(token.to_string()))
    }
}

struct TenantContext(String);

impl ContextHeader for TenantContext {
    const KEY: &'static str = "tenant";
    const HEADER: &'static str = "x-tenant-id";

    fn parse(raw: &str) -> Result<Self, ContextHeaderError> {
        if raw.starts_with("org_") {
            Ok(Self(raw.to_string()))
        } else {
            Err(ContextHeaderError::bad_request(
                "tenant id must start with org_",
            ))
        }
    }
}

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code")]
enum AuthError {
    Expired,
    Forbidden,
}

impl Error for AuthError {
    fn into_procedure_error(self) -> ProcedureError {
        ResolverError::from_value(self).into()
    }

    fn http_status(&self) -> u16 {
        match self {
            Self::Expired => 401,
            Self::Forbidden => 403,
        }
    }
}

#[derive(Debug, Serialize, Type)]
#[serde(tag = "code", content = "detail")]
enum AppError {
    EmptyName,
    MidStream { reason: String },
    CursorExpired,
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

// Only canonical decimal strings cross the JSON boundary.
#[derive(Clone, Copy, Deserialize, Serialize, Type)]
#[serde(try_from = "String", into = "String")]
#[specta(type = String)]
struct WideId(u64);

impl TryFrom<String> for WideId {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse::<u64>()
            .ok()
            .filter(|id| id.to_string() == raw)
            .map(Self)
            .ok_or("expected a canonical u64 decimal string")
    }
}

impl From<WideId> for String {
    fn from(id: WideId) -> Self {
        id.0.to_string()
    }
}

#[derive(Tag)]
enum E2eTag {
    Wide,
    User(u32),
    UsersList,
}

fn wide_id() -> rspc::Query<Ctx, WideId, WideId, AppError> {
    Procedure::builder::<AppError>()
        .query(|_, id| async move { Ok(id) })
        .reads([E2eTag::Wide])
}

#[derive(Clone)]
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

fn user() -> rspc::Query<Ctx, u32, User, AppError> {
    Procedure::builder::<AppError>().query_with_deps(|_, id: u32, deps| async move {
        deps.read(E2eTag::User(id));
        Ok(User {
            id,
            name: format!("user-{id}"),
        })
    })
}

fn list() -> rspc::Query<Ctx, u32, Vec<User>, AppError> {
    Procedure::builder::<AppError>()
        .query(|_, _: u32| async { Ok(Vec::new()) })
        .reads([E2eTag::UsersList])
}

#[tokio::main]
async fn main() {
    let sub_drops = Arc::new(AtomicU32::new(0));
    let sub_drops_sub = Arc::clone(&sub_drops);
    let sub_drops_read = Arc::clone(&sub_drops);

    let wide = Router::<Ctx>::new()
        .single_flight(true)
        .register("get", wide_id)
        .procedure(
            "write",
            Procedure::builder::<AppError>()
                .mutation(|_, id: WideId| async move { Ok(id) })
                .writes([E2eTag::Wide]),
        );

    let users = Router::<Ctx>::new()
        .register("get", user)
        .register("list", list)
        .procedure(
            "create",
            Procedure::builder::<AppError>().mutation_with_deps(
                |_, input: CreateInput, deps| async move {
                    deps.write(E2eTag::User(7));
                    deps.write(E2eTag::UsersList);
                    if input.name.is_empty() {
                        return Err(AppError::EmptyName);
                    }
                    Ok(User {
                        id: 7,
                        name: input.name,
                    })
                },
            ),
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
        )
        .procedure(
            "resumable",
            Procedure::builder::<AppError>().subscription_with_last_event_id(
                |_, count: u32, last: LastEventId| async move {
                    let start = match last.parse::<u32>() {
                        Ok(None) => 0,
                        Ok(Some(n)) if n <= 100 => n,
                        _ => return Err(AppError::CursorExpired),
                    };
                    let mut items = Vec::new();
                    for seq in (start + 1)..=count {
                        items.push(Ok(Tracked::new(seq, format!("ev-{seq}"))));
                        if seq == 1 {
                            items.push(Ok(Tracked::untracked("ephemeral".to_owned())));
                        }
                    }
                    Ok(stream::iter(items))
                },
            ),
        );

    let auth_layer = || {
        Layer::<Ctx, String, AuthContext, AuthError>::map(
            |_ctx: Ctx, auth: AuthContext| async move {
                match auth.0.as_str() {
                    "expired" => Err(AuthError::Expired),
                    "forbidden" => Err(AuthError::Forbidden),
                    user => Ok(user.to_string()),
                }
            },
        )
    };

    let tenant_layer = || {
        Layer::<String, (String, Option<String>), Option<TenantContext>, std::convert::Infallible>::map(
            |user: String, tenant: Option<TenantContext>| async move {
                Ok((user, tenant.map(|t| t.0)))
            },
        )
    };

    let ctx_routes = Router::<Ctx>::new()
        .procedure(
            "profile",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .with(tenant_layer())
                .query(|(user, tenant), _: ()| async move {
                    Ok(format!("{user}@{}", tenant.as_deref().unwrap_or("default")))
                }),
        )
        .procedure(
            "update",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .mutation(|user: String, input: CreateInput| async move {
                    if input.name.is_empty() {
                        return Err(AppError::EmptyName);
                    }
                    Ok(format!("{user}:{}", input.name))
                }),
        )
        .procedure(
            "stream",
            Procedure::builder::<AppError>()
                .with(auth_layer())
                .subscription(|user: String, count: u32| async move {
                    Ok(stream::iter(
                        (0..count).map(move |i| Ok::<_, AppError>(format!("{user}-{i}"))),
                    ))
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
        .nest("wide", wide)
        .nest("users", users)
        .nest("events", events)
        .nest("ctx", ctx_routes);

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
