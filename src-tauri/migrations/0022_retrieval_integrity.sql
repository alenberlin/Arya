-- Stable source identity makes import retries idempotent. Pending identities
-- exist only inside the same transaction as the note insertion.
CREATE TABLE import_sources (
    source_key TEXT PRIMARY KEY,
    note_id TEXT UNIQUE REFERENCES notes(id) ON DELETE CASCADE
);

-- Cancelling/retrying an ingest invalidates every earlier worker commit.
ALTER TABLE kb_documents ADD COLUMN ingest_generation INTEGER NOT NULL DEFAULT 0;
