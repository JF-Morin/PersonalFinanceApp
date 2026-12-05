/// Login through Authentik (OpenID Connect) — the routes; the protocol is in `crate::oidc`.
///
/// - `GET /login/oidc` — start: redirect to the provider (state + PKCE verifier in the signed
///   `oidc_flow` cookie).
/// - `GET /login/oidc/callback` — the provider sends the browser back here. A linked active
///   profile is logged in; an unknown account goes to the link page (its identity kept in
///   the signed `oidc_pending` cookie).
/// - `GET`/`POST /login/oidc/link` — link the provider's account to a profile, once, by
///   choosing the profile and entering its local password (proves it's theirs).
/// - `POST /settings/users/:id/oidc-unlink` — remove the link from one's own profile.
///
/// Both cookies are signed (can't be forged), HTTP-only, SameSite=Lax (sent on the
/// provider's top-level redirect back), and expire after `FLOW_MAX_AGE_SECS` — checked
/// against the time written inside them.
use axum::{
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::auth::{password_matches, start_session};
use crate::{
    error::{AppError, AppResult},
    models::User,
    sse::AppEvent,
    AppState,
};

const FLOW_COOKIE: &str = "oidc_flow";
const PENDING_COOKIE: &str = "oidc_pending";
/// A login started at the provider, or an identity waiting to be linked, is good this long.
const FLOW_MAX_AGE_SECS: u64 = 10 * 60;

/// Started login (`oidc_flow`).
#[derive(Serialize, Deserialize)]
struct Flow {
    state: String,
    verifier: String,
    at: u64,
}

/// Identity from the provider not linked to a profile yet (`oidc_pending`).
#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub sub: String,
    pub label: String,
    pub at: u64,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A short-lived signed cookie holding `value` (JSON, base64url so the cookie value only
/// has safe characters).
fn put<T: Serialize>(jar: SignedCookieJar, name: &'static str, value: &T) -> SignedCookieJar {
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap_or_default());
    jar.add(
        Cookie::build((name, encoded))
            .path("/login/oidc")
            .http_only(true)
            .same_site(SameSite::Lax)
            .build(),
    )
}

/// The value of a cookie written by `put`, if present, valid and not expired.
fn get<T: DeserializeOwned>(jar: &SignedCookieJar, name: &str, at: impl Fn(&T) -> u64) -> Option<T> {
    let bytes = URL_SAFE_NO_PAD.decode(jar.get(name)?.value()).ok()?;
    let value: T = serde_json::from_slice(&bytes).ok()?;
    (now().saturating_sub(at(&value)) <= FLOW_MAX_AGE_SECS).then_some(value)
}

fn remove(jar: SignedCookieJar, name: &'static str) -> SignedCookieJar {
    jar.remove(Cookie::build((name, "")).path("/login/oidc").build())
}

/// The configured provider, or the login page when OIDC is off.
fn provider(state: &AppState) -> Result<&crate::oidc::Oidc, Response> {
    state.oidc.as_deref().ok_or_else(|| Redirect::to("/login").into_response())
}

/// GET /login/oidc — send the browser to the provider's login page.
pub async fn get_start(State(state): State<AppState>, jar: SignedCookieJar) -> AppResult<Response> {
    let oidc = match provider(&state) {
        Ok(o) => o,
        Err(r) => return Ok(r),
    };
    let Some(discovery) = oidc.discover().await else {
        return Ok(Redirect::to("/login?error=oidc_down").into_response());
    };
    let flow = Flow {
        state: crate::oidc::random_token(32),
        verifier: crate::oidc::random_token(32),
        at: now(),
    };
    let url = oidc.authorize_url(&discovery, &flow.state, &flow.verifier)?;
    Ok((put(jar, FLOW_COOKIE, &flow), Redirect::to(&url)).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// GET /login/oidc/callback — finish the login started by `get_start`.
pub async fn get_callback(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Query(query): Query<CallbackQuery>,
) -> AppResult<Response> {
    let oidc = match provider(&state) {
        Ok(o) => o,
        Err(r) => return Ok(r),
    };
    let flow: Option<Flow> = get(&jar, FLOW_COOKIE, |f: &Flow| f.at);
    let jar = remove(jar, FLOW_COOKIE);
    let fail = |jar: SignedCookieJar, why: &str| -> AppResult<Response> {
        tracing::warn!(reason = %why, "OIDC login failed");
        Ok((jar, Redirect::to("/login?error=oidc")).into_response())
    };

    if let Some(error) = &query.error {
        let why = format!("provider error: {error} {}", query.error_description.as_deref().unwrap_or(""));
        return fail(jar, &why);
    }
    let (Some(flow), Some(code), Some(returned_state)) = (flow, query.code.as_deref(), query.state.as_deref()) else {
        return fail(jar, "missing or expired login (no flow cookie, code or state)");
    };
    if flow.state != returned_state {
        return fail(jar, "state mismatch");
    }
    let Some(discovery) = oidc.discover().await else {
        return Ok((jar, Redirect::to("/login?error=oidc_down")).into_response());
    };
    let info = match oidc.exchange(&discovery, code, &flow.verifier).await {
        Ok(info) => info,
        Err(e) => {
            // Ask the provider again on the next page load: it may be going down.
            oidc.mark_down();
            return fail(jar, &format!("{e:#}"));
        }
    };
    let label = info.label();
    login_or_link(&state, jar, info.sub, label).await
}

/// Log in the profile linked to `sub`, or send the browser to the link page.
pub(crate) async fn login_or_link(state: &AppState, jar: SignedCookieJar, sub: String, label: String) -> AppResult<Response> {
    let linked = sqlx::query_as::<_, User>("SELECT * FROM users WHERE oidc_subject = ?")
        .bind(&sub)
        .fetch_optional(&state.db)
        .await?;
    match linked {
        Some(user) if user.is_active => {
            tracing::info!(user_id = %user.id, account = %label, "OIDC login");
            start_session(state, jar, user.id).await
        }
        Some(user) => {
            tracing::warn!(user_id = %user.id, "OIDC login refused: profile deactivated");
            Ok((jar, Redirect::to("/login?error=inactive")).into_response())
        }
        None => {
            tracing::info!(account = %label, "OIDC account not linked yet — link page");
            let pending = Pending { sub, label, at: now() };
            Ok((put(jar, PENDING_COOKIE, &pending), Redirect::to("/login/oidc/link")).into_response())
        }
    }
}

/// A profile that can be linked: active, has a password, not linked yet.
#[derive(Serialize, sqlx::FromRow)]
struct LinkCandidate {
    id: i64,
    name: String,
    last_name: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct LinkQuery {
    error: Option<String>,
}

/// GET /login/oidc/link — choose one's profile and confirm with its password.
pub async fn get_link(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Query(query): Query<LinkQuery>,
) -> AppResult<Response> {
    let Some(pending) = get(&jar, PENDING_COOKIE, |p: &Pending| p.at) else {
        return Ok(Redirect::to("/login").into_response());
    };
    let candidates = sqlx::query_as::<_, LinkCandidate>(
        "SELECT id, name, last_name FROM users \
         WHERE is_active = 1 AND password_hash IS NOT NULL AND oidc_subject IS NULL ORDER BY name",
    )
    .fetch_all(&state.db)
    .await?;
    let theme = crate::db::get_setting(&state.db, "theme").await.unwrap_or_else(|_| "light".to_string());

    let mut ctx = tera::Context::new();
    ctx.insert("account", &pending.label);
    ctx.insert("provider_name", &state.oidc.as_ref().map(|o| o.config.provider_name.clone()).unwrap_or_default());
    ctx.insert("candidates", &candidates);
    ctx.insert("theme", &theme);
    ctx.insert("is_dark", &(theme == "dark"));
    if query.error.is_some() {
        super::insert_flash(&mut ctx, "Profil ou mot de passe incorrect. Réessayez.", false);
    }
    Ok(Html(state.tera.render("pages/auth/link.html", &ctx)?).into_response())
}

#[derive(Deserialize)]
pub struct LinkForm {
    pub user_id: i64,
    pub password: String,
}

/// POST /login/oidc/link — link the pending provider account to the chosen profile (its
/// password must match), then log in.
pub async fn post_link(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Form(form): Form<LinkForm>,
) -> AppResult<Response> {
    let Some(pending) = get(&jar, PENDING_COOKIE, |p: &Pending| p.at) else {
        return Ok(Redirect::to("/login?error=oidc").into_response());
    };
    let user = sqlx::query_as::<_, User>(
        "SELECT * FROM users WHERE id = ? AND is_active = 1 AND oidc_subject IS NULL",
    )
    .bind(form.user_id)
    .fetch_optional(&state.db)
    .await?;
    let ok = user
        .as_ref()
        .and_then(|u| u.password_hash.as_deref())
        .is_some_and(|hash| password_matches(hash, &form.password));
    if !ok {
        tracing::warn!(user_id = %form.user_id, "OIDC link refused: wrong profile or password");
        return Ok(Redirect::to("/login/oidc/link?error=1").into_response());
    }

    // `oidc_subject IS NULL` again: two tabs can't link the same profile twice; the unique
    // index refuses an account already linked to another profile.
    let linked = sqlx::query("UPDATE users SET oidc_subject = ? WHERE id = ? AND oidc_subject IS NULL")
        .bind(&pending.sub)
        .bind(form.user_id)
        .execute(&state.db)
        .await;
    match linked {
        Ok(r) if r.rows_affected() == 1 => {}
        Ok(_) => return Ok(Redirect::to("/login/oidc/link?error=1").into_response()),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            tracing::warn!(user_id = %form.user_id, "OIDC link refused: account already linked to another profile");
            return Ok((remove(jar, PENDING_COOKIE), Redirect::to("/login?error=oidc")).into_response());
        }
        Err(e) => return Err(e.into()),
    }
    tracing::info!(user_id = %form.user_id, account = %pending.label, "Profile linked to OIDC account");
    state.events.send(AppEvent { kind: "users", actor_id: form.user_id });
    start_session(&state, remove(jar, PENDING_COOKIE), form.user_id).await
}

/// POST /settings/users/:id/oidc-unlink — one's own profile only. The session goes on;
/// the next login through the provider asks to link again.
pub async fn post_unlink(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Path(id): Path<i64>,
) -> AppResult<Response> {
    if super::get_user_id(&jar)? != id {
        return Err(AppError::Other("Vous ne pouvez modifier que votre propre profil.".into()));
    }
    sqlx::query("UPDATE users SET oidc_subject = NULL WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await?;
    tracing::info!(user_id = %id, "Profile unlinked from OIDC account");
    state.events.send(AppEvent { kind: "users", actor_id: id });
    Ok(super::toast_response("Compte dissocié.", true, &["close-modal", "users-changed"]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc::{Discovery, LocalLogin, Oidc, OidcConfig};
    use crate::test_support::*;
    use axum::http::header::{LOCATION, SET_COOKIE};
    use std::sync::Arc;

    fn with_oidc(app: &mut TestApp, local_login: LocalLogin, up: bool) {
        let oidc = Oidc::new(OidcConfig {
            issuer_url: "https://auth.test/application/o/finance/".into(),
            client_id: "finance".into(),
            client_secret: "secret".into(),
            redirect_url: "https://finance.test/login/oidc/callback".into(),
            provider_name: "Authentik".into(),
            local_login,
        });
        oidc.set_discovery(up.then(|| Discovery {
            authorization_endpoint: "https://auth.test/application/o/authorize/".into(),
            token_endpoint: "https://auth.test/application/o/token/".into(),
            userinfo_endpoint: "https://auth.test/application/o/userinfo/".into(),
        }));
        app.state.oidc = Some(Arc::new(oidc));
    }

    async fn user_with_password(db: &crate::db::DbPool, name: &str, password: &str) -> i64 {
        use argon2::{password_hash::{rand_core::OsRng, SaltString}, Argon2, PasswordHasher};
        let id = add_user(db, name).await;
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
            .unwrap()
            .to_string();
        sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?").bind(hash).bind(id).execute(db).await.unwrap();
        id
    }

    fn location(r: &Response) -> &str {
        r.headers().get(LOCATION).unwrap().to_str().unwrap()
    }

    /// The jar the browser would send back after `r` (only the signed cookies it set).
    fn jar_after(state: &AppState, r: &Response) -> SignedCookieJar {
        let mut headers = axum::http::HeaderMap::new();
        let pairs: Vec<String> = r
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
            .filter(|kv| !kv.ends_with('='))
            .collect();
        headers.insert(axum::http::header::COOKIE, pairs.join("; ").parse().unwrap());
        SignedCookieJar::from_headers(&headers, state.cookie_key.clone())
    }

    async fn password_login(state: &AppState, user_id: i64, password: &str) -> Response {
        let form = super::super::auth::LoginForm { user_id, password: Some(password.into()), new_password: None };
        super::super::auth::post_login(State(state.clone()), SignedCookieJar::new(state.cookie_key.clone()), Form(form))
            .await
            .unwrap()
            .into_response()
    }

    #[tokio::test]
    async fn password_login_is_the_fallback_while_the_provider_is_down() {
        let mut app = test_app().await;
        let id = user_with_password(&app.state.db, "Alice", "pw").await;

        with_oidc(&mut app, LocalLogin::Fallback, true);
        let r = password_login(&app.state, id, "pw").await;
        assert_eq!(location(&r), "/login?error=local_disabled");

        with_oidc(&mut app, LocalLogin::Fallback, false);
        assert_eq!(location(&password_login(&app.state, id, "pw").await), "/");

        with_oidc(&mut app, LocalLogin::Always, true);
        assert_eq!(location(&password_login(&app.state, id, "pw").await), "/");
    }

    #[tokio::test]
    async fn unknown_account_is_linked_once_with_the_profile_password() {
        let mut app = test_app().await;
        with_oidc(&mut app, LocalLogin::Fallback, true);
        let alice = user_with_password(&app.state.db, "Alice", "alice-pw").await;
        let bob = user_with_password(&app.state.db, "Bob", "bob-pw").await;
        let empty = SignedCookieJar::new(app.state.cookie_key.clone());

        // Not linked yet: sent to the link page.
        let r = login_or_link(&app.state, empty.clone(), "sub-alice".into(), "alice".into()).await.unwrap();
        assert_eq!(location(&r), "/login/oidc/link");
        let pending = jar_after(&app.state, &r);

        // Wrong password (Bob's profile with Alice's password): refused, nothing linked.
        let form = LinkForm { user_id: bob, password: "alice-pw".into() };
        let r = post_link(State(app.state.clone()), pending.clone(), Form(form)).await.unwrap();
        assert_eq!(location(&r), "/login/oidc/link?error=1");

        // Right password: linked and logged in.
        let form = LinkForm { user_id: alice, password: "alice-pw".into() };
        let r = post_link(State(app.state.clone()), pending.clone(), Form(form)).await.unwrap();
        assert_eq!(location(&r), "/");
        let sub: Option<String> = sqlx::query_scalar("SELECT oidc_subject FROM users WHERE id = ?")
            .bind(alice).fetch_one(&app.state.db).await.unwrap();
        assert_eq!(sub.as_deref(), Some("sub-alice"));

        // The same account can't be linked to a second profile.
        let form = LinkForm { user_id: bob, password: "bob-pw".into() };
        let r = post_link(State(app.state.clone()), pending, Form(form)).await.unwrap();
        assert_eq!(location(&r), "/login?error=oidc");

        // Next time: logged in directly.
        let r = login_or_link(&app.state, empty.clone(), "sub-alice".into(), "alice".into()).await.unwrap();
        assert_eq!(location(&r), "/");

        // A deactivated profile can't log in through the provider either.
        sqlx::query("UPDATE users SET is_active = 0 WHERE id = ?").bind(alice).execute(&app.state.db).await.unwrap();
        let r = login_or_link(&app.state, empty, "sub-alice".into(), "alice".into()).await.unwrap();
        assert_eq!(location(&r), "/login?error=inactive");
    }

    #[tokio::test]
    async fn link_page_needs_a_pending_identity() {
        let app = test_app().await;
        let form = LinkForm { user_id: 1, password: "x".into() };
        let r = post_link(State(app.state.clone()), SignedCookieJar::new(app.state.cookie_key.clone()), Form(form))
            .await
            .unwrap();
        assert_eq!(location(&r), "/login?error=oidc");
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;
    use crate::oidc::{Discovery, LocalLogin, Oidc, OidcConfig};
    use crate::test_support::*;
    use std::sync::Arc;

    async fn login_page(app: &TestApp) -> String {
        let r = super::super::auth::get_login(
            State(app.state.clone()),
            SignedCookieJar::new(app.state.cookie_key.clone()),
            Query(Default::default()),
        )
        .await
        .unwrap()
        .into_response();
        let body = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    fn set_oidc(app: &mut TestApp, up: bool) {
        let oidc = Oidc::new(OidcConfig {
            issuer_url: "https://auth.test/".into(),
            client_id: "c".into(),
            client_secret: String::new(),
            redirect_url: "https://finance.test/login/oidc/callback".into(),
            provider_name: "Authentik".into(),
            local_login: LocalLogin::Fallback,
        });
        oidc.set_discovery(up.then(|| Discovery {
            authorization_endpoint: "https://auth.test/a".into(),
            token_endpoint: "https://auth.test/t".into(),
            userinfo_endpoint: "https://auth.test/u".into(),
        }));
        app.state.oidc = Some(Arc::new(oidc));
    }

    /// The login page offers the provider while it's up, the profiles while it's down.
    #[tokio::test]
    async fn login_page_shows_the_provider_or_the_fallback() {
        let mut app = test_app_with_templates().await;
        let id = add_user(&app.state.db, "Alice").await;
        sqlx::query("UPDATE users SET password_hash = 'x' WHERE id = ?").bind(id).execute(&app.state.db).await.unwrap();

        let page = login_page(&app).await; // no OIDC
        assert!(!page.contains("/login/oidc") && page.contains("/login/users/"));

        set_oidc(&mut app, true);
        let page = login_page(&app).await;
        assert!(page.contains("href=\"/login/oidc\"") && !page.contains("/login/users/"));

        set_oidc(&mut app, false);
        let page = login_page(&app).await;
        assert!(!page.contains("href=\"/login/oidc\"") && page.contains("/login/users/") && page.contains("ne répond pas"));
    }
}
