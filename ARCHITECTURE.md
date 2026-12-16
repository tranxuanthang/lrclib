# Architecture

## Overview

Rust workspace for the LRCLIB API server.

- Root crate: thin CLI wrapper in `src/main.rs`.
- Persistence/domain: `core/` crate (`lrclib-core`).
- HTTP runtime: `server/` crate (`lrclib-server`).
- Storage: SQLite via `rusqlite` + `r2d2`.
- HTTP: Axum.
- Allocator: mimalloc in the root binary, with the C `malloc` override for bundled SQLite.

Most behavior lives in `lrclib-core` and `lrclib-server`.

This is the public self-hosted product. The workspace intentionally does not include the hosted-only queue, gateway, rate-limit, or wiretap-client crates.

## Workspace Layout

- `src/main.rs`: CLI dispatch for `serve` and one-shot maintenance commands.
- `src/backfill_lock.rs`: shared exclusive process lock keyed by database identity, used by the maintenance backfills.
- `src/backfill_lyricsfiles.rs`: resumable Lyricsfile backfill orchestration, throttling, and dry-run reporting.
- `src/backfill_track_normalization.rs`: recomputes empty/NULL normalized track metadata from raw values, with preview, confirmation, dry-run, and guarded batch writes.
- `src/backfill_word_sync.rs`: idempotent word-sync backfill sweep with `instr` prefiltering, dry-run sampling, progress reporting, and row limits.
- `core/src/lib.rs`: thin crate facade that declares the persistence/domain modules.
- `core/src/db.rs`: SQLite pool setup, WAL/PRAGMAs, and embedded migrations.
- `core/src/repositories/*.rs`: SQL access layer.
- `core/src/entities/*.rs`: small DB/domain structs.
- `core/src/lyricsfile.rs`: shared Lyricsfile parsing, legacy LRC conversion, YAML generation, and metadata retargeting used by the publish path.
- `core/src/text.rs`: track/search input normalization shared by repositories and routes.
- `core/migrations/*`: embedded SQLite schema/migrations, applied on startup.
- `server/src/lib.rs`: thin crate facade that declares the HTTP/runtime modules and re-exports the public server API.
- `server/src/bootstrap.rs`: server startup, listener lifecycle, graceful shutdown, and runtime composition.
- `server/src/metrics.rs`: bounded in-memory aggregate and route-specific latency histograms and interval counters.
- `server/src/state.rs`: `AppState` and construction of shared caches and resources.
- `server/src/router.rs`: Axum route registration, request tracing, metrics middleware, and CORS.
- `server/src/background.rs`: request metrics, recent lyrics counter, and daily PRAGMA optimize tasks.
- `server/src/routes/*.rs`: HTTP handlers.
- `server/src/search_index.rs` + `server/src/search_index/*.rs`: embedded Tantivy search index over track metadata (schema, query building, polling indexer).
- `server/src/utils.rs`: publish-token verification and cache helpers; input normalization is re-exported from `lrclib_core::text`.
- `TANTIVY_SEARCH_PLAN.md`: implementation and rollout record for replacing the `/api/search` FTS5 query path with an embedded Tantivy index.

## Runtime Flow

Server startup in `lrclib_server::serve`, implemented in `server/src/bootstrap.rs`:

- init tracing from `LRCLIB_LOG`
- open SQLite pool
- apply PRAGMAs + migrations
- bootstrap the Tantivy search index + indexer thread; failures leave `/api/search` unavailable while other routes continue serving
- build shared `AppState`
- spawn background tasks
- build Axum router
- serve on `0.0.0.0:<port>` with graceful shutdown
- after shutdown, stop the search indexer with a final commit

Background tasks:

- request metrics reporter: once per minute logs aggregate HTTP metrics plus `/api/search` and `/api/get` request, cache, failure, and latency metrics
- recent lyrics counter: refreshes `last 10 minutes` publish count once/minute in `spawn_blocking`, so the indexed count query does not run on an async worker
- daily `PRAGMA optimize`: waits 24h after startup (the startup `PRAGMA optimize=0x10002` already runs during `init_db`), then runs `PRAGMA optimize` once/day with `analysis_limit = 400` inside `spawn_blocking`, so maintenance does not block the async runtime or scan entire indexes on large databases
- search indexer: dedicated OS thread that tails the `tracks` table into the Tantivy index (see Search Index)

## Process Allocator

The root `lrclib` binary installs mimalloc with `#[global_allocator]` and enables the crate's `override` feature. The override also defines the C `malloc` family used by bundled SQLite, so database allocations use mimalloc instead of the musl allocator on Alpine deployments. The allocator belongs to the binary crate; `lrclib-core` and `lrclib-server` do not select one for their embedders.

