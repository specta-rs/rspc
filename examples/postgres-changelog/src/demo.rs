//! A single server-selected scope. In a multi-tenant app derive it from
//! authenticated context, and apply the same partition to the domain SQL.

use std::{convert::Infallible, sync::Arc};

use rspc::{Deps, Fault, Freshness, FreshnessScope, Router, freshness::change_feed, internal};
use rspc_axum::Endpoint;

use crate::{ChangeLogError, PgChangeLog, db};

#[derive(Clone)]
struct Context {
    log: Arc<PgChangeLog>,
    scope: FreshnessScope,
}

#[derive(rspc::Tag)]
enum TodoTag {
    Todos,
    Shared(String),
}

pub async fn app(
    log: Arc<PgChangeLog>,
    scope: FreshnessScope,
) -> Result<axum::Router, ChangeLogError> {
    log.client()
        .await?
        .batch_execute(
            "BEGIN;
             SELECT pg_advisory_xact_lock(hashtextextended('rspc_demo_todos', 0));
             CREATE TABLE IF NOT EXISTS rspc_demo_todos (
                 scope text NOT NULL, title text NOT NULL, shared boolean NOT NULL,
                 PRIMARY KEY (scope, title)
             );
             COMMIT;",
        )
        .await
        .map_err(db)?;
    let ctx = Context {
        log: log.clone(),
        scope,
    };
    let (procedures, _) = Router::<Context>::new()
        .freshness(Freshness::with_changelog(log))
        .freshness_scope(|ctx| Some(ctx.scope.clone()))
        .query("todos.list", list)
        .mutation("todos.share", share)
        .mutation("todos.revoke", revoke)
        .procedure("changes", change_feed())
        .build()
        .map_err(|errors| ChangeLogError::new(format!("router build failed: {errors:?}")))?;
    Ok(Endpoint::new(procedures, move |()| ctx.clone()).mount("/rspc"))
}

async fn list(ctx: Context, deps: Deps) -> Result<Vec<String>, Fault<Infallible>> {
    deps.read(TodoTag::Todos);
    let rows = ctx
        .log
        .client()
        .await
        .map_err(internal)?
        .query(
            "SELECT title FROM rspc_demo_todos WHERE scope = $1 AND shared ORDER BY title",
            &[&ctx.scope.as_str()],
        )
        .await
        .map_err(internal)?;
    let mut titles = Vec::new();
    for row in rows {
        let title: String = row.try_get("title").map_err(internal)?;
        deps.read(TodoTag::Shared(title.clone()));
        titles.push(title);
    }
    Ok(titles)
}

async fn share(ctx: Context, title: String, deps: Deps) -> Result<(), Fault<Infallible>> {
    set_shared(ctx, title, true, deps).await
}

async fn revoke(ctx: Context, title: String, deps: Deps) -> Result<(), Fault<Infallible>> {
    deps.evict(TodoTag::Shared(title.clone()));
    set_shared(ctx, title, false, deps).await
}

async fn set_shared(
    ctx: Context,
    title: String,
    shared: bool,
    deps: Deps,
) -> Result<(), Fault<Infallible>> {
    let mut client = ctx.log.client().await.map_err(internal)?;
    let tx = client.transaction().await.map_err(internal)?;
    tx.execute(
        "INSERT INTO rspc_demo_todos (scope, title, shared) VALUES ($1, $2, $3)
         ON CONFLICT (scope, title) DO UPDATE SET shared = EXCLUDED.shared",
        &[&ctx.scope.as_str(), &title, &shared],
    )
    .await
    .map_err(internal)?;

    deps.write(TodoTag::Todos);
    let change = deps.pending_change().ok_or_else(|| {
        internal(ChangeLogError::new(
            "expected a scoped transactional change",
        ))
    })?;
    let event = ctx.log.record_in_tx(&tx, &change).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    deps.mark_committed(event);
    Ok(())
}
