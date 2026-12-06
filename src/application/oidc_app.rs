// Реализация OIDC/OAuth 2.0 сервиса

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use sha2::{Digest, Sha256};

use crate::application::oidc_jwt::OidcJwtKeys;
use crate::ports::{
    auth_code_repository::AuthCodeRepository,
    client_store::ClientStore,
    entities::{AuthCode, ClientRegistration, Jwks, OAuthClient, RefreshToken, TokenSet, UserInfo},
    error::Error,
    oidc_service::OidcService,
    refresh_token_repository::RefreshTokenRepository,
    user_repository::UserRepository,
};

const AUTH_CODE_TTL_SECS: u64 = 300;
const REFRESH_TOKEN_TTL_SECS: u64 = 30 * 24 * 3600;

// Ограничения динамической регистрации (RFC 7591)
const DYNAMIC_GRANT_TYPES: &[&str] = &["authorization_code", "refresh_token"];
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LEN: usize = 2048;
const MAX_CLIENT_NAME_LEN: usize = 200;

pub struct OidcApp {
    clients: Arc<dyn ClientStore>,
    auth_codes: Arc<dyn AuthCodeRepository>,
    refresh_tokens: Arc<dyn RefreshTokenRepository>,
    jwt: Arc<OidcJwtKeys>,
    users: Arc<dyn UserRepository>,
    issuer: String,
}

impl OidcApp {
    pub fn new(
        clients: Arc<dyn ClientStore>,
        auth_codes: Arc<dyn AuthCodeRepository>,
        refresh_tokens: Arc<dyn RefreshTokenRepository>,
        jwt: Arc<OidcJwtKeys>,
        users: Arc<dyn UserRepository>,
        issuer: String,
    ) -> Self {
        OidcApp {
            clients,
            auth_codes,
            refresh_tokens,
            jwt,
            users,
            issuer,
        }
    }

    /// Выдать refresh token, если клиенту разрешён grant refresh_token
    fn issue_refresh_token(
        &self,
        client: &OAuthClient,
        client_id: &str,
        user_id: &str,
        scopes: &[String],
    ) -> Result<Option<String>, Error> {
        if !client.grant_types.iter().any(|g| g == "refresh_token") {
            return Ok(None);
        }
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + REFRESH_TOKEN_TTL_SECS;
        self.refresh_tokens.create(&RefreshToken {
            token_hash: hash_token(&token),
            client_id: client_id.to_string(),
            user_id: user_id.to_string(),
            scopes: scopes.to_vec(),
            expires_at,
        })?;
        Ok(Some(token))
    }
}

fn hash_token(token: &str) -> String {
    BASE64_URL.encode(Sha256::digest(token.as_bytes()))
}

/// Сравнение redirect_uri. Для loopback (http://127.0.0.1, http://localhost, http://[::1])
/// порт игнорируется (RFC 8252 §7.3): нативные клиенты (MCP и т.п.) слушают на случайном порту.
fn redirect_uri_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    let (Ok(reg), Ok(req)) = (url::Url::parse(registered), url::Url::parse(requested)) else {
        return false;
    };
    let is_loopback = |u: &url::Url| {
        u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    };
    is_loopback(&reg)
        && is_loopback(&req)
        && reg.host_str() == req.host_str()
        && reg.path() == req.path()
        && reg.query() == req.query()
}

impl OidcService for OidcApp {
    fn create_authorization_code(
        &self,
        client_id: &str,
        user_id: &str,
        redirect_uri: &str,
        scope: Option<&str>,
        code_challenge: Option<&str>,
        code_challenge_method: Option<&str>,
    ) -> Result<AuthCode, Error> {
        let client = self
            .clients
            .get_client(client_id)
            .ok_or(Error::InvalidClient)?;
        if !client.grant_types.iter().any(|g| g == "authorization_code") {
            return Err(Error::UnauthorizedClient);
        }
        if !client
            .redirect_uris
            .iter()
            .any(|u| redirect_uri_matches(u, redirect_uri))
        {
            return Err(Error::InvalidRequest(
                "redirect_uri does not match".to_string(),
            ));
        }
        if client.require_pkce
            && (code_challenge.is_none() || code_challenge_method != Some("S256"))
        {
            return Err(Error::InvalidRequest(
                "PKCE with S256 is required".to_string(),
            ));
        }
        let scopes: Vec<String> = scope
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        let code = uuid::Uuid::new_v4().to_string();
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + AUTH_CODE_TTL_SECS;
        let auth_code = AuthCode {
            code: code.clone(),
            client_id: client_id.to_string(),
            user_id: user_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            code_challenge: code_challenge.map(String::from),
            code_challenge_method: code_challenge_method.map(String::from),
            expires_at,
            scopes: scopes.clone(),
        };
        self.auth_codes.create(&auth_code, AUTH_CODE_TTL_SECS)?;
        Ok(auth_code)
    }

