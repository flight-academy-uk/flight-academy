--
-- PostgreSQL database dump
--



SET statement_timeout = 0;
SET lock_timeout = 0;
SET idle_in_transaction_session_timeout = 0;
SET transaction_timeout = 0;
SET client_encoding = 'UTF8';
SET standard_conforming_strings = on;
SELECT pg_catalog.set_config('search_path', '', false);
SET check_function_bodies = false;
SET xmloption = content;
SET client_min_messages = warning;
SET row_security = off;

--
-- Name: public; Type: SCHEMA; Schema: -; Owner: -
--

-- *not* creating schema, since initdb creates it


--
-- Name: pgcrypto; Type: EXTENSION; Schema: -; Owner: -
--

CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA public;


--
-- Name: EXTENSION pgcrypto; Type: COMMENT; Schema: -; Owner: -
--

COMMENT ON EXTENSION pgcrypto IS 'cryptographic functions';


--
-- Name: audit_append(text, uuid, bigint, bytea, timestamp with time zone, text, uuid, uuid, jsonb, bytea); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_append(p_chain_kind text, p_chain_id uuid, p_seq bigint, p_prev_hash bytea, p_occurred_at timestamp with time zone, p_actor_class text, p_actor_id uuid, p_tenant_id uuid, p_payload jsonb, p_payload_hash bytea) RETURNS uuid
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
DECLARE
    ctx_user  uuid := NULLIF(current_setting('app.current_user', true), '')::uuid;
    ctx_class text := NULLIF(current_setting('app.current_actor_class', true), '');
    head     public.audit_chain_heads%ROWTYPE;
    row_id   uuid := gen_random_uuid();
BEGIN
    IF p_payload_hash IS NULL OR length(p_payload_hash) <> 32 THEN
        RAISE EXCEPTION 'payload_hash must be 32 bytes' USING ERRCODE = 'FA005';
    END IF;

    IF NOT public.audit_context_permits(p_chain_kind, p_chain_id)
       OR (ctx_user IS NULL
           AND (ctx_class IS NOT NULL
                OR p_actor_class IS DISTINCT FROM 'system'
                OR p_actor_id IS NOT NULL))
       OR (ctx_user IS NOT NULL
           AND (ctx_class IS NULL
                OR ctx_class NOT IN ('member', 'staff')
                OR p_actor_class IS DISTINCT FROM ctx_class
                OR p_actor_id IS DISTINCT FROM ctx_user
                OR (ctx_class = 'staff' AND p_chain_kind <> 'user'))) THEN
        RAISE EXCEPTION 'row is outside the transaction''s audit context'
            USING ERRCODE = 'FA001';
    END IF;

    IF (p_chain_kind = 'tenant' AND p_tenant_id IS DISTINCT FROM p_chain_id)
       OR (p_chain_kind = 'user' AND p_tenant_id IS NOT NULL) THEN
        RAISE EXCEPTION 'tenant_id does not fit the chain' USING ERRCODE = 'FA006';
    END IF;

    -- Self-sufficient: a caller that skipped audit_lock_tip still appends
    -- in order.
    INSERT INTO public.audit_chain_heads (chain_kind, chain_id)
    VALUES (p_chain_kind, p_chain_id)
    ON CONFLICT DO NOTHING;
    SELECT * INTO head
      FROM public.audit_chain_heads h
     WHERE h.chain_kind = p_chain_kind AND h.chain_id = p_chain_id
       FOR UPDATE;

    IF p_seq IS DISTINCT FROM head.seq + 1 THEN
        RAISE EXCEPTION 'seq % does not follow the chain head %', p_seq, head.seq
            USING ERRCODE = 'FA002';
    END IF;
    IF p_prev_hash IS DISTINCT FROM head.tip_hash THEN
        RAISE EXCEPTION 'prev_hash is not the chain''s tip' USING ERRCODE = 'FA003';
    END IF;
    IF p_occurred_at IS NULL
       OR p_occurred_at < head.last_occurred_at
       OR p_occurred_at > greatest(clock_timestamp(), head.last_occurred_at) THEN
        RAISE EXCEPTION 'occurred_at is outside the chain''s time range'
            USING ERRCODE = 'FA004';
    END IF;

    INSERT INTO public.audit_events
        (id, occurred_at, actor_class, actor_id, tenant_id,
         chain_kind, chain_id, seq, prev_hash, payload, payload_hash)
    VALUES
        (row_id, p_occurred_at, p_actor_class, p_actor_id, p_tenant_id,
         p_chain_kind, p_chain_id, p_seq, p_prev_hash, p_payload, p_payload_hash);

    UPDATE public.audit_chain_heads h
       SET seq = p_seq, tip_hash = p_payload_hash, last_occurred_at = p_occurred_at
     WHERE h.chain_kind = p_chain_kind AND h.chain_id = p_chain_id;

    RETURN row_id;
