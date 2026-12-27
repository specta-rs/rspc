//! Application-owned PostgreSQL change log for rspc.

use rspc::freshness::{
    ChangeEvent, ChangeListener, ChangeLog, ChangeLogError, MAX_REVISION_SEQ, PreparedChange,
    ReplayResult, Revision, SubscriptionGuard,
};
use tokio_postgres::{Client, Config, GenericClient, NoTls, Row, Transaction};

pub mod demo;
mod live;

#[cfg(test)]
mod conformance;

const REPLAY_CAP: u64 = 256;
const INIT: &str = "INSERT INTO rspc_change_scopes (scope) VALUES ($1) ON CONFLICT DO NOTHING";
const HEAD: &str = "SELECT epoch, seq FROM rspc_change_scopes WHERE scope = $1";

pub struct PgChangeLog {
    config: Config,
    live: live::Live,
}

fn db(error: tokio_postgres::Error) -> ChangeLogError {
    ChangeLogError::new(
        error
            .as_db_error()
            .map_or_else(|| error.to_string(), |e| e.to_string()),
    )
}

// A short-lived client per operation keeps this example pool-independent. Dropping
// the last client closes the connection and lets the driver task exit.
async fn connect(config: &Config) -> Result<Client, ChangeLogError> {
    let (client, connection) = config.connect(NoTls).await.map_err(db)?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("PostgreSQL connection failed: {error}");
        }
    });
    Ok(client)
}

impl PgChangeLog {
    /// Install the schema and wait for LISTEN to be active before accepting requests.
    pub async fn connect(url: &str) -> Result<Self, ChangeLogError> {
        let config = url.parse::<Config>().map_err(db)?;
        connect(&config)
            .await?
            .batch_execute(include_str!("schema.sql"))
            .await
            .map_err(db)?;
        let live = live::Live::start(config.clone()).await?;
        Ok(Self { config, live })
    }

    pub async fn client(&self) -> Result<Client, ChangeLogError> {
        connect(&self.config).await
    }

    /// Stop this host's LISTEN and replay tasks, including any reconnect timer.
    /// Dropping the log also stops them.
    pub fn shutdown(&self) {
        self.live.shutdown();
    }

    /// Call after all domain SQL, immediately before committing this transaction.
    pub async fn record_in_tx(
        &self,
        tx: &Transaction<'_>,
        change: &PreparedChange,
    ) -> Result<ChangeEvent, ChangeLogError> {
        append(tx, change).await
    }

    /// Keep the newest `keep` rows of the current epoch for this scope.
    pub async fn prune_keeping_latest_per_scope(
        &self,
        scope: &str,
        keep: u32,
    ) -> Result<u64, ChangeLogError> {
        self.client()
            .await?
            .execute(
                "DELETE FROM rspc_change_events AS e USING rspc_change_scopes AS s
                 WHERE s.scope = $1 AND e.scope = s.scope
                   AND (e.epoch <> s.epoch OR e.seq <= s.seq - $2)",
                &[&scope, &i64::from(keep)],
            )
            .await
            .map_err(db)
    }

    async fn watermark(&self, client: &Client, scope: &str) -> Result<Revision, ChangeLogError> {
        let head = read_head(client, scope).await?;
        // change_feed subscribes before reading its initial watermark. Remember
        // it so a lost first notification can be recovered on reconnect.
        self.live.seed(scope, &head);
        Ok(head)
    }
}

fn sequence(row: &Row) -> Result<u64, ChangeLogError> {
    let seq: i64 = row.try_get("seq").map_err(db)?;
    u64::try_from(seq).map_err(|_| ChangeLogError::new("negative change sequence"))
}

async fn read_head(client: &Client, scope: &str) -> Result<Revision, ChangeLogError> {
    let row = match client.query_opt(HEAD, &[&scope]).await.map_err(db)? {
        Some(row) => row,
        None => {
            client.execute(INIT, &[&scope]).await.map_err(db)?;
            // A separate READ COMMITTED statement sees a concurrent insert winner.
            client.query_one(HEAD, &[&scope]).await.map_err(db)?
        }
    };
    Ok(Revision {
        epoch: row.try_get("epoch").map_err(db)?,
        seq: sequence(&row)?,
    })
}

fn next_revision(epoch: String, seq: u64, fresh_epoch: String) -> Revision {
    if seq >= MAX_REVISION_SEQ {
        Revision {
            epoch: fresh_epoch,
            seq: 1,
        }
    } else {
        Revision {
            epoch,
            seq: seq + 1,
        }
    }
}

// Both the public Transaction API and the conformance fixture's owned BEGIN
// connection run exactly these statements on one transaction.
async fn append(
    tx: &impl GenericClient,
    change: &PreparedChange,
) -> Result<ChangeEvent, ChangeLogError> {
    let scope = &change.scope;
    tx.execute(INIT, &[scope]).await.map_err(db)?;
    let row = tx
        .query_one(
            "SELECT epoch, seq, gen_random_uuid()::text AS fresh_epoch
             FROM rspc_change_scopes WHERE scope = $1 FOR UPDATE",
            &[scope],
        )
        .await
        .map_err(db)?;
    let next = next_revision(
        row.try_get("epoch").map_err(db)?,
        sequence(&row)?,
        row.try_get("fresh_epoch").map_err(db)?,
    );
    tx.query_one(
        "WITH bumped AS (
             UPDATE rspc_change_scopes SET epoch = $2, seq = $3, updated_at = clock_timestamp()
             WHERE scope = $1 RETURNING scope, epoch, seq
         ), inserted AS (
             INSERT INTO rspc_change_events (scope, epoch, seq, tags, evict)
             SELECT scope, epoch, seq, $4, $5 FROM bumped
             RETURNING scope, epoch, seq
         )
         SELECT pg_notify('rspc_changes', row_to_json(inserted)::text) FROM inserted",
        &[
            scope,
            &next.epoch,
            &(next.seq as i64),
            &change.tags,
            &change.evict,
        ],
    )
    .await
    .map_err(db)?;
    Ok(change.clone().into_event(next.epoch, next.seq))
}