    fn exchange_code(
        &self,
        code: &str,
        client_id: &str,
        redirect_uri: &str,
        code_verifier: Option<&str>,
        client_secret: Option<&str>,
    ) -> Result<TokenSet, Error> {
        let client = self
            .clients
            .get_client(client_id)
            .ok_or(Error::InvalidClient)?;
        // Конфиденциальный клиент обязан предъявить секрет
        if let Some(secret) = &client.client_secret {
            if client_secret != Some(secret.as_str()) {
                return Err(Error::InvalidClient);
            }
        }
        let stored = self.auth_codes.get(code)?;
        if stored.client_id != client_id {
            return Err(Error::InvalidGrant);
        }
        if stored.redirect_uri != redirect_uri {
            return Err(Error::InvalidGrant);
        }
        if let (Some(challenge), Some(verifier)) = (&stored.code_challenge, code_verifier) {
            let method = stored.code_challenge_method.as_deref().unwrap_or("plain");
            if method == "S256" {
                let computed = BASE64_URL.encode(Sha256::digest(verifier.as_bytes()));
                if computed != *challenge {
                    return Err(Error::InvalidGrant);
                }
            } else if method == "plain" && verifier != challenge {
                return Err(Error::InvalidGrant);
            }
        } else if stored.code_challenge.is_some() && code_verifier.is_none() {
            return Err(Error::InvalidGrant);
        }
        self.auth_codes.delete(code)?;

        let scope_str = if stored.scopes.is_empty() {
            None
        } else {
            Some(stored.scopes.join(" "))
        };
        let wants_openid = stored.scopes.iter().any(|s| s == "openid");
        let access_token = self.jwt.sign_access_token(
            &self.issuer,
            &stored.user_id,
            client_id,
            scope_str.as_deref(),
        )?;
        let id_token = if wants_openid {
            let user = self.users.get(&stored.user_id).ok();
            let name = user.as_ref().map(|u| u.username.clone());
            let email = stored
                .scopes
                .iter()
                .any(|s| s == "email")
                .then(|| user.as_ref().map(|u| format!("{}@zid.local", u.username)))
                .flatten();
            let auth_time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            Some(self.jwt.sign_id_token(
                &self.issuer,
                &stored.user_id,
                client_id,
                name.as_deref(),
                name.as_deref(),
                Some(auth_time),
                email.as_deref(),
            )?)
        } else {
            None
        };
        let refresh_token =
            self.issue_refresh_token(&client, client_id, &stored.user_id, &stored.scopes)?;
        Ok(TokenSet {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: OidcJwtKeys::expires_in_secs(),
            refresh_token,
            id_token,
            scope: scope_str,
        })
    }