END
$$;


--
-- Name: audit_context_permits(text, uuid); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_context_permits(p_chain_kind text, p_chain_id uuid) RETURNS boolean
    LANGUAGE sql STABLE
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT CASE
        WHEN p_chain_id IS NULL OR p_chain_kind NOT IN ('tenant', 'user') THEN false
        WHEN NULLIF(current_setting('app.current_user', true), '') IS NULL THEN
            NULLIF(current_setting('app.current_tenant', true), '') IS NULL
        ELSE
            (p_chain_kind = 'tenant'
             AND p_chain_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid)
            OR (p_chain_kind = 'user'
                AND p_chain_id = NULLIF(current_setting('app.current_user', true), '')::uuid)
    END
$$;


--
-- Name: audit_ensure_partitions(integer); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_ensure_partitions(months_ahead integer) RETURNS integer
    LANGUAGE sql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
    SELECT public.audit_ensure_partitions_from(
        months_ahead,
        (now() AT TIME ZONE 'UTC')::date
    );
$$;


--
-- Name: audit_ensure_partitions_from(integer, date); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_ensure_partitions_from(months_ahead integer, from_month date) RETURNS integer
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    SET lock_timeout TO '2s'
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

    IF NOT pg_try_advisory_xact_lock(hashtext('public.audit_ensure_partitions')) THEN
        RAISE NOTICE 'audit partitions are being ensured by another session';
        RETURN 0;
    END IF;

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


--
-- Name: audit_events_immutable(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_events_immutable() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    RAISE EXCEPTION 'audit_events is INSERT-only (ADR-009 §A)';
END;
$$;


--
-- Name: audit_lock_tip(text, uuid); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.audit_lock_tip(p_chain_kind text, p_chain_id uuid) RETURNS TABLE(seq bigint, tip_hash bytea, occurred_at timestamp with time zone)
    LANGUAGE plpgsql SECURITY DEFINER
    SET search_path TO 'pg_catalog', 'pg_temp'
    AS $$
#variable_conflict use_column
BEGIN
    IF NOT public.audit_context_permits(p_chain_kind, p_chain_id) THEN
        RAISE EXCEPTION 'chain is outside the transaction''s audit context'
            USING ERRCODE = 'FA001';
    END IF;

    INSERT INTO public.audit_chain_heads (chain_kind, chain_id)
    VALUES (p_chain_kind, p_chain_id)
    ON CONFLICT DO NOTHING;

    -- Lock first, then read the clock, so a caller that waited records a
    -- time no older than the row it will link to.
    SELECT h.seq, h.tip_hash, greatest(clock_timestamp(), h.last_occurred_at)
      INTO seq, tip_hash, occurred_at
      FROM public.audit_chain_heads h
     WHERE h.chain_kind = p_chain_kind AND h.chain_id = p_chain_id
       FOR UPDATE;
    RETURN NEXT;
END
$$;


--
-- Name: tenants_bump_updated_at(); Type: FUNCTION; Schema: public; Owner: -
--

CREATE FUNCTION public.tenants_bump_updated_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    NEW.updated_at = now();
    RETURN NEW;
END;
$$;


SET default_tablespace = '';

SET default_table_access_method = heap;

--
-- Name: _sqlx_migrations; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public._sqlx_migrations (
    version bigint NOT NULL,
    description text NOT NULL,
    installed_on timestamp with time zone DEFAULT now() NOT NULL,
    success boolean NOT NULL,
    checksum bytea NOT NULL,
    execution_time bigint NOT NULL
);


--
-- Name: audit_chain_heads; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_chain_heads (
    chain_kind text NOT NULL,
    chain_id uuid,
    seq bigint DEFAULT 0 NOT NULL,
    tip_hash bytea,
    last_occurred_at timestamp with time zone,
    CONSTRAINT audit_chain_heads_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_chain_heads_empty CHECK (((seq = 0) = (tip_hash IS NULL))),
    CONSTRAINT audit_chain_heads_platform_id CHECK (((chain_kind = 'platform'::text) = (chain_id IS NULL))),
    CONSTRAINT audit_chain_heads_seq_check CHECK ((seq >= 0))
);

ALTER TABLE ONLY public.audit_chain_heads FORCE ROW LEVEL SECURITY;


--
-- Name: audit_events; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() NOT NULL,
    actor_class text NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb NOT NULL,
    payload_hash bytea NOT NULL,
    seq bigint NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
)
PARTITION BY RANGE (occurred_at);

