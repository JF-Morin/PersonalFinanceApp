-- Migration 012: link a profile to its account at the OpenID Connect provider (Authentik).
-- `oidc_subject` is the provider's stable user id (the `sub` claim); NULL = not linked.
-- A profile is linked once, by logging in through the provider and then confirming the
-- local password (see src/oidc.rs). The password login stays as the fallback.
ALTER TABLE users ADD COLUMN oidc_subject TEXT;
CREATE UNIQUE INDEX users_oidc_subject ON users (oidc_subject) WHERE oidc_subject IS NOT NULL;
