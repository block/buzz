SET LOCAL lock_timeout = '5s';

-- NULL is unresolved, including rows from a relay that predates the stamp.
-- The empty string marks a confirmed non-repository event.
ALTER TABLE events ADD COLUMN repo_coordinate TEXT;