    fn refresh(
        &self,
        refresh_token: &str,
        client_id: &str,
        client_secret: Option<&str>,
    ) -> Result<TokenSet, Error> {
        let client = self
            .clients
            .get_client(client_id)
            .ok_or(Error::InvalidClient)?;
        if !client.grant_types.iter().any(|g| g == "refresh_token") {
            return Err(Error::UnauthorizedClient);
        }
        // Конфиденциальный клиент обязан предъявить секрет
        if let Some(secret) = &client.client_secret {
            if client_secret != Some(secret.as_str()) {
                return Err(Error::InvalidClient);
            }
        }
        let token_hash = hash_token(refresh_token);
        // Ротация: старый токен одноразовый
        let stored = self.refresh_tokens.take(&token_hash)?;
        if stored.client_id != client_id {
            return Err(Error::InvalidGrant);
        }
        // Удалённый пользователь не должен продлевать доступ
        self.users
            .get(&stored.user_id)
            .map_err(|_| Error::InvalidGrant)?;

        let scope_str = if stored.scopes.is_empty() {
            None
        } else {
            Some(stored.scopes.join(" "))
        };
        let access_token = self.jwt.sign_access_token(
            &self.issuer,
            &stored.user_id,
            client_id,
            scope_str.as_deref(),
        )?;
        let refresh_token =
            self.issue_refresh_token(&client, client_id, &stored.user_id, &stored.scopes)?;
        Ok(TokenSet {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: OidcJwtKeys::expires_in_secs(),
            refresh_token,
            id_token: None,
            scope: scope_str,
        })
    }

    fn issue_client_credentials_tokens(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<TokenSet, Error> {
        let _client = self
            .clients
            .get_client(client_id)
            .ok_or(Error::InvalidClient)?;
        if !_client
            .grant_types
            .iter()
            .any(|g| g == "client_credentials")
        {
            return Err(Error::UnauthorizedClient);
        }
        match &_client.client_secret {
            Some(secret) if secret == client_secret => {}
            _ => return Err(Error::InvalidClient),
        }
        let access_token = self
            .jwt
            .sign_access_token(&self.issuer, client_id, client_id, None)?;
        Ok(TokenSet {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: OidcJwtKeys::expires_in_secs(),
            refresh_token: None,
            id_token: None,
            scope: None,
        })
    }

    fn validate_access_token(&self, access_token: &str) -> Result<UserInfo, Error> {
        let (mut info, scope) = self.jwt.verify_access_token(access_token, &self.issuer)?;
        if let Ok(user) = self.users.get(&info.sub) {
            let username = user.username.clone();
            info.name = Some(username.clone());
            info.preferred_username = Some(username.clone());
            if scope
                .as_deref()
                .map_or(false, |s| s.split_whitespace().any(|x| x == "email"))
            {
                info.email = Some(format!("{username}@zid.local"));
            }
        }
        Ok(info)
    }

    fn validate_userinfo_token(&self, token: &str) -> Result<UserInfo, Error> {
        // Сначала пробуем как access_token
        if let Ok(info) = self.validate_access_token(token) {
            return Ok(info);
        }
        // Иначе пробуем как id_token (issuer обязателен, aud не проверяем для упрощения)
        self.jwt.verify_id_token(token, &self.issuer, None)
    }

    fn get_jwks(&self) -> Jwks {
        self.jwt.get_jwks().clone()
    }

    fn register_client(&self, registration: ClientRegistration) -> Result<OAuthClient, Error> {
        // Открытая регистрация: только публичные клиенты, секрет выдавать бессмысленно
        if let Some(method) = registration.token_endpoint_auth_method.as_deref() {
            if method != "none" {
                return Err(Error::InvalidClientMetadata(format!(
                    "token_endpoint_auth_method {method} is not supported, use none"
                )));
            }
        }
        if let Some(types) = &registration.response_types {
            if types.iter().any(|t| t != "code") {
                return Err(Error::InvalidClientMetadata(
                    "only response_type code is supported".to_string(),
                ));
            }
        }
        let grant_types = registration
            .grant_types
            .unwrap_or_else(|| vec!["authorization_code".to_string()]);
        if let Some(g) = grant_types
            .iter()
            .find(|g| !DYNAMIC_GRANT_TYPES.contains(&g.as_str()))
        {
            return Err(Error::InvalidClientMetadata(format!(
                "grant_type {g} is not allowed"
            )));
        }
        if !grant_types.iter().any(|g| g == "authorization_code") {
            return Err(Error::InvalidClientMetadata(
                "grant_types must include authorization_code".to_string(),
            ));
        }
        if registration.redirect_uris.is_empty() {
            return Err(Error::InvalidRedirectUri(
                "redirect_uris is required".to_string(),
            ));
        }
        if registration.redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(Error::InvalidRedirectUri(format!(
                "at most {MAX_REDIRECT_URIS} redirect_uris allowed"
            )));
        }
        for uri in &registration.redirect_uris {
            validate_dynamic_redirect_uri(uri)?;
        }
        if registration
            .client_name
            .as_ref()
            .is_some_and(|n| n.chars().count() > MAX_CLIENT_NAME_LEN)
        {
            return Err(Error::InvalidClientMetadata(format!(
                "client_name is longer than {MAX_CLIENT_NAME_LEN} characters"
            )));
        }

        let mut dedup_grants: Vec<String> = Vec::new();
        for g in grant_types {
            if !dedup_grants.contains(&g) {
                dedup_grants.push(g);
            }
        }
        let issued_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let client = OAuthClient {
            client_id: uuid::Uuid::new_v4().to_string(),
            client_name: registration.client_name,
            client_secret: None,
            redirect_uris: registration.redirect_uris,
            grant_types: dedup_grants,
            require_pkce: true,
            client_id_issued_at: Some(issued_at),
        };
        self.clients.register_client(&client)?;
        Ok(client)
    }
}

