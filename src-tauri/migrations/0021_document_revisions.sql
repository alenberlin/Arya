ALTER TABLE notes ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE mindmaps ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;

-- Legacy writers (imports, generators, renames) must invalidate stale editor snapshots.
CREATE TRIGGER notes_content_revision AFTER UPDATE OF title, body_md, manual_notes, document_json ON notes
WHEN NEW.revision = OLD.revision
BEGIN
  UPDATE notes SET revision = OLD.revision + 1 WHERE id = NEW.id;
END;
CREATE TRIGGER mindmaps_content_revision AFTER UPDATE OF title, doc_json ON mindmaps
WHEN NEW.revision = OLD.revision
BEGIN
  UPDATE mindmaps SET revision = OLD.revision + 1 WHERE id = NEW.id;
END;
