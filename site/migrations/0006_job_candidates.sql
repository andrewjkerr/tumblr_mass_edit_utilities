-- The posts a dry run found, kept so the user can review them and choose which to change.
-- Deleted with the job (and so with the account, and after the retention period).
CREATE TABLE job_candidates (
    job_id   uuid NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    -- Keeps the order the posts were found in (newest first).
    ord      bigserial,
    post_id  text NOT NULL,
    post_url text NOT NULL,
    posted   text NOT NULL,
    summary  text NOT NULL,
    tags     text[] NOT NULL DEFAULT '{}',
    PRIMARY KEY (job_id, post_id)
);