- Confirm initialization with `MIMALLOC_VERBOSE=1 lrclib --version`.
- Print allocator statistics at process exit with `MIMALLOC_SHOW_STATS=1`.
- The `override` feature can interfere with sanitizers and Valgrind; use a scratch build without it for those tools.

## AppState

`AppState`, defined in `server/src/state.rs`, is the shared runtime container.

- `pool`: SQLite connection pool.
- `search_index`: optional embedded Tantivy index (`None` when bootstrap fails); `/api/search` requires it to be ready.
- `challenge_cache`: proof-of-work publish challenges, TTL 5 min.
- `get_metadata_cache`: `Cache<String, Option<TrackResponse>>` with 24h TTL / 4h idle; stores both hits and misses. Uses `try_get_with` for coalescing concurrent requests.
- `search_cache`: cached `/api/search` responses, 24h TTL, 4h idle timeout.
- `search_v2_cache`: cached `/api/v2/search` summary responses, 24h TTL, 4h idle timeout.
- `load_permits` / `load_queue_timeout`: bounded admission for blocking-load tasks; configurable via `LRCLIB_MAX_CONCURRENT_LOADS` (default 32) and `LRCLIB_LOAD_QUEUE_MS` (default 250). `GET /api/search`, `GET /api/v2/search`, `GET /api/get`, and `GET /api/get/:track_id` return `503 + Retry-After: 1` when the load budget is exhausted.

- Moka caches use AHash for lower-overhead in-memory key hashing.
- `http_metrics`: aggregate HTTP metrics plus `/api/search`, `/api/v2/search`, and metadata `/api/get` request, cache hit/miss, failure, route-latency, and backend-stage histograms; the reporter snapshots and resets these once per minute.
- `recent_lyrics_count`: recent publish-volume metric used to calculate challenge difficulty.

## Layering

There is no separate service layer.

- route handlers validate + normalize input
- handlers read/write caches when needed
- handlers call repository functions directly
- repositories contain SQL and row mapping

If you need API behavior changes, start in `routes/`.
If you need query/schema changes, start in `core/src/repositories/` and `core/migrations/`.

## API Surface

Routes are mounted under `/api` in `server/src/router.rs`.

- `GET /api/get`: lookup by metadata.
- `GET /api/get/:track_id`: lookup by track id.
- `GET /api/search`: Tantivy-backed search with full lyrics text.
- `GET /api/v2/search`: Tantivy-backed search summary without lyrics text.
- `POST /api/request-challenge`: create proof-of-work challenge.
- `POST /api/publish`: publish lyrics using challenge solution.
- `POST /api/flag`: flag current lyrics for a track.

## Main Request Paths

### Lyrics editions

`GET /api/get` and `GET /api/get/:track_id` accept an optional `edition=clean` or `edition=explicit`. `POST /api/publish` and `POST /api/flag` accept the same values in the JSON field `edition`. Omit the field or parameter for the default lyrics. Unknown values fail request deserialization (400 on lookup, 422 on publish or flag).

Both lookup routes return the existing response shape with all lyrics fields from one revision. A missing requested edition returns 404. An edition-only track is absent from default lookups and both search responses until a default is published. The track stays in the metadata index so its first default can become visible without reindexing. Lookup by ID reads SQLite directly.

Both search routes filter out edition-only tracks in SQLite after Tantivy ranks the top 20 matches. They do not fetch replacements, so they can return fewer than 20 results even when more default tracks match.

### `GET /api/get`

- Normalizes input with `utils::process_param`.
- Single-key cache lookup: `get:v7:{edition}:{track_name_lower}:{artist_name_lower}:{album_name_lower}:{duration_bucket}`. All requests use the cache (including duration-less requests).
- Coalescing via Moka's `try_get_with` on the same cache — concurrent misses for the same key share one database load.
- On cache miss, queries `track_repository::get_track_by_metadata`.
- Both hits (`Some`) and misses (`None`) are cached with 24h TTL / 4h idle.
- The cache key separates default, clean and explicit hits and misses.
- No manual invalidation on publish; eventual consistency via TTL expiry.

### `GET /api/search`

