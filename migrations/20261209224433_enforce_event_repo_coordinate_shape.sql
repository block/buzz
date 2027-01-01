SET LOCAL lock_timeout = '5s';

-- Rows written by pre-stamp relays keep NULL. Enforce the shape on new writes
-- without scanning the existing partitions during the upgrade.
ALTER TABLE events ADD CONSTRAINT events_repo_coordinate_shape CHECK (
    repo_coordinate IS NULL
    OR repo_coordinate = ''
    OR repo_coordinate ~ '^(30617:[0-9a-f]{64}:|30618:)[^:]+$'
) NOT VALID;
