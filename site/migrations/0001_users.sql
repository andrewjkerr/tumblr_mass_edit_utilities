-- Users are identified by their Tumblr username; there are no passwords.
CREATE TABLE users (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    tumblr_name text NOT NULL UNIQUE,
    created_at  timestamptz NOT NULL DEFAULT now()
);

-- The blogs a user can act on, refreshed from Tumblr's /user/info at every login.
CREATE TABLE blogs (
    id         uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id    uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       text NOT NULL,
    url        text NOT NULL,
    is_primary boolean NOT NULL,
    UNIQUE (user_id, name)
);
