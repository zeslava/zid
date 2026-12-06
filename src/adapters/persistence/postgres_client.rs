// PostgreSQL-хранилище динамически зарегистрированных OAuth-клиентов (RFC 7591)

use postgres::NoTls;
use r2d2::Pool;
use r2d2_postgres::PostgresConnectionManager;
use tracing::error;

use crate::ports::{client_store::ClientStore, entities::OAuthClient, error::Error};

pub struct PostgresClientStore {
    pool: Pool<PostgresConnectionManager<NoTls>>,
}

impl PostgresClientStore {
    pub fn new(pool: Pool<PostgresConnectionManager<NoTls>>) -> Self {
        PostgresClientStore { pool }
    }
}

impl ClientStore for PostgresClientStore {
    fn get_client(&self, client_id: &str) -> Option<OAuthClient> {
        let mut conn = self
            .pool
            .get()
            .inspect_err(|e| error!(error = %e, "oauth_clients: pool"))
            .ok()?;
        let row = conn
            .query_opt(
                "SELECT client_id, client_name, redirect_uris, grant_types, client_id_issued_at \
                 FROM oauth_clients WHERE client_id = $1",
                &[&client_id],
            )
            .inspect_err(|e| error!(error = %e, "oauth_clients: select"))
            .ok()??;
        let issued_at: i64 = row.get(4);
        // Динамические клиенты всегда публичные: секрета нет, PKCE обязателен
        Some(OAuthClient {
            client_id: row.get(0),
            client_name: row.get(1),
            client_secret: None,
            redirect_uris: row.get(2),
            grant_types: row.get(3),
            require_pkce: true,
            client_id_issued_at: Some(issued_at as u64),
        })
    }

    fn register_client(&self, client: &OAuthClient) -> Result<(), Error> {
        let mut conn = self
            .pool
            .get()
            .map_err(|e| Error::Repository(e.to_string()))?;

        let issued_at = client.client_id_issued_at.unwrap_or_default() as i64;

        conn.execute(
            "INSERT INTO oauth_clients (client_id, client_name, redirect_uris, grant_types, client_id_issued_at) \
             VALUES ($1, $2, $3, $4, $5)",
            &[
                &client.client_id,
                &client.client_name,
                &client.redirect_uris,
                &client.grant_types,
                &issued_at,
            ],
        )
        .map_err(|e| Error::Repository(e.to_string()))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{
        oidc::{composite_client_store::CompositeClientStore, file_client_store::FileClientStore},
        persistence::{
            postgres_auth_code::PostgresAuthCodeRepository,
            postgres_refresh_token::PostgresRefreshTokenRepository,
            postgres_user::PostgresUserRepository,
        },
    };
    use crate::application::{oidc_app::OidcApp, oidc_jwt::tests::setup_test_keys};
    use crate::ports::{
        entities::ClientRegistration, oidc_service::OidcService, user_repository::UserRepository,
    };
    use std::sync::Arc;
    use testcontainers::{
        Container, GenericImage, ImageExt,
        core::{IntoContainerPort, WaitFor, wait::LogWaitStrategy},
        runners::SyncRunner,
    };

    fn setup_test_pool() -> (
        Container<GenericImage>,
        Pool<PostgresConnectionManager<NoTls>>,
    ) {
        // Сначала готов временный сервер initdb, затем основной сервер с TCP-портом.
        let container = GenericImage::new("postgres", "16-alpine")
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::Log(
                LogWaitStrategy::stdout_or_stderr("database system is ready to accept connections")
                    .with_times(2),
            ))
            .with_env_var("POSTGRES_PASSWORD", "zid-test-only")
            .with_env_var("POSTGRES_DB", "zid_test")
            .start()
            .unwrap();
        let mut config = postgres::Config::new();
        config
            .host(&container.get_host().unwrap().to_string())
            .port(container.get_host_port_ipv4(5432).unwrap())
            .user("postgres")
            .password("zid-test-only")
            .dbname("zid_test");
        let pool = Pool::builder()
            .max_size(2)
            .connection_timeout(std::time::Duration::from_secs(3))
            .build(PostgresConnectionManager::new(config, NoTls))
            .unwrap();
        crate::migrations::run_pg(&pool).unwrap();
        (container, pool)
    }

    #[test]
    #[ignore] // Требуется Docker; testcontainers запускает и удаляет отдельную БД PostgreSQL.
    fn dynamic_registration_persists_and_completes_postgres_oidc_flow() {
        let (_container, pool) = setup_test_pool();
        let users = Arc::new(PostgresUserRepository::new(pool.clone()));
        users.create("alice").unwrap();
        let user = users.get_by_username("alice").unwrap();
        let store = Arc::new(PostgresClientStore::new(pool.clone()));
        let clients = Arc::new(CompositeClientStore::new(
            Arc::new(FileClientStore::empty()),
            store,
        ));
        let app = OidcApp::new(
            clients,
            Arc::new(PostgresAuthCodeRepository::new(pool.clone())),
            Arc::new(PostgresRefreshTokenRepository::new(pool.clone())),
            setup_test_keys(),
            users,
            "https://zid.example.com".to_string(),
        );
        let redirect = "com.example.app:/callback";
        let client = app
            .register_client(ClientRegistration {
                client_name: Some("Native app".to_string()),
                redirect_uris: vec![redirect.to_string()],
                grant_types: Some(vec![
                    "authorization_code".to_string(),
                    "refresh_token".to_string(),
                ]),
                ..Default::default()
            })
            .unwrap();
        // Новый экземпляр хранилища читает клиента из БД, без кэша первого экземпляра.
        let reloaded = PostgresClientStore::new(pool.clone())
            .get_client(&client.client_id)
            .unwrap();
        assert_eq!(reloaded.client_name, client.client_name);
        assert_eq!(reloaded.redirect_uris, client.redirect_uris);
        assert_eq!(reloaded.grant_types, client.grant_types);
        assert_eq!(reloaded.client_id_issued_at, client.client_id_issued_at);
        assert!(reloaded.client_secret.is_none());
        assert!(reloaded.require_pkce);
        assert!(
            PostgresClientStore::new(pool)
                .get_client("unknown")
                .is_none()
        );

        let code = app
            .create_authorization_code(
                &client.client_id,
                &user.id,
                redirect,
                Some("openid profile"),
                Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"),
                Some("S256"),
            )
            .unwrap();
        let tokens = app
            .exchange_code(
                &code.code,
                &client.client_id,
                redirect,
                Some("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
                None,
            )
            .unwrap();
        assert_eq!(
            app.validate_access_token(&tokens.access_token).unwrap().sub,
            user.id
        );
        let refresh = tokens.refresh_token.unwrap();
        let rotated = app.refresh(&refresh, &client.client_id, None).unwrap();
        assert_ne!(rotated.refresh_token.as_deref(), Some(refresh.as_str()));
        assert_eq!(
            app.validate_access_token(&rotated.access_token)
                .unwrap()
                .sub,
            user.id
        );
        assert!(matches!(
            app.refresh(&refresh, &client.client_id, None),
            Err(Error::InvalidGrant)
        ));
    }
}
