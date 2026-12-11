# Changelog

Chill uses coordinated repository versions from `VERSION`. The project is
pre-1.0; release notes call out contract and compatibility changes explicitly.

## Unreleased

### Added

- A source-only Unity 2022.3+ package with consent-gated scene, action, event,
  impression, and activity semantics plus bounded at-least-once OTLP delivery.
- A source-only Unreal Engine 5.4+ plugin with consent-gated sessions, pages,
  actions, events, impressions, and activities, a crash-safe durable queue, and
  bounded OTLP/HTTP delivery through a game instance subsystem.
- A standalone portable Rust SDK with Linux support, durable OTLP/HTTP export,
  semantic events/actions/activities, async trace context, trusted propagation,
  lifecycle and privacy-safe panic reporting.
- An ESM JavaScript runtime for pinned Node, Deno, and Bun releases.
- Payload-blind Electron and Tauri 2 adapters for host/renderer trace
  correlation and stable lifecycle facts.
- Portable V2 conformance, release-budget contracts, support matrix,
  integration guides, reproducible source artifacts, and live-ingestion smoke
  coverage.
- A canonical slimmer in `chilld` that replaces PostgreSQL canonical documents
  with `{}` once their rows are committed to Parquet and older than 72 hours,
  keeping key columns for dedupe, retention, deletion, and export checks.

### Compatibility

- Migration `000012_canonical_slimming` adds `slimmed_at` to canonical rows and
  `canonical_slimmed_at` to lake batches. Compaction skips slimmed batches; set
  `CHILL_CANONICAL_SLIM_ENABLED=false` to keep full documents.

- Canonical behavior V1 and its `conformance/v1` digest remain unchanged.
- Portable extensions use `conformance/v2` while host records retain
  `source.platform=server` and webviews retain `source.platform=web`.