- Normalizes query params.
- Uses `search_cache`.
- Cache keys are versioned as `search:v6`.
- On a cache miss, the Tantivy query and subsequent `track_repository::get_tracks_by_ids` SQLite join run in the same `spawn_blocking` task. The connection is acquired only after Tantivy returns nonempty ranked ids, and response order preserves the ranking.
- If the index is unavailable, still catching up, or a Tantivy query fails, the search request fails; there is no FTS5 query fallback.
- Concurrent misses for the same cache key are coalesced into one database load by Moka.
- Cache-miss and background-refresh searches run through a bounded admission queue on `spawn_blocking`; cache hits remain fully async. The admission semaphore is sized by `LRCLIB_MAX_CONCURRENT_LOADS` (default 32). When saturated, new loads wait up to `LRCLIB_LOAD_QUEUE_MS` ms (default 250, 0 = strict shed) before returning `503 Service Unavailable` + `Retry-After: 1`.

- Once-per-minute metrics report route latency plus `spawn_blocking` wait, Tantivy query, database-pool wait, and SQLite result-fetch latency p50/p95/p99, along with requests, cache hits/misses, and 5xx failures. Backend-stage histograms contain actual coalesced loader executions, not every request that observed an initial cache miss.

### `GET /api/v2/search`

- Uses the same normalized query parameters and Tantivy ranking as `/api/search`.
- Uses `search_v2_cache`; cache keys are versioned as `search:v6`.
- On a cache miss, ranked ids are joined to track metadata and lyrics availability flags through `track_repository::get_track_summaries_by_ids`; lyrics text columns are never selected or serialized.
- The response contains `id`, `trackName`, `artistName`, `albumName`, `duration`, `instrumental`, `hasWordSync`, `hasPlainLyrics`, `hasSyncedLyrics`, and `hasLyricsfile`.
- Shares the `/api/search` load-admission budget and returns `503 Service Unavailable` with `Retry-After: 1` when saturated.

### `POST /api/request-challenge`

- Generates a random prefix.
- Computes difficulty from recent publish volume.
- Stores `challenge:<prefix> -> target` in `challenge_cache`.

### `POST /api/publish`

- Requires `X-Publish-Token`.
- Token format is `prefix:nonce` and is verified against the cached challenge by SHA-256 threshold comparison.
- In one DB transaction, find or insert the track, then insert a new lyrics row.
- The track lookup is independent of edition. The insert advances only the requested edition’s current revision.
- If `lyricsfile` is supplied, it is stored as raw YAML, legacy `plainLyrics` / `syncedLyrics` inputs are ignored, and stored legacy columns are derived best-effort from the Lyricsfile payload.
- If only legacy lyrics are supplied, the shared converter generates Lyricsfile YAML before the transaction. It preserves plain text, converts LRC timestamps to millisecond `lines`, sorts lines, infers each `end_ms` from the next line, and retains the request duration at millisecond precision.
- If only synced lyrics are supplied, plain lyrics are derived while preserving stanza separators and untimed text.
- Instrumental markers (`[au: instrumental]`) produce a lyrics row with no text and `instrumental = true`.
- For `lyricsfile` publishes, `instrumental` is populated by a best-effort YAML read of `metadata.instrumental`; instrumental rows have no stored plain or synced text.
- Repository insert functions require a non-empty Lyricsfile, so all current API write paths set `has_lyricsfile = true`.
- `has_word_sync` comes from `PreparedLyrics`, so supplied Lyricsfiles are detected during the same parse used to derive legacy fields; legacy plain/synced publishes always store `false`.
- Metadata cache entries for the published track expire naturally via TTL (24h); publish does not actively invalidate them. Response-shape or query-semantics changes must bump the `get:`/`search:` cache key versions instead.

### `POST /api/flag`

- Reuses the same publish-token validation.
- A single `INSERT ... SELECT` flags the current revision for `trackId` and the requested edition. It uses `tracks.last_lyrics_id` when `edition` is omitted and `lyrics_editions.last_lyrics_id` for `clean` or `explicit`.
- Returns 201 on insertion. If the track or the requested revision is missing, including a null default, it returns 404 without inserting a flag or falling back to another edition.

## Maintenance CLI

`lrclib backfill-lyricsfiles --database <FILE>` populates Lyricsfile for historical rows where `has_lyricsfile = false`.

- Existing nonblank Lyricsfile is preserved and only its false presence flag is repaired; generated rows use legacy plain/synced text, stored instrumental state, and current track metadata.
- The update changes only `lyricsfile`, `has_lyricsfile`, and `has_word_sync`; `created_at`, `updated_at`, legacy representations, source, instrumental state, and `tracks.last_lyrics_id` remain unchanged. `has_word_sync` is derived from a preserved Lyricsfile and is always false for generated legacy rows.
- The batch update uses an exact compare-and-set against the selected Lyricsfile value. Concurrent changes are never overwritten or marked complete; they remain eligible for a later run.
- `--dry-run` opens SQLite read-only, never applies migrations or takes the writer lock, and does not write.

