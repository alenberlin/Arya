-- Knowledge search keeps a collection's searchable chunks in memory instead of
-- reading every chunk and vector from disk per question. The cache is valid
-- while the collection's chunks_version is unchanged; these triggers bump it
-- on every change that can alter what search loads (chunk rows, and the
-- document status / filename that search filters on and shows).
ALTER TABLE kb_collections ADD COLUMN chunks_version INTEGER NOT NULL DEFAULT 0;

CREATE TRIGGER kb_chunks_version_insert AFTER INSERT ON kb_chunks BEGIN
    UPDATE kb_collections SET chunks_version = chunks_version + 1 WHERE id = NEW.collection_id;
END;

CREATE TRIGGER kb_chunks_version_update AFTER UPDATE ON kb_chunks BEGIN
    UPDATE kb_collections SET chunks_version = chunks_version + 1
        WHERE id IN (NEW.collection_id, OLD.collection_id);
END;

CREATE TRIGGER kb_chunks_version_delete AFTER DELETE ON kb_chunks BEGIN
    UPDATE kb_collections SET chunks_version = chunks_version + 1 WHERE id = OLD.collection_id;
END;

CREATE TRIGGER kb_documents_version_update AFTER UPDATE OF status, filename ON kb_documents BEGIN
    UPDATE kb_collections SET chunks_version = chunks_version + 1
        WHERE id IN (NEW.collection_id, OLD.collection_id);
END;

-- Belt and braces beside the chunk-delete trigger (cascaded deletes also fire it).
CREATE TRIGGER kb_documents_version_delete AFTER DELETE ON kb_documents BEGIN
    UPDATE kb_collections SET chunks_version = chunks_version + 1 WHERE id = OLD.collection_id;
END;

-- A random identity per database file, so an in-process cache can never serve
-- one database's chunks for another's collection of the same id.
CREATE TABLE kb_meta (instance TEXT NOT NULL);
INSERT INTO kb_meta (instance) VALUES (lower(hex(randomblob(16))));
