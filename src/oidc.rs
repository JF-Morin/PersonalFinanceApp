/// Optional login through an OpenID Connect provider (Authentik), with the password login
/// as the fallback.
///
/// Enabled when `OIDC_ISSUER_URL` is set (see `.env.example`). The flow is the standard
/// authorization-code flow with PKCE, the app being a confidential client:
///   1. `GET /login/oidc` — redirect to the provider's authorization endpoint, with a random
///      `state` and PKCE verifier kept in a signed cookie (`oidc_flow`).
///   2. `GET /login/oidc/callback` — check `state`, exchange the code for an access token
///      (back channel, with the client secret and the PKCE verifier) and read the user's
///      `sub` from the userinfo endpoint. The ID token is not decoded: the identity comes
///      straight from the provider over TLS, which OIDC allows for the code flow.
///   3. The `sub` is looked up in `users.oidc_subject` (migration 012). A profile not linked
///      yet is linked once on `/login/oidc/link`, by entering that profile's local password.
///
/// "Is the provider up?" = its discovery document answers within a few seconds. The answer
/// is cached briefly (`UP_TTL` / `DOWN_TTL`) so the login page doesn't wait on every load.
/// When it is down (or not installed yet), the password login is offered; when it is up,
/// the password login is offered only with `OIDC_LOCAL_LOGIN=always`.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// How long a "provider is up" answer is trusted before asking again.
const UP_TTL: Duration = Duration::from_secs(60);
/// How long a "provider is down" answer is trusted (shorter: it should come back quickly).
const DOWN_TTL: Duration = Duration::from_secs(15);
/// Discovery must answer within this, or the provider counts as down.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Token exchange and userinfo requests.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// When the password login is offered while the provider is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalLogin {
    /// Only while the provider is down / unreachable (the default).
    Fallback,
    /// Always, next to the provider's button.
    Always,
}

#[derive(Clone, Debug)]
pub struct OidcConfig {
    /// e.g. `https://auth.example.com/application/o/finance/` (Authentik: the provider's
    /// "OpenID Configuration Issuer").
    pub issuer_url: String,
    pub client_id: String,
    /// Empty for a public client (then `client_id` is sent in the form instead).
    pub client_secret: String,
    /// This app's callback as the browser reaches it, e.g.
    /// `https://finance.example.com/login/oidc/callback` — must be listed in the provider.
    pub redirect_url: String,
    /// Shown on the login button ("Se connecter avec …").
    pub provider_name: String,
    pub local_login: LocalLogin,
}

impl OidcConfig {
    /// `None` when `OIDC_ISSUER_URL` is unset or empty (OIDC disabled).
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let var = |k: &str| std::env::var(k).unwrap_or_default().trim().to_string();
        let issuer_url = var("OIDC_ISSUER_URL");
        if issuer_url.is_empty() {
            return Ok(None);
        }
        let client_id = var("OIDC_CLIENT_ID");
        let redirect_url = var("OIDC_REDIRECT_URL");
        if client_id.is_empty() || redirect_url.is_empty() {
            anyhow::bail!("OIDC_ISSUER_URL is set: OIDC_CLIENT_ID and OIDC_REDIRECT_URL are required too");
        }
        let local_login = match var("OIDC_LOCAL_LOGIN").to_lowercase().as_str() {
            "" | "fallback" => LocalLogin::Fallback,
            "always" => LocalLogin::Always,
            other => anyhow::bail!("OIDC_LOCAL_LOGIN must be 'fallback' or 'always', not '{other}'"),
        };
        let provider_name = match var("OIDC_PROVIDER_NAME") {
            n if n.is_empty() => "Authentik".to_string(),
            n => n,
        };
        Ok(Some(OidcConfig {
            issuer_url,
            client_id,
            client_secret: var("OIDC_CLIENT_SECRET"),
            redirect_url,
            provider_name,
            local_login,
        }))
    }
}

/// The parts of the provider's discovery document the app uses.
#[derive(Clone, Debug, Deserialize)]
pub struct Discovery {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: String,
}

/// Who logged in, from the userinfo endpoint.
#[derive(Clone, Debug, Deserialize)]
pub struct UserInfo {
    /// The provider's stable id for the user (stored in `users.oidc_subject`).
    pub sub: String,
    pub preferred_username: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
}

impl UserInfo {
    /// A readable name for the link page and the logs.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.preferred_username.clone())
            .or_else(|| self.email.clone())
            .unwrap_or_else(|| self.sub.clone())
    }
}

