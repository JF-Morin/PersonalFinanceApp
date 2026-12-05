# Authentik Setup — Personal Finance App

The app can log users in through [Authentik](https://goauthentik.io) using OpenID Connect
(OIDC). This is **optional**:

- **Not configured** (`OIDC_ISSUER_URL` empty): the app only uses the password login.
- **Configured, Authentik answering**: the login page shows **"Se connecter avec Authentik"**.
- **Configured, Authentik down or unreachable**: the login page says *"Authentik ne répond
  pas : connexion par mot de passe"* and shows the normal profile list (the password login is
  the fallback).

Nothing has to change in the app's code. You configure Authentik, set a few environment
variables and restart the container.

---

## Contents

1. [Before you start](#1-before-you-start)
2. [Create the provider and application in Authentik](#2-create-the-provider-and-application-in-authentik)
3. [Configure the app](#3-configure-the-app)
4. [First login: link each profile](#4-first-login-link-each-profile)
5. [How the fallback works](#5-how-the-fallback-works)
6. [Troubleshooting](#6-troubleshooting)
7. [Turning Authentik off again](#7-turning-authentik-off-again)
8. [Testing on your PC](#8-testing-on-your-pc)

---

## 1. Before you start

You need:

| What | Why |
|---|---|
| Authentik installed and reachable, e.g. `https://auth.example.com` | It's the identity provider |
| The URL at which you open this app, e.g. `https://finance.example.com` | Authentik sends the browser back to it after login |
| An Authentik account for each person who uses the app | Each account gets linked to one profile in the app |
| Every app profile has a password | You link an account by entering its profile's password once |

**Two network rules to keep in mind:**

1. **Both the browser and the app container must reach Authentik at the same URL.** The browser
   goes to Authentik's login page, and the app calls Authentik directly (server to server) to
   finish the login. If the container can't resolve or reach `auth.example.com` (DNS, hairpin
   NAT, firewall), the app treats Authentik as down and shows the password login.
2. **Use a certificate the app trusts.** The app checks HTTPS certificates against the standard
   public authorities (as Let's Encrypt certificates are). A self-signed certificate is refused,
   and Authentik counts as down. Plain `http://` works too, but only use it on a trusted local
   network.

---

## 2. Create the provider and application in Authentik

In the Authentik admin interface:

1. Go to **Applications → Applications** and click **Create with provider**. (On older versions,
   create the provider first under **Applications → Providers**, then the application.)
2. **Application**
   - **Name:** `Finance Perso`
   - **Slug:** `finance` (it becomes part of the issuer URL)
   - **Launch URL** (optional): `https://finance.example.com/login/oidc`. With this, clicking
     the tile in Authentik's user portal logs you straight into the app.
3. **Provider type:** **OAuth2/OpenID Provider**
4. **Provider settings**
   - **Authorization flow:** the default (`default-provider-authorization-implicit-consent` skips
     the consent screen, `…-explicit-consent` asks once).
   - **Client type:** **Confidential**
   - **Client ID / Client Secret:** generated for you. Copy both: they go into the app's
     settings.
   - **Redirect URIs:** mode **Strict**, value:
     ```
     https://finance.example.com/login/oidc/callback
     ```
     Use the exact URL your browser uses for the app (scheme, host, port), followed by
     `/login/oidc/callback`.
   - **Signing key:** any (the default `authentik Self-signed Certificate` is fine: the app
     doesn't verify ID token signatures, see below).
   - **Advanced protocol settings → Scopes:** keep `openid`, `email`, `profile` (the defaults).
   - **Subject mode:** keep the default (**Based on the User's hashed ID**). **Don't change it
     later**: the app links profiles by this value, and every profile would have to be linked
     again.
5. **Bindings** (optional): to restrict who can use the app, bind a group or the users who can
   log in (e.g. a group `finance-users`). Without bindings, every Authentik user can log in to
   Authentik for this app, but they still need to link a profile with its password before they
   see any data (step 4).
6. Save, then open the **provider** and copy the **OpenID Configuration Issuer**, e.g.:
   ```
   https://auth.example.com/application/o/finance/
   ```

> Technical note: the app uses the authorization-code flow with PKCE, sends the client secret
> to the token endpoint (HTTP Basic), and reads the user from the userinfo endpoint. The ID
> token isn't decoded, which is why the signing key doesn't matter.

---

## 3. Configure the app

Set these environment variables:

| Variable | Example | Required | Description |
|---|---|---|---|
| `OIDC_ISSUER_URL` | `https://auth.example.com/application/o/finance/` | yes | The provider's *OpenID Configuration Issuer*. Empty = Authentik login off. |
| `OIDC_CLIENT_ID` | `aBcD…` | yes | From the provider. |
| `OIDC_CLIENT_SECRET` | `xYz…` | yes (confidential client) | From the provider. Keep it secret. |
| `OIDC_REDIRECT_URL` | `https://finance.example.com/login/oidc/callback` | yes | Must match the provider's redirect URI **exactly**. |
| `OIDC_LOCAL_LOGIN` | `fallback` | no | `fallback` (default): password login only while Authentik doesn't answer. `always`: both, always. |
| `OIDC_PROVIDER_NAME` | `Authentik` | no | Text on the login button ("Se connecter avec …"). |

The app refuses to start if `OIDC_ISSUER_URL` is set without `OIDC_CLIENT_ID` and
`OIDC_REDIRECT_URL`, or if `OIDC_LOCAL_LOGIN` is anything other than `fallback` / `always`.

### unRaid (template)

In the container's settings, click **Show more settings** and fill in the **Authentik …**
fields (added to `deploy/unraid-template.xml`). If your container was created from an older
template, add them as **Variables** by hand (**Add another Path, Port, Variable…**), with the
names from the table above. Then **Apply**.

### Docker Compose

`docker-compose.yml` already passes the variables through. Put the values in `.env`:

```bash
OIDC_ISSUER_URL=https://auth.example.com/application/o/finance/
OIDC_CLIENT_ID=…
OIDC_CLIENT_SECRET=…
OIDC_REDIRECT_URL=https://finance.example.com/login/oidc/callback
OIDC_LOCAL_LOGIN=fallback
```

then `docker compose up -d`.

### Locally (`cargo run`)

Same lines in `.env`, then `cargo run`.

### Check that it's on

At startup, the log shows:

```
OIDC login enabled issuer=https://auth.example.com/application/o/finance/ local_login=Fallback
```

(or `OIDC login disabled (OIDC_ISSUER_URL not set): password login only`). Open `/login`: you
should see the **Se connecter avec Authentik** button.

---

## 4. First login: link each profile

The app doesn't guess which Authentik account belongs to which profile (names and emails could
be faked). Each person links their account **once**:

1. On `/login`, click **Se connecter avec Authentik** and log in to Authentik.
2. The app shows **Associer votre compte** ("Connecté à Authentik : <your name>").
3. Choose **your profile** and enter **that profile's current password** (the app's password,
   not your Authentik password).
4. Click **Associer et se connecter**.

From then on, Authentik logs you in directly. The page has 10 minutes to be completed; after
that, start again from the login page.

Rules:

- One Authentik account ↔ one profile. An account already linked to another profile is refused.
- Only active profiles with a password, not linked yet, are offered.
- A **deactivated** profile can't log in through Authentik either.
- To unlink: **Paramètres → your profile (edit) → Authentik → Dissocier**. The next Authentik
  login will ask to link again.
- **Someone new:** create their profile (with a password) in **Paramètres** as usual, give them
  the password, and they link their Authentik account at their first login.

Keep the profile passwords even once everyone uses Authentik: they are the fallback (next
section).

---

## 5. How the fallback works

- Before showing the login page, the app asks Authentik for its configuration
  (`<issuer>/.well-known/openid-configuration`). An answer within **3 seconds** = up.
- The answer is remembered for **60 s** when up and **15 s** when down, so the login page
  doesn't wait on every load. A login that fails while finishing (token exchange) also marks
  Authentik as down right away.
- With `OIDC_LOCAL_LOGIN=fallback`:
  - **Authentik up:** only the Authentik button is shown, and the server refuses password
    logins (not just hidden).
  - **Authentik down:** the notice and the profile list are shown; log in with your password as
    before.
- With `OIDC_LOCAL_LOGIN=always`, both are always offered.
- **First run** (no profile yet, or nobody has a password): the password login / profile
  creation is always available, whatever the setting.
- **Logout** ends the app's session only, not your Authentik session. Clicking the button again
  logs you back in without a password while your Authentik session lasts (normal single
  sign-on behaviour).

---

## 6. Troubleshooting

Check the app's log (`docker logs personal-finance-app`, or `logs/app.log.YYYY-MM-DD`). OIDC
lines contain `OIDC`.

| Symptom | Likely cause | Fix |
|---|---|---|
| "Authentik ne répond pas" although Authentik works in the browser | The container can't reach the issuer URL (DNS, hairpin NAT, firewall), or the certificate isn't trusted (self-signed). The log says `OIDC provider unreachable … error=…` | From the unRaid shell: `docker exec -it personal-finance-app sh`, then try reaching the issuer URL from inside. Fix DNS / use a publicly trusted certificate. |
| Authentik shows *"Redirect URI Error"* | `OIDC_REDIRECT_URL` differs from the provider's redirect URI (http vs https, port, trailing slash) | Make them identical. |
| Back on the login page with *"La connexion avec le fournisseur d'identité a échoué"* | The log says `OIDC login failed reason=…`: `state mismatch` / `missing or expired login` (took > 10 min, or cookies blocked), `token request refused` (wrong client secret / client ID), `provider error: access_denied` (the user isn't allowed by the application's bindings) | Fix according to the reason, then try again. |
| *"Connectez-vous avec le fournisseur d'identité"* / *"La connexion par mot de passe n'est possible que si…"* | `OIDC_LOCAL_LOGIN=fallback` and Authentik is up | Use the Authentik button, or set `OIDC_LOCAL_LOGIN=always`. |
| Link page: *"aucun profil ne peut être associé"* | Every profile is already linked, deactivated, or without a password | Create a profile for this person in Paramètres, or unlink the wrong one. |
| Everyone has to link again | The provider's **Subject mode** changed, or the app now points to another provider/application | Set the Subject mode back, or have everyone unlink and link again. |

### Locked out (Authentik up but login broken)

With `fallback`, a misconfigured but answering Authentik hides the password login. To get back
in, set `OIDC_LOCAL_LOGIN=always` (or empty `OIDC_ISSUER_URL`), restart the container, log in
with your password, then fix the configuration.

---

## 7. Turning Authentik off again

Empty `OIDC_ISSUER_URL` and restart. The app goes back to the password login only. The links
stay stored on the profiles (column `users.oidc_subject`), so turning Authentik back on later
needs no new linking.

---

## 8. Testing on your PC

To try it before installing Authentik on the server, run Authentik locally with its official
Docker Compose file (see the Authentik documentation, *Installation → Docker Compose*), by
default on `http://localhost:9000`. Then:

- Create the provider/application as in step 2, with the redirect URI
  `http://localhost:3000/login/oidc/callback`.
- **Run the app with `cargo run`** (not in Docker), with in `.env`:
  ```bash
  OIDC_ISSUER_URL=http://localhost:9000/application/o/finance/
  OIDC_CLIENT_ID=…
  OIDC_CLIENT_SECRET=…
  OIDC_REDIRECT_URL=http://localhost:3000/login/oidc/callback
  ```
  In a container, `localhost` would mean the container itself, so the app couldn't reach
  Authentik at that address (rule 1 of section 1).
- To test the fallback, stop Authentik (`docker compose stop` in its folder): within 15 seconds
  the login page shows the notice and the profile list. Start it again: the button comes back
  within 15 seconds.
