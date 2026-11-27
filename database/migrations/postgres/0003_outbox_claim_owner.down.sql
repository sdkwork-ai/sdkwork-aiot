-- sdkwork:migration
-- id: 0003_outbox_claim_owner
-- engine: postgres
-- module: sdkwork-aiot
-- purpose: Remove claim fencing only after every outbox worker is stopped and
--   upgraded. New workers require claim_owner_token.
-- reversible: true
-- rollback: reapply 0003_outbox_claim_owner.up.sql and restart upgraded workers
-- transactional: true
-- lock_timeout: 2s
-- statement_timeout: 30s

BEGIN;

ALTER TABLE iot_outbox_event DROP COLUMN IF EXISTS claim_owner_token;

COMMIT;
