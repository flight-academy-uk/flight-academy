-- Monthly audit_events partitions are created by the application ahead of
-- time, instead of by a migration someone must remember to write.
--
-- audit_ensure_partitions_from(months_ahead, from_month) creates any month
-- from from_month's month through months_ahead months after it that has no
-- attached partition, each with explicit UTC bounds and its own TRUNCATE
-- guard (TRUNCATE triggers are not cloned onto partitions), and returns how
-- many it created. Only the owner can call it; tests use it with a fixed
-- month. audit_ensure_partitions(months_ahead) anchors it at today's UTC
-- date and is the only one the API may execute.
--
-- A month counts as present only when a partition of audit_events with
-- that month's name is attached. A table of that name that is not attached
-- is an error, not a month to skip. Callers are serialised by an advisory
-- lock, so concurrent calls do not race to create the same table.
-- Creating a partition takes an ACCESS EXCLUSIVE lock on audit_events;
-- lock_timeout makes the call give up instead of holding audited writes
-- behind a long-running reader, and the caller retries.
--
-- Both functions are SECURITY DEFINER, owned by app_migrator, with a
-- pinned search_path and schema-qualified names. Table names are built
-- only from the computed month, and months_ahead is bounded.

CREATE FUNCTION public.audit_ensure_partitions_from(
    months_ahead integer,
    from_month date
) RETURNS integer
LANGUAGE plpgsql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
SET lock_timeout = '2s'
AS $$
DECLARE
    first_month date;
    month_start date;
    partition_name text;
    created integer := 0;
BEGIN
    IF months_ahead IS NULL OR months_ahead < 1 OR months_ahead > 24 THEN
        RAISE EXCEPTION 'months_ahead must be between 1 and 24, got %', months_ahead;
    END IF;
    IF from_month IS NULL THEN
        RAISE EXCEPTION 'from_month is required';
    END IF;
    first_month := date_trunc('month', from_month)::date;

    PERFORM pg_advisory_xact_lock(hashtext('public.audit_ensure_partitions'));

    FOR offset_months IN 0..months_ahead LOOP
        month_start := (first_month + make_interval(months => offset_months))::date;
        partition_name := format('audit_events_%s', to_char(month_start, 'YYYY_MM'));

        CONTINUE WHEN EXISTS (
            SELECT 1
              FROM pg_inherits i
              JOIN pg_class c ON c.oid = i.inhrelid
             WHERE i.inhparent = 'public.audit_events'::regclass
               AND c.relnamespace = 'public'::regnamespace
               AND c.relname = partition_name
        );
        IF to_regclass(format('public.%I', partition_name)) IS NOT NULL THEN
            RAISE EXCEPTION 'public.% exists but is not a partition of audit_events',
                partition_name;
        END IF;

        EXECUTE format(
            'CREATE TABLE public.%I PARTITION OF public.audit_events
                 FOR VALUES FROM (%L) TO (%L)',
            partition_name,
            month_start::text || ' 00:00:00+00',
            (month_start + interval '1 month')::date::text || ' 00:00:00+00'
        );
        EXECUTE format(
            'CREATE TRIGGER audit_events_no_truncate
                 BEFORE TRUNCATE ON public.%I
                 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable()',
            partition_name
        );
        created := created + 1;
    END LOOP;
    RETURN created;
END
$$;

CREATE FUNCTION public.audit_ensure_partitions(months_ahead integer)
RETURNS integer
LANGUAGE sql
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
    SELECT public.audit_ensure_partitions_from(
        months_ahead,
        (now() AT TIME ZONE 'UTC')::date
    );
$$;

REVOKE ALL ON FUNCTION public.audit_ensure_partitions_from(integer, date) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.audit_ensure_partitions(integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.audit_ensure_partitions(integer) TO app_api;
