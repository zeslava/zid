-- Migration: 008_create_oauth_clients.sql
-- Description: Create oauth_clients table (динамическая регистрация публичных клиентов, RFC 7591)

CREATE TABLE IF NOT EXISTS oauth_clients (
    client_id TEXT PRIMARY KEY,
    client_name TEXT,
    redirect_uris TEXT[] NOT NULL,
    grant_types TEXT[] NOT NULL,
    client_id_issued_at BIGINT NOT NULL,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
);

DO $$
BEGIN
    RAISE NOTICE 'Migration 008_create_oauth_clients.sql completed successfully';
END $$;
