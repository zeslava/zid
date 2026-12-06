# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

ZID is a lightweight self-hosted identity provider (IdP) written in Rust. It provides CAS-style ticket authentication with optional OIDC/OAuth 2.0 support. Users log in → ZID issues a one-time ticket → client app verifies ticket via `/verify` → gets `user_id`/`username`.

## Build & Development Commands

```bash
# Build and run
task build                    # cargo build --release
task run                      # build + run ./target/release/zid
cargo test                    # unit tests (non-ignored only)
cargo test -- --include-ignored  # includes tests requiring PostgreSQL/Redis

# Docker infrastructure
task up                       # docker compose up -d (postgres, redis, zid-app)
task down                     # docker compose down

# Database migrations (requires sqlx-cli)
task migrate                  # apply migrations
task migrate-revert           # revert last migration
task migrate-add NAME=desc    # create new migration pair (.up.sql/.down.sql)

# OIDC key generation
task oidc-gen-keys            # generate RSA PEM key pair

# E2E tests (requires running server on localhost:5555)
./scripts/test.sh             # core auth flow
./scripts/test-oidc.sh        # OIDC flow
```

Environment is configured via `.env` (see `.env.example`). Storage backends (PostgreSQL, Redis, or SQLite) are switchable per-entity via `SESSION_STORAGE`, `TICKET_STORAGE`, `CREDENTIALS_STORAGE` env vars.

## Architecture: Hexagonal (Ports & Adapters)

```
adapters/http/ (async Axum handlers)
    → spawn_blocking →
ports/ (sync domain traits: ZidService, OidcService, *Repository)
    ←implemented by→
application/ (ZidApp, OidcApp, OidcJwtKeys)
    →uses→
adapters/persistence/ (PostgresXxx / RedisXxx repositories)
```

**Key rule: adapters depend on ports, never the reverse.**

- **`src/ports/`** — Domain traits and entities. `ZidService` (core auth), `OidcService` (OAuth 2.0), repository traits, `Error` enum.
- **`src/application/`** — Business logic. `ZidApp` implements `ZidService`, `OidcApp` implements `OidcService`, `oidc_jwt.rs` handles RS256 JWT signing/JWKS.
- **`src/adapters/http/`** — Axum handlers, routes, DTOs, SSO cookie management. `RouterState` holds `Arc<dyn ZidService>` + optional `Arc<dyn OidcService>`.
- **`src/adapters/persistence/`** — PostgreSQL (r2d2 sync pool), Redis, and SQLite (r2d2_sqlite) implementations for each repository.
- **`src/adapters/telegram/`** — Telegram Login Widget integration.
- **`src/main.rs`** — DI wiring, env var reading, server startup.

## Code Conventions

- **Comments and docs in Russian** (project convention)
- **Async/Sync boundary**: HTTP handlers are async; domain services/repositories are sync. Bridge via `tokio::task::spawn_blocking`
- **DI pattern**: All repositories are `Arc<dyn Trait>`, wired in `main.rs`
- **Naming**: `PostgresXxxRepository`/`RedisXxxRepository`, `XxxRequest`/`XxxResponse` for DTOs, PascalCase error variants
- **String formatting**: Prefer `format!("User {username}")` over `format!("User {}", username)`
- **Error handling**: Domain errors in `ports::error::Error`, mapped to HTTP status codes via `HttpError` in handlers
- **Tests with infra deps**: Mark `#[ignore]`, place in `#[cfg(test)] mod tests` at end of file
- **OIDC is optional**: Routes return 503 if OIDC is not configured (missing keys/clients). Auth codes are stored in PostgreSQL (table `oauth_auth_codes`). Refresh tokens (`grant_type=refresh_token`, only for clients with `refresh_token` in `grant_types`) are rotated on use, 30-day TTL, stored as SHA-256 hashes (`oauth_refresh_tokens`). Loopback redirect URIs match ignoring port (RFC 8252). `/.well-known/oauth-authorization-server` serves the same metadata as `openid-configuration`. Open Dynamic Client Registration (`POST /oauth/register`, RFC 7591) is enabled by `OIDC_DYNAMIC_REGISTRATION=true`: public clients only (`token_endpoint_auth_method=none`, PKCE S256 mandatory), stored in PostgreSQL (`oauth_clients`); `CompositeClientStore` looks up YAML clients first, then DB

## Key Environment Variables

| Variable | Values | Description |
|----------|--------|-------------|
| `SESSION_STORAGE` | `postgres` (default), `redis`, `sqlite` | Session storage backend |
| `TICKET_STORAGE` | `postgres` (default), `redis`, `sqlite` | Ticket storage backend |
| `CREDENTIALS_STORAGE` | `postgres` (default), `redis`, `sqlite` | Credentials storage backend |
| `SQLITE_PATH` | file path | SQLite database file (default: `zid.db`) |
| `TRUSTED_DOMAINS` | comma-separated | Trusted domains for return_to |
| `ZID_COOKIE_SECURE` | `auto`, `true`, `false` | Secure flag for SSO cookie |
| `OIDC_ENABLED` | `true` (default), `false` | Enable OIDC/OAuth 2.0 |
| `OIDC_ISSUER` | URL | Issuer base URL (discovery, JWT) |
| `OIDC_CLIENTS_FILE` | path | YAML client config file |
| `OIDC_DYNAMIC_REGISTRATION` | `true`, `false` (default) | Open dynamic client registration (RFC 7591) |
| `OIDC_JWT_PRIVATE_KEY` | path to PEM | Private key for JWT signing |
| `OIDC_JWT_PUBLIC_KEY` | path to PEM | Public key (JWKS, verification) |

Full list in `.env.example`.

## Constraints

- Do not use `sudo` — surface commands requiring elevated privileges to the user
- Do not change the hexagonal architecture without discussion
- New repositories: trait in `src/ports/`, implementations in `src/adapters/persistence/`
- Migrations in `migrations/` use `IF NOT EXISTS`/`IF EXISTS` for idempotency
