-- Each Knowledge collection is searched with one embedding scheme (model +
-- task prefixes). Existing collections were embedded with nomic-embed-text
-- and its search prefixes; new ones get the app's default at creation.
ALTER TABLE kb_collections ADD COLUMN embed_scheme TEXT NOT NULL
    DEFAULT 'nomic-embed-text/search-prefix-v1';

-- Vectors for a collection's next scheme, filled in the background while the
-- current ones keep serving searches, then swapped in by one transaction.
CREATE TABLE kb_chunk_vectors_next (
    chunk_id      TEXT PRIMARY KEY REFERENCES kb_chunks(id) ON DELETE CASCADE,
    collection_id TEXT NOT NULL,
    scheme        TEXT NOT NULL,
    embedding     BLOB NOT NULL
);
CREATE INDEX idx_kb_chunk_vectors_next_collection
    ON kb_chunk_vectors_next(collection_id, scheme);