fn replay_start(head: &Revision, after: &str) -> Option<u64> {
    let after = Revision::parse(after)?;
    (after.epoch == head.epoch && head.seq.checked_sub(after.seq)? <= REPLAY_CAP)
        .then_some(after.seq)
}

fn contiguous(head: &Revision, after: u64, rows: Vec<(u64, PreparedChange)>) -> ReplayResult {
    if rows.len() as u64 != head.seq - after
        || rows
            .iter()
            .enumerate()
            .any(|(i, (seq, _))| *seq != after + i as u64 + 1)
    {
        return ReplayResult::Resync {
            rev: head.to_string(),
        };
    }
    ReplayResult::Events(
        rows.into_iter()
            .map(|(seq, change)| change.into_event(&head.epoch, seq))
            .collect(),
    )
}

async fn replay(
    client: &Client,
    scope: &str,
    head: &Revision,
    after: &str,
) -> Result<ReplayResult, ChangeLogError> {
    let Some(start) = replay_start(head, after) else {
        return Ok(ReplayResult::Resync {
            rev: head.to_string(),
        });
    };
    if start == head.seq {
        return Ok(ReplayResult::Events(Vec::new()));
    }
    // Fence the second read at the sampled head. The PK and REPLAY_CAP bound
    // this range even as new writers commit. Concurrent pruning forces resync.
    let rows = client
        .query(
            "SELECT seq, tags, evict FROM rspc_change_events
             WHERE scope = $1 AND epoch = $2 AND seq > $3 AND seq <= $4 ORDER BY seq",
            &[&scope, &head.epoch, &(start as i64), &(head.seq as i64)],
        )
        .await
        .map_err(db)?;
    let rows = rows
        .into_iter()
        .map(|row| {
            Ok((
                sequence(&row)?,
                PreparedChange {
                    scope: scope.to_owned(),
                    tags: row.try_get("tags").map_err(db)?,
                    evict: row.try_get("evict").map_err(db)?,
                },
            ))
        })
        .collect::<Result<_, ChangeLogError>>()?;
    Ok(contiguous(head, start, rows))
}

impl ChangeLog for PgChangeLog {
    fn transactional(&self) -> bool {
        true
    }

    async fn head(&self, scope: &str) -> Result<String, ChangeLogError> {
        Ok(self
            .watermark(&self.client().await?, scope)
            .await?
            .to_string())
    }

    async fn record(
        &self,
        scope: &str,
        tags: Vec<String>,
        evict: Vec<String>,
    ) -> Result<Option<ChangeEvent>, ChangeLogError> {
        if tags.is_empty() && evict.is_empty() {
            return Ok(None);
        }
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(db)?;
        let change = PreparedChange {
            scope: scope.to_owned(),
            tags,
            evict,
        };
        let event = self.record_in_tx(&tx, &change).await?;
        tx.commit().await.map_err(db)?;
        self.on_committed(&event);
        Ok(Some(event))
    }

    async fn since(&self, scope: &str, after_rev: &str) -> Result<ReplayResult, ChangeLogError> {
        let client = self.client().await?;
        let head = self.watermark(&client, scope).await?;
        replay(&client, scope, &head, after_rev).await
    }

    fn subscribe(&self, scope: &str, listener: ChangeListener) -> SubscriptionGuard {
        self.live.subscribe(scope, listener)
    }

    fn on_committed(&self, event: &ChangeEvent) {
        self.live.on_committed(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(seq: u64) -> Revision {
        Revision {
            epoch: "e".into(),
            seq,
        }
    }

    #[test]
    fn rolls_over_only_after_the_last_js_safe_revision() {
        assert_eq!(
            next_revision("e".into(), MAX_REVISION_SEQ - 1, "new".into()),
            rev(MAX_REVISION_SEQ)
        );
        assert_eq!(
            next_revision("e".into(), MAX_REVISION_SEQ, "new".into()).to_string(),
            "new:1"
        );
    }

    #[test]
    fn cursor_must_be_valid_in_epoch_and_within_the_inclusive_cap() {
        let head = rev(REPLAY_CAP + 1);
        for cursor in ["broken", "other:1", "e:0", &rev(head.seq + 1).to_string()] {
            assert_eq!(replay_start(&head, cursor), None, "{cursor}");
        }
        assert_eq!(replay_start(&head, "e:1"), Some(1));
        assert_eq!(replay_start(&head, &head.to_string()), Some(head.seq));
    }

    #[test]
    fn replay_requires_every_successor_through_the_sampled_head() {
        let change = PreparedChange {
            scope: "s".into(),
            tags: vec!["Todo".into()],
            evict: vec!["Private".into()],
        };
        let check = |seqs: &[u64]| {
            contiguous(
                &rev(4),
                1,
                seqs.iter().map(|seq| (*seq, change.clone())).collect(),
            )
        };
        for seqs in [&[][..], &[3, 4], &[2, 4], &[2, 3], &[2, 2, 4], &[2, 4, 5]] {
            assert_eq!(check(seqs), ReplayResult::Resync { rev: "e:4".into() });
        }
        assert_eq!(
            check(&[2, 3, 4]),
            ReplayResult::Events(
                (2..=4)
                    .map(|seq| change.clone().into_event("e", seq))
                    .collect()
            )
        );
        assert_eq!(contiguous(&rev(4), 4, vec![]), ReplayResult::Events(vec![]));
    }
}
