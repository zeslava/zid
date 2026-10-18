// PostgreSQL-реализация репозитория refresh tokens

use postgres::NoTls;
use r2d2::Pool;
use r2d2_postgres::PostgresConnectionManager;

use crate::ports::{
    entities::RefreshToken, error::Error, refresh_token_repository::RefreshTokenRepository,
};

pub struct PostgresRefreshTokenRepository {
    pool: Pool<PostgresConnectionManager<NoTls>>,
}

impl PostgresRefreshTokenRepository {
    pub fn new(pool: Pool<PostgresConnectionManager<NoTls>>) -> Self {
        PostgresRefreshTokenRepository { pool }
    }
}

impl RefreshTokenRepository for PostgresRefreshTokenRepository {
    fn create(&self, token: &RefreshToken) -> Result<(), Error> {
        let mut conn = self
            .pool
            .get()
            .map_err(|e| Error::Repository(e.to_string()))?;

        let expires_at = token.expires_at as i64;
        let scopes = token.scopes.join(" ");

        conn.execute(
            "INSERT INTO oauth_refresh_tokens (token_hash, client_id, user_id, scopes, expires_at) \
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &token.token_hash,
                &token.client_id,
                &token.user_id,
                &scopes,
                &expires_at,
            ],
        )
        .map_err(|e| Error::Repository(e.to_string()))?;

        Ok(())
    }

    fn take(&self, token_hash: &str) -> Result<RefreshToken, Error> {
        let mut conn = self
            .pool
            .get()
            .map_err(|e| Error::Repository(e.to_string()))?;

        // DELETE ... RETURNING: параллельные запросы не смогут погасить один токен дважды
        let row = conn
            .query_opt(
                "DELETE FROM oauth_refresh_tokens WHERE token_hash = $1 \
                 RETURNING token_hash, client_id, user_id, scopes, expires_at",
                &[&token_hash],
            )
            .map_err(|e| Error::Repository(e.to_string()))?
            .ok_or(Error::InvalidGrant)?;

        let expires_at: i64 = row.get(4);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        if expires_at <= now {
            return Err(Error::InvalidGrant);
        }

        let scopes_str: String = row.get(3);
        let scopes = scopes_str.split_whitespace().map(String::from).collect();

        Ok(RefreshToken {
            token_hash: row.get(0),
            client_id: row.get(1),
            user_id: row.get(2),
            scopes,
            expires_at: expires_at as u64,
        })
    }
}