`lrclib backfill-word-sync --database <FILE>` detects word-level sync in stored Lyricsfiles and populates `has_word_sync`.

- Detection is canonical: a row is word-synced when any line in its stored Lyricsfile has a non-empty `words` array (`lyricsfile::parse_lyricsfile`); legacy plain/synced inputs can never produce word timing.
- The sweep scans `has_word_sync = false` rows in id order with a cheap `instr(lyricsfile, 'words')` prefilter, so only hinted Lyricsfiles are parsed in Rust. Instrumental files, malformed YAML, and false-positive hints are counted and left `false`.
- `apply_word_sync_backfill_batch` flips rows to `true` only behind a `has_word_sync = false` guard; `created_at`, `updated_at`, and `tracks.last_lyrics_id` remain unchanged.
- Rows with no stored Lyricsfile are correctly `false` and are skipped by the candidate query. The command is an idempotent full sweep rather than a drain: reruns re-check `false` rows, and `--limit` / `--start-after-id` support canaries and chunking. Each run takes `<database>.word-sync-backfill.lock`.
- `backfill-lyricsfiles` also writes `has_word_sync` for its candidates (derived for preserved Lyricsfiles, `false` for generated ones), so the two maintenance commands can run in either order.
- Defaults are 500 rows per pass and 50ms between write batches; `--sleep-ms 0` is intended for an offline run. `--dry-run` opens SQLite read-only, never applies migrations or takes the writer lock, and reports the sample scan/confirm counts.

`lrclib backfill-track-normalization --database <FILE>` recomputes empty or NULL `name_lower`, `artist_name_lower`, and `album_name_lower` values from the raw track metadata.

- Candidates are selected in id order where at least one normalized field is empty/NULL and the corresponding raw value is non-blank.
- The command previews planned changes, prompts for confirmation unless `--yes` is supplied, and leaves `created_at` / `updated_at` unchanged. `--dry-run` opens SQLite read-only and never takes the writer lock.
- Writes use a guarded compare-and-set against all three normalized values, so concurrent edits are not overwritten and remain eligible for a later run.
- Restart the server after a write run so the version-2 search index rebuild picks up rows below the indexer cursor. If the server already rebuilt the version-2 index before the backfill, remove `lrclib_index_version` from the index directory to force another rebuild.

## Data Model

Core schema is in `core/migrations/`.

- `tracks`: canonical track metadata plus normalized `*_lower` columns and `last_lyrics_id` for default lyrics.
- `lyrics_editions` stores the latest lyrics ID per `(track_id, edition)` for clean and explicit lyrics.
- `default_tracks` excludes tracks with editions but no default. Legacy metadata rows without any lyrics remain visible.
- `lyrics` retains each revision with its track ID and nullable `edition`. It also stores raw `lyricsfile` YAML plus `has_lyricsfile` for efficient presence/count queries. The column remains nullable for historical rows, but current repository writes require it. `has_word_sync` marks versions whose stored Lyricsfile contains at least one non-empty `lines[].words` array; it is `NOT NULL DEFAULT FALSE` and maintained by the write paths and the word-sync backfill.
- `flags`: reports against a lyrics row.
- `missing_tracks`: table created by migration 04; no code writes to it anymore.
- `tracks_fts`: retained FTS5 virtual table over normalized track fields; it is not queried by `/api/search`.

Important DB behavior:

- Migration 09 adds a nullable column without scanning historical lyrics. Existing rows have a NULL edition. Insert triggers update `tracks.last_lyrics_id` for NULL or upsert the corresponding `lyrics_editions` row for a named edition.
- FTS rows are maintained by insert/update/delete triggers on `tracks`.
- track uniqueness is enforced on normalized `(name_lower, artist_name_lower, album_name_lower, duration)`. Punctuation-only values keep their trimmed, lowercased literal text instead of normalizing to an empty string.
- the uniqueness constraint's autoindex covers full metadata lookups; `idx_tracks_metadata_no_album` separately supports metadata lookups that omit the album but include duration.
- DB opens in WAL mode with tuned PRAGMAs in `core/src/db.rs`; connection-local PRAGMAs and a busy timeout are applied to every pooled connection. Startup logs the linked SQLite version plus the effective and compiled maximum mmap sizes, with all SQLite compile options available at debug level. `LRCLIB_MMAP_SIZE` and `LRCLIB_CACHE_SIZE` override the mmap and suggested page-cache limits, while `LRCLIB_POOL_MAX_SIZE` sets the r2d2 connection limit (default 16).
- `LRCLIB_MAX_CONCURRENT_LOADS` (default 32) and `LRCLIB_LOAD_QUEUE_MS` (default 250) control the blocking-load admission. `LRCLIB_MAX_BLOCKING_THREADS` optionally caps the tokio blocking thread pool (only when explicitly set; default follows tokio). When permitted loads are exhausted, `/api/get`, `/api/get/:track_id`, and `/api/search` return `503 + Retry-After: 1`.
- `idx_lyrics_has_lyricsfile` supports efficient counts and filters over Lyricsfile adoption.
- `idx_lyrics_has_word_sync` is a partial index over `has_word_sync = TRUE`; it stays small because word-synced rows are the exception.

