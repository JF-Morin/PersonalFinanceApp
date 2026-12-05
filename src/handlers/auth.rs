/// Authentication handlers — login, logout, and first-login password setup.
///
/// Session management is cookie-based: a `user_id=<id>` HTTP-only, SameSite=Lax cookie,
/// signed with a key derived from COOKIE_SECRET (`SignedCookieJar`). There are no server-side
/// sessions; a cookie that was edited or forged fails the signature check and counts as
/// "not logged in".
///
/// Password hashing uses Argon2id via the `argon2` crate.  Passwords are never stored
/// in plaintext — only the hash string is kept in `users.password_hash`.
///
/// Every profile needs a password: it's required when the profile is created. A profile
/// without one (from before passwords were required) can't log in — its password must be
/// set from the settings page. The only exception is a database where nobody has a
/// password yet, so the app can't lock everyone out: then the first login sets it.
///
/// When Authentik (OIDC, `crate::oidc`) is configured, the login page shows its button and
/// the password login becomes the fallback: offered while the provider is down (or with
/// `OIDC_LOCAL_LOGIN=always`), see `local_login_allowed`. The OIDC routes are in
/// `handlers::oidc`.
use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use serde::{Deserialize, Serialize};

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, SaltString},
    Argon2, PasswordHasher, PasswordVerifier,
};

use crate::{
    db::get_setting,
    error::{AppError, AppResult},
    models::{Bank, User},
    AppState,
};

/// Safe subset of User sent to the login template — never exposes password_hash.
#[derive(Serialize)]
struct UserLoginView {
    id: i64,
    name: String,
    last_name: Option<String>,
    /// True when the user already has a password set (determines which modal to show).
    has_password: bool,
}

/// Query parameters for the login page — error messages after a redirect (shown as a toast).
#[derive(Deserialize, Default)]
pub struct LoginQuery {
    pub error: Option<String>,
    pub unauthorized: Option<String>,
    pub user_error: Option<String>,
}

/// GET /login — show the login page, or redirect to / if already logged in.
pub async fn get_login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Query(query): Query<LoginQuery>,
) -> AppResult<impl IntoResponse> {
    // If a cookie is present, verify the user still exists in the DB.
    if let Some(cookie) = jar.get("user_id") {
        let uid: Option<i64> = cookie.value().parse().ok();
        let exists = if let Some(id) = uid {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM users WHERE id = ? AND is_active = 1")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap_or(0) > 0
        } else {
            false
        };
        if exists {
            return Ok(Redirect::to("/").into_response());
        }
        // Stale cookie (user deleted or deactivated) — clear it and show login page
        let clean_jar = jar.remove(Cookie::build(("user_id", "")).path("/").build());
        let html = render_login_page(&state, &query).await?;
        return Ok((clean_jar, html).into_response());
    }

    let html = render_login_page(&state, &query).await?;
    Ok(html.into_response())
}

/// True when no profile has a password yet — the only case where logging in to a
/// password-less profile (and setting its password) is allowed.
pub(super) async fn nobody_has_password(db: &crate::db::DbPool) -> AppResult<bool> {
    Ok(!sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM users WHERE password_hash IS NOT NULL)")
        .fetch_one(db)
        .await?)
}

/// Login through the OIDC provider, as the login page sees it.
#[derive(Serialize)]
struct OidcView {
    /// "Authentik" (`OIDC_PROVIDER_NAME`).
    name: String,
    /// The provider answered: its button is shown.
    up: bool,
}

/// `None` when OIDC isn't configured; otherwise whether the provider answers right now.
async fn oidc_view(state: &AppState) -> Option<OidcView> {
    let oidc = state.oidc.as_ref()?;
    Some(OidcView {
        name: oidc.config.provider_name.clone(),
        up: oidc.discover().await.is_some(),
    })
}

/// True when the password login may be used: always without OIDC; with OIDC, while the
/// provider is down or with `OIDC_LOCAL_LOGIN=always`. Also while nobody has a password
/// yet (first run): the first profiles must be able to log in to be linked at all.
pub(super) async fn local_login_allowed(state: &AppState) -> AppResult<bool> {
    let Some(oidc) = state.oidc.as_ref() else { return Ok(true) };
    if oidc.config.local_login == crate::oidc::LocalLogin::Always || nobody_has_password(&state.db).await? {
        return Ok(true);
    }
    Ok(oidc.discover().await.is_none())
}

