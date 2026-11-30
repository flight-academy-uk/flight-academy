-- Immutability guards that hold on every audit_events partition.
--
-- The UPDATE and DELETE guards were statement-level triggers on the parent
-- table. PostgreSQL does not clone statement-level triggers onto
-- partitions, so DML that names a partition directly
-- (`UPDATE audit_events_2026_08 ...`, `DELETE FROM audit_events_2026_09`)
-- ran without them. A row-level trigger on a partitioned table is cloned
-- onto every existing partition and every partition attached later, and
-- fires for DML through either name.
--
-- The 20260605120100 migration replaced row triggers with statement
-- triggers on the grounds that PostgreSQL 17 forbids row triggers on
-- partitioned tables. It does not: BEFORE row triggers on partitioned
-- tables have been allowed since PostgreSQL 13, and this migration runs on
-- the supported PostgreSQL 18.
--
-- TRUNCATE triggers exist only at statement level and are not cloned, so
-- each partition gets its own. Whatever creates a partition later, a
-- migration or code that creates partitions at runtime, must add its
-- TRUNCATE trigger in the same transaction. A test checks that every
-- partition present after the migrations carries both guards; it cannot
-- see partitions created at runtime.

DROP TRIGGER audit_events_no_update ON audit_events;
DROP TRIGGER audit_events_no_delete ON audit_events;

CREATE TRIGGER audit_events_no_update_or_delete
    BEFORE UPDATE OR DELETE ON audit_events
    FOR EACH ROW EXECUTE FUNCTION audit_events_immutable();

DO $$
DECLARE
    partition regclass;
BEGIN
    FOR partition IN
        SELECT inhrelid::regclass
          FROM pg_inherits
         WHERE inhparent = 'audit_events'::regclass
    LOOP
        EXECUTE format(
            'CREATE TRIGGER audit_events_no_truncate
                 BEFORE TRUNCATE ON %s
                 FOR EACH STATEMENT EXECUTE FUNCTION audit_events_immutable()',
            partition
        );
    END LOOP;
END
$$;
