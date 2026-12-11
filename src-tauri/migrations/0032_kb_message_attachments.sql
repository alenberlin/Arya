-- Files attached to a Knowledge question (screenshots, one-off documents):
-- a JSON array of {name, kind, thumbnail?} so the history can show them. The
-- files themselves are never stored; they were context for that one question.
ALTER TABLE kb_session_messages ADD COLUMN attachments_json TEXT NOT NULL DEFAULT '[]';
