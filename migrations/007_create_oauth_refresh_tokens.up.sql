-- Migration: 007_create_oauth_refresh_tokens.sql
-- Description: Create oauth_refresh_tokens table (refresh_token grant, хранится SHA-256 хэш)

CREATE TABLE IF NOT EXISTS oauth_refresh_tokens (
    token_hash TEXT PRIMARY KEY,
    client_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    scopes TEXT NOT NULL DEFAULT '',
    expires_at BIGINT NOT NULL,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_oauth_refresh_tokens_expires_at ON oauth_refresh_tokens(expires_at);

DO $$
BEGIN
    RAISE NOTICE 'Migration 007_create_oauth_refresh_tokens.sql completed successfully';
END $$;
