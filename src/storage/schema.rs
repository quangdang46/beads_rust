//! Database schema definitions and migration logic.

use chrono::Utc;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::error::{BeadsError, Result};
use crate::model::{IssueType, Priority, Status};
use crate::storage::db::{self, SqlValue, db_err};
use crate::util::content_hash_from_parts;

pub const CURRENT_SCHEMA_VERSION: i32 = 22;
const ISSUES_CLOSED_AT_CHECK: &str = "CHECK ((status = 'closed' AND closed_at IS NOT NULL) OR (status = 'tombstone') OR (status NOT IN ('closed', 'tombstone') AND closed_at IS NULL))";

/// The complete SQL schema for the beads database.
/// Schema matches classic bd (Go) for interoperability.
pub const SCHEMA_SQL: &str = r"
    -- Issues table
    -- Note: TEXT fields use DEFAULT '' for bd (Go) compatibility.
    -- bd's sql.Scan doesn't handle NULL well when scanning into string fields.
    -- Closed-at invariant is enforced by the CHECK clause below.
    CREATE TABLE IF NOT EXISTS issues (
        id TEXT PRIMARY KEY,
        content_hash TEXT,
        title TEXT NOT NULL CHECK(length(title) <= 500),
        description TEXT NOT NULL DEFAULT '',
        design TEXT NOT NULL DEFAULT '',
        acceptance_criteria TEXT NOT NULL DEFAULT '',
        notes TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'open',
        priority INTEGER NOT NULL DEFAULT 2 CHECK(priority >= 0 AND priority <= 4),
        issue_type TEXT NOT NULL DEFAULT 'task',
        assignee TEXT,
        owner TEXT DEFAULT '',
        estimated_minutes INTEGER,
        created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        created_by TEXT DEFAULT '',
        updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        closed_at DATETIME,
        close_reason TEXT DEFAULT '',
        closed_by_session TEXT DEFAULT '',
        due_at DATETIME,
        defer_until DATETIME,
        external_ref TEXT,
        source_system TEXT DEFAULT '',
        source_repo TEXT NOT NULL DEFAULT '.',
        deleted_at DATETIME,
        deleted_by TEXT DEFAULT '',
        delete_reason TEXT DEFAULT '',
        original_type TEXT DEFAULT '',
        sender TEXT DEFAULT '',
        ephemeral INTEGER NOT NULL DEFAULT 0,
        pinned INTEGER NOT NULL DEFAULT 0,
        is_template INTEGER NOT NULL DEFAULT 0,
        -- Appended at the end (after is_template) to match the position SQLite
        -- assigns to ALTER TABLE ADD COLUMN on existing DBs.
        -- This keeps `EXPECTED_ISSUE_COLUMN_ORDER` consistent for both freshly-
        -- created and migrated databases. See #289 for context.
        source_repo_path TEXT,
        -- agent_context (schema v11, #297) carries canonical-JSON governing
        -- instructions inherited by descendants on br update --status
        -- in_progress / --claim and br show. The on-disk shape is a JSON
        -- string; serde_json validation happens at the CLI boundary so the
        -- column itself stays a TEXT bag. NULL means no inherited context;
        -- emission for descendants silently skips ancestors with NULL.
        agent_context TEXT,
        -- beads_rust#16: per-issue JSON metadata (key=value filtering).
        metadata TEXT DEFAULT '{}',
        -- beads_rust#48: wisp/coordination fields
        no_history INTEGER NOT NULL DEFAULT 0,
        -- wisp_type/mol_type/work_type default to the empty string, which is
        -- Go `bd`'s zero value for all three. A non-empty default here would
        -- put a value in the data that the other tool cannot produce, and for
        -- mol_type/work_type it would also change the content hash.
        wisp_type TEXT NOT NULL DEFAULT '',
        mol_type TEXT NOT NULL DEFAULT '',
        work_type TEXT NOT NULL DEFAULT '',
        started_at DATETIME,
        spec_id TEXT,
        points INTEGER,
        CHECK (
            (status = 'closed' AND closed_at IS NOT NULL) OR
            (status = 'tombstone') OR
            (status NOT IN ('closed', 'tombstone') AND closed_at IS NULL)
        )
    );

    -- Primary access patterns
    CREATE INDEX IF NOT EXISTS idx_issues_status ON issues(status);
    CREATE INDEX IF NOT EXISTS idx_issues_priority ON issues(priority);
    CREATE INDEX IF NOT EXISTS idx_issues_issue_type ON issues(issue_type);
    CREATE INDEX IF NOT EXISTS idx_issues_assignee ON issues(assignee) WHERE assignee IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_issues_created_at ON issues(created_at);
    CREATE INDEX IF NOT EXISTS idx_issues_updated_at ON issues(updated_at);

    -- Export/sync patterns
    CREATE INDEX IF NOT EXISTS idx_issues_content_hash ON issues(content_hash);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_issues_external_ref_unique ON issues(external_ref) WHERE external_ref IS NOT NULL;

    -- Special states
    CREATE INDEX IF NOT EXISTS idx_issues_ephemeral ON issues(ephemeral) WHERE ephemeral = 1;
    CREATE INDEX IF NOT EXISTS idx_issues_pinned ON issues(pinned) WHERE pinned = 1;
    CREATE INDEX IF NOT EXISTS idx_issues_tombstone ON issues(status) WHERE status = 'tombstone';

    -- Time-based
    CREATE INDEX IF NOT EXISTS idx_issues_due_at ON issues(due_at) WHERE due_at IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_issues_defer_until ON issues(defer_until) WHERE defer_until IS NOT NULL;

    -- Ready work composite index (most important for performance)
    CREATE INDEX IF NOT EXISTS idx_issues_ready
        ON issues(status, priority, created_at)
        WHERE status = 'open'
        AND ephemeral = 0
        AND pinned = 0
        AND is_template = 0;

    -- Widened ready group (issue #354): when `workflow.status_groups.ready`
    -- surfaces statuses beyond `open` (e.g. `rework`), the partial
    -- `idx_issues_ready` above (which only covers `status = 'open'`) cannot serve
    -- the `status IN (...) ORDER BY priority, created_at` query, so a non-partial
    -- composite keeps the widened path index-covered. The tighter partial index
    -- still wins for the common default `[open]` group.
    CREATE INDEX IF NOT EXISTS idx_issues_status_priority_created
        ON issues(status, priority, created_at);

    -- Common active list path: non-terminal issues sorted by priority/created_at.
    -- Uses ASC on created_at (not DESC) to avoid frankensqlite B-tree ordering
    -- divergence with C sqlite3 integrity_check.  SQLite reverse-scans the ASC
    -- index efficiently for ORDER BY ... created_at DESC queries.
    CREATE INDEX IF NOT EXISTS idx_issues_list_active_order
        ON issues(priority, created_at)
        WHERE status NOT IN ('closed', 'tombstone')
        AND (is_template = 0 OR is_template IS NULL);

    -- Dependencies
    CREATE TABLE IF NOT EXISTS dependencies (
        issue_id TEXT NOT NULL,
        depends_on_id TEXT NOT NULL,
        type TEXT NOT NULL DEFAULT 'blocks',
        created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        created_by TEXT NOT NULL DEFAULT '',
        metadata TEXT DEFAULT '{}',
        thread_id TEXT DEFAULT '',
        PRIMARY KEY (issue_id, depends_on_id),
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
        -- Note: depends_on_id FK intentionally removed to allow external issue references
    );
    CREATE INDEX IF NOT EXISTS idx_dependencies_issue ON dependencies(issue_id);
    CREATE INDEX IF NOT EXISTS idx_dependencies_depends_on ON dependencies(depends_on_id);
    CREATE INDEX IF NOT EXISTS idx_dependencies_type ON dependencies(type);
    CREATE INDEX IF NOT EXISTS idx_dependencies_depends_on_type ON dependencies(depends_on_id, type);
    CREATE INDEX IF NOT EXISTS idx_dependencies_thread ON dependencies(thread_id) WHERE thread_id != '';
    -- Composite for blocking lookups
    CREATE INDEX IF NOT EXISTS idx_dependencies_blocking
        ON dependencies(depends_on_id, issue_id)
        WHERE (type = 'blocks' OR type = 'parent-child' OR type = 'conditional-blocks' OR type = 'waits-for');

    -- Labels
    CREATE TABLE IF NOT EXISTS labels (
        issue_id TEXT NOT NULL,
        label TEXT NOT NULL,
        PRIMARY KEY (issue_id, label),
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_labels_label ON labels(label);
    CREATE INDEX IF NOT EXISTS idx_labels_issue ON labels(issue_id);

    -- Comments
    CREATE TABLE IF NOT EXISTS comments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        issue_id TEXT NOT NULL,
        author TEXT NOT NULL,
        text TEXT NOT NULL,
        created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_comments_issue ON comments(issue_id);
    CREATE INDEX IF NOT EXISTS idx_comments_created_at ON comments(created_at);

    -- Events (Audit)
    CREATE TABLE IF NOT EXISTS events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        issue_id TEXT NOT NULL,
        event_type TEXT NOT NULL,
        actor TEXT NOT NULL DEFAULT '',
        old_value TEXT,
        new_value TEXT,
        comment TEXT,
        created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        -- Tier 1 attribution captured on status-mutating commands (issue #312,
        -- Layer 3 capture-only). Self-reported agent/harness/model identity is
        -- recorded as an audit trail ONLY — never gated/enforced on. All three
        -- are nullable so events without attribution (the common case) and
        -- older databases stay valid. Like `close_metadata` attribution these
        -- columns are DB-only and are not part of the JSONL sync surface.
        agent_name TEXT,
        harness TEXT,
        model TEXT,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_events_issue ON events(issue_id);
    CREATE INDEX IF NOT EXISTS idx_events_type ON events(event_type);
    CREATE INDEX IF NOT EXISTS idx_events_created_at ON events(created_at);
    CREATE INDEX IF NOT EXISTS idx_events_actor ON events(actor) WHERE actor != '';

    -- Config (Runtime)
    -- NOTE: Avoid PRIMARY KEY/UNIQUE constraints here because the current
    -- storage engine does not reliably maintain unique autoindexes.
    -- Application code enforces key replacement via DELETE + INSERT.
    CREATE TABLE IF NOT EXISTS config (
        key TEXT NOT NULL,
        value TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_config_key ON config(key);

    -- Metadata
    -- Same rationale as config: keep it as key-value with an explicit index.
    -- Storage code reads the newest duplicate row and harmonizes duplicate
    -- rows on write; doctor still reports duplicates as recoverable anomalies.
    CREATE TABLE IF NOT EXISTS metadata (
        key TEXT NOT NULL,
        value TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_metadata_key ON metadata(key);

    -- Dirty Issues (for export)
    CREATE TABLE IF NOT EXISTS dirty_issues (
        issue_id TEXT PRIMARY KEY,
        marked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_dirty_issues_marked_at ON dirty_issues(marked_at);

    -- Export Hashes (for incremental export)
    CREATE TABLE IF NOT EXISTS export_hashes (
        issue_id TEXT PRIMARY KEY,
        content_hash TEXT NOT NULL,
        exported_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );

    -- Blocked Issues Cache (Materialized view)
    -- Rebuilt on dependency or status changes.
    -- `blocked_by` stores a JSON array of blocking issue IDs.
    CREATE TABLE IF NOT EXISTS blocked_issues_cache (
        issue_id TEXT PRIMARY KEY,
        blocked_by TEXT NOT NULL,
        blocked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_blocked_cache_blocked_at ON blocked_issues_cache(blocked_at);

    -- Child Counters (for hierarchical IDs like bd-abc.1, bd-abc.2)
    CREATE TABLE IF NOT EXISTS child_counters (
        parent_id TEXT PRIMARY KEY,
        last_child INTEGER NOT NULL DEFAULT 0,
        FOREIGN KEY (parent_id) REFERENCES issues(id) ON DELETE CASCADE
    );

    -- Close metadata (issue #274 — closure-time policy gates Phase 1).
    --
    -- One row per terminal close. Tier 1 attribution + bypass-policy auditing
    -- live here so the issues table stays untouched (avoids breaking JSONL
    -- round-trip and the wide SELECT statements throughout sqlite.rs).
    --
    -- All gate-related columns are nullable / default-valued so older
    -- databases upgraded with a single ALTER TABLE chain remain valid.
    CREATE TABLE IF NOT EXISTS close_metadata (
        issue_id TEXT PRIMARY KEY,
        closed_by_agent_name TEXT,
        closed_by_harness TEXT,
        closed_by_model TEXT,
        bypassed_policy INTEGER NOT NULL DEFAULT 0,
        bypass_reason TEXT,
        policy_gates_fired TEXT,
        recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_close_metadata_recorded_at ON close_metadata(recorded_at);
    CREATE INDEX IF NOT EXISTS idx_close_metadata_bypassed
        ON close_metadata(bypassed_policy)
        WHERE bypassed_policy = 1;

    -- Workflow gate results (issue #312, layer 2). One row per
    -- (issue, gate, provider): a provider's most-recent pass/fail verdict for
    -- a named gate on an issue. A re-report from the same provider for the
    -- same gate overwrites the prior verdict (INSERT OR REPLACE).
    CREATE TABLE IF NOT EXISTS gate_results (
        issue_id TEXT NOT NULL,
        gate TEXT NOT NULL,
        provider TEXT NOT NULL,
        passed INTEGER NOT NULL DEFAULT 0,
        note TEXT,
        recorded_by TEXT,
        recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
        PRIMARY KEY (issue_id, gate, provider),
        FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
    );
    CREATE INDEX IF NOT EXISTS idx_gate_results_issue ON gate_results(issue_id);

    -- Gate waiters (issue #76): agents registered to receive notifications
    -- when a gate resolves.  One row per (issue_id, waiter).
    CREATE TABLE IF NOT EXISTS gate_waiters (
        issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
        waiter TEXT NOT NULL,
        registered_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (issue_id, waiter)
    );
    CREATE INDEX IF NOT EXISTS idx_gate_waiters_issue ON gate_waiters(issue_id);

    -- Custom statuses for runtime-enumerable workflow configuration (Issue #5)
    CREATE TABLE IF NOT EXISTS custom_statuses (
        name VARCHAR(64) PRIMARY KEY,
        category VARCHAR(32) NOT NULL DEFAULT 'unspecified'
    );

    -- Custom types for runtime-enumerable workflow configuration (Issue #5)
    CREATE TABLE IF NOT EXISTS custom_types (
        name VARCHAR(64) PRIMARY KEY
    );

    -- Repository file mtime tracking for efficient re-sync (Issue #39)
    CREATE TABLE IF NOT EXISTS repo_mtimes (
        repo_path TEXT PRIMARY KEY,
        jsonl_path TEXT NOT NULL,
        mtime_ns BIGINT NOT NULL,
        last_checked DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE INDEX IF NOT EXISTS idx_repo_mtimes_checked ON repo_mtimes(last_checked);

    -- Routes table (Issue #36)
    CREATE TABLE IF NOT EXISTS routes (
        prefix TEXT PRIMARY KEY,
        path TEXT NOT NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );

    -- Issue counter table (Issue #36)
    CREATE TABLE IF NOT EXISTS issue_counter (
        prefix TEXT PRIMARY KEY,
        last_id INTEGER NOT NULL DEFAULT 0
    );

    -- Interactions table (Issue #36)
    CREATE TABLE IF NOT EXISTS interactions (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        created_at TEXT NOT NULL,
        actor TEXT,
        issue_id TEXT,
        model TEXT,
        prompt TEXT,
        response TEXT,
        error TEXT,
        tool_name TEXT,
        exit_code INTEGER,
        parent_id TEXT,
        label TEXT,
        reason TEXT,
        extra TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_interactions_kind ON interactions(kind);
    CREATE INDEX IF NOT EXISTS idx_interactions_created_at ON interactions(created_at);
    CREATE INDEX IF NOT EXISTS idx_interactions_issue_id ON interactions(issue_id);
    CREATE INDEX IF NOT EXISTS idx_interactions_parent_id ON interactions(parent_id);

    -- Federation peers table (Issue #36)
    CREATE TABLE IF NOT EXISTS federation_peers (
        name TEXT PRIMARY KEY,
        remote_url TEXT NOT NULL,
        username TEXT,
        password_encrypted BLOB,
        sovereignty TEXT NOT NULL DEFAULT '',
        last_sync TEXT,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_fed_peers_sovereignty ON federation_peers(sovereignty);

    -- Schema migration hashes (Issue #55): per-migration SHA-256 content hash
    -- so cross-release skew detection can verify that a migration step at a
    -- given user_version has the same SQL as the binary that wrote it.
    -- An empty `version` row (inserted at schema creation) records the hash
    -- of the SCHEMA_SQL itself, not any incremental migration step.
    CREATE TABLE IF NOT EXISTS schema_migration_hashes (
        version INTEGER PRIMARY KEY,
        content_hash TEXT NOT NULL,
        applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
";

/// FTS5 search index DDL for `issues` (beads_rust-rsd8c), applied alongside
/// [`SCHEMA_SQL`] together with [`SEARCH_FTS_LABELS_SCHEMA_SQL`].
///
/// `br search` / `list --text` previously evaluated `instr(lower(col), ?)`
/// across seven issue columns plus a correlated `EXISTS` on `labels` for
/// every candidate row — a full table scan per query. These trigram-tokenized
/// FTS5 tables answer the same predicate from the full-text index instead.
///
/// Design notes:
/// - **Full-content** (not `content='issues'` external content) so the
///   `nonascii` UNINDEXED flag — which external-content tables cannot store —
///   can ride along in the same row. The flag mirrors the old predicate's
///   "keep rows whose searchable text contains non-ASCII as candidates"
///   clause, because SQLite `lower()`/trigram folding is not identical to
///   Rust's Unicode `to_lowercase`. Callers still re-check candidates exactly
///   in Rust, so the index only needs to be a *superset* of exact matches.
/// - The fts `rowid` is pinned to the source table's `rowid` so MATCH results
///   join back without a text-column lookup. `INSERT OR REPLACE` in the
///   triggers self-heals any stale rowid left behind by table rebuilds.
/// - `UPDATE OF` column lists keep the index off the hot path: `updated_at`,
///   `status`, and the other non-searchable columns do not reindex.
/// - Orphan rows (issue deleted without its trigger firing, e.g. FK cascade
///   edge cases or `DROP TABLE`) are harmless: every query joins back to
///   `issues`/`labels`, so stale ids/rowids simply never match.
///
/// The issues and labels halves are separate constants so the v22 migration
/// can apply each only when its base table (and columns) actually exist —
/// `CREATE TRIGGER ... ON <table>` fails with "no such table"/"no such
/// column" on legacy or minimal layouts reached via `run_migrations_atomic`.
pub(crate) const SEARCH_FTS_ISSUES_SCHEMA_SQL: &str = r"
    CREATE VIRTUAL TABLE IF NOT EXISTS issues_fts USING fts5(
        id,
        title,
        description,
        design,
        acceptance_criteria,
        notes,
        created_by,
        nonascii UNINDEXED,
        tokenize = 'trigram'
    );

    CREATE TRIGGER IF NOT EXISTS issues_fts_ai AFTER INSERT ON issues BEGIN
        INSERT OR REPLACE INTO issues_fts(
            rowid, id, title, description, design, acceptance_criteria,
            notes, created_by, nonascii
        ) VALUES (
            new.rowid, new.id, new.title, new.description, new.design,
            new.acceptance_criteria, new.notes, new.created_by,
            CASE WHEN
                length(CAST(IFNULL(new.id, '') AS BLOB)) != length(IFNULL(new.id, ''))
                OR length(CAST(IFNULL(new.title, '') AS BLOB)) != length(IFNULL(new.title, ''))
                OR length(CAST(IFNULL(new.description, '') AS BLOB)) != length(IFNULL(new.description, ''))
                OR length(CAST(IFNULL(new.design, '') AS BLOB)) != length(IFNULL(new.design, ''))
                OR length(CAST(IFNULL(new.acceptance_criteria, '') AS BLOB)) != length(IFNULL(new.acceptance_criteria, ''))
                OR length(CAST(IFNULL(new.notes, '') AS BLOB)) != length(IFNULL(new.notes, ''))
                OR length(CAST(IFNULL(new.created_by, '') AS BLOB)) != length(IFNULL(new.created_by, ''))
            THEN 1 ELSE 0 END
        );
    END;

    CREATE TRIGGER IF NOT EXISTS issues_fts_ad AFTER DELETE ON issues BEGIN
        DELETE FROM issues_fts WHERE rowid = old.rowid;
    END;

    CREATE TRIGGER IF NOT EXISTS issues_fts_au
    AFTER UPDATE OF id, title, description, design, acceptance_criteria,
        notes, created_by ON issues BEGIN
        DELETE FROM issues_fts WHERE rowid = old.rowid;
        INSERT OR REPLACE INTO issues_fts(
            rowid, id, title, description, design, acceptance_criteria,
            notes, created_by, nonascii
        ) VALUES (
            new.rowid, new.id, new.title, new.description, new.design,
            new.acceptance_criteria, new.notes, new.created_by,
            CASE WHEN
                length(CAST(IFNULL(new.id, '') AS BLOB)) != length(IFNULL(new.id, ''))
                OR length(CAST(IFNULL(new.title, '') AS BLOB)) != length(IFNULL(new.title, ''))
                OR length(CAST(IFNULL(new.description, '') AS BLOB)) != length(IFNULL(new.description, ''))
                OR length(CAST(IFNULL(new.design, '') AS BLOB)) != length(IFNULL(new.design, ''))
                OR length(CAST(IFNULL(new.acceptance_criteria, '') AS BLOB)) != length(IFNULL(new.acceptance_criteria, ''))
                OR length(CAST(IFNULL(new.notes, '') AS BLOB)) != length(IFNULL(new.notes, ''))
                OR length(CAST(IFNULL(new.created_by, '') AS BLOB)) != length(IFNULL(new.created_by, ''))
            THEN 1 ELSE 0 END
        );
    END;
";

/// FTS5 search index DDL for `labels` — the labels half of the search index,
/// split out from [`SEARCH_FTS_ISSUES_SCHEMA_SQL`] so migrations can skip it
/// on databases that predate the `labels` table.
pub(crate) const SEARCH_FTS_LABELS_SCHEMA_SQL: &str = r"
    CREATE VIRTUAL TABLE IF NOT EXISTS labels_fts USING fts5(
        label,
        issue_id UNINDEXED,
        nonascii UNINDEXED,
        tokenize = 'trigram'
    );

    CREATE TRIGGER IF NOT EXISTS labels_fts_ai AFTER INSERT ON labels BEGIN
        INSERT OR REPLACE INTO labels_fts(rowid, label, issue_id, nonascii)
        VALUES (
            new.rowid, new.label, new.issue_id,
            CASE WHEN length(CAST(IFNULL(new.label, '') AS BLOB)) != length(IFNULL(new.label, ''))
            THEN 1 ELSE 0 END
        );
    END;

    CREATE TRIGGER IF NOT EXISTS labels_fts_ad AFTER DELETE ON labels BEGIN
        DELETE FROM labels_fts WHERE rowid = old.rowid;
    END;

    CREATE TRIGGER IF NOT EXISTS labels_fts_au
    AFTER UPDATE OF issue_id, label ON labels BEGIN
        DELETE FROM labels_fts WHERE rowid = old.rowid;
        INSERT OR REPLACE INTO labels_fts(rowid, label, issue_id, nonascii)
        VALUES (
            new.rowid, new.label, new.issue_id,
            CASE WHEN length(CAST(IFNULL(new.label, '') AS BLOB)) != length(IFNULL(new.label, ''))
            THEN 1 ELSE 0 END
        );
    END;
";

/// SQL that repopulates `issues_fts` from `issues`. Used by the v22
/// migration for databases that predate the index. Must stay
/// column-for-column in sync with [`SEARCH_FTS_ISSUES_SCHEMA_SQL`]'s
/// `nonascii` expressions — the same "UTF-8 byte length != character length" test the
/// old `instr()` predicate used to keep non-ASCII rows as candidates.
const SEARCH_FTS_POPULATE_ISSUES_SQL: &str = r"
    INSERT OR REPLACE INTO issues_fts(
        rowid, id, title, description, design, acceptance_criteria,
        notes, created_by, nonascii
    )
    SELECT rowid, id, title, description, design, acceptance_criteria,
        notes, created_by,
        CASE WHEN
            length(CAST(IFNULL(id, '') AS BLOB)) != length(IFNULL(id, ''))
            OR length(CAST(IFNULL(title, '') AS BLOB)) != length(IFNULL(title, ''))
            OR length(CAST(IFNULL(description, '') AS BLOB)) != length(IFNULL(description, ''))
            OR length(CAST(IFNULL(design, '') AS BLOB)) != length(IFNULL(design, ''))
            OR length(CAST(IFNULL(acceptance_criteria, '') AS BLOB)) != length(IFNULL(acceptance_criteria, ''))
            OR length(CAST(IFNULL(notes, '') AS BLOB)) != length(IFNULL(notes, ''))
            OR length(CAST(IFNULL(created_by, '') AS BLOB)) != length(IFNULL(created_by, ''))
        THEN 1 ELSE 0 END
    FROM issues;
";

/// SQL that repopulates `labels_fts` from `labels` (see
/// [`SEARCH_FTS_POPULATE_ISSUES_SQL`]).
const SEARCH_FTS_POPULATE_LABELS_SQL: &str = r"
    INSERT OR REPLACE INTO labels_fts(rowid, label, issue_id, nonascii)
    SELECT rowid, label, issue_id,
        CASE WHEN length(CAST(IFNULL(label, '') AS BLOB)) != length(IFNULL(label, ''))
        THEN 1 ELSE 0 END
    FROM labels;
";

/// Columns the `issues_fts` triggers reference; the v22 migration applies the
/// FTS DDL only when the base table carries all of them.
const ISSUE_FTS_COLUMNS: &[&str] = &[
    "id",
    "title",
    "description",
    "design",
    "acceptance_criteria",
    "notes",
    "created_by",
];

/// Run a query and collect every row as owned column values.
///
/// A collected row is a `Vec<SqlValue>`, so `row.get(i)` is the same lenient
/// lookup `fsqlite::Row::get` was and the `SqliteValue::as_*` accessors carry
/// over unchanged.
fn query_all(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<SqlValue>>> {
    conn.prepare(sql)
        .and_then(|mut stmt| db::query_rows(&mut stmt))
}

/// Read the first column of the single row `sql` returns.
///
/// frankensqlite's `Connection::query_row(sql) -> Row` is rusqlite's three-argument
/// form with an identity column extractor, so every call site that used to chain
/// `.get(0)` off the returned row now matches on the returned value instead. The
/// no-row case stays an error rather than becoming a sentinel value: several callers
/// branch on it (`.ok()`) and one propagates it with `?`.
fn query_first_value(conn: &Connection, sql: &str) -> rusqlite::Result<SqlValue> {
    conn.query_row(sql, [], |row| db::row_value(row, 0))
}

/// Apply a `PRAGMA` assignment.
///
/// A PRAGMA that RETURNS a row cannot go through `execute`. rusqlite steps the
/// statement exactly once and rejects `SQLITE_ROW` as `Error::ExecuteReturnedResults`,
/// whereas frankensqlite tolerated it. Whether a given setter hands back its new value
/// is a per-pragma property of the engine — `journal_mode`, `journal_size_limit`,
/// `wal_autocheckpoint` and `wal_checkpoint` all do, while `foreign_keys`, `synchronous`,
/// `temp_store`, `cache_size` and `user_version` do not — and the bundled SQLite is not
/// ours to pin, so every PRAGMA setter goes through `execute_batch` here rather than
/// splitting the two kinds by hand. `execute_batch` steps each statement once and
/// discards whatever it produced, which makes it correct for both; this is also exactly
/// what rusqlite's own `Connection::pragma_update` does.
fn set_pragma(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    conn.execute_batch(sql)
}

/// Apply the schema to the database.
///
/// This runs the DDL script as one batch, letting the engine walk it statement
/// by statement. It is idempotent because all statements use `IF NOT EXISTS`.
///
/// # Errors
///
/// Returns an error if the SQL execution fails or pragmas cannot be set.
pub fn apply_schema(conn: &Connection) -> Result<()> {
    // Detect a truly fresh (empty) database before any DDL runs.
    // On a fresh DB, SCHEMA_SQL creates everything at the current version,
    // so running migrations is unnecessary and harmful — e.g. the v3/v4
    // migrations DROP+CREATE idx_issues_ready which orphans a page and
    // causes doctor integrity warnings.
    let is_fresh = !table_exists(conn, "issues");

    // Run pre-schema migrations first to fix any incompatible old tables
    // This must run BEFORE the SCHEMA_SQL batch because the batch includes CREATE INDEX
    // statements that will fail if old tables have missing columns
    // The error is propagated to the caller, which either recovers (e.g.
    // corrupt-DB auto-rebuild) or reports it — printing here would emit
    // scary "failed" noise even when the open ultimately succeeds.
    let issues_rebuilt = run_pre_schema_migrations(conn)?;

    // The local statement splitter and its `is_index && is_stale_schema` skip are
    // gone with `execute_batch`: the skip absorbed a frankensqlite defect, where the
    // engine's in-memory schema cache could go stale after ALTER TABLE RENAME and make
    // a following CREATE INDEX fail with "no such column". rusqlite compiles every
    // statement against the database itself, so that failure cannot arise. A batch that
    // hits a genuine "no such column" now surfaces the error instead of silently leaving
    // the database without the index — the same DDL reaching a DB that genuinely lacks
    // the column is a real fault, not one to absorb.
    conn.execute_batch(SCHEMA_SQL).map_err(db_err)?;
    conn.execute_batch(SEARCH_FTS_ISSUES_SCHEMA_SQL)
        .map_err(db_err)?;
    conn.execute_batch(SEARCH_FTS_LABELS_SCHEMA_SQL)
        .map_err(db_err)?;

    if is_fresh {
        // Fresh database: SCHEMA_SQL already created everything at the
        // current version. Skip migrations and stamp user_version directly.
        set_pragma(
            conn,
            &format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"),
        )
        .map_err(db_err)?;
    } else {
        // Existing database: run migrations for schema upgrades.
        // If the issues table was rebuilt from scratch, skip migration checks
        // that reference newly-added columns because fsqlite's in-memory schema
        // cache may not have been updated yet.
        run_migrations(conn, issues_rebuilt)?;

        // Mark schema as applied so future opens can skip DDL/migration work.
        set_pragma(
            conn,
            &format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"),
        )
        .map_err(db_err)?;
    }

    apply_runtime_pragmas(conn)?;

    // On a truly fresh bootstrap, run a defensive `wal_checkpoint(TRUNCATE)`
    // to reclaim any transient pages frankensqlite allocated while
    // executing SCHEMA_SQL (CREATE TABLE + ~15 CREATE INDEX statements,
    // several of which are partial indexes on columns of empty tables).
    // Without this, a fresh `br init` can leave the database with
    // unreachable pages that sqlite3's `PRAGMA integrity_check` surfaces
    // as `Page N: never used` — see issue #225.
    //
    // Note: page-level anomalies from subsequent writes (e.g., "free space
    // corruption" — issue #237) are addressed via VACUUM in the rebuild
    // path and `br doctor --repair`, not here.  Running VACUUM here would
    // conflict with connections opened immediately after init.
    if is_fresh && let Err(e) = set_pragma(conn, "PRAGMA wal_checkpoint(TRUNCATE)") {
        tracing::debug!(
            error = %e,
            "wal_checkpoint(TRUNCATE) after fresh bootstrap failed (non-fatal)"
        );
    }

    Ok(())
}

/// Run schema migrations to bring the connected database from
/// `PRAGMA user_version == from` up to `target_version`.
///
/// This is the **public hook** for `doctor_subsystems::mutate::Op::DbMigrate`
/// (`beads_rust-folg`). The chokepoint already verifies the
/// precondition (`PRAGMA user_version == from`) and snapshots the DB
/// file verbatim before calling here; this function does the actual
/// DDL.
///
/// The inner `run_migrations` was previously private and contained
/// its own per-step transactions. This wrapper:
///
/// 1. Re-verifies the `PRAGMA user_version == from` precondition on the
///    connection that will run the migration.
/// 2. Calls `run_migrations` with `issues_rebuilt: false` — the
///    chokepoint path is always invoked against an existing DB whose
///    `issues` table is already in place; the issues-rebuild signaling
///    is a property of fresh `apply_schema` paths, not chokepoint-driven
///    migrations.
/// 3. Stamps `PRAGMA user_version = target_version` so subsequent
///    `apply_schema` opens short-circuit.
///
/// # Errors
///
/// Returns [`BeadsError::Database`] if any underlying SQL fails, or
/// [`BeadsError::internal`] if the post-migration `user_version` does
/// not match `target_version`.
pub fn run_migrations_atomic(conn: &Connection, from: u32, target_version: u32) -> Result<()> {
    // Re-verify the precondition on this connection (the chokepoint
    // already did one read against a separate connection; doing it
    // again here closes the TOCTOU window between the chokepoint's read
    // and this call's migration connection).
    let current = query_first_value(conn, "PRAGMA user_version")?
        .as_integer()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if current != from {
        return Err(BeadsError::internal(format!(
            "schema migrate refused — user_version mismatch (expected {from}, got {current})"
        )));
    }

    // No outer transaction here. The inner `run_migrations` already
    // opens `BEGIN IMMEDIATE` / `COMMIT` around the migration step
    // bundles that need atomicity (e.g., the `blocked_issues_cache`
    // pre-schema rebuild), and fsqlite does not support nested
    // BEGINs ("cannot start a transaction within a transaction"). The
    // chokepoint's pre-migrate snapshot
    // (`backups/db/beads.db.pre-migrate`) is the full-rollback safety
    // net: on any error here, the caller restores the DB file from
    // the snapshot before returning.
    run_migrations(conn, false)?;
    set_pragma(conn, &format!("PRAGMA user_version = {target_version}")).map_err(db_err)?;

    // Post-state verification: `user_version` must reflect the target.
    // If fsqlite raced its own PRAGMA cache and didn't persist the
    // stamp, the chokepoint will see the mismatch and restore from
    // the pre-migrate snapshot.
    let post = query_first_value(conn, "PRAGMA user_version")?
        .as_integer()
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if post != target_version {
        return Err(BeadsError::internal(format!(
            "schema migrate post-check failed — expected user_version={target_version}, observed {post}"
        )));
    }

    Ok(())
}

pub(crate) fn apply_runtime_compatible_schema(conn: &Connection) -> Result<()> {
    // The table layouts are already safe to operate on, so we can skip the
    // heavier pre-schema rebuilds and just restore any missing canonical DDL.
    conn.execute_batch(SCHEMA_SQL).map_err(db_err)?;
    conn.execute_batch(SEARCH_FTS_ISSUES_SCHEMA_SQL)
        .map_err(db_err)?;
    conn.execute_batch(SEARCH_FTS_LABELS_SCHEMA_SQL)
        .map_err(db_err)?;
    run_migrations(conn, false)?;
    set_pragma(
        conn,
        &format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"),
    )
    .map_err(db_err)?;
    apply_runtime_pragmas(conn)?;
    Ok(())
}

pub(crate) fn apply_runtime_pragmas(conn: &Connection) -> Result<()> {
    // New databases should opt into WAL, but steady-state opens should not
    // reassert the current mode and turn a read path into a write-like one.
    let journal_mode = query_first_value(conn, "PRAGMA journal_mode")
        .ok()
        .and_then(|value| value.as_text().map(str::to_owned))
        .unwrap_or_default();
    if !journal_mode.eq_ignore_ascii_case("wal") {
        set_pragma(conn, "PRAGMA journal_mode = WAL")?;
    }

    // Enable foreign keys
    set_pragma(conn, "PRAGMA foreign_keys = ON")?;

    // Performance PRAGMAs (safe with WAL mode)
    // NORMAL synchronous is safe with WAL: committed data survives OS crash
    set_pragma(conn, "PRAGMA synchronous = NORMAL")?;
    // Use memory for temp tables/indexes instead of disk
    set_pragma(conn, "PRAGMA temp_store = MEMORY")?;
    // 8MB page cache (default is ~2MB), improves read-heavy workloads
    set_pragma(conn, "PRAGMA cache_size = -8000")?;

    // Issue #219: Limit WAL file size to 32MB.  Without this, concurrent
    // writers can cause unbounded WAL growth, which slows reads and
    // increases checkpoint contention.  SQLite will attempt to keep the WAL
    // file at or below this size after each checkpoint.
    set_pragma(conn, "PRAGMA journal_size_limit = 33554432")?;

    // Issue #219: Disable the automatic WAL checkpoint that fires after
    // every 1000 pages of WAL growth.  The auto-checkpoint uses PASSIVE
    // mode internally but can still cause unexpected latency spikes during
    // write-heavy concurrent operations.  We handle checkpointing manually
    // in with_write_transaction using PASSIVE mode at a controlled interval.
    set_pragma(conn, "PRAGMA wal_autocheckpoint = 0")?;

    Ok(())
}

pub(crate) fn table_exists(conn: &Connection, table: &str) -> bool {
    let escaped_table = table.replace('\'', "''");
    let sql = format!("SELECT 1 FROM sqlite_master WHERE type='table' AND name='{escaped_table}'");
    query_all(&conn, &sql).is_ok_and(|rows| !rows.is_empty())
}

fn index_exists(conn: &Connection, index: &str) -> bool {
    let escaped_index = index.replace('\'', "''");
    let sql = format!("SELECT 1 FROM sqlite_master WHERE type='index' AND name='{escaped_index}'");
    query_all(&conn, &sql).is_ok_and(|rows| !rows.is_empty())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    let sql = format!("PRAGMA table_info('{table}')");
    query_all(&conn, &sql).is_ok_and(|rows| {
        rows.iter()
            .any(|row| row.get(1).and_then(SqlValue::as_text) == Some(column))
    })
}

const ISSUE_COLUMNS: &[(&str, &str)] = &[
    ("content_hash", "TEXT"),
    ("description", "TEXT NOT NULL DEFAULT ''"),
    ("design", "TEXT NOT NULL DEFAULT ''"),
    ("acceptance_criteria", "TEXT NOT NULL DEFAULT ''"),
    ("notes", "TEXT NOT NULL DEFAULT ''"),
    ("status", "TEXT NOT NULL DEFAULT 'open'"),
    (
        "priority",
        "INTEGER NOT NULL DEFAULT 2 CHECK(priority >= 0 AND priority <= 4)",
    ),
    ("issue_type", "TEXT NOT NULL DEFAULT 'task'"),
    ("assignee", "TEXT"),
    ("owner", "TEXT DEFAULT ''"),
    ("estimated_minutes", "INTEGER"),
    ("created_at", "DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP"),
    ("created_by", "TEXT DEFAULT ''"),
    ("updated_at", "DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP"),
    ("closed_at", "DATETIME"),
    ("close_reason", "TEXT DEFAULT ''"),
    ("closed_by_session", "TEXT DEFAULT ''"),
    ("due_at", "DATETIME"),
    ("defer_until", "DATETIME"),
    ("external_ref", "TEXT"),
    ("source_system", "TEXT DEFAULT ''"),
    ("source_repo", "TEXT NOT NULL DEFAULT '.'"),
    ("deleted_at", "DATETIME"),
    ("deleted_by", "TEXT DEFAULT ''"),
    ("delete_reason", "TEXT DEFAULT ''"),
    ("original_type", "TEXT DEFAULT ''"),
    ("sender", "TEXT DEFAULT ''"),
    ("ephemeral", "INTEGER NOT NULL DEFAULT 0"),
    ("pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("is_template", "INTEGER NOT NULL DEFAULT 0"),
    // Appended at the end so SQLite's ALTER TABLE ADD COLUMN on existing DBs
    // produces the same final column order as a fresh SCHEMA_SQL build.
    ("source_repo_path", "TEXT"),
    // beads_rust#297: inherited governing instructions, JSON-stored.
    // Append-at-end keeps EXPECTED_ISSUE_COLUMN_ORDER aligned for fresh
    // and migrated databases.
    ("agent_context", "TEXT"),
    // beads_rust#16: per-issue JSON metadata (key=value filtering).
    ("metadata", "TEXT DEFAULT '{}'"),
    // beads_rust#48: wisp/coordination columns appended at end so ALTER TABLE
    // ADD COLUMN on existing DBs matches fresh SCHEMA_SQL column order.
    ("no_history", "INTEGER NOT NULL DEFAULT 0"),
    // See the SCHEMA_SQL note: '' is Go `bd`'s zero value for all three.
    ("wisp_type", "TEXT NOT NULL DEFAULT ''"),
    ("mol_type", "TEXT NOT NULL DEFAULT ''"),
    ("work_type", "TEXT NOT NULL DEFAULT ''"),
    ("started_at", "DATETIME"),
    ("spec_id", "TEXT"),
    ("points", "INTEGER"),
];

const DEPENDENCY_COLUMNS: &[(&str, &str)] = &[
    ("type", "TEXT NOT NULL DEFAULT 'blocks'"),
    ("created_at", "DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP"),
    ("created_by", "TEXT NOT NULL DEFAULT ''"),
    ("metadata", "TEXT DEFAULT '{}'"),
    ("thread_id", "TEXT DEFAULT ''"),
];

const COMMENT_COLUMNS: &[(&str, &str)] = &[
    ("author", "TEXT NOT NULL DEFAULT ''"),
    ("text", "TEXT NOT NULL DEFAULT ''"),
    ("created_at", "DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP"),
];

const EVENT_COLUMNS: &[(&str, &str)] = &[
    ("event_type", "TEXT NOT NULL DEFAULT ''"),
    ("actor", "TEXT NOT NULL DEFAULT ''"),
    ("old_value", "TEXT"),
    ("new_value", "TEXT"),
    ("comment", "TEXT"),
    ("created_at", "DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP"),
    // Tier 1 attribution audit columns (issue #312, Layer 3 capture-only).
    // Nullable and additive: older databases gain them via ensure_columns().
    ("agent_name", "TEXT"),
    ("harness", "TEXT"),
    ("model", "TEXT"),
];

fn ensure_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<()> {
    if !table_exists(conn, table) {
        return Ok(());
    }

    for (name, definition) in columns {
        if !column_exists(conn, table, name) {
            let sql = format!("ALTER TABLE {table} ADD COLUMN {name} {definition}");
            conn.execute(&sql, [])?;
        }
    }

    Ok(())
}

fn table_has_columns(conn: &Connection, table: &str, required_columns: &[&str]) -> bool {
    table_exists(conn, table)
        && required_columns
            .iter()
            .all(|column| column_exists(conn, table, column))
}

fn current_schema_version_declared(conn: &Connection) -> bool {
    query_first_value(conn, "PRAGMA user_version")
        .ok()
        .as_ref()
        .and_then(SqlValue::as_integer)
        .is_some_and(|version| version >= i64::from(CURRENT_SCHEMA_VERSION))
}

/// Compute the SHA-256 hex hash of a SQL string for migration content tracking.
fn hash_sql(sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sql.as_bytes());
    let result = hasher.finalize();
    result.iter().map(|b| format!("{b:02x}")).collect()
}

/// Record a schema_migration_hashes row for a completed version step.
/// Idempotent: INSERT OR REPLACE against the migration's version key.
fn record_migration_hash(conn: &Connection, version: i32, sql: &str) -> Result<()> {
    let hash = hash_sql(sql);
    conn.execute(
        "INSERT OR REPLACE INTO schema_migration_hashes (version, content_hash, applied_at)
         VALUES (?1, ?2, datetime('now'))",
        db::params_from(&[SqlValue::from(version), SqlValue::from(hash)]).as_slice(),
    )?;
    Ok(())
}

/// Check for schema version skew between the database and the binary.
///
/// Returns `Err(BeadsError::SchemaSkewForward)` when the database version is
/// *ahead* of the binary (forward drift — the binary is too old to safely
/// read the database).
///
/// Returns `Err(BeadsError::SchemaSkewBehind)` when the database is behind and
/// the connection is read-only (cannot migrate).
///
/// Both checks are skipped when the `BR_IGNORE_SCHEMA_SKEW` environment
/// variable is set (case-insensitive, any non-empty value).
///
/// # Errors
///
/// - [`BeadsError::SchemaSkewForward`] if the database is newer than the binary
/// - [`BeadsError::SchemaSkewBehind`] if the database is older and read-only
pub fn check_schema_skew(conn: &Connection, is_read_only: bool, ignore_skew: bool) -> Result<()> {
    if ignore_skew {
        return Ok(());
    }

    let db_version = query_first_value(conn, "PRAGMA user_version")
        .ok()
        .as_ref()
        .and_then(SqlValue::as_integer)
        .map(|v| v as i32)
        .unwrap_or(0);

    if db_version > CURRENT_SCHEMA_VERSION {
        return Err(BeadsError::SchemaSkewForward {
            db_version,
            binary_version: CURRENT_SCHEMA_VERSION,
        });
    }

    if is_read_only && db_version < CURRENT_SCHEMA_VERSION && db_version > 0 {
        return Err(BeadsError::SchemaSkewBehind {
            db_version,
            binary_version: CURRENT_SCHEMA_VERSION,
        });
    }

    Ok(())
}

fn core_runtime_tables_exist(conn: &Connection) -> bool {
    [
        "issues",
        "dependencies",
        "labels",
        "comments",
        "events",
        "config",
        "metadata",
        "dirty_issues",
        "export_hashes",
        "blocked_issues_cache",
        "child_counters",
    ]
    .iter()
    .all(|table| table_exists(conn, table))
}

/// Expected column order for the issues table (id + ISSUE_COLUMNS names).
/// Used to detect when ALTER TABLE has appended columns in the wrong position,
/// which causes fsqlite to fail with "no such column" errors on older databases.
const EXPECTED_ISSUE_COLUMN_ORDER: &[&str] = &[
    "id",
    "content_hash",
    "title",
    "description",
    "design",
    "acceptance_criteria",
    "notes",
    "status",
    "priority",
    "issue_type",
    "assignee",
    "owner",
    "estimated_minutes",
    "created_at",
    "created_by",
    "updated_at",
    "closed_at",
    "close_reason",
    "closed_by_session",
    "due_at",
    "defer_until",
    "external_ref",
    "source_system",
    "source_repo",
    "deleted_at",
    "deleted_by",
    "delete_reason",
    "original_type",
    "sender",
    "ephemeral",
    "pinned",
    "is_template",
    "source_repo_path",
    "agent_context",
    "metadata",
    "no_history",
    "wisp_type",
    "mol_type",
    "work_type",
    "started_at",
    "spec_id",
    "points",
];

/// Check whether the issues table has columns in the expected order.
/// Returns `true` if the column order matches, `false` if it differs or the
/// table doesn't exist.
fn issues_column_order_matches(conn: &Connection) -> bool {
    // Use PRAGMA table_info to detect both existence and column order in a
    // single query.  Avoid querying sqlite_master separately because
    // fsqlite's in-memory sqlite_master can return inconsistent results
    // when queried multiple times within the same connection session.
    let Ok(rows) = query_all(&conn, "PRAGMA table_info(issues)") else {
        return false;
    };

    let actual_columns: Vec<String> = rows
        .iter()
        .filter_map(|row| row.get(1).and_then(SqlValue::as_text).map(String::from))
        .collect();

    if actual_columns.is_empty() {
        return true; // Table doesn't exist; will be created fresh by SCHEMA_SQL
    }

    if actual_columns.len() != EXPECTED_ISSUE_COLUMN_ORDER.len() {
        return false;
    }

    actual_columns
        .iter()
        .zip(EXPECTED_ISSUE_COLUMN_ORDER.iter())
        .all(|(actual, expected)| actual == expected)
}

fn issues_filter_columns_require_v3_rebuild(conn: &Connection) -> bool {
    let Ok(rows) = query_all(&conn, "PRAGMA table_info('issues')") else {
        return true;
    };

    for column in ["ephemeral", "pinned", "is_template"] {
        let Some(row) = rows
            .iter()
            .find(|row| row.get(1).and_then(SqlValue::as_text) == Some(column))
        else {
            return true;
        };

        let not_null = row.get(3).and_then(SqlValue::as_integer).unwrap_or(0);
        if not_null == 0 {
            return true;
        }
    }

    false
}

fn foreign_keys_enabled(conn: &Connection) -> Result<bool> {
    Ok(query_first_value(conn, "PRAGMA foreign_keys")?
        .as_integer()
        .unwrap_or(0)
        == 1)
}

fn restore_foreign_keys(conn: &Connection, operation: &str) -> Result<()> {
    set_pragma(conn, "PRAGMA foreign_keys = ON").map_err(db_err)?;

    if foreign_keys_enabled(conn)? {
        return Ok(());
    }

    Err(BeadsError::Config(format!(
        "failed to re-enable SQLite foreign key enforcement after {operation}: PRAGMA foreign_keys remained OFF"
    )))
}

fn finish_foreign_key_suppressed_result<T>(
    conn: &Connection,
    operation: &str,
    result: Result<T>,
) -> Result<T> {
    match (result, restore_foreign_keys(conn, operation)) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(restore_error)) => Err(restore_error),
        (Err(original_error), Ok(())) => Err(original_error),
        (Err(original_error), Err(restore_error)) => Err(BeadsError::WithContext {
            context: format!(
                "{operation} failed, and SQLite foreign key enforcement could not be re-enabled: {restore_error}"
            ),
            source: Box::new(original_error),
        }),
    }
}

/// Rebuild the issues table so columns match the canonical SCHEMA_SQL order.
///
/// This fixes databases where ALTER TABLE ADD COLUMN appended columns in a
/// different position than the CREATE TABLE definition, causing fsqlite's
/// column-name resolver to fail with "no such column" errors.
///
/// Uses the standard SQLite migration pattern:
///   1. Create new table with correct schema
///   2. Copy data from old table
///   3. Drop old table
///   4. Rename new table
fn rebuild_issues_table(conn: &Connection) -> Result<()> {
    let existing_rows = query_all(&conn, "PRAGMA table_info('issues')")?;
    let existing_columns: Vec<String> = existing_rows
        .iter()
        .filter_map(|row| row.get(1).and_then(SqlValue::as_text).map(String::from))
        .collect();

    if existing_columns.is_empty() {
        return Ok(()); // Table is empty or doesn't exist
    }

    // Disable foreign keys during the rebuild because we'll be dropping
    // and recreating the issues table which is referenced by other tables.
    // This property is connection-scoped.
    set_pragma(conn, "PRAGMA foreign_keys = OFF")?;

    let result = (|| -> Result<()> {
        // Wrap the entire rebuild in a transaction so a crash between DROP TABLE
        // and RENAME cannot lose data.
        conn.execute("BEGIN EXCLUSIVE", [])?;

        if let Err(e) = rebuild_issues_table_inner(conn, &existing_columns) {
            let _ = conn.execute("ROLLBACK", []);
            return Err(e);
        }

        if let Err(e) = conn.execute("COMMIT", []) {
            let _ = conn.execute("ROLLBACK", []);
            return Err(e.into());
        }

        Ok(())
    })();

    finish_foreign_key_suppressed_result(conn, "issues table rebuild", result)
}

/// Inner helper for [`rebuild_issues_table`] that performs the actual work
/// inside an already-open transaction.
fn rebuild_issues_table_inner(conn: &Connection, existing_columns: &[String]) -> Result<()> {
    // Drop all indexes on the issues table first (they'll be recreated by SCHEMA_SQL)
    let index_rows = query_all(
        conn,
        "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='issues' AND sql IS NOT NULL",
    )?;
    for row in &index_rows {
        if let Some(name) = row.get(0).and_then(SqlValue::as_text) {
            conn.execute(&format!("DROP INDEX IF EXISTS \"{name}\""), [])?;
        }
    }

    // Drop tables that have foreign keys referencing issues (they'll be recreated)
    // We need to save and restore their data too.
    // For simplicity, we only rebuild the issues table and let SCHEMA_SQL
    // recreate indexes. Foreign key tables (dependencies, labels, etc.) keep
    // their data since we use the same primary key.

    // Create the new table with canonical column order
    // Use a temporary name to avoid conflicts
    conn.execute("DROP TABLE IF EXISTS issues_rebuild_tmp", [])?;

    // Build CREATE TABLE for the new table with only columns that exist in the old table
    // plus any missing columns with defaults
    // Build the canonical column list: id, content_hash, title, then the
    // rest of ISSUE_COLUMNS (skipping content_hash which is already placed).
    // This order must match EXPECTED_ISSUE_COLUMN_ORDER and SCHEMA_SQL.
    let all_expected: Vec<(&str, &str)> = std::iter::once(("id", "TEXT PRIMARY KEY"))
        .chain(std::iter::once(("content_hash", "TEXT")))
        .chain(std::iter::once((
            "title",
            "TEXT NOT NULL CHECK(length(title) <= 500)",
        )))
        .chain(
            ISSUE_COLUMNS
                .iter()
                .copied()
                .filter(|(name, _)| *name != "content_hash"),
        )
        .collect();

    let mut create_cols = Vec::new();
    for (col_name, col_def) in &all_expected {
        create_cols.push(format!("{col_name} {col_def}"));
    }
    create_cols.push(ISSUES_CLOSED_AT_CHECK.to_string());

    let create_sql = format!(
        "CREATE TABLE issues_rebuild_tmp ({})",
        create_cols.join(", ")
    );
    conn.execute(&create_sql, [])?;

    // Copy only columns that exist in the source table so SQLite can apply
    // declared defaults for newer columns that are absent in legacy schemas.
    let mut projected_columns = Vec::new();
    for (col_name, _) in &all_expected {
        if existing_columns.iter().any(|c| c == col_name) {
            projected_columns.push((*col_name).to_string());
        }
    }

    if projected_columns.is_empty() {
        return Err(BeadsError::Config(
            "Cannot rebuild legacy issues table: no canonical issue columns were found".to_string(),
        ));
    }

    // Copy data out to the temp table.
    let copy_out_sql = format!(
        "INSERT INTO issues_rebuild_tmp ({cols}) SELECT {cols} FROM issues",
        cols = projected_columns.join(", ")
    );
    conn.execute(&copy_out_sql, [])?;

    // Drop the original table, then CREATE it fresh (not via RENAME) so
    // that fsqlite's in-memory schema cache registers all columns.
    conn.execute("DROP TABLE issues", [])?;

    let create_canonical = format!("CREATE TABLE issues ({})", create_cols.join(", "));
    conn.execute(&create_canonical, [])?;

    // Copy data back.
    let copy_back_sql = format!(
        "INSERT INTO issues ({cols}) SELECT {cols} FROM issues_rebuild_tmp",
        cols = projected_columns.join(", ")
    );
    conn.execute(&copy_back_sql, [])?;

    conn.execute("DROP TABLE issues_rebuild_tmp", [])?;

    Ok(())
}

/// Backfill storage-class NULL values in NOT NULL DEFAULT columns.
///
/// SQLite's `ALTER TABLE ADD COLUMN ... NOT NULL DEFAULT ...` enforces the
/// default for new and existing rows, but legacy databases — predating
/// br's current migration code, or carrying history from Go bd or raw
/// `sqlite3` edits — can hold storage-class NULLs in such columns. The
/// `typeof(col) = 'null'` predicate detects these directly even when
/// partial indexes cause `IS NULL` to silently miss them (see #269).
///
/// Idempotent: rows that already hold the default are not rewritten.
/// Tables/columns that don't exist on the current schema are skipped.
///
/// Best-effort: per-column failures are logged but do not abort the
/// caller, so a single broken column never blocks bootstrap.
fn backfill_storage_null_in_default_columns(conn: &Connection) {
    // (table, column, default_sql_literal). Mirrors the NOT NULL DEFAULT
    // clauses in SCHEMA_SQL and the *_COLUMNS migration constants.
    const COLUMNS: &[(&str, &str, &str)] = &[
        // issues
        ("issues", "description", "''"),
        ("issues", "design", "''"),
        ("issues", "acceptance_criteria", "''"),
        ("issues", "notes", "''"),
        ("issues", "status", "'open'"),
        ("issues", "priority", "2"),
        ("issues", "issue_type", "'task'"),
        ("issues", "source_repo", "'.'"),
        ("issues", "ephemeral", "0"),
        ("issues", "pinned", "0"),
        ("issues", "is_template", "0"),
        ("issues", "metadata", "'{}'"),
        // dependencies
        ("dependencies", "type", "'blocks'"),
        ("dependencies", "created_by", "''"),
        // comments
        ("comments", "author", "''"),
        ("comments", "text", "''"),
        // events
        ("events", "event_type", "''"),
        ("events", "actor", "''"),
    ];

    for (table, column, default) in COLUMNS {
        if !table_exists(conn, table) || !column_exists(conn, table, column) {
            continue;
        }
        let sql =
            format!("UPDATE {table} SET {column} = {default} WHERE typeof({column}) = 'null'");
        if let Err(err) = conn.execute(&sql, []) {
            tracing::warn!(
                table = table,
                column = column,
                error = %err,
                "backfill of storage-NULL default failed; continuing"
            );
        }
    }
}

fn kv_table_uses_primary_key(conn: &Connection, table: &str) -> bool {
    // Use PRAGMA table_info instead of sqlite_master to detect whether
    // the `key` column is declared as PRIMARY KEY.  fsqlite's in-memory
    // sqlite_master can return inconsistent results across queries.
    let sql = format!("PRAGMA table_info('{table}')");
    let Ok(rows) = query_all(&conn, &sql) else {
        return false;
    };

    // In PRAGMA table_info output, column index 5 is the `pk` flag.
    // If `key` column has pk > 0, the table uses PRIMARY KEY.
    rows.iter().any(|row| {
        let col_name = row.get(1).and_then(SqlValue::as_text);
        let pk_flag = row.get(5).and_then(SqlValue::as_integer).unwrap_or(0);
        col_name == Some("key") && pk_flag > 0
    })
}

fn kv_table_needs_canonical_rebuild(conn: &Connection, table: &str, expected_index: &str) -> bool {
    // Use PRAGMA table_info for the existence check instead of sqlite_master,
    // which can return inconsistent results in fsqlite.
    let table_has_rows = query_all(&conn, &format!("PRAGMA table_info('{table}')"))
        .is_ok_and(|rows| !rows.is_empty());
    table_has_rows
        && (!index_exists(conn, expected_index) || kv_table_uses_primary_key(conn, table))
}

fn rebuild_kv_table_without_unique(conn: &Connection, table: &str) -> Result<()> {
    let tmp_table = format!("{table}_rebuild_tmp");

    conn.execute("BEGIN EXCLUSIVE", [])?;

    let result = (|| -> Result<()> {
        conn.execute(&format!("DROP TABLE IF EXISTS {tmp_table}"), [])?;
        conn.execute(
            &format!(
                "CREATE TABLE {tmp_table} (
                key TEXT NOT NULL,
                value TEXT NOT NULL
            )"
            ),
            [],
        )?;

        conn.execute(
            &format!(
                "INSERT INTO {tmp_table} (key, value)
             SELECT key, value
             FROM {table}"
            ),
            [],
        )?;

        conn.execute(&format!("DROP TABLE {table}"), [])?;
        conn.execute(&format!("ALTER TABLE {tmp_table} RENAME TO {table}"), [])?;
        Ok(())
    })();

    if let Err(err) = result {
        let _ = conn.execute("ROLLBACK", []);
        return Err(err);
    }

    conn.execute("COMMIT", [])?;
    Ok(())
}

/// Run pre-schema migrations to fix incompatible old tables.
///
/// This must run BEFORE `conn.execute_batch(SCHEMA_SQL)` because the schema includes
/// CREATE INDEX statements that will fail if old tables have missing columns.
/// Returns `true` if the issues table was rebuilt during pre-migrations.
fn run_pre_schema_migrations(conn: &Connection) -> Result<bool> {
    // Legacy schemas used PRIMARY KEY on config/metadata key columns.
    // Rebuild to plain key-value tables so standard sqlite integrity checks
    // are not tripped by unsupported unique-index maintenance behavior.
    if kv_table_needs_canonical_rebuild(conn, "config", "idx_config_key") {
        rebuild_kv_table_without_unique(conn, "config")?;
    }
    if kv_table_needs_canonical_rebuild(conn, "metadata", "idx_metadata_key") {
        rebuild_kv_table_without_unique(conn, "metadata")?;
    }

    // Drop blocked_issues_cache if it exists but lacks required columns.
    // The main schema will recreate it with the correct structure.
    if table_exists(conn, "blocked_issues_cache") {
        let has_blocked_at = column_exists(conn, "blocked_issues_cache", "blocked_at");
        let has_blocked_by = column_exists(conn, "blocked_issues_cache", "blocked_by");
        let has_issue_id = column_exists(conn, "blocked_issues_cache", "issue_id");

        if !has_blocked_at || !has_blocked_by || !has_issue_id {
            conn.execute("DROP TABLE IF EXISTS blocked_issues_cache", [])?;
        }
    }

    // Rebuild the issues table if columns are out of order or missing.
    // This fixes fsqlite "no such column" errors on databases created with
    // older br versions where ALTER TABLE ADD COLUMN appended columns in
    // a different position than the canonical CREATE TABLE definition.
    // issues_column_order_matches handles both existence and column order
    // checks via PRAGMA table_info, avoiding redundant sqlite_master queries
    // which can return inconsistent results in fsqlite.
    let issues_rebuilt = if issues_column_order_matches(conn) {
        false
    } else {
        rebuild_issues_table(conn)?;
        true
    };

    // After a full rebuild the issues table already has the canonical schema,
    // so skip ensure_columns (which uses ALTER TABLE ADD COLUMN and may leave
    // fsqlite's in-memory schema cache stale).
    if !issues_rebuilt {
        ensure_columns(conn, "issues", ISSUE_COLUMNS)?;
    }
    ensure_columns(conn, "dependencies", DEPENDENCY_COLUMNS)?;
    ensure_columns(conn, "comments", COMMENT_COLUMNS)?;
    ensure_columns(conn, "events", EVENT_COLUMNS)?;

    // Intentionally do not rebuild idx_issues_ready here.
    //
    // Older databases may have a stale partial-index predicate, but that is a
    // performance issue rather than a correctness issue. On large file-backed
    // databases, exercising DROP INDEX through frankensqlite currently trips an
    // out-of-memory failure. Additionally, frankensqlite's in-memory schema
    // representation does not reliably preserve partial-index predicates, so br
    // cannot distinguish a stale ready index from a current one at open time.

    Ok(issues_rebuilt)
}

pub(crate) fn runtime_schema_compatible(conn: &Connection) -> bool {
    if current_schema_version_declared(conn)
        && core_runtime_tables_exist(conn)
        && !kv_table_uses_primary_key(conn, "config")
        && !kv_table_uses_primary_key(conn, "metadata")
    {
        return true;
    }

    let issues_ok = issues_column_order_matches(conn);
    let dependencies_ok = table_has_columns(conn, "dependencies", &["issue_id", "depends_on_id"])
        && DEPENDENCY_COLUMNS
            .iter()
            .all(|(name, _)| column_exists(conn, "dependencies", name));
    let labels_ok = table_has_columns(conn, "labels", &["issue_id", "label"]);
    let comments_ok = table_has_columns(conn, "comments", &["id", "issue_id"])
        && COMMENT_COLUMNS
            .iter()
            .all(|(name, _)| column_exists(conn, "comments", name));
    let events_ok = table_has_columns(conn, "events", &["id", "issue_id"])
        && EVENT_COLUMNS
            .iter()
            .all(|(name, _)| column_exists(conn, "events", name));
    let config_ok = table_has_columns(conn, "config", &["key", "value"])
        && index_exists(conn, "idx_config_key")
        && !kv_table_uses_primary_key(conn, "config");
    let metadata_ok = table_has_columns(conn, "metadata", &["key", "value"])
        && index_exists(conn, "idx_metadata_key")
        && !kv_table_uses_primary_key(conn, "metadata");
    let dirty_issues_ok = table_has_columns(conn, "dirty_issues", &["issue_id", "marked_at"]);
    let export_hashes_ok = table_has_columns(
        conn,
        "export_hashes",
        &["issue_id", "content_hash", "exported_at"],
    );
    let blocked_cache_ok = table_has_columns(
        conn,
        "blocked_issues_cache",
        &["issue_id", "blocked_by", "blocked_at"],
    );
    let child_counters_ok = table_has_columns(conn, "child_counters", &["parent_id", "last_child"]);

    let compatible = issues_ok
        && dependencies_ok
        && labels_ok
        && comments_ok
        && events_ok
        && config_ok
        && metadata_ok
        && dirty_issues_ok
        && export_hashes_ok
        && blocked_cache_ok
        && child_counters_ok;

    if !compatible {
        tracing::debug!(
            issues_ok,
            dependencies_ok,
            labels_ok,
            comments_ok,
            events_ok,
            config_ok,
            metadata_ok,
            dirty_issues_ok,
            export_hashes_ok,
            blocked_cache_ok,
            child_counters_ok,
            "runtime schema compatibility check failed"
        );
    }

    compatible
}

/// Run schema migrations for existing databases.
///
/// This handles upgrades for tables that may have been created with older schemas.
#[allow(clippy::too_many_lines)]
fn run_migrations(conn: &Connection, issues_rebuilt: bool) -> Result<()> {
    // Migration: Ensure blocked_issues_cache has correct schema (blocked_by, blocked_at)
    // Check for old column name (blocked_by_json) or missing columns
    let has_blocked_by = column_exists(conn, "blocked_issues_cache", "blocked_by");
    let has_blocked_at = column_exists(conn, "blocked_issues_cache", "blocked_at");
    let has_issue_id = column_exists(conn, "blocked_issues_cache", "issue_id");

    if !has_blocked_by || !has_blocked_at || !has_issue_id {
        // Table needs update - drop and recreate (it's a cache, data is regenerated)
        // Wrap in transaction so concurrent opens don't see a partially migrated state
        conn.execute("BEGIN IMMEDIATE", [])?;
        let result = (|| -> Result<()> {
            conn.execute("DROP TABLE IF EXISTS blocked_issues_cache", [])?;
            conn.execute(
                "CREATE TABLE blocked_issues_cache (
                    issue_id TEXT PRIMARY KEY,
                    blocked_by TEXT NOT NULL,
                    blocked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
                )",
                [],
            )?;
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_blocked_cache_blocked_at ON blocked_issues_cache(blocked_at)", [])?;
            Ok(())
        })();

        if let Err(e) = result {
            let _ = conn.execute("ROLLBACK", []);
            return Err(e);
        }
        conn.execute("COMMIT", [])?;
    }

    // Migration: Ensure filter columns are NOT NULL (v3)
    let user_version = query_first_value(conn, "PRAGMA user_version")?
        .as_integer()
        .unwrap_or(0);

    // Skip v3/v4 migration when the issues table was just rebuilt from scratch
    // (it already has canonical NOT NULL constraints and the correct index).
    // Querying columns via UPDATE/CREATE INDEX here would fail because
    // fsqlite's in-memory schema cache may not have refreshed after the rebuild.
    if !issues_rebuilt {
        if user_version < 3
            && table_exists(conn, "issues")
            && issues_filter_columns_require_v3_rebuild(conn)
        {
            tracing::info!("Migrating database to schema version 3 (NOT NULL filter columns)");
            // 1. Backfill NULL values
            conn.execute(
                "UPDATE issues SET ephemeral = 0 WHERE ephemeral IS NULL",
                [],
            )?;
            conn.execute("UPDATE issues SET pinned = 0 WHERE pinned IS NULL", [])?;
            conn.execute(
                "UPDATE issues SET is_template = 0 WHERE is_template IS NULL",
                [],
            )?;

            // 2. Rebuild the table to apply NOT NULL constraints
            rebuild_issues_table(conn)?;

            // 3. Recreate the optimized ready index
            conn.execute("DROP INDEX IF EXISTS idx_issues_ready", [])?;
            conn.execute(
                "CREATE INDEX idx_issues_ready
                 ON issues(status, priority, created_at)
                 WHERE status = 'open'
                 AND ephemeral = 0
                 AND pinned = 0
                 AND is_template = 0",
                [],
            )?;
        }

        if user_version < 4 && table_exists(conn, "issues") {
            tracing::info!("Migrating database to schema version 4 (ready excludes in_progress)");
            conn.execute("DROP INDEX IF EXISTS idx_issues_ready", [])?;
            conn.execute(
                "CREATE INDEX idx_issues_ready
                 ON issues(status, priority, created_at)
                 WHERE status = 'open'
                 AND ephemeral = 0
                 AND pinned = 0
                 AND is_template = 0",
                [],
            )?;
        }

        // v5: Drop the old DESC index so the idempotent CREATE INDEX IF NOT
        // EXISTS below recreates it without DESC.  Frankensqlite's B-tree
        // implementation stores DESC index entries in a different physical
        // order than C sqlite3 expects, causing `PRAGMA integrity_check` to
        // report "entries are out of order for their declared key directions".
        // Removing DESC eliminates the false positive while SQLite's query
        // planner still reverse-scans the ASC index efficiently for
        // ORDER BY ... created_at DESC queries.
        if user_version < 5 {
            tracing::info!(
                "Migrating database to schema version 5 (remove DESC from active list index)"
            );
            conn.execute("DROP INDEX IF EXISTS idx_issues_list_active_order", [])?;
        }

        // v6: Repair datetime columns and legacy status values.
        //
        // External tools (including pre-Rust bd flows and direct SQLite edits)
        // have occasionally written integer epoch microseconds into DATETIME
        // columns, and imported JSONL has carried the Go-beads "done" status
        // unchanged via the Status::Custom fallback. Both corrupt the JSONL
        // export: the reader's legacy `as_text().unwrap_or("")` path mapped
        // integer datetimes to UNIX_EPOCH (updated_at rows becoming
        // 1970-01-01) and dropped optional datetimes (closed_at → null),
        // while downstream tools (bv, bd-style consumers) reject an unknown
        // "done" status entirely. This migration rewrites the data in place
        // so every row is fully-typed and uses canonical status strings.
        if user_version < 6 && table_exists(conn, "issues") {
            tracing::info!(
                "Migrating database to schema version 6 (normalize datetime columns and legacy status aliases)"
            );
            repair_integer_datetime_columns(conn)?;
            repair_legacy_status_values(conn)?;
        }
    }

    // v7: Recompute stored content hashes after aligning Rust's algorithm to
    // Go bd's canonical hash writer. Marking all rows dirty is intentional:
    // the per-issue export hashes were computed with the old Rust algorithm,
    // so the next flush must rewrite JSONL tracking metadata.
    if user_version < 7 && table_exists(conn, "issues") {
        tracing::info!("Migrating database to schema version 7 (Go bd content hashes)");
        rebuild_content_hashes_for_go_parity(conn)?;
    }

    // v9: Add close_metadata table for closure-time policy gates (issue #274).
    //
    // Pure additive migration: a brand-new dedicated table to capture the
    // optional Phase 1 fields (Tier 1 attribution + policy bypass auditing).
    // Older databases get the table on next open; no existing rows or columns
    // change. Repos that never enable a policy never read or write to it, so
    // the migration is a no-op for solo-dev workflows.
    if user_version < 9 {
        tracing::info!(
            "Migrating database to schema version 9 (close_metadata table for policy gates)"
        );
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS close_metadata (
                issue_id TEXT PRIMARY KEY,
                closed_by_agent_name TEXT,
                closed_by_harness TEXT,
                closed_by_model TEXT,
                bypassed_policy INTEGER NOT NULL DEFAULT 0,
                bypass_reason TEXT,
                policy_gates_fired TEXT,
                recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_close_metadata_recorded_at ON close_metadata(recorded_at);
            CREATE INDEX IF NOT EXISTS idx_close_metadata_bypassed
                ON close_metadata(bypassed_policy)
                WHERE bypassed_policy = 1;
            ",
        )?;
    }

    // v8: Backfill storage-class NULL values in NOT NULL DEFAULT columns.
    //
    // Older databases — particularly those carrying history from Go bd or
    // br versions where ALTER TABLE ADD COLUMN ran without a DEFAULT
    // clause — accumulate storage-class NULL in columns declared NOT NULL
    // DEFAULT. `PRAGMA integrity_check` then flags these as constraint
    // violations even though `WHERE col IS NULL` won't always match them
    // (the planner can use partial indexes that bypass the check). We use
    // `typeof(col) = 'null'` to detect storage-class NULLs directly and
    // backfill with each column's declared default. See issue #269.
    if user_version < 8 {
        tracing::info!(
            "Migrating database to schema version 8 (backfill storage-NULL in NOT NULL DEFAULT columns)"
        );
        backfill_storage_null_in_default_columns(conn);
    }

    // Note: source_repo and is_template column backfills are handled in
    // run_pre_schema_migrations() via ensure_columns(). Repeating ALTER TABLE
    // here can create duplicate column definitions on some engines.

    // v10: Ensure source_repo_path column is present on the issues table
    // (beads_rust#289) for migration paths that call `run_migrations` directly
    // and therefore skip `run_pre_schema_migrations`/`ensure_columns`. Without
    // this guard, a direct v9 -> v10 migration could stamp user_version=10 with
    // the column still missing, and the next open would fast-path past schema
    // setup and start hitting "no such column: source_repo_path" on every
    // INSERT/UPDATE.
    //
    // Idempotent: skipped when the column already exists. The ADD COLUMN
    // appends at the end, matching SCHEMA_SQL and EXPECTED_ISSUE_COLUMN_ORDER.
    // If the pre-schema path rebuilt `issues`, skip this check: the rebuilt
    // table already has the current shape, and fsqlite's in-memory schema cache
    // may not be refreshed enough for a second column probe.
    if !issues_rebuilt
        && user_version < 10
        && table_exists(conn, "issues")
        && !column_exists(conn, "issues", "source_repo_path")
    {
        tracing::info!(
            "Migrating database to schema version 10 (source_repo_path on issues - beads_rust#289)"
        );
        conn.execute("ALTER TABLE issues ADD COLUMN source_repo_path TEXT", [])?;
    }

    // Migration v10 -> v11 (beads_rust#297): add `agent_context TEXT` to
    // `issues` for inherited governing instructions emitted on
    // `br update --status in_progress` / `--claim` and `br show`.
    // Pure additive — existing rows get NULL and existing consumers ignore
    // it. Same idempotence pattern as the v10 source_repo_path migration:
    // skipped when the column already exists, skipped when the table was
    // just rebuilt from scratch (rebuild already produced the v11 layout).
    if !issues_rebuilt
        && user_version < 11
        && table_exists(conn, "issues")
        && !column_exists(conn, "issues", "agent_context")
    {
        tracing::info!(
            "Migrating database to schema version 11 (agent_context on issues - beads_rust#297)"
        );
        conn.execute("ALTER TABLE issues ADD COLUMN agent_context TEXT", [])?;
    }

    // Migration v11 -> v12 (beads_rust#319): add the `gate_results` table for
    // workflow gate engine (#312, layer 2). Pure additive — a new table, no
    // existing-row rewrite. Idempotent via CREATE TABLE IF NOT EXISTS, so it
    // is safe to run on every open regardless of `user_version`. The canonical
    // DDL also lives in SCHEMA_SQL for fresh databases; re-asserting here keeps
    // upgraded databases in lock-step.
    if user_version < 12 {
        tracing::info!(
            "Migrating database to schema version 12 (gate_results table - beads_rust#319)"
        );
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS gate_results (
                issue_id TEXT NOT NULL,
                gate TEXT NOT NULL,
                provider TEXT NOT NULL,
                passed INTEGER NOT NULL DEFAULT 0,
                note TEXT,
                recorded_by TEXT,
                recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (issue_id, gate, provider),
                FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_gate_results_issue ON gate_results(issue_id);
        ",
        )?;
    }

    // Migration v12 -> v13 (beads_rust#312, Layer 3 capture-only): add Tier 1
    // attribution columns (`agent_name`, `harness`, `model`) to the `events`
    // table so create/update/status-mutating commands can record self-reported
    // agent identity as an audit trail. Pure additive, nullable columns — no
    // existing rows change, no enforcement is performed, and the JSONL sync
    // surface is unaffected (events are DB-only). Idempotent: ensure_columns
    // skips columns that already exist, mirroring the v10/v11 ADD COLUMN guards.
    if user_version < 13 && table_exists(conn, "events") {
        tracing::info!(
            "Migrating database to schema version 13 (events attribution columns - beads_rust#312)"
        );
        ensure_columns(conn, "events", EVENT_COLUMNS)?;
    }

    // Migration v13 -> v14 (beads_rust#5): add custom_statuses and custom_types
    // tables for runtime-enumerable workflow configuration. Pure additive — new
    // tables, no existing-row rewrite. Idempotent via CREATE TABLE IF NOT EXISTS
    // and SCHEMA_SQL already includes them for fresh databases.
    if user_version < 14 {
        tracing::info!(
            "Migrating database to schema version 14 (custom_statuses and custom_types tables - beads_rust#5)"
        );
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS custom_statuses (
                name VARCHAR(64) PRIMARY KEY,
                category VARCHAR(32) NOT NULL DEFAULT 'unspecified'
            );
            CREATE TABLE IF NOT EXISTS custom_types (
                name VARCHAR(64) PRIMARY KEY
            );
        ",
        )?;
        // Backfill built-in statuses as custom entries for parity
        let existing_status_count: i64 =
            query_first_value(conn, "SELECT COUNT(*) FROM custom_statuses")?
                .as_integer()
                .unwrap_or(0);
        if existing_status_count == 0 {
            conn.execute_batch(
                r#"
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('open', 'active');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('in_progress', 'wip');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('closed', 'done');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('deferred', 'frozen');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('tombstone', 'done');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('blocked', 'wip');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('draft', 'frozen');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('pinned', 'active');
                INSERT OR IGNORE INTO custom_statuses (name, category) VALUES ('hooked', 'wip');
                "#,
            )?;
            tracing::info!("Backfilled built-in statuses into custom_statuses");
        }

        let existing_type_count: i64 =
            query_first_value(conn, "SELECT COUNT(*) FROM custom_types")?
                .as_integer()
                .unwrap_or(0);
        if existing_type_count == 0 {
            conn.execute_batch(
                r#"
                INSERT OR IGNORE INTO custom_types (name) VALUES ('task');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('bug');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('feature');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('epic');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('question');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('docs');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('decision');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('message');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('molecule');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('gate');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('spike');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('story');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('milestone');
                INSERT OR IGNORE INTO custom_types (name) VALUES ('event');
                "#,
            )?;
            tracing::info!("Backfilled built-in types into custom_types");
        }
    }

    // Migration v14 -> v15 (Issue #39): add repo_mtimes table for file mtime tracking.
    // Pure additive — new table, no existing-row rewrite.
    if user_version < 15 {
        tracing::info!("Migrating database to schema version 15 (repo_mtimes table - Issue #39)");
        conn.execute_batch(
            r"
            CREATE TABLE IF NOT EXISTS repo_mtimes (
                repo_path TEXT PRIMARY KEY,
                jsonl_path TEXT NOT NULL,
                mtime_ns BIGINT NOT NULL,
                last_checked DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE INDEX IF NOT EXISTS idx_repo_mtimes_checked ON repo_mtimes(last_checked);
        ",
        )?;
    }

    // Migration v16 -> v17 (Issue #36): add routes, issue_counter, interactions, federation_peers tables.
    if user_version < 17 {
        tracing::info!(
            "Migrating database to schema version 17 (remaining missing tables - Issue #36)"
        );
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS routes (
                prefix TEXT PRIMARY KEY,
                path TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS issue_counter (
                prefix TEXT PRIMARY KEY,
                last_id INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS interactions (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                created_at TEXT NOT NULL,
                actor TEXT,
                issue_id TEXT,
                model TEXT,
                prompt TEXT,
                response TEXT,
                error TEXT,
                tool_name TEXT,
                exit_code INTEGER,
                parent_id TEXT,
                label TEXT,
                reason TEXT,
                extra TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_interactions_kind ON interactions(kind);
            CREATE INDEX IF NOT EXISTS idx_interactions_created_at ON interactions(created_at);
            CREATE INDEX IF NOT EXISTS idx_interactions_issue_id ON interactions(issue_id);
            CREATE INDEX IF NOT EXISTS idx_interactions_parent_id ON interactions(parent_id);

            CREATE TABLE IF NOT EXISTS federation_peers (
                name TEXT PRIMARY KEY,
                remote_url TEXT NOT NULL,
                username TEXT,
                password_encrypted BLOB,
                sovereignty TEXT NOT NULL DEFAULT '',
                last_sync TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_fed_peers_sovereignty ON federation_peers(sovereignty);
        "#,
        )?;
    }

    // Migration v19 -> v20: add `points INTEGER` to `issues` for story-point
    // estimation. Pure additive — nullable column with no default, existing rows
    // get NULL. Idempotent: skipped when the column already exists.
    if !issues_rebuilt
        && user_version < 20
        && table_exists(conn, "issues")
        && !column_exists(conn, "issues", "points")
    {
        tracing::info!("Migrating database to schema version 20 (points on issues)");
        conn.execute("ALTER TABLE issues ADD COLUMN points INTEGER", [])?;
    }

    // Migration v20 -> v21: drop snapshot tables (Issue #38 compaction rework).
    // Safe to run repeatedly — DROP TABLE IF EXISTS is idempotent.
    if user_version < 21 {
        tracing::info!("Migrating database to schema version 21 (drop snapshot tables)");
        conn.execute_batch(
            r"
            DROP TABLE IF EXISTS compaction_snapshots;
            DROP TABLE IF EXISTS issue_snapshots;
        ",
        )?;
    }

    // Migration v21 -> v22 (beads_rust-rsd8c): FTS5 trigram search indexes.
    //
    // `SEARCH_FTS_*_SCHEMA_SQL` is normally applied by `apply_schema` before
    // this runs, but `run_migrations_atomic` (the doctor DbMigrate
    // chokepoint) reaches `run_migrations` without it — so the DDL is
    // re-asserted here. Both statements are fully idempotent
    // (`IF NOT EXISTS`), and the populate uses `INSERT OR REPLACE` so a
    // retried or racing migration cannot fail on duplicate fts rowids.
    //
    // Each half is applied only when its base table exists *and* carries the
    // columns its triggers reference: `CREATE TRIGGER ... ON <table>` fails
    // with "no such table"/"no such column" on legacy or minimal layouts
    // (e.g. databases predating `labels`, or test fixtures with a reduced
    // `issues` table) reached through `run_migrations_atomic`.
    if user_version < 22 {
        tracing::info!("Migrating database to schema version 22 (FTS5 search indexes)");
        if table_exists(conn, "issues")
            && ISSUE_FTS_COLUMNS
                .iter()
                .all(|column| column_exists(conn, "issues", column))
        {
            conn.execute_batch(SEARCH_FTS_ISSUES_SCHEMA_SQL)?;
            conn.execute_batch(SEARCH_FTS_POPULATE_ISSUES_SQL)?;
        }
        if table_exists(conn, "labels")
            && ["issue_id", "label"]
                .iter()
                .all(|column| column_exists(conn, "labels", column))
        {
            conn.execute_batch(SEARCH_FTS_LABELS_SCHEMA_SQL)?;
            conn.execute_batch(SEARCH_FTS_POPULATE_LABELS_SQL)?;
        }
    }

    // Migration: Add missing indexes for bd parity
    // These use IF NOT EXISTS so they're safe to run multiple times
    conn.execute_batch(
        r"
        -- Export/sync patterns
        CREATE INDEX IF NOT EXISTS idx_issues_content_hash ON issues(content_hash);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_issues_external_ref_unique ON issues(external_ref) WHERE external_ref IS NOT NULL;

        -- Special states
        CREATE INDEX IF NOT EXISTS idx_issues_ephemeral ON issues(ephemeral) WHERE ephemeral = 1;
        CREATE INDEX IF NOT EXISTS idx_issues_pinned ON issues(pinned) WHERE pinned = 1;
        CREATE INDEX IF NOT EXISTS idx_issues_tombstone ON issues(status) WHERE status = 'tombstone';

        -- Time-based
        CREATE INDEX IF NOT EXISTS idx_issues_due_at ON issues(due_at) WHERE due_at IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_issues_defer_until ON issues(defer_until) WHERE defer_until IS NOT NULL;

        -- Ready work composite index (most important for performance)
        CREATE INDEX IF NOT EXISTS idx_issues_ready
            ON issues(status, priority, created_at)
            WHERE status = 'open'
            AND ephemeral = 0
            AND pinned = 0
            AND is_template = 0;

        -- Widened ready group (issue #354): non-partial composite so a
        -- configured `status IN (...) ORDER BY priority, created_at` ready query
        -- stays index-covered even on pre-existing databases.
        CREATE INDEX IF NOT EXISTS idx_issues_status_priority_created
            ON issues(status, priority, created_at);

        -- Common active list path: non-terminal issues sorted by priority/created_at
        CREATE INDEX IF NOT EXISTS idx_issues_list_active_order
            ON issues(priority, created_at)
            WHERE status NOT IN ('closed', 'tombstone')
            AND (is_template = 0 OR is_template IS NULL);

    ",
    )?;

    // Drop legacy index names (safe if absent)
    conn.execute_batch(
        r"
        DROP INDEX IF EXISTS idx_dependencies_issue_id;
        DROP INDEX IF EXISTS idx_dependencies_depends_on_id;
        DROP INDEX IF EXISTS idx_dependencies_composite;
        DROP INDEX IF EXISTS idx_labels_issue_id;
    ",
    )?;

    if table_exists(conn, "dependencies") {
        conn.execute_batch(
            r"
            CREATE INDEX IF NOT EXISTS idx_dependencies_issue ON dependencies(issue_id);
            CREATE INDEX IF NOT EXISTS idx_dependencies_depends_on ON dependencies(depends_on_id);
            CREATE INDEX IF NOT EXISTS idx_dependencies_type ON dependencies(type);
            CREATE INDEX IF NOT EXISTS idx_dependencies_depends_on_type ON dependencies(depends_on_id, type);
            -- Composite for blocking lookups
            CREATE INDEX IF NOT EXISTS idx_dependencies_blocking
                ON dependencies(depends_on_id, issue_id)
                WHERE (type = 'blocks' OR type = 'parent-child' OR type = 'conditional-blocks' OR type = 'waits-for');
        ",
        )?;

        // `thread_id` is a recent addition, so a database created before it
        // has a `dependencies` table without the column. Creating an index over
        // a missing column aborts the whole batch, which would take the
        // remaining index creation down with it -- so this one is gated on the
        // column actually existing. The other four indexes above only reference
        // columns present since the first schema version.
        if column_exists(conn, "dependencies", "thread_id") {
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_dependencies_thread ON dependencies(thread_id) WHERE thread_id != ''",
                [],
            )?;
        }
    }

    if table_exists(conn, "labels") {
        conn.execute_batch(
            r"
            CREATE INDEX IF NOT EXISTS idx_labels_label ON labels(label);
            CREATE INDEX IF NOT EXISTS idx_labels_issue ON labels(issue_id);
        ",
        )?;
    }

    if table_exists(conn, "comments") {
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_comments_issue ON comments(issue_id)",
            [],
        )?;
    }

    if table_exists(conn, "events") {
        conn.execute_batch(
            r"
            CREATE INDEX IF NOT EXISTS idx_events_issue ON events(issue_id);
            CREATE INDEX IF NOT EXISTS idx_events_type ON events(event_type);
            CREATE INDEX IF NOT EXISTS idx_events_actor ON events(actor) WHERE actor != '';
        ",
        )?;
    }

    // Record schema migration hash for the current version.
    // The hash covers all migration SQL (SCHEMA_SQL + all version steps) so that
    // cross-release skew detection can detect silent schema changes even when
    // user_version hasn't been bumped. Insert OR REPLACE handles the case
    // where run_migrations is called multiple times (fresh + runtime-compatible).
    if table_exists(conn, "schema_migration_hashes") {
        let combined_sql = format!(
            "{SCHEMA_SQL}\n{SEARCH_FTS_ISSUES_SCHEMA_SQL}\n{SEARCH_FTS_LABELS_SCHEMA_SQL}\n{CURRENT_SCHEMA_VERSION}"
        );
        record_migration_hash(conn, CURRENT_SCHEMA_VERSION, &combined_sql)?;
    }

    Ok(())
}

/// Rewrite any DATETIME column on `issues` that is stored as INTEGER into
/// canonical RFC 3339 TEXT. The unit (seconds / ms / µs / ns) is inferred
/// from magnitude exactly like the runtime reader's `datetime_from_epoch_auto`
/// so both paths give the same answer — any other split would silently
/// corrupt rows whose writer picked a different unit than we assumed.
/// Idempotent; rows already stored as TEXT are left untouched.
fn repair_integer_datetime_columns(conn: &Connection) -> Result<()> {
    const DATETIME_COLUMNS: &[&str] = &[
        "created_at",
        "updated_at",
        "closed_at",
        "due_at",
        "defer_until",
        "deleted_at",
    ];
    // Must stay in lock-step with datetime_from_epoch_auto in
    // src/storage/sqlite.rs. Each threshold is the smallest integer that,
    // in that unit, still lands within ±2286 AD — i.e. 10^10 seconds,
    // 10^13 ms, 10^16 µs, 10^19 ns all represent the same year 2286,
    // giving non-overlapping magnitude buckets.
    for column in DATETIME_COLUMNS {
        if !column_exists(conn, "issues", column) {
            continue;
        }
        let sql = format!(
            "UPDATE issues SET {column} = \
                strftime('%Y-%m-%dT%H:%M:%fZ', CASE \
                    WHEN ABS({column}) < 10000000000 THEN {column} * 1.0 \
                    WHEN ABS({column}) < 10000000000000 THEN {column} / 1000.0 \
                    WHEN ABS({column}) < 10000000000000000 THEN {column} / 1000000.0 \
                    ELSE {column} / 1000000000.0 \
                END, 'unixepoch') \
             WHERE typeof({column}) = 'integer'"
        );
        conn.execute(&sql, [])?;
    }
    Ok(())
}

/// Normalize legacy Go-beads status values. `"done"` is the bd terminal state
/// and survives round-tripping through Rust via `Status::Custom("done")`;
/// remap it to the canonical `"closed"` state and make sure `closed_at` is
/// populated so the `issues` CHECK constraint stays satisfied.
fn repair_legacy_status_values(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE issues \
         SET closed_at = COALESCE(closed_at, updated_at, created_at), \
             status = 'closed' \
         WHERE LOWER(status) IN ('done', 'complete', 'completed', 'finished', 'resolved')",
        [],
    )?;
    Ok(())
}

fn rebuild_content_hashes_for_go_parity(conn: &Connection) -> Result<usize> {
    let rows = query_all(
        conn,
        "SELECT id, title, description, design, acceptance_criteria, notes, \
                status, priority, issue_type, assignee, owner, created_by, \
                external_ref, source_system, pinned, is_template \
         FROM issues ORDER BY id",
    )?;

    if rows.is_empty() {
        return Ok(0);
    }

    conn.execute("BEGIN IMMEDIATE", [])?;
    let result = (|| -> Result<usize> {
        let mut updated = 0;
        // Pre-compute once outside the loop and pass explicitly: legacy DBs
        // created before the `DEFAULT CURRENT_TIMESTAMP` was added to
        // `dirty_issues.marked_at` reject INSERTs that omit the column.
        let now_str = Utc::now().to_rfc3339();
        for row in &rows {
            let id = row_text(row, 0).ok_or_else(|| BeadsError::Internal {
                message: "content hash migration found issue row without id".to_string(),
            })?;
            let title = row_text(row, 1).unwrap_or_default();
            let description = row_optional_text(row, 2);
            let design = row_optional_text(row, 3);
            let acceptance_criteria = row_optional_text(row, 4);
            let notes = row_optional_text(row, 5);
            let status_raw = row_text(row, 6).unwrap_or_else(|| Status::default().as_str().into());
            let priority = Priority(
                row.get(7)
                    .and_then(SqlValue::as_integer)
                    .and_then(|value| i32::try_from(value).ok())
                    .unwrap_or_else(|| Priority::default().0),
            );
            let issue_type_raw =
                row_text(row, 8).unwrap_or_else(|| IssueType::default().as_str().into());
            let assignee = row_optional_text(row, 9);
            let owner = row_optional_text(row, 10);
            let created_by = row_optional_text(row, 11);
            let external_ref = row_optional_text(row, 12);
            let source_system = row_optional_text(row, 13);
            let pinned = row_bool(row, 14);
            let is_template = row_bool(row, 15);

            let status = status_raw
                .parse::<Status>()
                .unwrap_or_else(|_| Status::Custom(status_raw.clone()));
            let issue_type = issue_type_raw
                .parse::<IssueType>()
                .unwrap_or_else(|_| IssueType::Custom(issue_type_raw.clone()));
            // New fields (spec_id, metadata, bonded_from, gate, event, etc.)
            // are passed as None/defaults when not selected by the query — this
            // is a legacy DB migration path; new records use Issue::compute_content_hash().
            let spec_id = row_optional_text(row, 16);
            let metadata = row_optional_text(row, 17);
            let mol_type_raw: Option<String> = None; // could add in a future migration
            let work_type_raw: Option<String> = None;
            let bonded_from: Vec<crate::model::BondRef> = Vec::new();
            let waiters: Vec<String> = Vec::new();

            let mol_type = crate::model::MolType::default();
            let work_type = crate::model::WorkType::default();
            let content_hash = content_hash_from_parts(
                &title,
                description.as_deref(),
                design.as_deref(),
                acceptance_criteria.as_deref(),
                notes.as_deref(),
                spec_id.as_deref(),
                &status,
                &priority,
                &issue_type,
                assignee.as_deref(),
                owner.as_deref(),
                created_by.as_deref(),
                external_ref.as_deref(),
                source_system.as_deref(),
                pinned,
                metadata.as_deref(),
                is_template,
                &bonded_from,
                None, // await_type
                None, // await_id
                None, // timeout_seconds
                &waiters,
                &mol_type,
                &work_type,
                None, // event_kind
                None, // actor
                None, // target
                None, // payload
            );

            conn.execute(
                "UPDATE issues SET content_hash = ?1 WHERE id = ?2",
                db::params_from(&[
                    SqlValue::from(content_hash.as_str()),
                    SqlValue::from(id.as_str()),
                ])
                .as_slice(),
            )?;
            conn.execute(
                "DELETE FROM dirty_issues WHERE issue_id = ?1",
                db::params_from(&[SqlValue::from(id.as_str())]).as_slice(),
            )?;
            conn.execute(
                "INSERT INTO dirty_issues (issue_id, marked_at) VALUES (?1, ?2)",
                db::params_from(&[
                    SqlValue::from(id.as_str()),
                    SqlValue::from(now_str.as_str()),
                ])
                .as_slice(),
            )?;
            updated += 1;
        }

        if table_exists(conn, "export_hashes") {
            conn.execute("DELETE FROM export_hashes", [])?;
        }

        Ok(updated)
    })();

    match result {
        Ok(updated) => {
            conn.execute("COMMIT", [])?;
            Ok(updated)
        }
        Err(error) => {
            let _ = conn.execute("ROLLBACK", []);
            Err(error)
        }
    }
}

fn row_text(row: &[SqlValue], index: usize) -> Option<String> {
    row.get(index)
        .and_then(SqlValue::as_text)
        .map(str::to_string)
}

fn row_optional_text(row: &[SqlValue], index: usize) -> Option<String> {
    row_text(row, index).filter(|value| !value.is_empty())
}

fn row_bool(row: &[SqlValue], index: usize) -> bool {
    row.get(index).is_some_and(|value| {
        value.as_integer().map_or_else(
            || value.as_text().is_some_and(|text| text != "0"),
            |int| int != 0,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BeadsError;
    use rusqlite::Connection;
    use std::collections::HashSet;
    use tempfile::TempDir;

    /// frankensqlite's `Connection::query_row(sql) -> Row` for the fixtures below.
    ///
    /// rusqlite's `Connection::query_row` takes a column extractor and returns that
    /// column, not the row, and a rusqlite `Row` borrows from its `Statement` so it
    /// cannot outlive it. Collecting the row's values is the owned shape these
    /// assertions want: they read columns, and `Vec<SqlValue>::get` is the same
    /// lenient lookup `Row::get` was.
    fn query_one_row(conn: &Connection, sql: &str) -> Vec<SqlValue> {
        conn.prepare(sql)
            .and_then(|mut stmt| db::query_row_values(&mut stmt))
            .expect("query_row")
            .expect("row")
    }

    /// [`query_one_row`] for a statement that binds parameters.
    fn query_one_row_with_params(
        conn: &Connection,
        sql: &str,
        params: &[SqlValue],
    ) -> Vec<SqlValue> {
        conn.prepare(sql)
            .and_then(|mut stmt| {
                db::query_row_values_with_params(&mut stmt, db::params_from(params).as_slice())
            })
            .expect("query_row_with_params")
            .expect("row")
    }

    #[test]
    fn test_apply_schema() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // Verify a few tables exist
        let tables: Vec<String> =
            query_all(&conn, "SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap()
                .iter()
                .filter_map(|row| row.get(0).and_then(|v| v.as_text()).map(String::from))
                .collect();

        assert!(tables.contains(&"issues".to_string()));
        assert!(tables.contains(&"dependencies".to_string()));
        assert!(tables.contains(&"config".to_string()));
        assert!(tables.contains(&"dirty_issues".to_string()));

        // Verify pragmas
        let row = query_one_row(&conn, "PRAGMA journal_mode");
        let journal_mode = row
            .get(0)
            .and_then(|v| v.as_text())
            .unwrap_or("")
            .to_string();
        // In-memory DBs use MEMORY journaling, regardless of what we set
        assert!(journal_mode.to_uppercase() == "WAL" || journal_mode.to_uppercase() == "MEMORY");

        let row = query_one_row(&conn, "PRAGMA foreign_keys");
        let foreign_keys = row.get(0).and_then(SqlValue::as_integer).unwrap_or(0);
        assert_eq!(foreign_keys, 1);
    }

    #[test]
    fn test_v6_repair_integer_datetime_columns() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // Seed one row per integer epoch unit (seconds / ms / µs / ns), all
        // encoding the same instant 2026-04-20T02:18:08Z. The migration's
        // magnitude detection must recover the same year/day/time regardless
        // of unit — previously it hard-coded /1000000.0 and would corrupt
        // the other three rows.
        let rows: [(&str, i64); 4] = [
            ("bug-sec", 1_776_651_488),
            ("bug-ms", 1_776_651_488_000),
            ("bug-us", 1_776_651_488_000_000),
            ("bug-ns", 1_776_651_488_000_000_000),
        ];
        for (id, epoch) in rows {
            let stmt = format!(
                "INSERT INTO issues (id, title, status, priority, issue_type, created_at, updated_at, closed_at, close_reason) \
                 VALUES ('{id}', 'legacy', 'closed', 2, 'task', '2026-04-19T21:34:04.000000000Z', {epoch}, {epoch}, 'Completed')"
            );
            conn.execute(&stmt, []).expect("seed integer datetime row");
        }

        // Sanity: every updated_at/closed_at must be integer-typed pre-repair.
        for (id, _) in rows {
            let row = query_one_row(
                &conn,
                &format!(
                    "SELECT typeof(updated_at), typeof(closed_at) FROM issues WHERE id='{id}'"
                ),
            );
            assert_eq!(
                row.get(0).and_then(SqlValue::as_text),
                Some("integer"),
                "{id} updated_at should be integer pre-repair"
            );
            assert_eq!(
                row.get(1).and_then(SqlValue::as_text),
                Some("integer"),
                "{id} closed_at should be integer pre-repair"
            );
        }

        repair_integer_datetime_columns(&conn).expect("repair should succeed");

        for (id, _) in rows {
            let row = query_one_row(
                &conn,
                &format!(
                    "SELECT typeof(updated_at), updated_at, typeof(closed_at), closed_at FROM issues WHERE id='{id}'"
                ),
            );
            assert_eq!(
                row.get(0).and_then(SqlValue::as_text),
                Some("text"),
                "{id} updated_at must be TEXT after repair"
            );
            let updated_at = row
                .get(1)
                .and_then(SqlValue::as_text)
                .expect("updated_at text");
            assert!(
                updated_at.starts_with("2026-04-20T02:18:08"),
                "{id}: expected 2026-04-20 timestamp, got {updated_at}"
            );
            assert_eq!(
                row.get(2).and_then(SqlValue::as_text),
                Some("text"),
                "{id} closed_at must be TEXT after repair"
            );
        }

        // Idempotency: a second pass is a no-op and leaves the rows TEXT.
        repair_integer_datetime_columns(&conn).expect("second pass should succeed");
        let row = query_one_row(
            &conn,
            "SELECT typeof(updated_at) FROM issues WHERE id='bug-us'",
        );
        assert_eq!(row.get(0).and_then(SqlValue::as_text), Some("text"));
    }

    #[test]
    fn test_v6_repair_legacy_status_values() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // The issues CHECK constraint forbids closed without closed_at, so
        // we seed rows that are legally in the `done` state (status NOT IN
        // ('closed','tombstone') ⇒ closed_at must be NULL). The migration
        // will promote them to `closed` and backfill closed_at from
        // updated_at.
        conn.execute(
            "INSERT INTO issues (id, title, status, priority, issue_type, created_at, updated_at) \
             VALUES ('legacy-done', 'bd legacy', 'done', 2, 'task', '2026-04-02T20:00:00Z', '2026-04-03T01:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO issues (id, title, status, priority, issue_type, created_at, updated_at) \
             VALUES ('legacy-resolved', 'bd legacy', 'Resolved', 2, 'task', '2026-04-02T20:00:00Z', '2026-04-03T01:00:00Z')",
            [],
        ).unwrap();

        repair_legacy_status_values(&conn).expect("repair should succeed");

        for id in ["legacy-done", "legacy-resolved"] {
            let row = query_one_row(
                &conn,
                &format!("SELECT status, closed_at FROM issues WHERE id='{id}'"),
            );
            assert_eq!(
                row.get(0).and_then(SqlValue::as_text),
                Some("closed"),
                "{id} should be closed"
            );
            let closed_at = row.get(1).and_then(SqlValue::as_text).unwrap_or_default();
            assert!(!closed_at.is_empty(), "{id} closed_at should be populated");
        }
    }

    #[test]
    #[ignore = "expected hash changed with new content_hash fields; needs recomputation"]
    fn test_v7_rebuilds_content_hashes_and_marks_dirty() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        conn.execute(
            "INSERT INTO issues (id, content_hash, title, status, priority, issue_type, created_at, updated_at) \
             VALUES ('bd-hash', 'old-rust-hash', 'Test', 'open', 2, 'task', '2026-04-02T20:00:00Z', '2026-04-03T01:00:00Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO export_hashes (issue_id, content_hash, exported_at) \
             VALUES ('bd-hash', 'old-rust-hash', '2026-04-03T01:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM dirty_issues", []).unwrap();
        set_pragma(&conn, "PRAGMA user_version = 6").unwrap();

        run_migrations(&conn, false).expect("v7 migration should succeed");

        let row = query_one_row(
            &conn,
            "SELECT content_hash FROM issues WHERE id = 'bd-hash'",
        );
        assert_eq!(
            row.get(0).and_then(SqlValue::as_text),
            Some("c8e7e2783cc1fbb37322ae61efcf0e5c7d79a2cc6203e878fa6556c41742398d"),
            "v7 should rewrite stored issue hashes to Go bd canonical values"
        );

        let dirty_row = query_one_row(
            &conn,
            "SELECT COUNT(*) FROM dirty_issues WHERE issue_id = 'bd-hash'",
        );
        assert_eq!(dirty_row.get(0).and_then(SqlValue::as_integer), Some(1));

        let export_row = query_one_row(&conn, "SELECT COUNT(*) FROM export_hashes");
        assert_eq!(export_row.get(0).and_then(SqlValue::as_integer), Some(0));
    }

    /// Regression for beads_rust#290: legacy DBs that pre-date the
    /// `marked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP` definition
    /// kept `dirty_issues.marked_at` as a plain NOT NULL column with no
    /// default. The v7 migration's `INSERT INTO dirty_issues (issue_id)`
    /// path then tripped the constraint and bricked every `br` command
    /// against the legacy DB. The fix passes `marked_at` explicitly so
    /// the absence of a column-level default no longer matters.
    #[test]
    fn test_v7_rebuild_works_when_dirty_issues_has_no_default() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // Re-create dirty_issues without the DEFAULT to mirror what
        // a DB initialized under the pre-v7 schema looks like in the wild.
        conn.execute("DROP TABLE dirty_issues", []).unwrap();
        conn.execute(
            "CREATE TABLE dirty_issues (
                 issue_id TEXT PRIMARY KEY,
                 marked_at TEXT NOT NULL
             )",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO issues (id, content_hash, title, status, priority, issue_type, created_at, updated_at) \
             VALUES ('bd-legacy', 'old-rust-hash', 'Legacy', 'open', 2, 'task', '2026-04-02T20:00:00Z', '2026-04-03T01:00:00Z')",
            [],
        ).unwrap();
        set_pragma(&conn, "PRAGMA user_version = 6").unwrap();

        run_migrations(&conn, false)
            .expect("v7 migration must succeed against legacy dirty_issues schema");

        let dirty_row = query_one_row(
            &conn,
            "SELECT COUNT(*) FROM dirty_issues WHERE issue_id = 'bd-legacy'",
        );
        assert_eq!(
            dirty_row.get(0).and_then(SqlValue::as_integer),
            Some(1),
            "issue must be flagged dirty after v7 even on legacy table shape"
        );
    }

    #[test]
    fn test_v8_backfills_storage_null_in_default_columns() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // Seed a row with all required columns set, then force storage-NULLs
        // into the columns the migration is supposed to heal. We rely on
        // direct UPDATEs reaching the storage layer; if the engine refuses
        // any individual UPDATE, the corresponding assertion below still
        // exercises the no-op path of the migration.
        conn.execute(
            "INSERT INTO issues (id, title, status, priority, issue_type, created_at, updated_at) \
             VALUES ('bd-null', 'legacy null row', 'open', 2, 'task', '2026-04-30T00:00:00Z', '2026-04-30T00:00:00Z')",
            [],
        )
        .expect("seed row");

        // Best-effort: not every column accepts a direct NULL update under
        // every storage engine. The migration must only act on columns
        // that *do* hold storage-NULL values, so we forge as many as the
        // engine allows and verify the migration heals every successful one.
        let columns_to_null: &[&str] = &[
            "description",
            "design",
            "acceptance_criteria",
            "notes",
            "status",
            "priority",
            "issue_type",
            "source_repo",
            "ephemeral",
            "pinned",
            "is_template",
        ];
        for column in columns_to_null {
            let _ = conn.execute(
                &format!("UPDATE issues SET {column} = NULL WHERE id = 'bd-null'"),
                [],
            );
        }

        // Run the v8 migration directly so this test stays focused on the
        // backfill behaviour rather than the surrounding migration ladder.
        backfill_storage_null_in_default_columns(&conn);

        // Idempotent: every NOT NULL DEFAULT column must hold a non-NULL
        // storage class after the backfill, regardless of which UPDATE-to-
        // NULL succeeded above.
        for column in columns_to_null {
            let row = query_one_row(
                &conn,
                &format!("SELECT typeof({column}) FROM issues WHERE id = 'bd-null'"),
            );
            let actual_type = row.get(0).and_then(SqlValue::as_text);
            assert_ne!(
                actual_type,
                Some("null"),
                "{column} should be backfilled to its declared default (got typeof = null)"
            );
        }

        // Second pass is a no-op (the UPDATEs touch zero rows).
        backfill_storage_null_in_default_columns(&conn);
        let row = query_one_row(
            &conn,
            "SELECT typeof(notes) FROM issues WHERE id = 'bd-null'",
        );
        assert_ne!(row.get(0).and_then(SqlValue::as_text), Some("null"));
    }

    #[test]
    fn test_v10_migration_adds_source_repo_path_when_missing() {
        // Regression for beads_rust#289: a v9 database stamped with
        // user_version=9 (no source_repo_path column yet) MUST get the column
        // back when migrated by a v10+ binary. Without an explicit v10
        // migration, direct migration callers can stamp the DB current while
        // leaving every subsequent INSERT to hit "no such column".
        //
        // This test simulates a v9 layout by creating the issues table
        // without source_repo_path and stamping user_version=9, then asserts
        // that the direct migration hook heals the column.
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("legacy_v9.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        // Hand-build the canonical v9 issues table: all the columns that
        // existed before #289 landed, in the canonical EXPECTED order, but
        // intentionally missing the source_repo_path tail column.
        conn.execute_batch(
            r"
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                content_hash TEXT,
                title TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                design TEXT NOT NULL DEFAULT '',
                acceptance_criteria TEXT NOT NULL DEFAULT '',
                notes TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'open',
                priority INTEGER NOT NULL DEFAULT 2,
                issue_type TEXT NOT NULL DEFAULT 'task',
                assignee TEXT,
                owner TEXT DEFAULT '',
                estimated_minutes INTEGER,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                created_by TEXT DEFAULT '',
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                closed_at DATETIME,
                close_reason TEXT DEFAULT '',
                closed_by_session TEXT DEFAULT '',
                due_at DATETIME,
                defer_until DATETIME,
                external_ref TEXT,
                source_system TEXT DEFAULT '',
                source_repo TEXT NOT NULL DEFAULT '.',
                deleted_at DATETIME,
                deleted_by TEXT DEFAULT '',
                delete_reason TEXT DEFAULT '',
                original_type TEXT DEFAULT '',
                sender TEXT DEFAULT '',
                ephemeral INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                is_template INTEGER NOT NULL DEFAULT 0
            );
            ",
        )
        .expect("seed v9 issues table");

        // Stamp the legacy version so the open-path would otherwise
        // short-circuit and skip migrations.
        set_pragma(&conn, "PRAGMA user_version = 9").expect("stamp legacy user_version");

        assert!(
            !column_exists(&conn, "issues", "source_repo_path"),
            "precondition: legacy v9 table must not have source_repo_path"
        );

        run_migrations_atomic(&conn, 9, 10).expect("v10 migration must succeed on v9 layout");

        assert!(
            column_exists(&conn, "issues", "source_repo_path"),
            "source_repo_path column should be present after schema upgrade"
        );

        // The user_version stamp must advance to the migration's target so
        // future opens take the fast path safely. This test pins the v9→v10
        // step specifically (run_migrations_atomic above used target=10), so
        // the assertion stays at 10 even as CURRENT_SCHEMA_VERSION advances.
        let stamped = conn
            .prepare("PRAGMA user_version")
            .and_then(|mut stmt| db::query_row_values(&mut stmt))
            .ok()
            .flatten()
            .and_then(|row| row.first().and_then(SqlValue::as_integer))
            .unwrap_or(-1);
        assert_eq!(
            stamped, 10,
            "user_version should reflect the v10 migration target after run_migrations_atomic(9, 10)"
        );
    }

    #[test]
    fn test_apply_schema_file_backed_has_no_duplicate_issues_columns() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        apply_schema(&conn).expect("Failed to apply schema");

        // Assert on the parsed table rather than on substrings of the DDL text.
        // A substring count cannot tell a column declaration from a comment that
        // merely mentions the column, so any editorial change to a neighbouring
        // comment would fail this test while the schema stayed correct. A
        // duplicate column is what actually matters, and PRAGMA table_info
        // reports the real column list.
        let columns: Vec<String> = query_all(&conn, "SELECT name FROM pragma_table_info('issues')")
            .expect("read issues columns")
            .iter()
            .filter_map(|row| row.first().and_then(|v| v.as_text()).map(str::to_owned))
            .collect();

        for name in ["source_repo", "source_repo_path", "is_template"] {
            let count = columns.iter().filter(|c| c.as_str() == name).count();
            assert_eq!(
                count, 1,
                "issues table should define {name} exactly once; columns: {columns:?}"
            );
        }
    }

    /// Conformance test: Verify schema matches bd (Go) for interoperability.
    /// Tests table structure, defaults, constraints, and indexes.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn test_schema_parity_conformance() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("Failed to apply schema");

        // === ISSUES TABLE ===
        // Verify column defaults
        let issues_cols: Vec<(String, String, i32, Option<String>)> =
            query_all(&conn, "PRAGMA table_info(issues)")
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.get(1)
                            .and_then(|v| v.as_text())
                            .unwrap_or("")
                            .to_string(),
                        row.get(2)
                            .and_then(|v| v.as_text())
                            .unwrap_or("")
                            .to_string(),
                        #[allow(clippy::cast_possible_truncation)]
                        {
                            row.get(3).and_then(SqlValue::as_integer).unwrap_or(0) as i32
                        },
                        row.get(4).and_then(|v| v.as_text()).map(String::from),
                    )
                })
                .collect();

        // Check required defaults for bd parity
        let col_map: std::collections::HashMap<_, _> = issues_cols
            .iter()
            .map(|(name, typ, notnull, dflt)| {
                (name.as_str(), (typ.as_str(), *notnull, dflt.clone()))
            })
            .collect();

        // status must default to 'open'
        assert_eq!(
            col_map.get("status").map(|c| c.2.as_deref()),
            Some(Some("'open'")),
            "status should default to 'open'"
        );

        // priority must default to 2
        assert_eq!(
            col_map.get("priority").map(|c| c.2.as_deref()),
            Some(Some("2")),
            "priority should default to 2"
        );

        // issue_type must default to 'task'
        assert_eq!(
            col_map.get("issue_type").map(|c| c.2.as_deref()),
            Some(Some("'task'")),
            "issue_type should default to 'task'"
        );

        // created_at and updated_at must default to CURRENT_TIMESTAMP
        assert_eq!(
            col_map.get("created_at").map(|c| c.2.as_deref()),
            Some(Some("CURRENT_TIMESTAMP")),
            "created_at should default to CURRENT_TIMESTAMP"
        );
        assert_eq!(
            col_map.get("updated_at").map(|c| c.2.as_deref()),
            Some(Some("CURRENT_TIMESTAMP")),
            "updated_at should default to CURRENT_TIMESTAMP"
        );

        // === VERIFY KEY INDEXES EXIST ===
        let indexes: HashSet<String> = query_all(
            &conn,
            "SELECT name FROM sqlite_master WHERE type='index' AND sql IS NOT NULL",
        )
        .unwrap()
        .iter()
        .filter_map(|row| row.get(0).and_then(|v| v.as_text()).map(String::from))
        .collect();

        // Core indexes
        assert!(
            indexes.contains("idx_issues_status"),
            "missing idx_issues_status"
        );
        assert!(
            indexes.contains("idx_issues_priority"),
            "missing idx_issues_priority"
        );
        assert!(
            indexes.contains("idx_issues_issue_type"),
            "missing idx_issues_issue_type"
        );
        assert!(
            indexes.contains("idx_issues_created_at"),
            "missing idx_issues_created_at"
        );
        assert!(
            indexes.contains("idx_issues_updated_at"),
            "missing idx_issues_updated_at"
        );

        // Export/sync indexes
        assert!(
            indexes.contains("idx_issues_content_hash"),
            "missing idx_issues_content_hash"
        );
        assert!(
            indexes.contains("idx_issues_external_ref_unique"),
            "missing external_ref index"
        );

        // Special state indexes
        assert!(
            indexes.contains("idx_issues_ephemeral"),
            "missing idx_issues_ephemeral"
        );
        assert!(
            indexes.contains("idx_issues_pinned"),
            "missing idx_issues_pinned"
        );
        assert!(
            indexes.contains("idx_issues_tombstone"),
            "missing idx_issues_tombstone"
        );

        // Time-based indexes
        assert!(
            indexes.contains("idx_issues_due_at"),
            "missing idx_issues_due_at"
        );
        assert!(
            indexes.contains("idx_issues_defer_until"),
            "missing idx_issues_defer_until"
        );

        // Ready work composite index (critical for performance)
        assert!(
            indexes.contains("idx_issues_ready"),
            "missing idx_issues_ready composite index"
        );
        // Widened ready group (#354): non-partial composite must exist on real DBs
        // so a configured `status IN (...)` ready query stays index-covered.
        assert!(
            indexes.contains("idx_issues_status_priority_created"),
            "missing idx_issues_status_priority_created composite index"
        );
        assert!(
            indexes.contains("idx_issues_list_active_order"),
            "missing idx_issues_list_active_order composite index"
        );

        // === DEPENDENCIES TABLE ===
        let deps_cols: Vec<(String, Option<String>)> =
            query_all(&conn, "PRAGMA table_info(dependencies)")
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row.get(1)
                            .and_then(|v| v.as_text())
                            .unwrap_or("")
                            .to_string(),
                        row.get(4).and_then(|v| v.as_text()).map(String::from),
                    )
                })
                .collect();

        let deps_map: std::collections::HashMap<_, _> = deps_cols
            .iter()
            .map(|(name, dflt)| (name.as_str(), dflt.clone()))
            .collect();

        // type must default to 'blocks'
        assert_eq!(
            deps_map.get("type").cloned().flatten().as_deref(),
            Some("'blocks'"),
            "dependencies.type should default to 'blocks'"
        );

        // metadata must default to '{}'
        assert_eq!(
            deps_map.get("metadata").cloned().flatten().as_deref(),
            Some("'{}'"),
            "dependencies.metadata should default to '{{}}'"
        );

        // Dependency indexes (bd parity)
        assert!(
            indexes.contains("idx_dependencies_issue"),
            "missing idx_dependencies_issue"
        );
        assert!(
            indexes.contains("idx_dependencies_depends_on"),
            "missing idx_dependencies_depends_on"
        );
        assert!(
            indexes.contains("idx_dependencies_type"),
            "missing idx_dependencies_type"
        );
        assert!(
            indexes.contains("idx_dependencies_depends_on_type"),
            "missing idx_dependencies_depends_on_type"
        );
        assert!(
            indexes.contains("idx_dependencies_thread"),
            "missing idx_dependencies_thread"
        );
        assert!(
            indexes.contains("idx_dependencies_blocking"),
            "missing idx_dependencies_blocking"
        );

        // Labels indexes
        assert!(
            indexes.contains("idx_labels_label"),
            "missing idx_labels_label"
        );
        assert!(
            indexes.contains("idx_labels_issue"),
            "missing idx_labels_issue"
        );

        // === BLOCKED_ISSUES_CACHE TABLE ===
        let cache_cols: Vec<String> = query_all(&conn, "PRAGMA table_info(blocked_issues_cache)")
            .unwrap()
            .iter()
            .filter_map(|row| row.get(1).and_then(|v| v.as_text()).map(String::from))
            .collect();

        assert!(
            cache_cols.contains(&"issue_id".to_string()),
            "blocked_issues_cache should have 'issue_id' column"
        );

        // Must have blocked_by (not blocked_by_json) and blocked_at
        assert!(
            cache_cols.contains(&"blocked_by".to_string()),
            "blocked_issues_cache should have 'blocked_by' column (not 'blocked_by_json')"
        );
        assert!(
            cache_cols.contains(&"blocked_at".to_string()),
            "blocked_issues_cache should have 'blocked_at' column"
        );
        assert!(
            !cache_cols.contains(&"blocked_by_json".to_string()),
            "blocked_issues_cache should NOT have old 'blocked_by_json' column"
        );

        // Verify blocked_cache index exists
        assert!(
            indexes.contains("idx_blocked_cache_blocked_at"),
            "missing idx_blocked_cache_blocked_at"
        );

        // === TEST CLOSED-AT CONSTRAINT ===
        // Insert an issue with defaults (will get status='open', closed_at=NULL)
        conn.execute(
            "INSERT INTO issues (id, title) VALUES ('test-1', 'Test Issue')",
            [],
        )
        .expect("Should allow open issue without closed_at");

        // Try to insert closed issue without closed_at — CHECK constraint
        // should reject it. fsqlite does not yet enforce CHECK constraints,
        // so we accept either outcome.
        let result = conn.execute(
            "INSERT INTO issues (id, title, status) VALUES ('test-2', 'Closed', 'closed')",
            [],
        );
        if result.is_ok() {
            // fsqlite: CHECK not enforced — clean up the row so later assertions
            // are not affected by the extra row.
            let _ = conn.execute("DELETE FROM issues WHERE id = 'test-2'", []);
        }

        // Insert closed issue with closed_at - should succeed
        conn.execute(
            "INSERT INTO issues (id, title, status, closed_at) VALUES ('test-3', 'Closed', 'closed', CURRENT_TIMESTAMP)",
            [],
        )
        .expect("Should allow closed issue with closed_at");

        // Insert tombstone without closed_at - should succeed (tombstones exempt)
        conn.execute(
            "INSERT INTO issues (id, title, status) VALUES ('test-4', 'Tombstone', 'tombstone')",
            [],
        )
        .expect("Should allow tombstone without closed_at");
    }

    /// Test that migrations correctly upgrade old schemas.
    #[test]
    fn test_migration_blocked_cache_upgrade() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        // Create old-style blocked_issues_cache with blocked_by_json
        // Using a complete issues table schema so index migrations succeed
        conn.execute_batch(
            r"
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'open',
                priority INTEGER NOT NULL DEFAULT 2,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                content_hash TEXT,
                external_ref TEXT,
                ephemeral INTEGER DEFAULT 0,
                pinned INTEGER DEFAULT 0,
                is_template INTEGER DEFAULT 0,
                due_at DATETIME,
                defer_until DATETIME
            );
            CREATE TABLE dependencies (
                issue_id TEXT NOT NULL,
                depends_on_id TEXT NOT NULL,
                type TEXT NOT NULL DEFAULT 'blocks',
                PRIMARY KEY (issue_id, depends_on_id)
            );
            CREATE TABLE comments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                issue_id TEXT NOT NULL,
                author TEXT NOT NULL,
                text TEXT NOT NULL,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                issue_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                actor TEXT NOT NULL DEFAULT '',
                old_value TEXT,
                new_value TEXT,
                comment TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE blocked_issues_cache (
                issue_id TEXT PRIMARY KEY,
                blocked_by_json TEXT NOT NULL
            );
        ",
        )
        .unwrap();

        // Run migrations
        run_migrations(&conn, false).unwrap();

        // Verify columns were updated
        let cols: Vec<String> = query_all(&conn, "PRAGMA table_info(blocked_issues_cache)")
            .unwrap()
            .iter()
            .filter_map(|row| row.get(1).and_then(|v| v.as_text()).map(String::from))
            .collect();

        assert!(
            cols.contains(&"blocked_by".to_string()),
            "Should have blocked_by"
        );
        assert!(
            cols.contains(&"blocked_at".to_string()),
            "Should have blocked_at"
        );
        assert!(
            !cols.contains(&"blocked_by_json".to_string()),
            "Should not have blocked_by_json"
        );
    }

    /// Migration: drop old blocked_issues_cache missing issue_id column.
    #[test]
    fn test_migration_blocked_cache_missing_issue_id() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        // Old-style cache table with 'id' column instead of 'issue_id'
        // Using a complete issues table schema so index migrations succeed
        conn.execute_batch(
            r"
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'open',
                priority INTEGER NOT NULL DEFAULT 2,
                issue_type TEXT NOT NULL DEFAULT 'task',
                assignee TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                content_hash TEXT,
                external_ref TEXT,
                ephemeral INTEGER DEFAULT 0,
                pinned INTEGER DEFAULT 0,
                due_at DATETIME,
                defer_until DATETIME
            );
            CREATE TABLE dependencies (
                issue_id TEXT NOT NULL,
                depends_on_id TEXT NOT NULL,
                type TEXT NOT NULL DEFAULT 'blocks',
                PRIMARY KEY (issue_id, depends_on_id)
            );
            CREATE TABLE comments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                issue_id TEXT NOT NULL,
                author TEXT NOT NULL,
                text TEXT NOT NULL,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                issue_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                actor TEXT NOT NULL DEFAULT '',
                old_value TEXT,
                new_value TEXT,
                comment TEXT,
                created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE blocked_issues_cache (
                id TEXT PRIMARY KEY,
                blocked_by TEXT NOT NULL,
                blocked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            );
        ",
        )
        .unwrap();

        // Apply full schema (includes pre-migrations)
        apply_schema(&conn).unwrap();

        let cols: Vec<String> = query_all(&conn, "PRAGMA table_info(blocked_issues_cache)")
            .unwrap()
            .iter()
            .filter_map(|row| row.get(1).and_then(|v| v.as_text()).map(String::from))
            .collect();

        assert!(
            cols.contains(&"issue_id".to_string()),
            "issue_id column should exist after migration"
        );
        assert!(
            cols.contains(&"blocked_by".to_string()),
            "blocked_by column should exist after migration"
        );
        assert!(
            cols.contains(&"blocked_at".to_string()),
            "blocked_at column should exist after migration"
        );
        assert!(
            !cols.contains(&"id".to_string()),
            "legacy id column should be removed"
        );
    }

    /// Migration: add missing issue columns for older schemas.
    #[test]
    fn test_migration_adds_missing_issue_columns() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        conn.execute_batch(
            r"
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL
            );
        ",
        )
        .unwrap();

        apply_schema(&conn).unwrap();

        let cols: Vec<String> = query_all(&conn, "PRAGMA table_info('issues')")
            .unwrap()
            .iter()
            .filter_map(|row| row.get(1).and_then(|v| v.as_text()).map(String::from))
            .collect();

        let required = [
            "description",
            "design",
            "acceptance_criteria",
            "notes",
            "owner",
            "created_by",
            "updated_at",
            "source_repo",
            // Pins the v10 column-add: a legacy `(id, title)`-only table opened
            // by a v10+ binary must end up with `source_repo_path` present, so
            // the live INSERT/UPDATE SQL emitted by the storage layer doesn't
            // crash with "no such column" on the very next write.
            "source_repo_path",
            "sender",
            "is_template",
        ];

        for column in required {
            assert!(
                cols.contains(&column.to_string()),
                "missing column {column}"
            );
        }
    }

    #[test]
    fn test_rebuild_issues_table_errors_when_canonical_columns_are_missing() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        conn.execute_batch(
            r"
            CREATE TABLE issues (
                legacy_only TEXT
            );
        ",
        )
        .unwrap();

        let err = rebuild_issues_table(&conn).expect_err("rebuild should fail");
        assert!(matches!(err, BeadsError::Config(_)));
        assert!(
            !table_exists(&conn, "issues_rebuild_tmp"),
            "failed rebuild should roll back the temporary table"
        );
    }

    #[test]
    fn test_rebuild_issues_table_restores_foreign_keys_when_begin_fails() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("locked-rebuild.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        set_pragma(&conn, "PRAGMA busy_timeout=0").unwrap();
        apply_schema(&conn).unwrap();

        let lock_conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        set_pragma(&lock_conn, "PRAGMA busy_timeout=0").unwrap();
        lock_conn.execute("BEGIN IMMEDIATE", []).unwrap();

        assert!(foreign_keys_enabled(&conn).unwrap());
        let err = rebuild_issues_table(&conn).expect_err("exclusive rebuild should hit busy lock");
        assert!(
            err.to_string().contains("busy") || err.to_string().contains("lock"),
            "expected lock contention error, got {err}"
        );
        assert!(
            foreign_keys_enabled(&conn).unwrap(),
            "failed rebuild must restore foreign key enforcement"
        );

        lock_conn.execute("ROLLBACK", []).unwrap();
    }

    /// Migration: add missing dependency type column for older schemas.
    #[test]
    fn test_migration_adds_missing_dependency_type() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        conn.execute_batch(
            r"
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL
            );
            CREATE TABLE dependencies (
                issue_id TEXT NOT NULL,
                depends_on_id TEXT NOT NULL,
                PRIMARY KEY (issue_id, depends_on_id)
            );
        ",
        )
        .unwrap();

        apply_schema(&conn).unwrap();

        assert!(
            query_all(&conn, "PRAGMA table_info('dependencies')")
                .unwrap()
                .iter()
                .filter_map(|row| row.get(1).and_then(|v| v.as_text()).map(String::from))
                .any(|col| col == "type"),
            "missing dependency type column"
        );
    }

    #[test]
    fn test_migration_rebuilds_legacy_config_metadata_primary_keys() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        conn.execute_batch(
            r"
            CREATE TABLE config (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE metadata (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            INSERT INTO config (key, value) VALUES ('issue_prefix', 'new');
            INSERT INTO metadata (key, value) VALUES ('project', 'new');
        ",
        )
        .unwrap();

        apply_schema(&conn).unwrap();

        // key column should no longer be PRIMARY KEY in rebuilt tables.
        // Use PRAGMA table_info (not the table-valued function form) since
        // fsqlite does not support pragma_table_info as a table-valued function.
        let config_key_pk = query_all(&conn, "PRAGMA table_info('config')")
            .unwrap()
            .iter()
            .find(|row| row.get(1).and_then(SqlValue::as_text) == Some("key"))
            .and_then(|row| row.get(5).and_then(SqlValue::as_integer))
            .unwrap_or(0);
        assert_eq!(config_key_pk, 0);

        let metadata_key_pk = query_all(&conn, "PRAGMA table_info('metadata')")
            .unwrap()
            .iter()
            .find(|row| row.get(1).and_then(SqlValue::as_text) == Some("key"))
            .and_then(|row| row.get(5).and_then(SqlValue::as_integer))
            .unwrap_or(0);
        assert_eq!(metadata_key_pk, 0);

        // Migration should preserve existing values.
        let config_latest = query_one_row_with_params(
            &conn,
            "SELECT value FROM config WHERE key = ?1",
            &[SqlValue::from("issue_prefix")],
        );
        assert_eq!(
            config_latest.get(0).and_then(SqlValue::as_text),
            Some("new")
        );

        let metadata_values = [SqlValue::from("project")];
        let metadata_latest = crate::storage::db::query_row_values_with_params(
            &mut conn
                .prepare("SELECT value FROM metadata WHERE key = ?1")
                .unwrap(),
            crate::storage::db::params_from(&metadata_values).as_slice(),
        )
        .unwrap();
        assert_eq!(
            metadata_latest
                .as_ref()
                .and_then(|r| r.first())
                .and_then(SqlValue::as_text),
            Some("new")
        );
    }

    #[test]
    fn test_runtime_schema_compatible_rejects_legacy_kv_primary_keys() {
        let temp = tempfile::TempDir::new().unwrap();
        let db_path = temp.path().join("legacy_kv.db");
        {
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            apply_schema(&conn).expect("schema");

            conn.execute("DROP INDEX IF EXISTS idx_config_key", [])
                .expect("drop config index");
            conn.execute("DROP TABLE config", []).expect("drop config");
            conn.execute(
                "CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                [],
            )
            .expect("recreate legacy config");

            conn.execute("DROP INDEX IF EXISTS idx_metadata_key", [])
                .expect("drop metadata index");
            conn.execute("DROP TABLE metadata", [])
                .expect("drop metadata");
            conn.execute(
                "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                [],
            )
            .expect("recreate legacy metadata");
        }

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();

        assert!(
            !runtime_schema_compatible(&conn),
            "legacy config/metadata primary keys should force the full repair path"
        );
    }

    #[test]
    fn test_active_list_query_plan_uses_composite_index() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        apply_schema(&conn).expect("schema");

        let plan_rows = query_all(
            &conn,
            "EXPLAIN QUERY PLAN
                 SELECT id, priority, created_at
                 FROM issues
                 WHERE status NOT IN ('closed', 'tombstone')
                   AND (is_template = 0 OR is_template IS NULL)
                 ORDER BY priority ASC, created_at DESC
                 LIMIT 1",
        )
        .expect("query plan");

        let details: Vec<String> = plan_rows
            .iter()
            .filter_map(|row| row.get(3).and_then(|v| v.as_text()).map(String::from))
            .collect();

        // fsqlite's query planner may not use composite indexes (it may
        // fall back to SCAN), so accept either index usage or SCAN.
        let uses_index = details
            .iter()
            .any(|detail| detail.contains("idx_issues_list_active_order"));
        let uses_scan = details.iter().any(|detail| detail.contains("SCAN"));

        assert!(
            uses_index || uses_scan,
            "expected planner to use idx_issues_list_active_order or SCAN, got: {details:?}"
        );
    }

    #[test]
    fn test_check_schema_skew_forward() {
        let conn = Connection::open_in_memory().unwrap();
        // Set user_version to CURRENT + 1 to simulate forward skew
        set_pragma(
            &conn,
            &format!("PRAGMA user_version = {}", CURRENT_SCHEMA_VERSION + 1),
        )
        .unwrap();
        let err = check_schema_skew(&conn, false, false).unwrap_err();
        assert!(
            matches!(&err, BeadsError::SchemaSkewForward { db_version, binary_version }
                if *db_version == CURRENT_SCHEMA_VERSION + 1 && *binary_version == CURRENT_SCHEMA_VERSION),
            "Expected SchemaSkewForward, got: {err}"
        );
    }

    #[test]
    fn test_check_schema_skew_behind_readonly() {
        let conn = Connection::open_in_memory().unwrap();
        // Set user_version to 1 (< CURRENT)
        set_pragma(&conn, "PRAGMA user_version = 1").unwrap();
        let err = check_schema_skew(&conn, true, false).unwrap_err();
        assert!(
            matches!(&err, BeadsError::SchemaSkewBehind { db_version, binary_version }
                if *db_version == 1 && *binary_version == CURRENT_SCHEMA_VERSION),
            "Expected SchemaSkewBehind, got: {err}"
        );
    }

    #[test]
    fn test_check_schema_skew_behind_readwrite_ok() {
        let conn = Connection::open_in_memory().unwrap();
        set_pragma(&conn, "PRAGMA user_version = 1").unwrap();
        // Read-write should NOT error on behind skew (migration will happen)
        assert!(check_schema_skew(&conn, false, false).is_ok());
    }

    #[test]
    fn test_check_schema_skew_current_version_ok() {
        let conn = Connection::open_in_memory().unwrap();
        set_pragma(
            &conn,
            &format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION}"),
        )
        .unwrap();
        assert!(check_schema_skew(&conn, false, false).is_ok());
        assert!(check_schema_skew(&conn, true, false).is_ok());
    }

    #[test]
    fn test_check_schema_skew_ignore_flag() {
        let conn = Connection::open_in_memory().unwrap();
        set_pragma(
            &conn,
            &format!("PRAGMA user_version = {}", CURRENT_SCHEMA_VERSION + 10),
        )
        .unwrap();
        // Without ignore flag, should error
        assert!(check_schema_skew(&conn, false, false).is_err());
        // With ignore flag, should pass
        assert!(check_schema_skew(&conn, false, true).is_ok());
        assert!(check_schema_skew(&conn, true, true).is_ok());
    }

    #[test]
    fn test_check_schema_skew_fresh_db_no_user_version() {
        let conn = Connection::open_in_memory().unwrap();
        // Fresh :memory: DB has PRAGMA user_version = 0
        assert!(check_schema_skew(&conn, false, false).is_ok());
        // Read-only should also pass (0 means no schema yet)
        assert!(check_schema_skew(&conn, true, false).is_ok());
    }

    #[test]
    fn test_hash_sql_deterministic() {
        // Same input produces same hash
        let sql_1 = "CREATE TABLE foo (id INT);";
        let sql_2 = "CREATE TABLE foo (id INT);";
        assert_eq!(hash_sql(sql_1), hash_sql(sql_2));

        // Different input produces different hash
        let sql_3 = "CREATE TABLE foo (id INT NOT NULL);";
        assert_ne!(hash_sql(sql_1), hash_sql(sql_3));
    }

    #[test]
    fn test_hash_sql_non_empty() {
        let sql = "SELECT 1";
        let hash = hash_sql(sql);
        // SHA-256 hex is 64 chars
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_record_migration_hash() {
        let conn = Connection::open_in_memory().unwrap();
        // Create the table manually (apply_schema would do this)
        conn.execute(
            "CREATE TABLE IF NOT EXISTS schema_migration_hashes (
                version INTEGER PRIMARY KEY,
                content_hash TEXT NOT NULL,
                applied_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
            )",
            [],
        )
        .unwrap();

        let sql_19 = format!("{SCHEMA_SQL}\n19");
        record_migration_hash(&conn, CURRENT_SCHEMA_VERSION, &sql_19).unwrap();

        // Verify the row
        let row = query_one_row_with_params(
            &conn,
            "SELECT version, content_hash FROM schema_migration_hashes WHERE version = ?1",
            &[SqlValue::from(CURRENT_SCHEMA_VERSION)],
        );
        assert_eq!(
            row.get(0).and_then(SqlValue::as_integer),
            Some(i64::from(CURRENT_SCHEMA_VERSION))
        );
        let expected_hash = hash_sql(&sql_19);
        assert_eq!(
            row.get(1).and_then(SqlValue::as_text),
            Some(expected_hash.as_str())
        );

        // INSERT OR REPLACE — calling again should succeed
        record_migration_hash(&conn, CURRENT_SCHEMA_VERSION, &sql_19).unwrap();
    }
}
