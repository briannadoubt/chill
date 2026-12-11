//! `PostgreSQL` coverage for slimming canonical documents after Parquet commit.

use std::{env, time::Duration};

use anyhow::{Context as _, Result};
use chill_control_plane::{BootstrapRequest, CredentialIssuer, Store};
use chill_ingest::{Candidate, Limits, PayloadFormat, Service, SignalKind};
use chill_lake::{
    Processor, ProcessorConfiguration, SlimReport, Slimmer, SlimmerConfiguration, decode_parquet,
};
use chill_normalize::{
    Decoder, Processor as Normalizer, ProcessorConfiguration as NormalizeConfiguration,
    TimingPolicy,
};
use chill_objects::ImmutableStore;
use opentelemetry_proto::tonic::{
    collector::logs::v1::ExportLogsServiceRequest,
    common::v1::InstrumentationScope,
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
};
use prost::Message as _;
use sqlx::{Executor as _, postgres::PgPoolOptions};
use time::OffsetDateTime;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires CHILL_TEST_DATABASE_URL and PostgreSQL"]
#[allow(
    clippy::too_many_lines,
    reason = "one fixture verifies slimming, compaction exclusion, and the publish guard together"
)]
async fn committed_canonical_documents_are_slimmed_and_never_recompacted() -> Result<()> {
    let database_url =
        env::var("CHILL_TEST_DATABASE_URL").context("CHILL_TEST_DATABASE_URL is required")?;
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await?;
    chill_migrations::migrate(&admin).await?;
    let issuer = CredentialIssuer::new(&[0x5d; 32])?;
    let suffix = Uuid::new_v4().simple().to_string();
    let mut bootstrap_request = BootstrapRequest::local_default(
        &format!("slim-{suffix}@example.invalid"),
        serde_json::json!({"type":"object"}),
    );
    bootstrap_request.idempotency_key = format!("rust-slim-bootstrap-{suffix}");
    bootstrap_request.organization.slug = format!("rust-slim-{}", &suffix[..12]);
    bootstrap_request.project.slug = format!("project-{}", &suffix[12..24]);
    let bootstrap = Store::new(admin.clone(), issuer.clone())
        .bootstrap(bootstrap_request)
        .await?;
    let organization_id = bootstrap.organization_id.clone();
    let sdk_key = bootstrap.sdk_key.context("bootstrap SDK key missing")?;
    let runtime = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection.execute("SET ROLE chill_app").await?;
                Ok(())
            })
        })
        .connect(&database_url)
        .await?;
    let control = Store::new(runtime.clone(), issuer);
    Service::new(control.clone(), Limits::default())?
        .accept(Candidate {
            kind: SignalKind::Logs,
            format: PayloadFormat::Protobuf,
            payload: generic_logs(4).encode_to_vec(),
            credential: sdk_key,
            idempotency_key: "rust-slim-request".to_owned(),
            replay: None,
        })
        .await?;
    Normalizer::new(
        runtime.clone(),
        control.clone(),
        Decoder::new(TimingPolicy::default()),
        NormalizeConfiguration::production("rust-slim-normalizer"),
    )?
    .process_organization(&organization_id)
    .await?;

    let root = env::temp_dir().join(format!("chill-slim-{}", Uuid::new_v4()));
    let objects = ImmutableStore::filesystem(&root)?;
    let mut configuration = ProcessorConfiguration::production("rust-slim-publisher");
    configuration.batch_size = 1;
    configuration.compaction_minimum = 2;
    configuration.compaction_maximum = 4;
    configuration.maximum_compacted_rows = 8;
    let processor = Processor::new(
        runtime.clone(),
        control.clone(),
        objects.clone(),
        configuration,
    )?;
    for _ in 0..4 {
        assert_eq!(processor.process_organization(&organization_id).await?, 1);
    }

    // Age two of the four committed micro-batches past the window. Only their
    // rows may be slimmed.
    let now = OffsetDateTime::now_utc();
    let old = u64::try_from((now - time::Duration::days(4)).unix_timestamp_nanos())?;
    let aged = sqlx::query_scalar::<_, String>(
        r"UPDATE lake.export_batches SET min_server_received_at_unix_nano=$2::numeric,
            max_server_received_at_unix_nano=$2::numeric
          WHERE batch_id IN (SELECT batch_id FROM lake.export_batches
            WHERE organization_id=$1::uuid AND batch_kind='micro' AND status='committed'
            ORDER BY batch_id LIMIT 2)
          RETURNING batch_id",
    )
    .bind(&organization_id)
    .bind(old.to_string())
    .fetch_all(&admin)
    .await?;
    assert_eq!(aged.len(), 2);

    let mut slim_configuration = SlimmerConfiguration::production();
    slim_configuration.retain_full_documents = Duration::from_hours(72);
    let worker = Slimmer::new(runtime.clone(), control.clone(), slim_configuration)?;
    assert_eq!(
        worker.slim_organization(&organization_id, now).await?,
        SlimReport {
            batches: 2,
            records: 2
        }
    );
    assert_eq!(
        worker.slim_organization(&organization_id, now).await?,
        SlimReport::default()
    );
    let (slimmed, full, slimmed_batches) = sqlx::query_as::<_, (i64, i64, i64)>(
        r"SELECT
            (SELECT count(*) FROM ingest.canonical_envelopes WHERE organization_id=$1::uuid
              AND slimmed_at IS NOT NULL AND canonical='{}'::jsonb),
            (SELECT count(*) FROM ingest.canonical_envelopes WHERE organization_id=$1::uuid
              AND slimmed_at IS NULL AND canonical<>'{}'::jsonb),
            (SELECT count(*) FROM lake.export_batches WHERE organization_id=$1::uuid
              AND canonical_slimmed_at IS NOT NULL AND batch_id=ANY($2))",
    )
    .bind(&organization_id)
    .bind(&aged)
    .fetch_one(&admin)
    .await?;
    assert_eq!((slimmed, full, slimmed_batches), (2, 2, 2));
    // Key columns used by dedupe, retention, and deletion stay in place.
    let keyed = sqlx::query_scalar::<_, i64>(
        r"SELECT count(*) FROM ingest.canonical_envelopes WHERE organization_id=$1::uuid
          AND slimmed_at IS NOT NULL AND record_id IS NOT NULL AND octet_length(record_sha256)=32",
    )
    .bind(&organization_id)
    .fetch_one(&admin)
    .await?;
    assert_eq!(keyed, 2);

    // Compaction only merges the two unslimmed batches, and its Parquet keeps
    // full canonical documents.
    assert_eq!(processor.process_organization(&organization_id).await?, 1);
    let (object_key, row_count) = sqlx::query_as::<_, (String, i32)>(
        r"SELECT object_key,row_count FROM lake.export_batches
          WHERE organization_id=$1::uuid AND batch_kind='compaction' AND status='committed'",
    )
    .bind(&organization_id)
    .fetch_one(&admin)
    .await?;
    assert_eq!(row_count, 2);
    let rows = decode_parquet(objects.get(&object_key).await?)?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.canonical_json != "{}"));
    let still_committed = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM lake.export_batches WHERE batch_id=ANY($1) AND status='committed'",
    )
    .bind(&aged)
    .fetch_one(&admin)
    .await?;
    assert_eq!(still_committed, 2);
    assert_eq!(processor.process_organization(&organization_id).await?, 0);

    // Defense in depth: a batch that would re-encode slimmed rows is
    // dead-lettered instead of publishing empty documents.
    sqlx::query(
        r"UPDATE lake.export_batches SET status='pending',available_at=clock_timestamp(),
          lease_owner=NULL,lease_expires_at=NULL,object_key=NULL,manifest_key=NULL,
          object_sha256=NULL,manifest_sha256=NULL,byte_count=NULL,published_at=NULL,
          canonical_slimmed_at=NULL WHERE batch_id=$1",
    )
    .bind(&aged[0])
    .execute(&admin)
    .await?;
    assert_eq!(processor.process_organization(&organization_id).await?, 1);
    let (status, code) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT status,last_error_code FROM lake.export_batches WHERE batch_id=$1",
    )
    .bind(&aged[0])
    .fetch_one(&admin)
    .await?;
    assert_eq!(status, "dead_letter");
    assert_eq!(code.as_deref(), Some("lake.source_slimmed"));

    for statement in [
        "DELETE FROM lake.batch_records WHERE organization_id=$1::uuid",
        "DELETE FROM lake.source_claims WHERE organization_id=$1::uuid",
        "DELETE FROM lake.compaction_sources WHERE organization_id=$1::uuid",
        "DELETE FROM lake.export_batches WHERE organization_id=$1::uuid",
        "DELETE FROM ingest.canonical_envelopes WHERE organization_id=$1::uuid",
        "DELETE FROM ingest.inbox WHERE organization_id=$1::uuid",
    ] {
        sqlx::query(statement)
            .bind(&organization_id)
            .execute(&admin)
            .await?;
    }
    let _ = std::fs::remove_dir_all(root);
    Ok(())
}

fn generic_logs(count: usize) -> ExportLogsServiceRequest {
    let now = u64::try_from(OffsetDateTime::now_utc().unix_timestamp_nanos()).unwrap_or_default();
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "example.instrumentation".to_owned(),
                    ..Default::default()
                }),
                log_records: (0..count)
                    .map(|index| LogRecord {
                        time_unix_nano: now,
                        event_name: format!("slim.event.{index}"),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
