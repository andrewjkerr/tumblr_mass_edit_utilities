-- Background jobs. A job is worked on one small step at a time (one page of posts); after
-- each step it goes back to 'queued' so other users' jobs get a turn.
CREATE TABLE jobs (
    id               uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id          uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind             text NOT NULL,
    params           jsonb NOT NULL,
    status           text NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'running', 'paused', 'needs_reauth', 'done', 'failed', 'cancelled')),
    -- Where the job got to, so a restarted worker resumes instead of starting over.
    cursor           jsonb,
    progress         jsonb NOT NULL DEFAULT '{}',
    attempts         integer NOT NULL DEFAULT 0,
    -- Not started before this time (used for retry backoff and waiting for API budget).
    run_after        timestamptz NOT NULL DEFAULT now(),
    last_error       text,
    -- Updated while a step runs; a 'running' job whose heartbeat is old belongs to a dead worker.
    heartbeat_at     timestamptz,
    -- Set when the user cancels a job that is mid-step; checked between steps.
    cancel_requested boolean NOT NULL DEFAULT false,
    -- When a worker last picked this job up; the job that waited longest goes first.
    last_run_at      timestamptz,
    created_at       timestamptz NOT NULL DEFAULT now(),
    finished_at      timestamptz
);

-- At most ONE unfinished job per user, enforced by the database itself. Two browser tabs
-- submitting at once cannot both win.
CREATE UNIQUE INDEX jobs_one_active_per_user ON jobs (user_id)
    WHERE status IN ('queued', 'running', 'paused', 'needs_reauth');

CREATE INDEX jobs_claim_order ON jobs (last_run_at NULLS FIRST, created_at) WHERE status = 'queued';

-- Every post a job changed, so a later "undo" is possible.
CREATE TABLE job_changed_items (
    job_id         uuid NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    blog           text NOT NULL,
    post_id        text NOT NULL,
    previous_state text NOT NULL,
    changed_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (job_id, post_id)
);
