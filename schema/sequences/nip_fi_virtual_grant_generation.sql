-- A delayed close must not match a later grant, even if a host is provisioned again.
CREATE SEQUENCE nip_fi_virtual_grant_generation AS BIGINT;
