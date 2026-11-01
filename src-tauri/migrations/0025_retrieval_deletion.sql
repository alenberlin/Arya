-- Derived search text must share the authoritative source deletion transaction.
-- This also covers cascaded child-note deletion and app termination between calls.
CREATE TRIGGER notes_delete_rag AFTER DELETE ON notes BEGIN
    DELETE FROM rag_chunks WHERE source_id = OLD.id AND source_kind IN ('note', 'transcript');
END;
CREATE TRIGGER dictation_delete_rag AFTER DELETE ON dictation_history BEGIN
    DELETE FROM rag_chunks WHERE source_id = OLD.id AND source_kind = 'dictation';
END;
CREATE TRIGGER agent_session_delete_rag AFTER DELETE ON agent_sessions BEGIN
    DELETE FROM rag_chunks WHERE source_id = OLD.id AND source_kind = 'session';
END;
CREATE TRIGGER kb_document_delete_fts AFTER DELETE ON kb_documents BEGIN
    DELETE FROM kb_chunks_fts WHERE document_id = OLD.id;
END;

-- Repair derived rows left behind by interrupted deletes in earlier versions.
DELETE FROM rag_chunks WHERE NOT (
    (source_kind IN ('note','transcript') AND EXISTS(SELECT 1 FROM notes WHERE id=source_id)) OR
    (source_kind='dictation' AND EXISTS(SELECT 1 FROM dictation_history WHERE id=source_id)) OR
    (source_kind='session' AND EXISTS(SELECT 1 FROM agent_sessions WHERE id=source_id))
);
DELETE FROM kb_chunks_fts WHERE NOT EXISTS (
    SELECT 1 FROM kb_documents WHERE id=kb_chunks_fts.document_id
);