`GET /api/get`, `GET /api/get/:track_id`, and `GET /api/search` share `track_repository::simple_track_from_row`:

- If either `plain_lyrics` or `synced_lyrics` is non-NULL, both values are returned as stored.
- For non-instrumental rows with both columns NULL, the reader derives `plainLyrics` and `syncedLyrics` from the current Lyricsfile without writing back. Missing, blank, or malformed YAML leaves both fields null.
- The raw `lyricsfile` and stored `hasWordSync` flag are preserved. `/api/v2/search` reads only metadata and stored availability flags.

## Search Index (Tantivy)

`server/src/search_index.rs` embeds a Tantivy index over `(track_id, name_lower, artist_name_lower, album_name_lower)`. It is the sole search backend for `/api/search` (see `TANTIVY_SEARCH_PLAN.md`).

- SQLite remains the source of truth; the index is a disposable derived artifact under `<db_path>.tantivy/` (override: `LRCLIB_SEARCH_INDEX_DIR`).
- The indexer is a dedicated OS thread that polls `tracks` for `id > cursor` (default every 2s, batches of 10k). This is race-free because `tracks.id` is AUTOINCREMENT-monotonic and the indexed name columns are immutable after insert; there is no hook in the publish path.
- The cursor (last indexed track id) is stored as the Tantivy commit payload, so it is atomic with each commit. Restarts replay `id > cursor`; crashes lose only uncommitted work that the replay re-indexes.
- `SearchIndex::is_ready()` turns true once the indexer has caught up. Search requests fail until then; missing/corrupt/version-mismatched indexes rebuild in the background while non-search routes continue serving.
- The index format version lives in `lrclib_index_version` inside the index dir; bump `INDEX_FORMAT_VERSION` when the schema/tokenizer changes to force a rebuild. The current format is version 2. Recreation refuses to wipe directories that do not look like a search index.
- Result collection opens the track-id fast field once per segment and reuses the handle for every hit; reopening it per result is O(rows per segment) in Tantivy 0.26.
- Values with no alphanumeric characters (for example a track named `?`) are indexed and queried through one deterministic synthetic token, so punctuation-only metadata remains searchable without changing ordinary tokenization.
- Query semantics: `q` = AND of terms across the three columns. Structured `track_name` and `album_name` are per-column phrase queries; `artist_name` requires every token in the artist column in any order and boosts the exact phrase. Artist connector words (`feat`, `ft`, `featuring`) are optional only between other artist tokens; leading, trailing, and all-connector occurrences stay literal. A punctuation-only `q` is a keyword query only when no structured parameters are supplied; with structured parameters it remains ignored, preserving the previous precedence behavior. Inputs are expected to be normalized by `lrclib_core::text::prepare_input`.
- Tantivy emits its own `tracing` logs; use e.g. `LRCLIB_LOG=info,tantivy=warn` to quiet them.

## Matching Rules

Track matching is intentionally fuzzy but narrow:

- names are normalized by `lrclib_core::text::prepare_input`
- punctuation is mostly removed/collapsed, but punctuation-only values keep their trimmed, lowercased literal text and use a synthetic search token
- comparisons are lowercase
- metadata duration matching uses about +/-2 seconds
- `/api/get` selects the lowest matching track ID among tracks available for the requested edition

If you change matching behavior, review both:

- `utils::prepare_input`
- repository metadata queries
- `search_index/query.rs`

## Agent Notes

- Most edits belong in `server/`, not the root crate.
- Preserve write transactions around track + lyrics creation.
- All new lyrics repository writes must supply a non-empty Lyricsfile; old rows may still contain `NULL`.
- All new lyrics repository writes must pass `PreparedLyrics.has_word_sync`; word timing only exists in Lyricsfile `lines[].words`, never in legacy plain/synced text.
- Historical Lyricsfile and word-sync population belongs in the root maintenance CLI; keep schema-aware batch SQL and its timestamp-invariance tests in `lyrics_repository`.
- Schema changes require a new migration and usually repository updates. Migrations are append-only: never edit or renumber an applied migration; add a new numbered migration for each schema change.
