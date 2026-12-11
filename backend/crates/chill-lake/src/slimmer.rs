use std::time::Duration;

use chill_control_plane::Store;
use sqlx::PgPool;
use time::OffsetDateTime;
use tokio::time::MissedTickBehavior;
use tracing::{error, info};

use crate::ProcessorError;

/// Bounded configuration for replacing committed canonical documents.
#[derive(Clone, Debug)]
pub struct SlimmerConfiguration {
    /// How long full canonical documents stay in `PostgreSQL` after the server
    /// received them. Older documents are read from Parquet.
    pub retain_full_documents: Duration,
    /// Maximum committed batches slimmed in one tenant transaction.
    pub batches_per_pass: usize,
    /// Idle polling interval.
    pub poll_interval: Duration,
}

impl SlimmerConfiguration {
    /// Returns production defaults: three days of full documents.
    #[must_use]
    pub const fn production() -> Self {
        Self {
            retain_full_documents: Duration::from_hours(72),
            batches_per_pass: 64,
            poll_interval: Duration::from_mins(10),
        }
    }

    fn validate(&self) -> Result<(), ProcessorError> {
        if self.retain_full_documents < Duration::from_hours(1)
            || !(1..=10_000).contains(&self.batches_per_pass)
            || self.poll_interval.is_zero()
        {
            return Err(ProcessorError::InvalidConfiguration);
        }
        Ok(())
    }
}

/// Rows and batches changed by one slimming pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SlimReport {
    /// Committed batches marked as slimmed.
    pub batches: u64,
    /// Canonical documents replaced with an empty object.
    pub records: u64,
}

/// Replaces canonical `jsonb` documents with `{}` once their rows are committed
/// to Parquet and older than the configured window.
///
/// Key columns stay intact, so dedupe, retention, data-subject deletion,
/// export checks, and lake lineage keep working. Compaction never selects a
/// slimmed batch because it re-reads canonical documents from `PostgreSQL`.
#[derive(Clone)]
pub struct Slimmer {
    pool: PgPool,
    control: Store,
    configuration: SlimmerConfiguration,
}

impl Slimmer {
    /// Creates a bounded slimmer.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid configuration.
    pub fn new(
        pool: PgPool,
        control: Store,
        configuration: SlimmerConfiguration,
    ) -> Result<Self, ProcessorError> {
        configuration.validate()?;
        Ok(Self {
            pool,
            control,
            configuration,
        })
    }

    /// Runs until the task is cancelled.
    pub async fn run(&self) {
        let mut ticker = tokio::time::interval(self.configuration.poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match self.slim_available(OffsetDateTime::now_utc()).await {
                Ok(report) if report.batches > 0 => {
                    info!(
                        batches = report.batches,
                        records = report.records,
                        "canonical slimming pass completed"
                    );
                }
                Ok(_) => {}
                Err(cause) => error!(%cause, "canonical slimming pass failed"),
            }
        }
    }

