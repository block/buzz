-- Whether only the channel's owners and admins may add people. While it is
-- on, a kind:9000 from anyone else that admits someone or changes a role is
-- refused, and nobody may join on their own (kind:9021, a kind:9000
-- self-add, or a default-channel auto-join). Published in kind:39000 as a
-- bare `admin_adds` tag, with the NIP-29 `restricted` and `closed` flags. The constant default
-- fills existing rows without a table rewrite and keeps today's admission
-- rules for every existing channel.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels
    ADD COLUMN admin_adds BOOLEAN NOT NULL DEFAULT FALSE;