pub struct Oidc {
    pub config: OidcConfig,
    http: reqwest::Client,
    /// Last discovery answer and when it was fetched (`None` inside = provider down).
    cache: Mutex<Option<(Instant, Option<Arc<Discovery>>)>>,
}

impl Oidc {
    pub fn new(config: OidcConfig) -> Self {
        Oidc {
            config,
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .expect("HTTP client"),
            cache: Mutex::new(None),
        }
    }

    /// The provider's endpoints, or `None` when it doesn't answer (down, not installed,
    /// misconfigured). Cached for `UP_TTL` / `DOWN_TTL`.
    pub async fn discover(&self) -> Option<Arc<Discovery>> {
        if let Some((at, cached)) = self.cache.lock().unwrap().as_ref() {
            let ttl = if cached.is_some() { UP_TTL } else { DOWN_TTL };
            if at.elapsed() < ttl {
                return cached.clone();
            }
        }
        let fetched = match self.fetch_discovery().await {
            Ok(d) => Some(Arc::new(d)),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "OIDC provider unreachable — password login offered");
                None
            }
        };
        *self.cache.lock().unwrap() = Some((Instant::now(), fetched.clone()));
        fetched
    }

    /// Forget the cached answer, e.g. after a failed token exchange (the next page load
    /// asks the provider again).
    pub fn mark_down(&self) {
        *self.cache.lock().unwrap() = Some((Instant::now(), None));
    }

    /// Tests: pretend the provider answered (or not), without any request.
    #[cfg(test)]
    pub fn set_discovery(&self, discovery: Option<Discovery>) {
        *self.cache.lock().unwrap() = Some((Instant::now(), discovery.map(Arc::new)));
    }

    async fn fetch_discovery(&self) -> anyhow::Result<Discovery> {
        if cfg!(test) {
            anyhow::bail!("no network in tests");
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer_url.trim_end_matches('/')
        );
        Ok(self
            .http
            .get(&url)
            .timeout(DISCOVERY_TIMEOUT)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?
            .error_for_status()?
            .json::<Discovery>()
            .await
            .context("discovery document")?)
    }

    /// Where to send the browser to log in.
    pub fn authorize_url(&self, discovery: &Discovery, state: &str, verifier: &str) -> anyhow::Result<String> {
        let url = reqwest::Url::parse_with_params(
            &discovery.authorization_endpoint,
            &[
                ("response_type", "code"),
                ("client_id", self.config.client_id.as_str()),
                ("redirect_uri", self.config.redirect_url.as_str()),
                ("scope", "openid profile email"),
                ("state", state),
                ("code_challenge", &pkce_challenge(verifier)),
                ("code_challenge_method", "S256"),
            ],
        )?;
        Ok(url.into())
    }

    /// Exchange the authorization code for an access token, then read who logged in.
    pub async fn exchange(&self, discovery: &Discovery, code: &str, verifier: &str) -> anyhow::Result<UserInfo> {
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: String,
        }
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.config.redirect_url.as_str()),
            ("code_verifier", verifier),
        ];
        let mut request = self.http.post(&discovery.token_endpoint);
        if self.config.client_secret.is_empty() {
            form.push(("client_id", self.config.client_id.as_str()));
        } else {
            request = request.basic_auth(&self.config.client_id, Some(&self.config.client_secret));
        }
        let token: TokenResponse = request
            .form(&form)
            .send()
            .await
            .context("token request")?
            .error_for_status()
            .context("token request refused")?
            .json()
            .await
            .context("token response")?;
        let info: UserInfo = self
            .http
            .get(&discovery.userinfo_endpoint)
            .bearer_auth(&token.access_token)
            .send()
            .await
            .context("userinfo request")?
            .error_for_status()
            .context("userinfo request refused")?
            .json()
            .await
            .context("userinfo response")?;
        if info.sub.is_empty() {
            anyhow::bail!("userinfo without a subject");
        }
        Ok(info)
    }
}

/// `n` random bytes, base64url without padding (state values, PKCE verifier).
pub fn random_token(n: usize) -> String {
    use argon2::password_hash::rand_core::{OsRng, RngCore};
    let mut bytes = vec![0u8; n];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// PKCE S256: base64url(SHA-256(verifier)).
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_base64url_sha256() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mtGhhMH4qD0ORr-jkCH8Sz-xIGWAlM"),
            "V335JtmhBDhQPexxF35JBn6V0yq1DOvXkLbIK7wKhJk"
        );
    }

    #[test]
    fn random_tokens_are_long_and_url_safe() {
        let t = random_token(32);
        assert_eq!(t.len(), 43); // PKCE verifiers need 43–128 characters
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(t, random_token(32));
    }
}
