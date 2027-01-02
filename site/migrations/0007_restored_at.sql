-- When a logged post was made public again by an undo. Empty until then.
ALTER TABLE job_changed_items ADD COLUMN restored_at timestamptz;
