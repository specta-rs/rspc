//! Loopback-only backend for examples/nextjs. These are demo selectors, not session credentials.
use axum::http::{header::COOKIE, request::Parts};
use rspc::{Procedure, Router};
use tokio::sync::watch;

type Account = (&'static str, watch::Sender<u32>);
type Context = Option<Account>;

#[tokio::main]
async fn main() {
    let (procedures, types) = Router::<Context>::new()
        .procedure(
            "counter",
            Procedure::builder::<String>().query(|ctx: Context, ()| async move {
                let (name, count) = ctx.ok_or("Choose a demo account")?;
                let value = *count.borrow();
                Ok((name.to_owned(), value))
            }),
        )
        .procedure(
            "increment",
            Procedure::builder::<String>().mutation(|ctx: Context, ()| async move {
                let (_, count) = ctx.ok_or("Choose a demo account")?;
                count.send_modify(|n| *n += 1);
                Ok(())
            }),
        )
        .procedure(
            "changes",
            Procedure::builder::<String>().subscription(|ctx: Context, ()| async move {
                let (_, count) = ctx.ok_or("Choose a demo account")?;
                let mut rx = count.subscribe();
                rx.mark_changed();
                Ok(futures::stream::unfold(rx, |mut rx| async move {
                    rx.changed().await.ok()?;
                    let value = *rx.borrow_and_update();
                    Some((Ok::<_, String>(value), rx))
                }))
            }),
        )
        .build()
        .unwrap();
    rspc::Typescript::default()
        .export_to(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../nextjs/src/rspc/bindings.ts"
            ),
            &types,
        )
        .unwrap();
    let blue = watch::Sender::new(0);
    let green = watch::Sender::new(0);
    let app = rspc_axum::endpoint("/rspc", procedures, move |parts: Parts| {
        parts
            .headers
            .get(COOKIE)?
            .to_str()
            .ok()?
            .split(';')
            .find_map(|cookie| match cookie.trim() {
                "demo=blue" => Some(("blue", blue.clone())),
                "demo=green" => Some(("green", green.clone())),
                _ => None,
            })
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:4011")
        .await
        .unwrap();
    axum::serve(listener, app).await.unwrap();
}
