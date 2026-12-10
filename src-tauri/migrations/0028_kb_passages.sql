-- Structure-aware Knowledge index. A passage is a bounded section of a
-- document under its heading path; it is what the model reads. Chunks become
-- small search keys inside a passage. Legacy chunks (passage_id NULL) keep
-- working until their document is re-indexed.
CREATE TABLE kb_passages (
    id            TEXT PRIMARY KEY,
    collection_id TEXT NOT NULL,
    document_id   TEXT NOT NULL REFERENCES kb_documents(id) ON DELETE CASCADE,
    ordinal       INTEGER NOT NULL,
    -- "MAIN COURSE › LAUKI CURRY"; empty when the document has no structure
    heading_path  TEXT NOT NULL DEFAULT '',
    page_start    INTEGER,
    page_end      INTEGER,
    content       TEXT NOT NULL
);
CREATE INDEX idx_kb_passages_document ON kb_passages(document_id);

ALTER TABLE kb_chunks ADD COLUMN passage_id TEXT REFERENCES kb_passages(id) ON DELETE CASCADE;
ALTER TABLE kb_chunks ADD COLUMN heading_path TEXT NOT NULL DEFAULT '';
CREATE INDEX idx_kb_chunks_passage ON kb_chunks(passage_id);

-- Which ingestion pipeline produced a document's index; older ones are
-- re-indexed in the background while they stay searchable.
ALTER TABLE kb_documents ADD COLUMN pipeline_version INTEGER NOT NULL DEFAULT 0;
