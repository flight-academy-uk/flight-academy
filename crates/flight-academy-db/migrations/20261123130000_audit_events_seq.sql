-- Per-chain sequence numbers on audit_events.
--
-- A chain is ordered by `seq`: the first row of a chain is 1 and each
-- append is the chain head's seq + 1, assigned while the head row is
-- locked. `occurred_at` stays for display and partitioning. Ordering by
-- seq instead of time means a gap or a repeat shows a missing or inserted
-- row, which time order cannot reveal.
--
-- PostgreSQL requires a unique constraint on a partitioned table to include
-- the partition key, so (chain_kind, chain_id, seq) cannot be declared
-- unique here. The head-row lock assigns each value once, so a walk of a
-- chain in seq order shows any gap or repeat.

ALTER TABLE audit_events ADD COLUMN seq bigint;

-- Development databases can already hold rows. No production audit data
-- exists, so they are numbered in the order the previous writer used,
-- (occurred_at, id) within each chain. The UPDATE needs the immutability
-- guard off; it is switched off and on inside this migration's
-- transaction, so a failure part way leaves the guard in place. No later
-- migration may do this once production data exists.
ALTER TABLE audit_events DISABLE TRIGGER audit_events_no_update_or_delete;

UPDATE audit_events AS e
   SET seq = numbered.seq
  FROM (
        SELECT id, occurred_at,
               row_number() OVER (PARTITION BY chain_kind, chain_id
                                  ORDER BY occurred_at, id) AS seq
          FROM audit_events
       ) AS numbered
 WHERE e.id = numbered.id
   AND e.occurred_at = numbered.occurred_at;

ALTER TABLE audit_events ENABLE TRIGGER audit_events_no_update_or_delete;

ALTER TABLE audit_events ALTER COLUMN seq SET NOT NULL;
ALTER TABLE audit_events ADD CONSTRAINT audit_events_seq_positive CHECK (seq >= 1);

-- Chains are walked and counted by (chain_kind, chain_id, seq); the time
-- index it replaces served the tip lookup the chain head now answers.
CREATE INDEX audit_events_chain_seq_idx ON audit_events (chain_kind, chain_id, seq);
DROP INDEX audit_events_chain_idx;
