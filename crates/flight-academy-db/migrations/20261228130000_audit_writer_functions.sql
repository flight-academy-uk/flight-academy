-- Audit rows are appended only through two narrow functions (ADR-004 §D,
-- ADR-009 §C).
--
-- audit_lock_tip(chain_kind, chain_id) creates the chain's head row if it
-- is missing, locks it until the transaction ends, and returns the tip and
-- a timestamp read after the lock. The caller builds the row and its hash,
-- then calls audit_append(...), which re-locks the head and inserts the
-- row only if it extends the chain exactly:
--
--   FA001  the chain or actor does not match the transaction's context
--   FA002  seq is not the head's seq + 1
--   FA003  prev_hash is not the head's tip
--   FA004  occurred_at is before the chain's last row, or later than both
--          the clock and that row
--   FA005  payload_hash is missing or not 32 bytes
--   FA006  the row's tenant_id does not fit its chain
--
-- Time. occurred_at is for display and partitioning; seq orders the
-- chain. audit_lock_tip returns the later of the clock and the chain's
-- last occurred_at, so times never go backwards within a chain and a
-- database clock that steps back does not stop audited writes.
--
-- Both functions are SECURITY DEFINER and owned by audit_writer, the only
-- role granted INSERT on audit_events and access to audit_chain_heads
-- (the table owner and roles that bypass row-level security aside). Their
-- callers need EXECUTE on the functions and nothing on either table.
--
-- Context. A request transaction sets app.current_user,
-- app.current_actor_class (member or staff) and, when the subject acts in
-- a tenant, app.current_tenant, all from the authenticated subject. Such a transaction may append only as that
-- user: a member to that tenant's chain or the member's own user chain,
-- staff to their own user chain only (staff actions belong on the
-- platform chain, ADR-010 §E, which the staff plane will write). A
-- transaction with no user context is a system
-- transaction: it may append to tenant and user chains, but only with
-- actor_class 'system' and no actor. The platform chain is reserved for
-- the staff plane and refused here. The settings are transaction-local
-- (set_config(..., true)); an unset or empty setting counts as absent,
-- and a malformed one fails the cast with SQLSTATE 22P02.
--
-- The role audit_writer is created by migrate's administrative step,
-- because app_migrator cannot create roles.

DO $check$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'audit_writer') THEN
        RAISE EXCEPTION 'role audit_writer does not exist; run migrate once through an administrative connection';
    END IF;
END
$check$;

-- What audit_writer may do. audit_chain_heads already has row-level
-- security forced with no policy; this policy admits audit_writer alone.
GRANT SELECT, INSERT, UPDATE ON audit_chain_heads TO audit_writer;
CREATE POLICY audit_chain_heads_writer ON audit_chain_heads
    FOR ALL TO audit_writer USING (true) WITH CHECK (true);

GRANT INSERT ON audit_events TO audit_writer;
ALTER TABLE audit_events FORCE ROW LEVEL SECURITY;
CREATE POLICY audit_events_writer_insert ON audit_events
    FOR INSERT TO audit_writer WITH CHECK (true);

-- Whether the transaction's context permits appending to a chain. Plain
-- SQL, not SECURITY DEFINER: it reads only settings.
CREATE FUNCTION public.audit_context_permits(p_chain_kind text, p_chain_id uuid)
RETURNS boolean
LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp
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

CREATE FUNCTION public.audit_lock_tip(p_chain_kind text, p_chain_id uuid)
RETURNS TABLE (seq bigint, tip_hash bytea, occurred_at timestamptz)
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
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

CREATE FUNCTION public.audit_append(
    p_chain_kind   text,
    p_chain_id     uuid,
    p_seq          bigint,
    p_prev_hash    bytea,
    p_occurred_at  timestamptz,
    p_actor_class  text,
    p_actor_id     uuid,
    p_tenant_id    uuid,
    p_payload      jsonb,
    p_payload_hash bytea
)
RETURNS uuid
LANGUAGE plpgsql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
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

-- Hand the functions to audit_writer. Changing an owner needs the new
-- owner to hold CREATE on the schema; it is granted for this block only.
GRANT CREATE ON SCHEMA public TO audit_writer;
ALTER FUNCTION public.audit_context_permits(text, uuid) OWNER TO audit_writer;
ALTER FUNCTION public.audit_lock_tip(text, uuid) OWNER TO audit_writer;
ALTER FUNCTION public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)
    OWNER TO audit_writer;
REVOKE CREATE ON SCHEMA public FROM audit_writer;

REVOKE ALL ON FUNCTION public.audit_context_permits(text, uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.audit_lock_tip(text, uuid) FROM PUBLIC;
REVOKE ALL ON FUNCTION public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)
    FROM PUBLIC;