/// True when `password` matches the Argon2 hash `stored`.
pub(super) fn password_matches(stored: &str, password: &str) -> bool {
    PasswordHash::new(stored)
        .map(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
        .unwrap_or(false)
}

/// Log `user_id` in: record the login time, set the signed session cookie and go home.
pub(super) async fn start_session(state: &AppState, jar: SignedCookieJar, user_id: i64) -> AppResult<Response> {
    sqlx::query("UPDATE users SET last_login = datetime('now') WHERE id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await?;

    // `http_only` prevents JavaScript from reading the cookie — a small XSS mitigation.
    // Signed by the SignedCookieJar (see AppState::cookie_key). SameSite=Lax keeps other
    // websites from sending requests with it (CSRF).
    let cookie = Cookie::build(("user_id", user_id.to_string()))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .build();
    tracing::info!(user_id = %user_id, "User logged in");
    Ok((jar.add(cookie), Redirect::to("/")).into_response())
}

/// Build and render the login page template with the list of users and banks.
async fn render_login_page(state: &crate::AppState, query: &LoginQuery) -> AppResult<Html<String>> {
    // Deactivated users can't log in: they aren't listed.
    let users = sqlx::query_as::<_, User>("SELECT * FROM users WHERE is_active = 1 ORDER BY name")
        .fetch_all(&state.db)
        .await?;

    // Map to the safe view — strip the password hash before passing to the template.
    let user_views: Vec<UserLoginView> = users
        .into_iter()
        .map(|u| UserLoginView {
            id: u.id,
            name: u.name,
            last_name: u.last_name,
            has_password: u.password_hash.is_some(),
        })
        .collect();

    let banks = sqlx::query_as::<_, Bank>("SELECT * FROM banks ORDER BY name")
        .fetch_all(&state.db)
        .await?;

    let theme = get_setting(&state.db, "theme")
        .await
        .unwrap_or_else(|_| "light".to_string());

    let mut ctx = tera::Context::new();
    ctx.insert("oidc", &oidc_view(state).await);
    // Profiles (password login) are listed only when it's allowed; first run (no user)
    // always shows the creation form.
    ctx.insert("local_login", &local_login_allowed(state).await?);
    ctx.insert("users", &user_views);
    ctx.insert("can_set_password", &nobody_has_password(&state.db).await?);
    ctx.insert("banks", &banks);
    ctx.insert("theme", &theme);
    ctx.insert("is_dark", &(theme == "dark"));
    let flash = if query.error.as_deref() == Some("inactive") {
        Some("Ce profil n'existe pas ou a été désactivé.")
    } else if query.error.as_deref() == Some("nopassword") {
        Some("Ce profil n'a pas de mot de passe et ne peut pas se connecter. Contactez l'administrateur.")
    } else if query.error.as_deref() == Some("oidc") {
        Some("La connexion avec le fournisseur d'identité a échoué. Réessayez.")
    } else if query.error.as_deref() == Some("oidc_down") {
        Some("Le fournisseur d'identité ne répond pas : utilisez votre mot de passe.")
    } else if query.error.as_deref() == Some("local_disabled") {
        Some("La connexion par mot de passe n'est possible que si le fournisseur d'identité ne répond pas.")
    } else if query.error.is_some() {
        Some("Mot de passe incorrect. Réessayez.")
    } else if query.user_error.as_deref() == Some("empty") {
        Some("Le mot de passe est obligatoire.")
    } else if query.user_error.as_deref() == Some("mismatch") {
        Some("Les mots de passe ne correspondent pas.")
    } else if query.user_error.as_deref() == Some("noname") {
        Some("Le prénom est obligatoire.")
    } else if query.user_error.as_deref() == Some("duplicate") {
        Some("Un profil avec ce prénom existe déjà.")
    } else if query.unauthorized.is_some() {
        Some("Accès refusé. Connectez-vous pour accéder à cette page.")
    } else {
        None
    };
    if let Some(msg) = flash {
        super::insert_flash(&mut ctx, msg, false);
    }

    Ok(Html(state.tera.render("pages/auth/login.html", &ctx)?))
}

/// GET /login/users/:id — the password modal for one profile: "verify" when the user
/// has a password, "set" on first login. Public, like the login page itself.
pub async fn get_login_modal(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> AppResult<Html<String>> {
    let u = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ? AND is_active = 1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| AppError::Other("Utilisateur introuvable".into()))?;
    let user = UserLoginView {
        id: u.id,
        name: u.name,
        last_name: u.last_name,
        has_password: u.password_hash.is_some(),
    };
    if !local_login_allowed(&state).await? {
        return Err(AppError::Other("Connectez-vous avec le fournisseur d'identité.".into()));
    }
    if !user.has_password && !nobody_has_password(&state.db).await? {
        return Err(AppError::Other("Ce profil n'a pas de mot de passe.".into()));
    }
    let mut ctx = tera::Context::new();
    ctx.insert("mode", if user.has_password { "verify" } else { "set" });
    ctx.insert("user", &user);
    Ok(Html(state.tera.render("modal/login.html", &ctx)?))
}

#[derive(Deserialize)]
pub struct LoginForm {
    pub user_id: i64,
    /// Submitted when verifying an existing password.
    pub password: Option<String>,
    /// Submitted when setting a password for the first time.
    pub new_password: Option<String>,
}

/// POST /login — handle both the first-login (set password) and returning-user flows.
pub async fn post_login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Form(form): Form<LoginForm>,
) -> AppResult<impl IntoResponse> {
    // With Authentik up (and OIDC_LOCAL_LOGIN=fallback), the password login is closed —
    // checked here too, not only by hiding the profiles.
    if !local_login_allowed(&state).await? {
        tracing::warn!(user_id = %form.user_id, "Password login refused: OIDC provider is up");
        return Ok(Redirect::to("/login?error=local_disabled").into_response());
    }
    // A deactivated user can't log in (same answer as an unknown profile).
    let Some(user) = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ? AND is_active = 1")
        .bind(form.user_id)
        .fetch_optional(&state.db)
        .await?
    else {
        tracing::warn!(user_id = %form.user_id, "Login refused: unknown or deactivated profile");
        return Ok(Redirect::to("/login?error=inactive").into_response());
    };

    if user.password_hash.is_none() {
        // ── Password-less profile: only allowed while nobody has a password ─────────
        if !nobody_has_password(&state.db).await? {
            tracing::warn!(user_id = %form.user_id, "Login refused: profile has no password");
            return Ok(Redirect::to("/login?error=nopassword").into_response());
        }
        let new_pw = form.new_password.as_deref().unwrap_or("");
        if new_pw.is_empty() {
            return Ok(Redirect::to("/login?error=1").into_response());
        }
        // Generate a random salt and hash the password with Argon2id.
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(new_pw.as_bytes(), &salt)
            .map_err(|e| AppError::Other(e.to_string()))?
            .to_string();
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
            .bind(&hash)
            .bind(form.user_id)
            .execute(&state.db)
            .await?;
        tracing::info!(user_id = %form.user_id, "Password set on first login");
    } else {
        // ── Returning user: verify their existing password ───────────────────────────
        let submitted = form.password.as_deref().unwrap_or("");
        if submitted.is_empty() {
            return Ok(Redirect::to("/login?error=1").into_response());
        }
        if !password_matches(user.password_hash.as_deref().unwrap_or_default(), submitted) {
            tracing::warn!(user_id = %form.user_id, "Failed login attempt");
            return Ok(Redirect::to("/login?error=1").into_response());
        }
    }

    start_session(&state, jar, form.user_id).await
}

/// POST /logout — clear the session cookie and redirect to login.
pub async fn post_logout(jar: SignedCookieJar) -> impl IntoResponse {
    let jar = jar.remove(Cookie::build(("user_id", "")).path("/").build());
    (jar, Redirect::to("/login"))
}
