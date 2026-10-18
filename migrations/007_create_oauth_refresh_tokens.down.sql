-- Revert: 007_create_oauth_refresh_tokens.sql

DROP INDEX IF EXISTS idx_oauth_refresh_tokens_expires_at;
DROP TABLE IF EXISTS oauth_refresh_tokens;