    /// Slims every active tenant until no eligible batch remains.
    ///
    /// # Errors
    ///
    /// Returns tenant or database failures.
    pub async fn slim_available(&self, now: OffsetDateTime) -> Result<SlimReport, ProcessorError> {
        let organizations = sqlx::query_scalar::<_, String>(
            "SELECT organization_id::text FROM control.list_active_organization_ids() AS organization_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut total = SlimReport::default();
        for organization in organizations {
            loop {
                let report = self.slim_organization(&organization, now).await?;
                total.batches += report.batches;
                total.records += report.records;
                if report.batches == 0 {
                    break;
                }
            }
        }
        Ok(total)
    }

    /// Slims at most one bounded set of committed batches for a tenant.
    ///
    /// # Errors
    ///
    /// Returns tenant, database, or numeric failures.
    pub async fn slim_organization(
        &self,
        organization: &str,
        now: OffsetDateTime,
    ) -> Result<SlimReport, ProcessorError> {
        let cutoff = cutoff_unix_nano(now, self.configuration.retain_full_documents)?;
        let limit = i64::try_from(self.configuration.batches_per_pass)
            .map_err(|_| ProcessorError::InvalidNumeric)?;
        let mut transaction = self.control.begin_tenant(organization).await?;
        // Lock candidates first. A compaction claim locks its source batches
        // until it commits, so once this statement holds a lock, any
        // compaction that used the batch is already visible to the next
        // statement's snapshot.
        let locked = sqlx::query_scalar::<_, String>(
            r"SELECT batch.batch_id FROM lake.export_batches AS batch
              WHERE batch.organization_id=$1::uuid AND batch.status='committed'
                AND batch.canonical_slimmed_at IS NULL
                AND batch.max_server_received_at_unix_nano < $2::numeric
              ORDER BY batch.max_server_received_at_unix_nano,batch.batch_id
              FOR UPDATE OF batch SKIP LOCKED LIMIT $3",
        )
        .bind(organization)
        .bind(cutoff.to_string())
        .bind(limit)
        .fetch_all(&mut *transaction)
        .await?;
        if locked.is_empty() {
            transaction.commit().await?;
            return Ok(SlimReport::default());
        }
        // A pending or leased compaction will still load these rows from
        // PostgreSQL, so leave its sources alone until it commits.
        let eligible = sqlx::query_scalar::<_, String>(
            r"SELECT batch.batch_id FROM lake.export_batches AS batch
              WHERE batch.batch_id=ANY($1) AND batch.status='committed'
                AND batch.canonical_slimmed_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM lake.compaction_sources AS source
                  JOIN lake.export_batches AS compaction
                    ON compaction.batch_id=source.compaction_batch_id
                  WHERE source.source_batch_id=batch.batch_id
                    AND compaction.status IN ('pending','leased'))
              ORDER BY batch.batch_id",
        )
        .bind(&locked)
        .fetch_all(&mut *transaction)
        .await?;
        if eligible.is_empty() {
            transaction.commit().await?;
            return Ok(SlimReport::default());
        }
        let records = sqlx::query(
            r"UPDATE ingest.canonical_envelopes AS envelope
              SET canonical='{}'::jsonb,slimmed_at=clock_timestamp()
              FROM lake.batch_records AS member
              WHERE member.batch_id=ANY($1)
                AND envelope.id=member.canonical_envelope_id
                AND envelope.organization_id=member.organization_id
                AND envelope.slimmed_at IS NULL",
        )
        .bind(&eligible)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        let batches = sqlx::query(
            r"UPDATE lake.export_batches SET canonical_slimmed_at=clock_timestamp()
              WHERE batch_id=ANY($1) AND status='committed' AND canonical_slimmed_at IS NULL",
        )
        .bind(&eligible)
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        transaction.commit().await?;
        Ok(SlimReport { batches, records })
    }
}

fn cutoff_unix_nano(now: OffsetDateTime, retain: Duration) -> Result<u64, ProcessorError> {
    let retain = time::Duration::try_from(retain).map_err(|_| ProcessorError::InvalidNumeric)?;
    let cutoff = now
        .checked_sub(retain)
        .ok_or(ProcessorError::InvalidNumeric)?
        .unix_timestamp_nanos();
    u64::try_from(cutoff).map_err(|_| ProcessorError::InvalidNumeric)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_configuration_keeps_three_days() {
        let configuration = SlimmerConfiguration::production();
        assert!(configuration.validate().is_ok());
        assert_eq!(
            configuration.retain_full_documents,
            Duration::from_hours(72)
        );
    }

    #[test]
    fn rejects_unsafe_configuration() {
        let mut configuration = SlimmerConfiguration::production();
        configuration.retain_full_documents = Duration::from_mins(5);
        assert!(configuration.validate().is_err());
        let mut configuration = SlimmerConfiguration::production();
        configuration.batches_per_pass = 0;
        assert!(configuration.validate().is_err());
    }

    #[test]
    fn cutoff_subtracts_the_retention_window() {
        let now =
            OffsetDateTime::from_unix_timestamp(10 * 86_400).unwrap_or(OffsetDateTime::UNIX_EPOCH);
        let cutoff = cutoff_unix_nano(now, Duration::from_hours(72));
        assert_eq!(cutoff.ok(), Some(7 * 86_400 * 1_000_000_000));
        assert!(cutoff_unix_nano(OffsetDateTime::UNIX_EPOCH, Duration::from_hours(72)).is_err());
    }
}
