-- The Knowledge chat model last used successfully in each collection, so the
-- choice survives restarts. NULL until a collection has answered a question.
ALTER TABLE kb_collections ADD COLUMN chat_model TEXT;