ALTER TABLE ONLY public.audit_events FORCE ROW LEVEL SECURITY;


--
-- Name: audit_events_2026_06; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_06 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_07; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_07 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_08; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_08 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_09; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_09 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_10; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_10 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_11; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_11 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2026_12; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2026_12 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_01; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_01 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_02; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_02 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_03; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_03 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_04; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_04 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_05; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_05 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_06; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_06 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_07; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_07 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_08; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_08 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_09; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_09 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_10; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_10 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_11; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_11 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: audit_events_2027_12; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.audit_events_2027_12 (
    id uuid DEFAULT gen_random_uuid() CONSTRAINT audit_events_id_not_null NOT NULL,
    occurred_at timestamp with time zone DEFAULT now() CONSTRAINT audit_events_occurred_at_not_null NOT NULL,
    actor_class text CONSTRAINT audit_events_actor_class_not_null NOT NULL,
    actor_id uuid,
    tenant_id uuid,
    chain_kind text CONSTRAINT audit_events_chain_kind_not_null NOT NULL,
    chain_id uuid,
    prev_hash bytea,
    payload jsonb CONSTRAINT audit_events_payload_not_null NOT NULL,
    payload_hash bytea CONSTRAINT audit_events_payload_hash_not_null NOT NULL,
    seq bigint CONSTRAINT audit_events_seq_not_null NOT NULL,
    CONSTRAINT audit_events_actor_class_check CHECK ((actor_class = ANY (ARRAY['member'::text, 'staff'::text, 'system'::text]))),
    CONSTRAINT audit_events_chain_kind_check CHECK ((chain_kind = ANY (ARRAY['tenant'::text, 'user'::text, 'platform'::text]))),
    CONSTRAINT audit_events_seq_positive CHECK ((seq >= 1))
);


--
-- Name: tenant_dek_wrappings; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.tenant_dek_wrappings (
    tenant_id uuid NOT NULL,
    record_kind text NOT NULL,
    dek_version integer NOT NULL,
    wrapped_bytes bytea NOT NULL,
    wrap_algo_id smallint NOT NULL,
    kek_id text NOT NULL,
    state text NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    retired_at timestamp with time zone,
    CONSTRAINT tenant_dek_wrappings_dek_version_check CHECK ((dek_version >= 1)),
    CONSTRAINT tenant_dek_wrappings_kek_id_check CHECK (((length(kek_id) >= 1) AND (length(kek_id) <= 200))),
    CONSTRAINT tenant_dek_wrappings_record_kind_check CHECK (((length(record_kind) >= 1) AND (length(record_kind) <= 64))),
    CONSTRAINT tenant_dek_wrappings_state_check CHECK ((state = ANY (ARRAY['active'::text, 'retired'::text]))),
    CONSTRAINT tenant_dek_wrappings_state_consistency CHECK ((((state = 'active'::text) AND (retired_at IS NULL)) OR ((state = 'retired'::text) AND (retired_at IS NOT NULL)))),
    CONSTRAINT tenant_dek_wrappings_wrap_algo_id_check CHECK (((wrap_algo_id >= 1) AND (wrap_algo_id <= 254))),
    CONSTRAINT tenant_dek_wrappings_wrapped_bytes_check CHECK (((octet_length(wrapped_bytes) >= 32) AND (octet_length(wrapped_bytes) <= 1024)))
);


