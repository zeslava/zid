// Реализация OIDC/OAuth 2.0 сервиса

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use sha2::{Digest, Sha256};

use crate::application::oidc_jwt::OidcJwtKeys;
use crate::ports::{
    auth_code_repository::AuthCodeRepository,
    client_store::ClientStore,
    entities::{AuthCode, Jwks, OAuthClient, RefreshToken, TokenSet, UserInfo},
    error::Error,
    oidc_service::OidcService,
    refresh_token_repository::RefreshTokenRepository,
    user_repository::UserRepository,
};

const AUTH_CODE_TTL_SECS: u64 = 300;
const REFRESH_TOKEN_TTL_SECS: u64 = 30 * 24 * 3600;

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
        let (mut info, scope) = self.jwt.verify_access_token(access_token)?;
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
}
