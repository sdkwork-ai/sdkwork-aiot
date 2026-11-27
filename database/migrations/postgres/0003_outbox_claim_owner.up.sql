-- sdkwork:migration
-- id: 0003_outbox_claim_owner
-- engine: postgres
-- module: sdkwork-aiot
-- purpose: Persist an opaque claim owner token so publish ACK/retry mutations can
--   reject stale workers after lease expiry and reclamation. next_attempt_at is
--   reused as the explicit lease expiry while status is claimed; no second
--   expiry column is needed. Existing rows remain NULL and are immediately
--   reclaimable when their claimed lease has expired.
-- reversible: true
-- rollback: down-migration drops claim_owner_token after all workers are stopped
--   and upgraded; this intentionally disables stale-worker fencing.
-- transactional: true
-- lock: lightweight
-- lock_timeout: 2s
-- statement_timeout: 30s

BEGIN;

ALTER TABLE iot_outbox_event ADD COLUMN IF NOT EXISTS claim_owner_token VARCHAR(64);

COMMIT;