--
-- Name: tenants; Type: TABLE; Schema: public; Owner: -
--

CREATE TABLE public.tenants (
    id uuid DEFAULT gen_random_uuid() NOT NULL,
    slug text NOT NULL,
    name text NOT NULL,
    tenant_type text NOT NULL,
    settings jsonb DEFAULT '{}'::jsonb NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    deleted_at timestamp with time zone,
    deletion_reason text,
    CONSTRAINT tenants_deletion_consistency CHECK ((((deleted_at IS NULL) AND (deletion_reason IS NULL)) OR ((deleted_at IS NOT NULL) AND (deletion_reason IS NOT NULL)))),
    CONSTRAINT tenants_name_check CHECK (((length(name) >= 1) AND (length(name) <= 200))),
    CONSTRAINT tenants_slug_check CHECK ((slug ~ '^[a-z][a-z0-9-]{1,62}$'::text)),
    CONSTRAINT tenants_tenant_type_check CHECK ((tenant_type = ANY (ARRAY['ato'::text, 'part_145'::text, 'airfield_operator'::text])))
);


--
-- Name: audit_events_2026_06; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_06 FOR VALUES FROM ('2026-06-01 00:00:00+00') TO ('2026-07-01 00:00:00+00');


--
-- Name: audit_events_2026_07; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_07 FOR VALUES FROM ('2026-07-01 00:00:00+00') TO ('2026-08-01 00:00:00+00');


--
-- Name: audit_events_2026_08; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_08 FOR VALUES FROM ('2026-08-01 00:00:00+00') TO ('2026-09-01 00:00:00+00');


--
-- Name: audit_events_2026_09; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_09 FOR VALUES FROM ('2026-09-01 00:00:00+00') TO ('2026-10-01 00:00:00+00');


--
-- Name: audit_events_2026_10; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_10 FOR VALUES FROM ('2026-10-01 00:00:00+00') TO ('2026-11-01 00:00:00+00');


--
-- Name: audit_events_2026_11; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_11 FOR VALUES FROM ('2026-11-01 00:00:00+00') TO ('2026-12-01 00:00:00+00');


--
-- Name: audit_events_2026_12; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2026_12 FOR VALUES FROM ('2026-12-01 00:00:00+00') TO ('2027-01-01 00:00:00+00');


--
-- Name: audit_events_2027_01; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_01 FOR VALUES FROM ('2027-01-01 00:00:00+00') TO ('2027-02-01 00:00:00+00');


--
-- Name: audit_events_2027_02; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_02 FOR VALUES FROM ('2027-02-01 00:00:00+00') TO ('2027-03-01 00:00:00+00');


--
-- Name: audit_events_2027_03; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_03 FOR VALUES FROM ('2027-03-01 00:00:00+00') TO ('2027-04-01 00:00:00+00');


--
-- Name: audit_events_2027_04; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_04 FOR VALUES FROM ('2027-04-01 00:00:00+00') TO ('2027-05-01 00:00:00+00');


--
-- Name: audit_events_2027_05; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_05 FOR VALUES FROM ('2027-05-01 00:00:00+00') TO ('2027-06-01 00:00:00+00');


--
-- Name: audit_events_2027_06; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_06 FOR VALUES FROM ('2027-06-01 00:00:00+00') TO ('2027-07-01 00:00:00+00');


--
-- Name: audit_events_2027_07; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_07 FOR VALUES FROM ('2027-07-01 00:00:00+00') TO ('2027-08-01 00:00:00+00');


