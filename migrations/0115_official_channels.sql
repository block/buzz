-- Official channels. `channels.official` is set with kind:9002
-- ["official", ...] by owners, admins and maintainers, and published in
-- kind:39000 while the channel is open, listed and unarchived. The constant
-- default fills existing rows without a table rewrite: nothing is official.
SET LOCAL lock_timeout = '5s';

ALTER TABLE channels
    ADD COLUMN official BOOLEAN NOT NULL DEFAULT false;
