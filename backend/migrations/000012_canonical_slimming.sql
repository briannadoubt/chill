-- Canonical documents are only needed in PostgreSQL until their rows are
-- durably committed to Parquet. After that, the slimmer replaces the jsonb
-- document with an empty object while keeping every key column used by
-- dedupe, retention, data-subject deletion, export checks, and lineage.

ALTER TABLE ingest.canonical_envelopes
  ADD COLUMN slimmed_at timestamptz;

ALTER TABLE ingest.canonical_envelopes
  ADD CONSTRAINT canonical_slimmed_document CHECK (
    slimmed_at IS NULL OR canonical = '{}'::jsonb
  ) NOT VALID;

ALTER TABLE ingest.canonical_envelopes
  VALIDATE CONSTRAINT canonical_slimmed_document;

-- A batch is marked once every canonical row it references has been slimmed.
-- Compaction never selects a marked batch, because it re-reads canonical
-- documents from PostgreSQL.
ALTER TABLE lake.export_batches
  ADD COLUMN canonical_slimmed_at timestamptz;

ALTER TABLE lake.export_batches
  ADD CONSTRAINT lake_canonical_slimmed_state CHECK (
    canonical_slimmed_at IS NULL
    OR status IN ('committed', 'superseded', 'tombstoned')
  ) NOT VALID;

ALTER TABLE lake.export_batches
  VALIDATE CONSTRAINT lake_canonical_slimmed_state;

CREATE INDEX lake_slim_candidate_index
  ON lake.export_batches (
    organization_id, max_server_received_at_unix_nano, batch_id
  )
  WHERE status = 'committed' AND canonical_slimmed_at IS NULL;
