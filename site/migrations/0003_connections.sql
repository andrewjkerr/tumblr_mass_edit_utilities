-- One Tumblr connection per user. Both tokens are stored encrypted (AES-256-GCM).
CREATE TABLE tumblr_connections (
    user_id           uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    access_token_enc  bytea NOT NULL,
    refresh_token_enc bytea NOT NULL,
    expires_at        timestamptz NOT NULL,
    -- Which encryption key was used, so the key can be rotated later.
    key_version       integer NOT NULL DEFAULT 1,
    -- Set when Tumblr rejects the refresh token: the user must log in again.
    needs_reauth      boolean NOT NULL DEFAULT false,
    updated_at        timestamptz NOT NULL DEFAULT now()
);