--
-- Name: audit_events_2027_08; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_08 FOR VALUES FROM ('2027-08-01 00:00:00+00') TO ('2027-09-01 00:00:00+00');


--
-- Name: audit_events_2027_09; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_09 FOR VALUES FROM ('2027-09-01 00:00:00+00') TO ('2027-10-01 00:00:00+00');


--
-- Name: audit_events_2027_10; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_10 FOR VALUES FROM ('2027-10-01 00:00:00+00') TO ('2027-11-01 00:00:00+00');


--
-- Name: audit_events_2027_11; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_11 FOR VALUES FROM ('2027-11-01 00:00:00+00') TO ('2027-12-01 00:00:00+00');


--
-- Name: audit_events_2027_12; Type: TABLE ATTACH; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events ATTACH PARTITION public.audit_events_2027_12 FOR VALUES FROM ('2027-12-01 00:00:00+00') TO ('2028-01-01 00:00:00+00');


--
-- Name: _sqlx_migrations _sqlx_migrations_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public._sqlx_migrations
    ADD CONSTRAINT _sqlx_migrations_pkey PRIMARY KEY (version);


--
-- Name: audit_chain_heads audit_chain_heads_chain_key; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_chain_heads
    ADD CONSTRAINT audit_chain_heads_chain_key UNIQUE NULLS NOT DISTINCT (chain_kind, chain_id);


--
-- Name: audit_events audit_events_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events
    ADD CONSTRAINT audit_events_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_06 audit_events_2026_06_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_06
    ADD CONSTRAINT audit_events_2026_06_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_07 audit_events_2026_07_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_07
    ADD CONSTRAINT audit_events_2026_07_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_08 audit_events_2026_08_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_08
    ADD CONSTRAINT audit_events_2026_08_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_09 audit_events_2026_09_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_09
    ADD CONSTRAINT audit_events_2026_09_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_10 audit_events_2026_10_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_10
    ADD CONSTRAINT audit_events_2026_10_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_11 audit_events_2026_11_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_11
    ADD CONSTRAINT audit_events_2026_11_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2026_12 audit_events_2026_12_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2026_12
    ADD CONSTRAINT audit_events_2026_12_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_01 audit_events_2027_01_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_01
    ADD CONSTRAINT audit_events_2027_01_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_02 audit_events_2027_02_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_02
    ADD CONSTRAINT audit_events_2027_02_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_03 audit_events_2027_03_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_03
    ADD CONSTRAINT audit_events_2027_03_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_04 audit_events_2027_04_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_04
    ADD CONSTRAINT audit_events_2027_04_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_05 audit_events_2027_05_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_05
    ADD CONSTRAINT audit_events_2027_05_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_06 audit_events_2027_06_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_06
    ADD CONSTRAINT audit_events_2027_06_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_07 audit_events_2027_07_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_07
    ADD CONSTRAINT audit_events_2027_07_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_08 audit_events_2027_08_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_08
    ADD CONSTRAINT audit_events_2027_08_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_09 audit_events_2027_09_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_09
    ADD CONSTRAINT audit_events_2027_09_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_10 audit_events_2027_10_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_10
    ADD CONSTRAINT audit_events_2027_10_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_11 audit_events_2027_11_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_11
    ADD CONSTRAINT audit_events_2027_11_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: audit_events_2027_12 audit_events_2027_12_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.audit_events_2027_12
    ADD CONSTRAINT audit_events_2027_12_pkey PRIMARY KEY (occurred_at, id);


--
-- Name: tenant_dek_wrappings tenant_dek_wrappings_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tenant_dek_wrappings
    ADD CONSTRAINT tenant_dek_wrappings_pkey PRIMARY KEY (tenant_id, record_kind, dek_version);


--
-- Name: tenants tenants_pkey; Type: CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tenants
    ADD CONSTRAINT tenants_pkey PRIMARY KEY (id);


