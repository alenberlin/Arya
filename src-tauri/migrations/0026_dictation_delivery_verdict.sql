-- The precise delivery verdict, kept alongside the coarse delivery_status
-- bucket so the history can distinguish "landed and proven" from "landed but
-- unproven" from "did not land", and which mechanism delivered the text.
ALTER TABLE dictation_history ADD COLUMN delivery_verdict TEXT;
ALTER TABLE dictation_history ADD COLUMN delivery_mechanism TEXT;