/// Проверка redirect_uri при динамической регистрации:
/// https, http только для loopback (RFC 8252 §7.3), либо private-use схема нативного приложения (§7.1).
/// Private-use схема — обратное доменное имя, URI содержит путь без authority (§8.4).
/// Fragment (RFC 6749 §3.1.2) и учётные данные запрещены.
fn validate_dynamic_redirect_uri(uri: &str) -> Result<(), Error> {
    if uri.len() > MAX_REDIRECT_URI_LEN {
        return Err(Error::InvalidRedirectUri(format!(
            "redirect_uri is longer than {MAX_REDIRECT_URI_LEN} characters"
        )));
    }
    let parsed = url::Url::parse(uri)
        .map_err(|_| Error::InvalidRedirectUri(format!("{uri}: not an absolute URI")))?;
    if parsed.fragment().is_some() {
        return Err(Error::InvalidRedirectUri(format!(
            "{uri}: fragment is not allowed"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::InvalidRedirectUri(format!(
            "{uri}: credentials are not allowed"
        )));
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) => Ok(()),
        "http" => Err(Error::InvalidRedirectUri(format!(
            "{uri}: http is allowed only for loopback"
        ))),
        scheme
            if scheme.contains('.')
                && scheme.split('.').all(|label| {
                    !label.is_empty()
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
                && !parsed.has_authority()
                && parsed.path().starts_with('/')
                && !parsed.path().starts_with("//") =>
        {
            Ok(())
        }
        _ => Err(Error::InvalidRedirectUri(format!(
            "{uri}: use https, loopback http, or a reverse-domain scheme with an absolute path and no authority"
        ))),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ports::entities::User;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const REDIRECT_URI: &str = "http://127.0.0.1:49152/callback";
    const USER_ID: &str = "test-user";
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    #[derive(Default)]
    pub(crate) struct TestRepositories {
        clients: Mutex<HashMap<String, OAuthClient>>,
        codes: Mutex<HashMap<String, AuthCode>>,
        refresh_tokens: Mutex<HashMap<String, RefreshToken>>,
    }

    impl ClientStore for TestRepositories {
        fn get_client(&self, client_id: &str) -> Option<OAuthClient> {
            self.clients.lock().unwrap().get(client_id).cloned()
        }

        fn register_client(&self, client: &OAuthClient) -> Result<(), Error> {
            self.clients
                .lock()
                .unwrap()
                .insert(client.client_id.clone(), client.clone());
            Ok(())
        }
    }

    impl AuthCodeRepository for TestRepositories {
        fn create(&self, code: &AuthCode, _ttl_secs: u64) -> Result<(), Error> {
            self.codes
                .lock()
                .unwrap()
                .insert(code.code.clone(), code.clone());
            Ok(())
        }

        fn get(&self, code: &str) -> Result<AuthCode, Error> {
            self.codes
                .lock()
                .unwrap()
                .get(code)
                .cloned()
                .ok_or(Error::InvalidGrant)
        }

        fn delete(&self, code: &str) -> Result<(), Error> {
            self.codes.lock().unwrap().remove(code);
            Ok(())
        }
    }

    impl RefreshTokenRepository for TestRepositories {
        fn create(&self, token: &RefreshToken) -> Result<(), Error> {
            self.refresh_tokens
                .lock()
                .unwrap()
                .insert(token.token_hash.clone(), token.clone());
            Ok(())
        }

        fn take(&self, hash: &str) -> Result<RefreshToken, Error> {
            self.refresh_tokens
                .lock()
                .unwrap()
                .remove(hash)
                .ok_or(Error::InvalidGrant)
        }
    }

    struct TestUsers;

    impl UserRepository for TestUsers {
        fn get(&self, user_id: &str) -> Result<User, Error> {
            if user_id != USER_ID {
                return Err(Error::UserNotFound);
            }
            Ok(User {
                id: USER_ID.to_string(),
                username: "alice".to_string(),
                telegram_id: None,
                telegram_username: None,
                telegram_first_name: None,
                telegram_last_name: None,
            })
        }

        fn get_by_username(&self, _: &str) -> Result<User, Error> {
            unreachable!("В этих тестах поиск по имени не используется")
        }

        fn create(&self, _: &str) -> Result<(), Error> {
            unreachable!("В этих тестах создание пользователя не используется")
        }

        fn get_by_telegram_id(&self, _: i64) -> Result<User, Error> {
            unreachable!("В этих тестах Telegram не используется")
        }

        fn create_telegram_user(
            &self,
            _: i64,
            _: Option<String>,
            _: Option<String>,
            _: Option<String>,
        ) -> Result<User, Error> {
            unreachable!("В этих тестах Telegram не используется")
        }

        fn update_telegram_data(
            &self,
            _: &str,
            _: i64,
            _: Option<String>,
            _: Option<String>,
            _: Option<String>,
        ) -> Result<(), Error> {
            unreachable!("В этих тестах Telegram не используется")
        }
    }

    pub(crate) fn setup_test_app(
        users: Arc<dyn UserRepository>,
    ) -> (Arc<OidcApp>, Arc<TestRepositories>) {
        let repositories = Arc::new(TestRepositories::default());
        let app = Arc::new(OidcApp::new(
            repositories.clone(),
            repositories.clone(),
            repositories.clone(),
            crate::application::oidc_jwt::tests::setup_test_keys(),
            users,
            "https://zid.example.com".to_string(),
        ));
        (app, repositories)
    }

    fn registration() -> ClientRegistration {
        ClientRegistration {
            redirect_uris: vec![REDIRECT_URI.to_string()],
            ..Default::default()
        }
    }

    #[test]
    fn dynamic_redirect_uri_accepts_web_loopback_and_reverse_domain_schemes() {
        for uri in [
            "https://example.com/callback?provider=zid",
            "https://[::1]:8443/callback",
            REDIRECT_URI,
            "http://localhost:49152/callback",
            "http://[::1]:49152/callback",
            "com.example.app:/oauth2redirect/zid",
            "com.example.my-app:/callback?provider=zid",
        ] {
            assert!(validate_dynamic_redirect_uri(uri).is_ok(), "Отклонён {uri}");
        }
    }

    #[test]
    fn dynamic_redirect_uri_rejects_other_schemes_and_invalid_native_uris() {
        for uri in [
            "javascript:alert(1)",
            "data:text/html,test",
            "file:///tmp/callback",
            "vbscript:msgbox(1)",
            "blob:https://example.com/id",
            "about:blank",
            "ftp://example.com/callback",
            "ws://example.com/callback",
            "wss://example.com/callback",
            "mailto:alice@example.com",
            "tel:+12345",
            "sms:+12345",
            "urn:example:callback",
            "intent:/callback",
            "myapp:/callback",
            "ms-vscode:/callback",
            "com..example:/callback",
            "com.-example:/callback",
            "com.example-:/callback",
            "com.example+app:/callback",
            "com.example.:/callback",
            "com.example.app:callback",
            "com.example.app:",
            "com.example.app://callback",
            "com.example.app:///callback",
            "javascript.example:alert(1)",
        ] {
            assert!(
                matches!(
                    validate_dynamic_redirect_uri(uri),
                    Err(Error::InvalidRedirectUri(_))
                ),
                "Принят {uri}"
            );
        }
    }

    #[test]
    fn dynamic_redirect_uri_rejects_fragments_credentials_and_remote_http() {
        for uri in [
            "",
            "/callback",
            "//example.com/callback",
            "https://",
            "http://[::1",
            "http://example.com/callback",
            "http://localhost.example.com/callback",
            "http://192.168.1.1/callback",
            "http://[::2]/callback",
            "https://example.com/callback#fragment",
            "http://127.0.0.1/callback#",
            "com.example.app:/callback#fragment",
            "https://alice:secret@example.com/callback",
            "https://alice@example.com/callback",
            "http://alice@localhost/callback",
        ] {
            assert!(
                matches!(
                    validate_dynamic_redirect_uri(uri),
                    Err(Error::InvalidRedirectUri(_))
                ),
                "Принят {uri}"
            );
        }
        let prefix = "https://example.com/";
        let uri = format!(
            "{prefix}{}",
            "a".repeat(MAX_REDIRECT_URI_LEN - prefix.len())
        );
        assert!(validate_dynamic_redirect_uri(&uri).is_ok());
        assert!(matches!(
            validate_dynamic_redirect_uri(&format!("{uri}a")),
            Err(Error::InvalidRedirectUri(_))
        ));
    }

    #[test]
    fn registration_persists_unique_public_clients_with_defaults() {
        let (app, repositories) = setup_test_app(Arc::new(TestUsers));
        let client = app.register_client(registration()).unwrap();
        let second = app.register_client(registration()).unwrap();
        assert_ne!(client.client_id, second.client_id);
        assert!(uuid::Uuid::parse_str(&client.client_id).is_ok());
        let saved = repositories.get_client(&client.client_id).unwrap();
        assert_eq!(saved.redirect_uris, [REDIRECT_URI]);
        assert_eq!(saved.grant_types, ["authorization_code"]);
        assert!(saved.client_secret.is_none());
        assert!(saved.client_name.is_none());
        assert!(saved.require_pkce);
        assert!(saved.client_id_issued_at.is_some_and(|t| t > 0));
    }

    #[test]
    fn registration_rejects_invalid_metadata_without_persisting() {
        let (app, repositories) = setup_test_app(Arc::new(TestUsers));
        for metadata in [
            json!({"token_endpoint_auth_method": "client_secret_basic"}),
            json!({"token_endpoint_auth_method": "client_secret_post"}),
            json!({"response_types": ["token"]}),
            json!({"response_types": ["code", "id_token"]}),
            json!({"grant_types": ["client_credentials"]}),
            json!({"grant_types": ["authorization_code", "password"]}),
            json!({"grant_types": ["refresh_token"]}),
            json!({"grant_types": []}),
            json!({"client_name": "я".repeat(MAX_CLIENT_NAME_LEN + 1)}),
        ] {
            let mut input: ClientRegistration = serde_json::from_value(metadata.clone()).unwrap();
            input.redirect_uris = vec![REDIRECT_URI.to_string()];
            assert!(
                matches!(
                    app.register_client(input),
                    Err(Error::InvalidClientMetadata(_))
                ),
                "Приняты метаданные {metadata}"
            );
        }
        assert!(repositories.clients.lock().unwrap().is_empty());
    }

    #[test]
    fn registration_enforces_redirect_uri_count_and_validation() {
        let (app, repositories) = setup_test_app(Arc::new(TestUsers));
        for uris in [
            vec![],
            vec![REDIRECT_URI.to_string(); MAX_REDIRECT_URIS + 1],
            vec![
                REDIRECT_URI.to_string(),
                "mailto:alice@example.com".to_string(),
            ],
        ] {
            assert!(matches!(
                app.register_client(ClientRegistration {
                    redirect_uris: uris,
                    ..Default::default()
                }),
                Err(Error::InvalidRedirectUri(_))
            ));
        }
        assert!(repositories.clients.lock().unwrap().is_empty());
        let client = app
            .register_client(ClientRegistration {
                redirect_uris: (0..MAX_REDIRECT_URIS)
                    .map(|i| format!("https://example.com/callback/{i}"))
                    .collect(),
                client_name: Some("я".repeat(MAX_CLIENT_NAME_LEN)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(client.redirect_uris.len(), MAX_REDIRECT_URIS);
        assert_eq!(
            client.client_name.unwrap().chars().count(),
            MAX_CLIENT_NAME_LEN
        );
    }

    #[test]
    fn dynamically_registered_client_requires_s256_pkce_and_registered_redirect() {
        let (app, repositories) = setup_test_app(Arc::new(TestUsers));
        let client = app.register_client(registration()).unwrap();
        for (challenge, method) in [
            (None, None),
            (None, Some("S256")),
            (Some(CHALLENGE), None),
            (Some(CHALLENGE), Some("plain")),
        ] {
            assert!(matches!(
                app.create_authorization_code(
                    &client.client_id,
                    USER_ID,
                    REDIRECT_URI,
                    None,
                    challenge,
                    method
                ),
                Err(Error::InvalidRequest(_))
            ));
        }
        assert!(matches!(
            app.create_authorization_code(
                &client.client_id,
                USER_ID,
                "https://other.example.com/callback",
                None,
                Some(CHALLENGE),
                Some("S256")
            ),
            Err(Error::InvalidRequest(_))
        ));
        assert!(repositories.codes.lock().unwrap().is_empty());
    }

    #[test]
    fn registered_client_can_exchange_pkce_code_and_rotate_refresh_token() {
        let (app, _) = setup_test_app(Arc::new(TestUsers));
        let client = app
            .register_client(ClientRegistration {
                grant_types: Some(vec![
                    "authorization_code".to_string(),
                    "refresh_token".to_string(),
                    "refresh_token".to_string(),
                ]),
                token_endpoint_auth_method: Some("none".to_string()),
                response_types: Some(vec!["code".to_string()]),
                ..registration()
            })
            .unwrap();
        assert_eq!(client.grant_types, ["authorization_code", "refresh_token"]);
        // Зарегистрированный loopback URI допускает другой порт, но обмен использует точный URI запроса.
        let redirect = "http://127.0.0.1:54321/callback";
        let code = app
            .create_authorization_code(
                &client.client_id,
                USER_ID,
                redirect,
                Some("openid profile"),
                Some(CHALLENGE),
                Some("S256"),
            )
            .unwrap();
        for verifier in [None, Some("wrong-verifier")] {
            assert!(matches!(
                app.exchange_code(&code.code, &client.client_id, redirect, verifier, None),
                Err(Error::InvalidGrant)
            ));
        }
        assert!(matches!(
            app.exchange_code(
                &code.code,
                &client.client_id,
                REDIRECT_URI,
                Some(VERIFIER),
                None
            ),
            Err(Error::InvalidGrant)
        ));
        let tokens = app
            .exchange_code(
                &code.code,
                &client.client_id,
                redirect,
                Some(VERIFIER),
                None,
            )
            .unwrap();
        assert_eq!(tokens.scope.as_deref(), Some("openid profile"));
        assert_eq!(
            app.validate_access_token(&tokens.access_token).unwrap().sub,
            USER_ID
        );
        assert_eq!(
            app.jwt
                .verify_id_token(
                    tokens.id_token.as_deref().unwrap(),
                    &app.issuer,
                    Some(&client.client_id)
                )
                .unwrap()
                .sub,
            USER_ID
        );
        assert!(matches!(
            app.exchange_code(
                &code.code,
                &client.client_id,
                redirect,
                Some(VERIFIER),
                None
            ),
            Err(Error::InvalidGrant)
        ));
        let refresh = tokens.refresh_token.unwrap();
        let rotated = app.refresh(&refresh, &client.client_id, None).unwrap();
        assert_ne!(rotated.refresh_token.as_deref(), Some(refresh.as_str()));
        assert_eq!(
            app.validate_access_token(&rotated.access_token)
                .unwrap()
                .sub,
            USER_ID
        );
        assert!(matches!(
            app.refresh(&refresh, &client.client_id, None),
            Err(Error::InvalidGrant)
        ));
    }
}
