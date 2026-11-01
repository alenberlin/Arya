-- Transcript reuse is scoped to the recording artifact, never merely the note.
ALTER TABLE transcript_turns ADD COLUMN session_id TEXT REFERENCES recording_sessions(id) ON DELETE CASCADE;
DROP INDEX idx_turns_unique;
CREATE UNIQUE INDEX idx_turns_session_unique ON transcript_turns(session_id, turn_index) WHERE session_id IS NOT NULL;
CREATE UNIQUE INDEX idx_turns_legacy_unique ON transcript_turns(note_id, turn_index) WHERE session_id IS NULL;
ALTER TABLE recording_sessions ADD COLUMN processing_status TEXT NOT NULL DEFAULT 'pending';
ALTER TABLE recording_sessions ADD COLUMN artifact_digest TEXT;
-- Historic completed notes should not suddenly appear as unfinished recovery jobs.
UPDATE recording_sessions SET processing_status = 'ready'
WHERE status = 'finished' AND note_id IN (SELECT id FROM notes WHERE processing_status = 'ready');

-- Generation is durable before any optional application to an editor document.
CREATE TABLE recording_results (
    session_id TEXT PRIMARY KEY REFERENCES recording_sessions(id) ON DELETE CASCADE,
    note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    body_md TEXT NOT NULL,
    base_revision INTEGER NOT NULL,
    applied INTEGER NOT NULL DEFAULT 0,
    summary_note_id TEXT REFERENCES notes(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
