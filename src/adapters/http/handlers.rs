// HTTP handlers (login, verify, logout)

use std::sync::Arc;

use tracing::{error, warn};

/// Экранирование строки для безопасной вставки в HTML-атрибуты и JS-литералы.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            '/' => out.push_str("&#x2F;"),
            _ => out.push(c),
        }
    }
    out
}

/// Ссылка "назад" на форму логина с сохранением return_to,
/// чтобы неудачная попытка входа не выбрасывала пользователя из OAuth-флоу.
fn back_href(return_to: Option<&str>) -> String {
    match return_to.filter(|s| !s.is_empty()) {
        Some(url) => format!("/?return_to={}", urlencoding::encode(url)),
        None => "/".to_string(),
    }
}

/// Страница "Unauthorized" со ссылкой обратно на форму логина (с сохранённым return_to)
fn login_error_page(return_to: Option<&str>) -> String {
    format!(
        r#"
        <!DOCTYPE html>
        <html>
        <head>
            <title>Unauthorized</title>
            <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
            <style>
                body {{ font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; }}
                .error {{ padding: 20px; background: #f8d7da; border: 1px solid #f5c6cb; border-radius: 4px; text-align: center; }}
                a {{ color: #007bff; text-decoration: none; }}
                a:hover {{ text-decoration: underline; }}
            </style>
        </head>
        <body>
            <div class="error">
                <h2>Unauthorized</h2>
                <p><a href="{}">← Back</a></p>
            </div>
        </body>
        </html>
        "#,
        html_escape(&back_href(return_to))
    )
}

/// CSRF: имя cookie и поля формы
const CSRF_COOKIE_NAME: &str = "zid_csrf";
/// Генерация случайного CSRF-токена (32 hex символа)
fn generate_csrf_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Извлечение CSRF-токена из cookie
fn get_csrf_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie_header = headers.get(axum::http::header::COOKIE)?;
    let cookie_str = cookie_header.to_str().ok()?;
    for part in cookie_str.split(';') {
        let part = part.trim();
        let mut it = part.splitn(2, '=');
        let name = it.next()?.trim();
        let value = it.next().unwrap_or("").trim();
        if name == CSRF_COOKIE_NAME && !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Проверка CSRF: сравнение cookie и form field (double-submit cookie pattern)
fn verify_csrf(headers: &HeaderMap, form_token: &str) -> bool {
    match get_csrf_cookie(headers) {
        Some(cookie_token) => {
            !cookie_token.is_empty() && !form_token.is_empty() && cookie_token == form_token
        }
        None => false,
    }
}

/// Строит Set-Cookie для CSRF-токена
fn build_csrf_cookie(token: &str, secure: bool) -> String {
    let mut out = format!("{CSRF_COOKIE_NAME}={token}; Path=/; SameSite=Lax");
    if secure {
        out.push_str("; Secure");
    }
    out
}

use axum::debug_handler;
use axum::{
    Form, Json,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{
    adapters::http::{
        dto::{
            ClientRegistrationResponse, ContinueAsRequest, CreateUserRequest, LoginRequest,
            LoginResponse, LogoutRequest,
            LogoutResponse, OidcDiscoveryResponse, TelegramLoginRequest, TokenErrorResponse,
            TokenSuccessResponse, VerifyRequest, VerifyResponse,
        },
        sso_cookie::{
            DEFAULT_SSO_TTL_SECS, build_clear_cookie, build_set_cookie, default_config_for_request,
            get_sso_session_id,
        },
    },
    adapters::telegram::TelegramAuthData,
    ports::{
        entities::{ClientRegistration, TokenSet},
        error::Error,
        oidc_service::OidcService,
        zid_service::ZidService,
    },
};

#[derive(Clone)]
pub struct RouterState {
    pub zid: Arc<dyn ZidService>,
    /// OIDC: при OIDC_ENABLED заполняется в main
    pub oidc: Option<Arc<dyn OidcService>>,
    /// Базовый URL issuer для OIDC (например https://zid.example.com)
    pub oidc_issuer: Option<String>,
    /// Открытая динамическая регистрация клиентов (OIDC_DYNAMIC_REGISTRATION)
    pub oidc_registration: bool,
}

impl RouterState {
    pub fn new(zid: Arc<dyn ZidService>) -> Self {
        Self {
            zid,
            oidc: None,
            oidc_issuer: None,
            oidc_registration: false,
        }
    }

    pub fn with_oidc(mut self, oidc: Arc<dyn OidcService>, issuer: String) -> Self {
        self.oidc = Some(oidc);
        self.oidc_issuer = Some(issuer);
        self
    }

    pub fn with_oidc_registration(mut self, enabled: bool) -> Self {
        self.oidc_registration = enabled;
        self
    }
}

// Health check endpoint
pub async fn health_check() -> impl IntoResponse {
    (StatusCode::OK, "OK")
}

pub async fn login_form(
    State(state): State<RouterState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let return_to_raw = params.get("return_to").map(|s| s.as_str()).unwrap_or("");
    let return_to = html_escape(return_to_raw);

    // Если пользователь явно нажал "войти под другим пользователем" — пропускаем ветку Continue
    // и чистим SSO cookie, чтобы показать форму логина.
    let force_switch = params.get("switch").map(|s| s.as_str()) == Some("1");

    // Если есть SSO cookie — аккуратно проверяем, что сессия действительно валидна.
    //
    // Если сессия невалидна/просрочена:
    // - не показываем "Continue"
    // - чистим cookie на клиенте (чтобы не было "залипания" на протухшей сессии)
    // - показываем обычную форму логина
    //
    // Важно: никаких повторных проверок — решение принимается один раз, далее просто строим ответ.
    let (signed_in_as, clear_cookie): (Option<String>, bool) = match get_sso_session_id(&headers) {
        _ if force_switch => (None, true),
        None => (None, false),
        Some(session_id) => {
            let state2 = state.clone();

            let resolved = tokio::task::spawn_blocking(move || {
                // resolve_session() делает sessions.get(session_id) — хранилище само
                // валидирует и чистит протухшую сессию — и отдаёт username.
                //
                // Тикет здесь не нужен, поэтому не используем continue_as(): он бы
                // плодил одноразовый тикет на каждый рендер страницы. Sliding refresh
                // сессии всё равно произойдёт в continue_as() при нажатии "Continue".
                state2.zid.resolve_session(&session_id)
            })
            .await;

            match resolved {
                Ok(Ok(v)) => (Some(v.username), false),
                _ => (None, true),
            }
        }
    };

    if let Some(username) = signed_in_as {
        let username = html_escape(&username);
        let csrf_token = generate_csrf_token();
        let cookie_secure = crate::adapters::http::sso_cookie::cookie_secure_effective(&headers);
        let csrf_cookie = build_csrf_cookie(&csrf_token, cookie_secure);

        let html = format!(
            r#"
                    <!DOCTYPE html>
                    <html>
                    <head>
                        <title>ZID Login</title>
                        <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                        <style>
                            body {{ font-family: Arial, sans-serif; max-width: 500px; margin: 100px auto; padding: 20px; }}
                            .card {{ padding: 20px; border: 1px solid #ddd; border-radius: 8px; }}
                            .muted {{ color: #666; }}
                            .row {{ display: flex; gap: 10px; margin-top: 15px; }}
                            button {{ padding: 10px; background: #007bff; color: white; border: none; border-radius: 4px; cursor: pointer; }}
                            button:hover {{ background: #0056b3; }}
                            form {{ margin: 0; }}
                            .secondary {{ background: #6c757d; }}
                            .secondary:hover {{ background: #545b62; }}
                            a {{ color: #007bff; text-decoration: none; }}
                            a:hover {{ text-decoration: underline; }}
                        </style>
                    </head>
                    <body>
                        <h1>ZID Login</h1>
                        <div class="card">
                            <p class="muted">Signed in as <strong>{username}</strong></p>

                            <div class="row">
                                <form method="post" action="/continue">
                                    <input type="hidden" name="return_to" value="{return_to}" />
                                    <input type="hidden" name="csrf_token" value="{csrf_token}" />
                                    <button type="submit">Continue as {username}</button>
                                </form>

                                <form method="get" action="/">
                                    <input type="hidden" name="switch" value="1" />
                                    <input type="hidden" name="return_to" value="{return_to}" />
                                    <button type="submit" class="secondary">Sign in as another user</button>
                                </form>
                            </div>

                            <p class="muted" style="margin-top: 15px;">
                                If you want to sign out from ZID, use the API <code>/logout</code>.
                            </p>
                        </div>
                    </body>
                    </html>
                    "#
        );

        let mut resp = axum::response::Html(html).into_response();
        resp.headers_mut().insert(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_str(&csrf_cookie).unwrap(),
        );
        return resp;
    }

    // Получаем bot username для Telegram Widget (опционально)
    let telegram_bot_username = std::env::var("TELEGRAM_BOT_USERNAME").unwrap_or_default();

    // Telegram Widget будет показываться только если настроен bot username
    let telegram_widget = if !telegram_bot_username.is_empty() {
        format!(
            r#"
            <div class="divider">
                <span>OR</span>
            </div>
            <div id="telegram-login-container">
                <script async src="https://telegram.org/js/telegram-widget.js?22"
                    data-telegram-login="{}"
                    data-size="large"
                    data-onauth="onTelegramAuth(user)"
                    data-request-access="write">
                </script>
            </div>
            "#,
            telegram_bot_username
        )
    } else {
        String::new()
    };

    let csrf_token = generate_csrf_token();
    let cookie_secure = crate::adapters::http::sso_cookie::cookie_secure_effective(&headers);
    let csrf_cookie = build_csrf_cookie(&csrf_token, cookie_secure);

    let html = format!(
        r#"
        <!DOCTYPE html>
        <html>
        <head>
            <title>ZID Login</title>
            <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
            <style>
                body {{ font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; }}
                form {{ display: flex; flex-direction: column; gap: 10px; }}
                input {{ padding: 10px; border: 1px solid #ddd; border-radius: 4px; }}
                button {{ padding: 10px; background: #007bff; color: white; border: none; border-radius: 4px; cursor: pointer; }}
                button:hover {{ background: #0056b3; }}
                .link {{ text-align: center; margin-top: 15px; }}
                a {{ color: #007bff; text-decoration: none; }}
                a:hover {{ text-decoration: underline; }}
                .divider {{
                    display: flex;
                    align-items: center;
                    text-align: center;
                    margin: 20px 0;
                }}
                .divider::before,
                .divider::after {{
                    content: '';
                    flex: 1;
                    border-bottom: 1px solid #ddd;
                }}
                .divider span {{
                    padding: 0 10px;
                    color: #666;
                    font-size: 14px;
                }}
                #telegram-login-container {{
                    display: flex;
                    justify-content: center;
                    margin: 15px 0;
                }}
                .loading {{
                    text-align: center;
                    color: #666;
                    padding: 10px;
                }}
            </style>
        </head>
        <body>
            <h1>ZID Login</h1>
            <form method="post" action="/">
                <input type="text" name="username" placeholder="Username" required />
                <input type="password" name="password" placeholder="Password" required />
                <input type="hidden" name="return_to" value="{}" />
                <input type="hidden" name="csrf_token" value="{}" />
                <button type="submit">Login</button>
            </form>
            {}
            <div class="link">
                <a href="/register">Don't have an account? Register</a>
            </div>
            <script>
                // Обработчик успешной аутентификации через Telegram
                function onTelegramAuth(user) {{
                    console.log('Telegram auth success:', user);

                    // Показываем индикатор загрузки
                    const container = document.getElementById('telegram-login-container');
                    container.innerHTML = '<div class="loading">Logging in via Telegram...</div>';

                    // Отправляем данные на сервер
                    fetch('/login/telegram', {{
                        method: 'POST',
                        headers: {{
                            'Content-Type': 'application/json',
                        }},
                        body: JSON.stringify({{
                            id: user.id,
                            first_name: user.first_name,
                            last_name: user.last_name,
                            username: user.username,
                            photo_url: user.photo_url,
                            auth_date: user.auth_date,
                            hash: user.hash,
                            return_to: '{}'
                        }})
                    }})
                    .then(response => {{
                        if (!response.ok) {{
                            return response.json().then(err => {{
                                throw new Error(err.error || 'Authentication failed');
                            }});
                        }}
                        return response.json();
                    }})
                    .then(data => {{
                        console.log('Login successful:', data);
                        // Редирект на return_to с тикетом
                        window.location.href = data.redirect_url;
                    }})
                    .catch(error => {{
                        console.error('Error:', error);
                        container.innerHTML = '<div class="loading" style="color: #dc3545;">Error: ' + error.message + '</div>';
                        // Восстанавливаем Telegram widget через 3 секунды
                        setTimeout(() => {{
                            location.reload();
                        }}, 3000);
                    }});
                }}
            </script>
        </body>
        </html>
        "#,
        return_to, csrf_token, telegram_widget, return_to
    );

    let mut resp = axum::response::Html(html).into_response();
    resp.headers_mut().append(
        axum::http::header::SET_COOKIE,
        axum::http::HeaderValue::from_str(&csrf_cookie).unwrap(),
    );

    if clear_cookie {
        let mut cookie_cfg = default_config_for_request(&headers);
        cookie_cfg.ttl_secs = DEFAULT_SSO_TTL_SECS;
        let clear_cookie_value = build_clear_cookie(&cookie_cfg);

        resp.headers_mut().append(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_str(&clear_cookie_value).unwrap(),
        );
    }

    resp
}

pub async fn register_form(
    State(_state): State<RouterState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let csrf_token = generate_csrf_token();
    let cookie_secure = crate::adapters::http::sso_cookie::cookie_secure_effective(&headers);
    let csrf_cookie = build_csrf_cookie(&csrf_token, cookie_secure);

    let html = format!(
        r#"
        <!DOCTYPE html>
        <html>
        <head>
            <title>ZID Registration</title>
            <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
            <style>
                body {{ font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; }}
                form {{ display: flex; flex-direction: column; gap: 10px; }}
                input {{ padding: 10px; border: 1px solid #ddd; border-radius: 4px; }}
                input.error {{ border-color: #dc3545; }}
                button {{ padding: 10px; background: #28a745; color: white; border: none; border-radius: 4px; cursor: pointer; }}
                button:hover {{ background: #218838; }}
                button:disabled {{ background: #6c757d; cursor: not-allowed; }}
                .link {{ text-align: center; margin-top: 15px; }}
                a {{ color: #007bff; text-decoration: none; }}
                a:hover {{ text-decoration: underline; }}
                .error-message {{ color: #dc3545; font-size: 14px; margin-top: -5px; display: none; }}
                .error-message.show {{ display: block; }}
            </style>
        </head>
        <body>
            <h1>Create Account</h1>
            <form method="post" action="/register" id="registerForm">
                <input type="text" name="username" id="username" placeholder="Username" required minlength="3" />
                <input type="password" name="password" id="password" placeholder="Password" required minlength="6" />
                <input type="password" name="password_confirm" id="password_confirm" placeholder="Confirm Password" required minlength="6" />
                <input type="hidden" name="csrf_token" value="{}" />
                <div class="error-message" id="passwordError">Passwords do not match</div>
                <button type="submit" id="submitBtn">Register</button>
            </form>"#,
        csrf_token
    );
    let html2 = r#"
            <div class="link">
                <a href="/">Already have an account? Login</a>
            </div>
            <script>
                const password = document.getElementById('password');
                const passwordConfirm = document.getElementById('password_confirm');
                const submitBtn = document.getElementById('submitBtn');
                const errorMessage = document.getElementById('passwordError');

                function validatePasswords() {
                    if (passwordConfirm.value.length > 0) {
                        if (password.value !== passwordConfirm.value) {
                            passwordConfirm.classList.add('error');
                            errorMessage.classList.add('show');
                            submitBtn.disabled = true;
                        } else {
                            passwordConfirm.classList.remove('error');
                            errorMessage.classList.remove('show');
                            submitBtn.disabled = false;
                        }
                    } else {
                        passwordConfirm.classList.remove('error');
                        errorMessage.classList.remove('show');
                        submitBtn.disabled = false;
                    }
                }

                password.addEventListener('input', validatePasswords);
                passwordConfirm.addEventListener('input', validatePasswords);
            </script>
        </body>
        </html>
    "#;

    let full_html = format!("{html}{html2}");
    let mut resp = axum::response::Html(full_html).into_response();
    resp.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        axum::http::HeaderValue::from_str(&csrf_cookie).unwrap(),
    );
    resp
}

#[debug_handler]
pub async fn login_form_submit(
    State(state): State<RouterState>,
    headers: HeaderMap,
    Form(req): Form<LoginRequest>,
) -> impl IntoResponse {
    if !verify_csrf(&headers, req.csrf_token.as_deref().unwrap_or("")) {
        warn!("CSRF validation failed on login form");
        let href = html_escape(&back_href(req.return_to.as_deref()));
        return (
            StatusCode::FORBIDDEN,
            axum::response::Html(format!("CSRF token invalid. <a href=\"{href}\">Back</a>")),
        )
            .into_response();
    }

    let return_to = req.return_to.clone();
    let return_to_clone = return_to.clone();
    let username = req.username.trim().to_string();
    let username_for_error = username.clone();
    let password = req.password.trim().to_string();

    // Запускаем синхронный код в отдельном thread pool
    let result = tokio::task::spawn_blocking(move || {
        state
            .zid
            .login(&username, &password, return_to_clone.as_deref())
    })
    .await;

    // Handle the result and return appropriate HTML
    match result {
        Ok(Ok(ticket)) => {
            // ZID SSO cookie should store the *session id*.
            // A ticket is created for a session, so we must use `ticket.session_id` here.
            // Refresh/issue SSO cookie (sliding expiration on client).
            //
            // Secure-by-default for production:
            // - if running behind HTTPS + proxy provides `X-Forwarded-Proto=https` -> Secure=true
            // - for local dev over plain HTTP: set `ZID_COOKIE_SECURE=false`
            let mut cookie_cfg = default_config_for_request(&headers);
            cookie_cfg.ttl_secs = DEFAULT_SSO_TTL_SECS;
            let set_cookie_value = build_set_cookie(&ticket.session_id, &cookie_cfg);

            let _existing = get_sso_session_id(&headers);

            // Check if return_to is provided and not empty
            if let Some(ref url) = return_to
                && !url.is_empty()
            {
                // OAuth: return_to = /oauth/authorize?params — редирект как есть, без ticket
                let redirect_url = if url.starts_with("/oauth/authorize") {
                    url.clone()
                } else if url.contains('?') {
                    format!("{url}&ticket={}", ticket.id)
                } else {
                    format!("{url}?ticket={}", ticket.id)
                };

                // Возвращаем HTML с редиректом
                let html = format!(
                    r#"
                        <!DOCTYPE html>
                        <html>
                        <head>
                            <title>Redirecting</title>
                            <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                            <meta http-equiv="refresh" content="0;url={}" />
                            <style>
                                body {{ font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; }}
                                .message {{ padding: 20px; background: #d4edda; border-radius: 4px; text-align: center; }}
                            </style>
                        </head>
                        <body>
                            <div class="message">
                                <p>Redirecting...</p>
                                <p>If not redirected, <a href="{}">click here</a></p>
                            </div>
                        </body>
                        </html>
                        "#,
                    redirect_url, redirect_url
                );

                let mut resp = axum::response::Html(html).into_response();
                resp.headers_mut().insert(
                    axum::http::header::SET_COOKIE,
                    axum::http::HeaderValue::from_str(&set_cookie_value).unwrap(),
                );
                return resp;
            }

            // No redirect - return success page with ticket info
            let html = format!(
                r#"
                <!DOCTYPE html>
                <html>
                <head>
                    <title>Login Successful</title>
                    <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                    <style>
                        body {{ font-family: Arial, sans-serif; max-width: 500px; margin: 100px auto; padding: 20px; }}
                        .success {{ padding: 20px; background: #d4edda; border: 1px solid #c3e6cb; border-radius: 4px; text-align: center; }}
                        .ticket {{ font-family: monospace; background: #f8f9fa; padding: 10px; border-radius: 4px; margin: 15px 0; word-break: break-all; }}
                        h2 {{ color: #155724; }}
                    </style>
                </head>
                <body>
                    <div class="success">
                        <h2>✓ Login Successful!</h2>
                        <p>Your authentication ticket:</p>
                        <div class="ticket">{}</div>
                    </div>
                </body>
                </html>
                "#,
                ticket.id
            );

            let mut resp = axum::response::Html(html).into_response();
            resp.headers_mut().insert(
                axum::http::header::SET_COOKIE,
                axum::http::HeaderValue::from_str(&set_cookie_value).unwrap(),
            );
            resp
        }
        Ok(Err(e)) => {
            // Log the error for debugging (only on server)
            warn!(username = %username_for_error, error = ?e, "Login failed");

            (
                StatusCode::UNAUTHORIZED,
                axum::response::Html(login_error_page(return_to.as_deref())),
            )
                .into_response()
        }
        Err(_e) => {
            // Log the error for debugging (only on server)
            // Task error already logged

            (
                StatusCode::UNAUTHORIZED,
                axum::response::Html(login_error_page(return_to.as_deref())),
            )
                .into_response()
        }
    }
}

/// "Continue as ..." submit handler.
///
/// Uses existing ZID SSO cookie (`zid_sso`) to:
/// 1) validate the session,
/// 2) refresh session expiry (sliding expiration),
/// 3) issue a new one-time ticket for the provided `return_to`,
/// 4) refresh the browser cookie (sliding expiration on client as well),
/// 5) redirect if `return_to` is provided, otherwise return a success page with the ticket.
#[debug_handler]
pub async fn continue_as_form_submit(
    State(state): State<RouterState>,
    headers: HeaderMap,
    Form(req): Form<ContinueAsRequest>,
) -> impl IntoResponse {
    if !verify_csrf(&headers, req.csrf_token.as_deref().unwrap_or("")) {
        warn!("CSRF validation failed on continue form");
        let href = html_escape(&back_href(req.return_to.as_deref()));
        return (
            StatusCode::FORBIDDEN,
            axum::response::Html(format!("CSRF token invalid. <a href=\"{href}\">Back</a>")),
        )
            .into_response();
    }

    let session_id = match get_sso_session_id(&headers) {
        Some(s) => s,
        None => {
            // No cookie -> user must log in again
            return (
                StatusCode::UNAUTHORIZED,
                axum::response::Html(login_error_page(req.return_to.as_deref())),
            )
                .into_response();
        }
    };
    let return_to = req.return_to.clone();

    // Avoid moves across await boundaries by cloning what we need
    let session_id_for_service = session_id.clone();
    let return_to_for_service = return_to.clone();

    let result = tokio::task::spawn_blocking(move || {
        state
            .zid
            .continue_as(&session_id_for_service, return_to_for_service.as_deref())
    })
    .await;

    match result {
        Ok(Ok(ticket)) => {
            // Refresh cookie too (client sliding expiration)
            //
            // Secure-by-default for production:
            // - if running behind HTTPS + proxy provides `X-Forwarded-Proto=https` -> Secure=true
            // - for local dev over plain HTTP: set `ZID_COOKIE_SECURE=false`
            let mut cookie_cfg = default_config_for_request(&headers);
            cookie_cfg.ttl_secs = DEFAULT_SSO_TTL_SECS;
            let set_cookie_value = build_set_cookie(&session_id, &cookie_cfg);

            if let Some(url) = return_to.as_ref().filter(|s| !s.is_empty()) {
                let redirect_url = if url.starts_with("/oauth/authorize") {
                    url.clone()
                } else if url.contains('?') {
                    format!("{url}&ticket={}", ticket.id)
                } else {
                    format!("{url}?ticket={}", ticket.id)
                };

                let html = format!(
                    r#"
                    <!DOCTYPE html>
                    <html>
                    <head>
                        <title>Redirecting</title>
                        <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                        <meta http-equiv="refresh" content="0;url={}" />
                    </head>
                    <body>
                        <p>Redirecting... <a href="{}">click here</a></p>
                    </body>
                    </html>
                    "#,
                    redirect_url, redirect_url
                );

                let mut resp = axum::response::Html(html).into_response();
                resp.headers_mut().insert(
                    axum::http::header::SET_COOKIE,
                    axum::http::HeaderValue::from_str(&set_cookie_value).unwrap(),
                );
                return resp;
            }

            // No return_to -> show ticket
            let html = format!(
                r#"
                <!DOCTYPE html>
                <html>
                <head>
                    <title>Ticket Issued</title>
                    <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                    <style>
                        body {{ font-family: Arial, sans-serif; max-width: 500px; margin: 100px auto; padding: 20px; }}
                        .success {{ padding: 20px; background: #d4edda; border: 1px solid #c3e6cb; border-radius: 4px; text-align: center; }}
                        .ticket {{ font-family: monospace; background: #f8f9fa; padding: 10px; border-radius: 4px; margin: 15px 0; word-break: break-all; }}
                    </style>
                </head>
                <body>
                    <div class="success">
                        <h2>✓ Ticket issued</h2>
                        <p>Your authentication ticket:</p>
                        <div class="ticket">{}</div>
                    </div>
                </body>
                </html>
                "#,
                ticket.id
            );

            let mut resp = axum::response::Html(html).into_response();
            resp.headers_mut().insert(
                axum::http::header::SET_COOKIE,
                axum::http::HeaderValue::from_str(&set_cookie_value).unwrap(),
            );
            resp
        }
        Ok(Err(e)) => {
            warn!(error = ?e, "Continue-as failed");
            (
                StatusCode::UNAUTHORIZED,
                axum::response::Html(login_error_page(return_to.as_deref())),
            )
                .into_response()
        }
        Err(_e) => (
            StatusCode::UNAUTHORIZED,
            axum::response::Html(login_error_page(return_to.as_deref())),
        )
            .into_response(),
    }
}

pub async fn login_json(
    State(state): State<RouterState>,
    Json(req): Json<LoginRequest>,
) -> Result<LoginResponse, HttpError> {
    let return_to = req.return_to.clone();
    let return_to_clone = return_to.clone();
    let username = req.username.trim().to_string();
    let password = req.password.trim().to_string();

    // Запускаем синхронный код в отдельном thread pool
    let ticket = tokio::task::spawn_blocking(move || {
        state
            .zid
            .login(&username, &password, return_to_clone.as_deref())
    })
    .await??;

    // Build redirect_url only if return_to is provided
    let redirect_url = return_to
        .filter(|s| !s.is_empty())
        .map(|url| format!("{}?ticket={}", url, ticket.id));

    Ok(LoginResponse {
        ticket: ticket.id,
        redirect_url,
    })
}

pub async fn login_telegram(
    State(state): State<RouterState>,
    Json(req): Json<TelegramLoginRequest>,
) -> Result<LoginResponse, HttpError> {
    // Получаем токен бота из переменной окружения
    let bot_token = std::env::var("TELEGRAM_BOT_TOKEN").map_err(|_| {
        HttpError(Error::Internal(
            "TELEGRAM_BOT_TOKEN not configured".to_string(),
        ))
    })?;

    // Создаем структуру для валидации
    let auth_data = TelegramAuthData {
        id: req.id,
        first_name: req.first_name.clone(),
        last_name: req.last_name.clone(),
        username: req.username.clone(),
        photo_url: req.photo_url.clone(),
        auth_date: req.auth_date,
        hash: req.hash.clone(),
    };

    // Проверяем подлинность данных от Telegram
    auth_data
        .verify(&bot_token)
        .map_err(|_e| HttpError(Error::AuthenticationFailed))?;

    let return_to = req.return_to.clone();

    // Запускаем синхронный код в отдельном thread pool
    let ticket = tokio::task::spawn_blocking(move || {
        state.zid.login_telegram(
            req.id,
            req.username,
            req.first_name,
            req.last_name,
            req.return_to.as_deref(),
        )
    })
    .await??;

    // Build redirect_url only if return_to is provided
    let redirect_url = return_to
        .filter(|s| !s.is_empty())
        .map(|url| format!("{}?ticket={}", url, ticket.id));

    Ok(LoginResponse {
        ticket: ticket.id,
        redirect_url,
    })
}

pub async fn verify(
    State(state): State<RouterState>,
    Json(req): Json<VerifyRequest>,
) -> Result<VerifyResponse, HttpError> {
    // Запускаем синхронный код в отдельном thread pool
    let result =
        tokio::task::spawn_blocking(move || state.zid.verify(&req.ticket, &req.service)).await??;

    Ok(VerifyResponse {
        success: true,
        user_id: result.user_id,
        username: result.username,
        session_id: result.session_id,
    })
}

pub async fn logout(
    State(state): State<RouterState>,
    Json(cmd): Json<LogoutRequest>,
) -> Result<LogoutResponse, HttpError> {
    // Запускаем синхронный код в отдельном thread pool
    tokio::task::spawn_blocking(move || state.zid.logout(&cmd.session_id)).await??;

    Ok(LogoutResponse {})
}

pub async fn register_form_submit(
    State(state): State<RouterState>,
    headers: HeaderMap,
    Form(req): Form<CreateUserRequest>,
) -> impl IntoResponse {
    if !verify_csrf(&headers, req.csrf_token.as_deref().unwrap_or("")) {
        warn!("CSRF validation failed on register form");
        return (
            StatusCode::FORBIDDEN,
            axum::response::Html("CSRF token invalid. <a href=\"/register\">Back</a>"),
        )
            .into_response();
    }

    // Нормализуем логин и пароль (убираем пробелы по краям)
    let username = req.username.trim().to_string();
    let password = req.password.trim().to_string();
    let password_confirm = req.password_confirm.trim().to_string();

    const REG_ERROR_HTML: &str = r#"
        <!DOCTYPE html>
        <html>
        <head>
            <title>Registration Failed</title>
            <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
            <style>
                body { font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; text-align: center; }
                .error { padding: 20px; background: #f8d7da; border: 1px solid #f5c6cb; border-radius: 4px; }
                a { color: #007bff; text-decoration: none; margin-top: 10px; display: inline-block; }
            </style>
        </head>
        <body>
            <div class="error">
                <h2>Registration Failed</h2>
                <p>{{MSG}}</p>
                <a href="/register">← Try again</a>
            </div>
        </body>
        </html>
    "#;

    if username.is_empty() {
        let html = REG_ERROR_HTML.replace("{{MSG}}", "Username cannot be empty");
        return (StatusCode::BAD_REQUEST, axum::response::Html(html)).into_response();
    }
    if password.is_empty() {
        let html = REG_ERROR_HTML.replace("{{MSG}}", "Password cannot be empty");
        return (StatusCode::BAD_REQUEST, axum::response::Html(html)).into_response();
    }

    // Проверяем совпадение паролей
    if password != password_confirm {
        let html = REG_ERROR_HTML.replace("{{MSG}}", "Passwords do not match");
        return (StatusCode::BAD_REQUEST, axum::response::Html(html)).into_response();
    }

    // Запускаем синхронный код в отдельном thread pool
    let result =
        tokio::task::spawn_blocking(move || state.zid.create_user(&username, &password)).await;

    match result {
        Ok(Ok(_)) => {
            // Success - redirect to login
            let html = r#"
                <!DOCTYPE html>
                <html>
                <head>
                    <title>Registration Successful</title>
                    <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                    <meta http-equiv="refresh" content="2;url=/" />
                    <style>
                        body { font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; text-align: center; }
                        .success { color: #155724; padding: 20px; background: #d4edda; border: 1px solid #c3e6cb; border-radius: 4px; }
                        a { color: #007bff; text-decoration: none; }
                    </style>
                </head>
                <body>
                    <div class="success">
                        <h2>✓ Registration Successful!</h2>
                        <p>Redirecting to login page...</p>
                        <p><a href="/">Click here if not redirected</a></p>
                    </div>
                </body>
                </html>
            "#;
            (StatusCode::OK, axum::response::Html(html)).into_response()
        }
        Ok(Err(_)) | Err(_) => {
            // Error - show error page
            let html = r#"
                <!DOCTYPE html>
                <html>
                <head>
                    <title>Registration Failed</title>
                    <link rel="icon" type="image/svg+xml" href="/static/favicon.svg">
                    <style>
                        body { font-family: Arial, sans-serif; max-width: 400px; margin: 100px auto; padding: 20px; text-align: center; }
                        .error { padding: 20px; background: #f8d7da; border: 1px solid #f5c6cb; border-radius: 4px; }
                        a { color: #007bff; text-decoration: none; margin-top: 10px; display: inline-block; }
                    </style>
                </head>
                <body>
                    <div class="error">
                        <h2>Registration Failed</h2>
                        <p>Username already exists or invalid input</p>
                        <a href="/register">← Try again</a>
                    </div>
                </body>
                </html>
            "#;
            (StatusCode::CONFLICT, axum::response::Html(html)).into_response()
        }
    }
}

// --- OIDC/OAuth 2.0 handlers ---

/// GET /.well-known/openid-configuration, /.well-known/oauth-authorization-server
pub async fn oidc_discovery(State(state): State<RouterState>) -> Response {
    let Some(_oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC is not configured on this server",
        )
            .into_response();
    };
    let Some(issuer) = &state.oidc_issuer else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "OIDC issuer not set").into_response();
    };
    let base = issuer.trim_end_matches('/');
    let discovery = OidcDiscoveryResponse {
        issuer: base.to_string(),
        authorization_endpoint: format!("{base}/oauth/authorize"),
        token_endpoint: format!("{base}/oauth/token"),
        userinfo_endpoint: format!("{base}/oauth/userinfo"),
        jwks_uri: format!("{base}/oauth/jwks"),
        scopes_supported: vec![
            "openid".to_string(),
            "profile".to_string(),
            "email".to_string(),
        ],
        response_types_supported: vec!["code".to_string()],
        grant_types_supported: vec![
            "authorization_code".to_string(),
            "client_credentials".to_string(),
            "refresh_token".to_string(),
        ],
        code_challenge_methods_supported: vec!["S256".to_string(), "plain".to_string()],
        token_endpoint_auth_methods_supported: vec![
            "none".to_string(),
            "client_secret_post".to_string(),
        ],
        registration_endpoint: state
            .oidc_registration
            .then(|| format!("{base}/oauth/register")),
    };
    (StatusCode::OK, Json(discovery)).into_response()
}

/// POST /oauth/register — открытая динамическая регистрация публичных клиентов (RFC 7591)
pub async fn oidc_register(State(state): State<RouterState>, body: axum::body::Bytes) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC is not configured on this server",
        )
            .into_response();
    };
    if !state.oidc_registration {
        return StatusCode::NOT_FOUND.into_response();
    }
    let registration_error = |error: &str, description: String| {
        (
            StatusCode::BAD_REQUEST,
            [(header::CACHE_CONTROL, "no-store")],
            Json(TokenErrorResponse {
                error: error.to_string(),
                error_description: Some(description),
            }),
        )
            .into_response()
    };
    // Разбираем сами, чтобы ошибка JSON была в формате RFC 7591 §3.2.2
    let registration: ClientRegistration = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return registration_error("invalid_client_metadata", e.to_string()),
    };

    let result = tokio::task::spawn_blocking({
        let oidc = oidc.clone();
        move || oidc.register_client(registration)
    })
    .await;

    match result {
        Ok(Ok(client)) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(ClientRegistrationResponse {
                client_id: client.client_id,
                client_id_issued_at: client.client_id_issued_at.unwrap_or_default(),
                client_name: client.client_name,
                redirect_uris: client.redirect_uris,
                grant_types: client.grant_types,
                response_types: vec!["code".to_string()],
                token_endpoint_auth_method: "none".to_string(),
            }),
        )
            .into_response(),
        Ok(Err(Error::InvalidRedirectUri(msg))) => registration_error("invalid_redirect_uri", msg),
        Ok(Err(Error::InvalidClientMetadata(msg))) => {
            registration_error("invalid_client_metadata", msg)
        }
        Ok(Err(e)) => {
            error!(error = ?e, "client registration failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(e) => {
            error!(error = %e, "client registration task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// GET /oauth/authorize — редирект на логин при отсутствии сессии, иначе выдача code и редирект на redirect_uri
pub async fn oidc_authorize(
    State(state): State<RouterState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC is not configured on this server",
        )
            .into_response();
    };
    let response_type = params.get("response_type").cloned().unwrap_or_default();
    let client_id = params.get("client_id").cloned().unwrap_or_default();
    let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
    let scope = params.get("scope").cloned();
    let state_param = params.get("state").cloned().unwrap_or_default();
    let code_challenge = params.get("code_challenge").cloned();
    let code_challenge_method = params.get("code_challenge_method").cloned();
    let current_query: String = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let return_to_current = format!("/oauth/authorize?{current_query}");

    if response_type != "code" || client_id.is_empty() || redirect_uri.is_empty() {
        let loc = format!("{redirect_uri}?error=invalid_request&state={state_param}");
        return (StatusCode::FOUND, [("Location", loc)]).into_response();
    }

    let session_id = match get_sso_session_id(&headers) {
        Some(s) => s,
        None => {
            let return_to = urlencoding::encode(&return_to_current);
            let loc = format!("/?return_to={return_to}");
            return (StatusCode::FOUND, [("Location", loc)]).into_response();
        }
    };

    let result = tokio::task::spawn_blocking({
        let zid = state.zid.clone();
        let session_id = session_id.clone();
        move || zid.resolve_session(&session_id)
    })
    .await;

    let verification = match result {
        Ok(Ok(v)) => v,
        _ => {
            let return_to = urlencoding::encode(&return_to_current);
            let loc = format!("/?return_to={return_to}");
            return (StatusCode::FOUND, [("Location", loc)]).into_response();
        }
    };

    let create_result = tokio::task::spawn_blocking({
        let oidc = oidc.clone();
        let client_id = client_id.clone();
        let redirect_uri = redirect_uri.clone();
        let scope = scope.clone();
        let code_challenge = code_challenge.clone();
        let code_challenge_method = code_challenge_method.clone();
        move || {
            oidc.create_authorization_code(
                &client_id,
                &verification.user_id,
                &redirect_uri,
                scope.as_deref(),
                code_challenge.as_deref(),
                code_challenge_method.as_deref(),
            )
        }
    })
    .await;

    let auth_code = match create_result {
        Ok(Ok(ac)) => ac,
        Ok(Err(e)) => {
            let err = match &e {
                Error::InvalidClient => "invalid_client",
                Error::UnauthorizedClient => "unauthorized_client",
                Error::InvalidRequest(_) => "invalid_request",
                _ => "server_error",
            };
            let loc = format!("{redirect_uri}?error={err}&state={state_param}");
            return (StatusCode::FOUND, [("Location", loc)]).into_response();
        }
        _ => return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response(),
    };

    let loc = format!("{redirect_uri}?code={}&state={state_param}", auth_code.code);
    (StatusCode::FOUND, [("Location", loc)]).into_response()
}

/// POST /oauth/token — application/x-www-form-urlencoded
pub async fn oidc_token(
    State(state): State<RouterState>,
    axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>,
) -> Response {
    let mut response = oidc_token_inner(state, form).await;
    // RFC 6749 §5.1: ответы token endpoint не должны кешироваться
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// Единый маппинг результата выдачи токенов в HTTP-ответ (RFC 6749 §5.1, §5.2)
fn token_response(result: Result<Result<TokenSet, Error>, tokio::task::JoinError>) -> Response {
    let (status, error) = match result {
        Ok(Ok(tokens)) => {
            return (
                StatusCode::OK,
                Json(TokenSuccessResponse {
                    access_token: tokens.access_token,
                    token_type: tokens.token_type,
                    expires_in: tokens.expires_in,
                    refresh_token: tokens.refresh_token,
                    id_token: tokens.id_token,
                    scope: tokens.scope,
                }),
            )
                .into_response();
        }
        Ok(Err(Error::InvalidClient)) => (StatusCode::UNAUTHORIZED, "invalid_client"),
        Ok(Err(Error::UnauthorizedClient)) => (StatusCode::BAD_REQUEST, "unauthorized_client"),
        Ok(Err(Error::Repository(_) | Error::Internal(_))) | Err(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "server_error")
        }
        Ok(Err(_)) => (StatusCode::BAD_REQUEST, "invalid_grant"),
    };
    (
        status,
        Json(TokenErrorResponse {
            error: error.to_string(),
            error_description: None,
        }),
    )
        .into_response()
}

async fn oidc_token_inner(
    state: RouterState,
    form: std::collections::HashMap<String, String>,
) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(TokenErrorResponse {
                error: "server_error".to_string(),
                error_description: Some("OIDC is not configured on this server".to_string()),
            }),
        )
            .into_response();
    };
    let grant_type = form.get("grant_type").map(|s| s.as_str()).unwrap_or("");
    let client_id = form.get("client_id").map(|s| s.as_str()).unwrap_or("");
    let client_secret = form.get("client_secret").map(|s| s.as_str()).unwrap_or("");

    if grant_type == "client_credentials" {
        let result = tokio::task::spawn_blocking({
            let oidc = oidc.clone();
            let client_id = client_id.to_string();
            let client_secret = client_secret.to_string();
            move || oidc.issue_client_credentials_tokens(&client_id, &client_secret)
        })
        .await;
        return token_response(result);
    }

    if grant_type == "refresh_token" {
        let refresh_token = form.get("refresh_token").map(|s| s.as_str()).unwrap_or("");
        if refresh_token.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(TokenErrorResponse {
                    error: "invalid_request".to_string(),
                    error_description: Some("missing refresh_token".to_string()),
                }),
            )
                .into_response();
        }
        let result = tokio::task::spawn_blocking({
            let oidc = oidc.clone();
            let refresh_token = refresh_token.to_string();
            let client_id = client_id.to_string();
            let client_secret = form.get("client_secret").cloned();
            move || oidc.refresh(&refresh_token, &client_id, client_secret.as_deref())
        })
        .await;
        return token_response(result);
    }

    if grant_type == "authorization_code" {
        let code = form.get("code").map(|s| s.as_str()).unwrap_or("");
        let redirect_uri = form.get("redirect_uri").map(|s| s.as_str()).unwrap_or("");
        let code_verifier = form.get("code_verifier").map(|s| s.as_str());
        if code.is_empty() || redirect_uri.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(TokenErrorResponse {
                    error: "invalid_request".to_string(),
                    error_description: Some("missing code or redirect_uri".to_string()),
                }),
            )
                .into_response();
        }
        let result = tokio::task::spawn_blocking({
            let oidc = oidc.clone();
            let code = code.to_string();
            let client_id = client_id.to_string();
            let redirect_uri = redirect_uri.to_string();
            let code_verifier = code_verifier.map(String::from);
            let client_secret = form.get("client_secret").cloned();
            move || {
                oidc.exchange_code(
                    &code,
                    &client_id,
                    &redirect_uri,
                    code_verifier.as_deref(),
                    client_secret.as_deref(),
                )
            }
        })
        .await;
        return token_response(result);
    }

    (
        StatusCode::BAD_REQUEST,
        Json(TokenErrorResponse {
            error: "unsupported_grant_type".to_string(),
            error_description: None,
        }),
    )
        .into_response()
}

/// GET /oauth/userinfo — токен в заголовке Authorization: Bearer или в query access_token (access_token или id_token)
pub async fn oidc_userinfo(
    State(state): State<RouterState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC is not configured on this server",
        )
            .into_response();
    };
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .map(String::from);
    let token = bearer.or_else(|| query.get("access_token").cloned());
    let Some(token) = token else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing token: use Authorization: Bearer <token> or query access_token=<token>",
        )
            .into_response();
    };
    let result = tokio::task::spawn_blocking({
        let oidc = oidc.clone();
        move || oidc.validate_userinfo_token(&token)
    })
    .await;
    match result {
        Ok(Ok(info)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "sub": info.sub,
                "name": info.name,
                "preferred_username": info.preferred_username,
                "email": info.email,
            })),
        )
            .into_response(),
        _ => (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }
}

/// GET /oauth/jwks
pub async fn oidc_jwks(State(state): State<RouterState>) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "OIDC is not configured on this server",
        )
            .into_response();
    };
    let jwks = oidc.get_jwks();
    (StatusCode::OK, Json(jwks)).into_response()
}

// HTTP error wrapper type
pub struct HttpError(crate::ports::error::Error);

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        // Log the actual error for debugging (only on server)
        error!(error = ?self.0, "Domain error");

        // Map domain errors to HTTP status codes
        let status = match self.0 {
            Error::AuthenticationFailed | Error::UserNotFound | Error::InvalidCredentials => {
                StatusCode::UNAUTHORIZED
            }

            Error::TicketNotFound
            | Error::TicketExpired
            | Error::TicketConsumed
            | Error::ServiceMismatch { .. }
            | Error::SessionNotFound => StatusCode::FORBIDDEN,

            Error::UserAlreadyExists => StatusCode::CONFLICT,

            // OAuth 2.0 (RFC 6749)
            Error::InvalidClient => StatusCode::UNAUTHORIZED,
            Error::InvalidGrant
            | Error::UnauthorizedClient
            | Error::InvalidScope
            | Error::InvalidRequest(_)
            | Error::InvalidRedirectUri(_)
            | Error::InvalidClientMetadata(_) => StatusCode::BAD_REQUEST,

            Error::Repository(_) | Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };

        // Return only status code, no error details
        status.into_response()
    }
}

impl From<crate::ports::error::Error> for HttpError {
    fn from(err: crate::ports::error::Error) -> Self {
        Self(err)
    }
}

// Convert tokio JoinError to Error
impl From<tokio::task::JoinError> for HttpError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self(crate::ports::error::Error::Internal(err.to_string()))
    }
}
