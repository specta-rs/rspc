use std::time::Duration;

use rspc::freshness::conformance::{
    ConformanceConfig, TransactionalFixture, verify_changelog, verify_transactional_changelog,
};

use super::*;

// TransactionalFixture needs an owned Tx. A tokio_postgres::Transaction borrows
// its Client, so keep an exclusive connection with explicit BEGIN here.
impl TransactionalFixture for PgChangeLog {
    type Log = Self;
    type Tx = (Client, Vec<ChangeEvent>);

    fn changelog(&self) -> &Self::Log {
        self
    }

    async fn begin(&self) -> Result<Self::Tx, ChangeLogError> {
        let client = self.client().await?;
        client.batch_execute("BEGIN").await.map_err(db)?;
        Ok((client, Vec::new()))
    }

    async fn record_in_tx(
        &self,
        (client, staged): &mut Self::Tx,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        if tags.is_empty() && evict.is_empty() {
            return Ok(None);
        }
        let change = PreparedChange {
            scope: scope.to_owned(),
            tags,
            evict,
        };
        let event = append(client, &change).await?;
        staged.push(event.clone());
        Ok(Some(event))
    }

    async fn commit(&self, (client, staged): Self::Tx) -> Result<(), ChangeLogError> {
        client.batch_execute("COMMIT").await.map_err(db)?;
        for event in staged {
            self.on_committed(&event);
        }
        Ok(())
    }

    async fn rollback(&self, (client, _): Self::Tx) -> Result<(), ChangeLogError> {
        client.batch_execute("ROLLBACK").await.map_err(db)
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn postgres_conformance() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL to run PostgreSQL tests");
    let log = PgChangeLog::connect(&url).await?;
    let config = ConformanceConfig::new()
        .scope_prefix("rspc:postgres")
        .subscribe_timeout(Duration::from_secs(5));
    verify_changelog(&log, config.clone()).await?;
    verify_transactional_changelog(&log, config).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL; set DATABASE_URL and run with -- --ignored"]
async fn reconnect_recovers_a_missed_change() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL").expect("set DATABASE_URL to run PostgreSQL tests");
    let log = PgChangeLog::connect(&url).await?;
    let client = log.client().await?;
    let scope: String = client
        .query_one("SELECT gen_random_uuid()::text", &[])
        .await?
        .try_get(0)?;

    // PostgreSQL closes this test listener on idle. No other session is affected.
    let mut config = log.config.clone();
    config.options("-c idle_session_timeout=500ms");
    let initial = log.head(&scope).await?;
    let listener = live::Live::start(config).await?;
    let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
    let _guard = listener.subscribe(
        &scope,
        std::sync::Arc::new(move |event| send.send(event).is_ok()),
    );
    listener.seed(
        &scope,
        &Revision::parse(&initial).ok_or("bad initial head")?,
    );

    // Persist a successor without either wakeup. Only reconnect reconciliation
    // can find it before the 30-second periodic sweep.
    client
        .execute(
            "WITH bumped AS (
                 UPDATE rspc_change_scopes SET seq = seq + 1 WHERE scope = $1
                 RETURNING scope, epoch, seq
             )
             INSERT INTO rspc_change_events (scope, epoch, seq, tags, evict)
             SELECT scope, epoch, seq, ARRAY['Missed'], ARRAY['Private'] FROM bumped",
            &[&scope],
        )
        .await?;
    let event = tokio::time::timeout(Duration::from_secs(5), received.recv())
        .await?
        .ok_or("listener ended")?;
    if event.from.as_deref() != Some(&initial)
        || event.tags != ["Missed"]
        || event.evict != ["Private"]
    {
        return Err(format!("wrong catch-up event: {event:?}").into());
    }
    Ok(())
}
