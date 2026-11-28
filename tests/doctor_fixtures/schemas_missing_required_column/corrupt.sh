#!/usr/bin/env bash
# Fixture: schemas_missing_required_column
# FM: fm-schemas-missing-required-column (P1)
#
# Drops the required `comments.text` column (one of the columns the
# `schema.columns` check actively watches). `--repair` reapplies the
# canonical schema via the JSONL→DB rebuild path, which re-creates the
# comments table with the full column set.
#
# Note: the rebuild path is destructive at the table level (full rebuild),
# which is acceptable here because the lost column would have been NULL on
# every existing row anyway. Test harness recreates the table without the
# column (portable across sqlite3 versions — ALTER TABLE DROP COLUMN is not
# supported everywhere); the fixer never DROPs.

set -euo pipefail
target_dir="${1:?usage: corrupt.sh <target_dir>}"
tool_bin="${TOOL_BIN:-br}"

mkdir -p "$target_dir"
cd "$target_dir"
"$tool_bin" init >/dev/null 2>&1

"$tool_bin" create --title "missing-column seed" --type task --priority 2 --json >/dev/null
"$tool_bin" sync --flush-only >/dev/null 2>&1 || true

# Recreate `comments` without the `text` column, preserving rows. Plain
# CREATE/INSERT/DROP works on every sqlite3 version; DROP COLUMN does not.
printf '%s\n' \
  "PRAGMA foreign_keys=OFF;" \
  "BEGIN;" \
  "ALTER TABLE comments RENAME TO comments__missing_text;" \
  "CREATE TABLE comments (" \
  "  id INTEGER PRIMARY KEY AUTOINCREMENT," \
  "  issue_id TEXT NOT NULL," \
  "  author TEXT NOT NULL," \
  "  created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP," \
  "  FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE" \
  ");" \
  "INSERT INTO comments (id, issue_id, author, created_at)" \
  "  SELECT id, issue_id, author, created_at FROM comments__missing_text;" \
  "DROP TABLE comments__missing_text;" \
  "CREATE INDEX idx_comments_issue ON comments(issue_id);" \
  "CREATE INDEX idx_comments_created_at ON comments(created_at);" \
  "COMMIT;" \
  "PRAGMA foreign_keys=ON;" \
  | sqlite3 .beads/beads.db

if [ -e .fixture_baseline ]; then
  echo "fixture baseline already exists; expected a fresh workspace" >&2
  exit 1
fi
mkdir -p .fixture_baseline
tar --exclude=.fixture_baseline -cf .fixture_baseline/state.tar .
