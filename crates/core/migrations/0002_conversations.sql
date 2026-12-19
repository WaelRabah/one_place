-- 0002: conversation grouping for items.
--
-- `conversation_id` groups items that belong to one conversation
-- (channel, DM, mail thread, …); `context_label` is its human-readable
-- name (e.g. `#eng`), denormalized onto each row so the conversation
-- list needs no extra lookup. Both are nullable: legacy rows and
-- providers that don't set them keep working with NULL, and are simply
-- excluded from conversation-scoped queries.

ALTER TABLE items ADD COLUMN conversation_id TEXT;
ALTER TABLE items ADD COLUMN context_label TEXT;
CREATE INDEX idx_items_conversation ON items (conversation_id);
