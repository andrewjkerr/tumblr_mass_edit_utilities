-- Server-side session storage, in the shape tower-sessions-sqlx-store expects.
-- The browser only ever holds a signed random session ID; the data lives here.
CREATE SCHEMA IF NOT EXISTS tower_sessions;

CREATE TABLE IF NOT EXISTS tower_sessions.session (
    id          text PRIMARY KEY NOT NULL,
    data        bytea NOT NULL,
    expiry_date timestamptz NOT NULL
);
