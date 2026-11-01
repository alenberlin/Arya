ALTER TABLE dictation_history ADD COLUMN delivery_status TEXT NOT NULL DEFAULT 'saved';
ALTER TABLE dictation_history ADD COLUMN error TEXT;
ALTER TABLE dictation_history ADD COLUMN checkpoint INTEGER NOT NULL DEFAULT 0;
CREATE TABLE deleted_dictation_attempts (id TEXT PRIMARY KEY);
CREATE INDEX dictation_history_page ON dictation_history(created_at DESC, id DESC);
