-- One row per call to Tumblr's API, so the whole site can stay under the app's rate limit.
-- Counts over the last 24 hours decide whether more calls are allowed.
CREATE TABLE api_calls (
    id      bigserial PRIMARY KEY,
    -- Who the call was for. NULL for calls made before we know the user (login), and after a
    -- user deletes their account (the call still happened, so it still counts for the budget).
    user_id uuid REFERENCES users (id) ON DELETE SET NULL,
    at      timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX api_calls_at ON api_calls (at);
CREATE INDEX api_calls_user_at ON api_calls (user_id, at);
