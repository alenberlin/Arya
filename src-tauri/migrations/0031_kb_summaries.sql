-- Summary tree (Knowledge blueprint D5). After a document is searchable, a
-- background job writes section, chapter and whole-book summaries with the
-- local model. Each summary is a passage of kind 'summary' with one search
-- chunk, so it is retrieved, cached, re-embedded and deleted exactly like the
-- text it summarises; Apply answers search it, Lookups do not.
ALTER TABLE kb_passages ADD COLUMN kind TEXT NOT NULL DEFAULT 'text';
-- Identifies a summary node within its document's plan, so an interrupted job
-- resumes without redoing finished nodes. NULL for text passages.
ALTER TABLE kb_passages ADD COLUMN summary_key TEXT;
CREATE UNIQUE INDEX idx_kb_passages_summary_key
    ON kb_passages(document_id, summary_key) WHERE summary_key IS NOT NULL;

ALTER TABLE kb_chunks ADD COLUMN kind TEXT NOT NULL DEFAULT 'text';

-- pending | running | ready | failed | cancelled
ALTER TABLE kb_documents ADD COLUMN summary_status TEXT NOT NULL DEFAULT 'pending';
ALTER TABLE kb_documents ADD COLUMN summary_done INTEGER NOT NULL DEFAULT 0;
ALTER TABLE kb_documents ADD COLUMN summary_total INTEGER NOT NULL DEFAULT 0;
ALTER TABLE kb_documents ADD COLUMN summary_error TEXT;