--
-- Name: audit_events_chain_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_chain_seq_idx ON ONLY public.audit_events USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_06_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_06_chain_kind_chain_id_seq_idx ON public.audit_events_2026_06 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_07_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_07_chain_kind_chain_id_seq_idx ON public.audit_events_2026_07 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_08_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_08_chain_kind_chain_id_seq_idx ON public.audit_events_2026_08 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_09_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_09_chain_kind_chain_id_seq_idx ON public.audit_events_2026_09 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_10_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_10_chain_kind_chain_id_seq_idx ON public.audit_events_2026_10 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_11_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_11_chain_kind_chain_id_seq_idx ON public.audit_events_2026_11 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2026_12_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2026_12_chain_kind_chain_id_seq_idx ON public.audit_events_2026_12 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_01_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_01_chain_kind_chain_id_seq_idx ON public.audit_events_2027_01 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_02_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_02_chain_kind_chain_id_seq_idx ON public.audit_events_2027_02 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_03_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_03_chain_kind_chain_id_seq_idx ON public.audit_events_2027_03 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_04_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_04_chain_kind_chain_id_seq_idx ON public.audit_events_2027_04 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_05_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_05_chain_kind_chain_id_seq_idx ON public.audit_events_2027_05 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_06_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_06_chain_kind_chain_id_seq_idx ON public.audit_events_2027_06 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_07_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_07_chain_kind_chain_id_seq_idx ON public.audit_events_2027_07 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_08_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_08_chain_kind_chain_id_seq_idx ON public.audit_events_2027_08 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_09_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_09_chain_kind_chain_id_seq_idx ON public.audit_events_2027_09 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_10_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_10_chain_kind_chain_id_seq_idx ON public.audit_events_2027_10 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_11_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_11_chain_kind_chain_id_seq_idx ON public.audit_events_2027_11 USING btree (chain_kind, chain_id, seq);


--
-- Name: audit_events_2027_12_chain_kind_chain_id_seq_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX audit_events_2027_12_chain_kind_chain_id_seq_idx ON public.audit_events_2027_12 USING btree (chain_kind, chain_id, seq);


--
-- Name: tenant_dek_wrappings_one_active; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX tenant_dek_wrappings_one_active ON public.tenant_dek_wrappings USING btree (tenant_id, record_kind) WHERE (state = 'active'::text);


--
-- Name: tenants_slug_unique; Type: INDEX; Schema: public; Owner: -
--

CREATE UNIQUE INDEX tenants_slug_unique ON public.tenants USING btree (slug) WHERE (deleted_at IS NULL);


--
-- Name: tenants_updated_at_id_idx; Type: INDEX; Schema: public; Owner: -
--

CREATE INDEX tenants_updated_at_id_idx ON public.tenants USING btree (updated_at, id);


--
-- Name: audit_events_2026_06_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_06_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_06_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_06_pkey;


--
-- Name: audit_events_2026_07_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_07_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_07_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_07_pkey;


--
-- Name: audit_events_2026_08_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_08_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_08_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_08_pkey;


--
-- Name: audit_events_2026_09_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_09_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_09_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_09_pkey;


--
-- Name: audit_events_2026_10_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_10_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_10_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_10_pkey;


--
-- Name: audit_events_2026_11_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_11_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_11_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_11_pkey;


--
-- Name: audit_events_2026_12_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2026_12_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2026_12_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2026_12_pkey;


--
-- Name: audit_events_2027_01_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_01_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_01_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_01_pkey;


--
-- Name: audit_events_2027_02_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_02_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_02_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_02_pkey;


--
-- Name: audit_events_2027_03_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_03_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_03_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_03_pkey;


--
-- Name: audit_events_2027_04_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_04_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_04_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_04_pkey;


--
-- Name: audit_events_2027_05_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_05_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_05_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_05_pkey;


--
-- Name: audit_events_2027_06_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_06_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_06_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_06_pkey;


--
-- Name: audit_events_2027_07_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_07_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_07_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_07_pkey;


--
-- Name: audit_events_2027_08_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_08_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_08_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_08_pkey;


--
-- Name: audit_events_2027_09_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_09_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_09_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_09_pkey;


