-- Which undo job made a post public again, so that job's page can list its posts.
ALTER TABLE job_changed_items ADD COLUMN restored_by uuid REFERENCES jobs (id) ON DELETE SET NULL;

-- Undo jobs that ran before this column existed: if a job was undone by exactly one undo job,
-- that job is the one that restored its posts.
UPDATE job_changed_items c
SET restored_by = r.id
FROM jobs r
WHERE r.kind = 'restore_posts'
  AND r.params->>'undo_of' = c.job_id::text
  AND c.restored_at IS NOT NULL
  AND c.restored_by IS NULL
  AND (SELECT count(*) FROM jobs x
       WHERE x.kind = 'restore_posts' AND x.params->>'undo_of' = c.job_id::text) = 1;