--
-- Name: audit_events_2027_10_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_10_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_10_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_10_pkey;


--
-- Name: audit_events_2027_11_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_11_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_11_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_11_pkey;


--
-- Name: audit_events_2027_12_chain_kind_chain_id_seq_idx; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_chain_seq_idx ATTACH PARTITION public.audit_events_2027_12_chain_kind_chain_id_seq_idx;


--
-- Name: audit_events_2027_12_pkey; Type: INDEX ATTACH; Schema: public; Owner: -
--

ALTER INDEX public.audit_events_pkey ATTACH PARTITION public.audit_events_2027_12_pkey;


--
-- Name: audit_events audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_06 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_06 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_07 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_07 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_08 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_08 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_09 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_09 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_10 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_10 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_11 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_11 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2026_12 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2026_12 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_01 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_01 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_02 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_02 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_03 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_03 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_04 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_04 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_05 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_05 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_06 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_06 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_07 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_07 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_08 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_08 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_09 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_09 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_10 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_10 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_11 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_11 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events_2027_12 audit_events_no_truncate; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_truncate BEFORE TRUNCATE ON public.audit_events_2027_12 FOR EACH STATEMENT EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: audit_events audit_events_no_update_or_delete; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER audit_events_no_update_or_delete BEFORE DELETE OR UPDATE ON public.audit_events FOR EACH ROW EXECUTE FUNCTION public.audit_events_immutable();


--
-- Name: tenants tenants_bump_updated_at; Type: TRIGGER; Schema: public; Owner: -
--

CREATE TRIGGER tenants_bump_updated_at BEFORE UPDATE ON public.tenants FOR EACH ROW EXECUTE FUNCTION public.tenants_bump_updated_at();


--
-- Name: tenant_dek_wrappings tenant_dek_wrappings_tenant_id_fkey; Type: FK CONSTRAINT; Schema: public; Owner: -
--

ALTER TABLE ONLY public.tenant_dek_wrappings
    ADD CONSTRAINT tenant_dek_wrappings_tenant_id_fkey FOREIGN KEY (tenant_id) REFERENCES public.tenants(id) ON DELETE CASCADE;


--
-- Name: audit_chain_heads; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.audit_chain_heads ENABLE ROW LEVEL SECURITY;

--
-- Name: audit_chain_heads audit_chain_heads_writer; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY audit_chain_heads_writer ON public.audit_chain_heads TO audit_writer USING (true) WITH CHECK (true);


--
-- Name: audit_events; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.audit_events ENABLE ROW LEVEL SECURITY;

--
-- Name: audit_events audit_events_context_read; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY audit_events_context_read ON public.audit_events FOR SELECT TO app_api USING ((((chain_kind = 'tenant'::text) AND (chain_id = (NULLIF(current_setting('app.current_tenant'::text, true), ''::text))::uuid)) OR ((chain_kind = 'user'::text) AND (chain_id = (NULLIF(current_setting('app.current_user'::text, true), ''::text))::uuid))));


--
-- Name: audit_events audit_events_writer_insert; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY audit_events_writer_insert ON public.audit_events FOR INSERT TO audit_writer WITH CHECK (true);


--
-- Name: tenants; Type: ROW SECURITY; Schema: public; Owner: -
--

ALTER TABLE public.tenants ENABLE ROW LEVEL SECURITY;

--
-- Name: tenants tenants_context_read; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY tenants_context_read ON public.tenants FOR SELECT TO app_api USING ((id = (NULLIF(current_setting('app.current_tenant'::text, true), ''::text))::uuid));


--
-- Name: tenants tenants_context_update; Type: POLICY; Schema: public; Owner: -
--

CREATE POLICY tenants_context_update ON public.tenants FOR UPDATE TO app_api USING ((id = (NULLIF(current_setting('app.current_tenant'::text, true), ''::text))::uuid)) WITH CHECK ((id = (NULLIF(current_setting('app.current_tenant'::text, true), ''::text))::uuid));


--
-- PostgreSQL database dump complete
--


