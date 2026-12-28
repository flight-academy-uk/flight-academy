-- No role other than the owner holds UPDATE, DELETE or TRUNCATE on
-- audit_events or any of its partitions. The guard triggers refuse those
-- statements already; this removes the privileges as well, so a later
-- grant has to be made deliberately and shows in review.
--
-- Every grant chain starts at the owner, so revoking each privilege the
-- owner granted, with CASCADE, also removes grants that a grantee made
-- onward with GRANT OPTION. PUBLIC appears as grantee 0.

DO $$
DECLARE
    grant_row record;
BEGIN
    FOR grant_row IN
        SELECT DISTINCT c.oid::regclass AS relation,
                        a.privilege_type,
                        a.grantee
          FROM pg_class c
          LEFT JOIN pg_inherits i ON i.inhrelid = c.oid
         CROSS JOIN LATERAL aclexplode(c.relacl) a
         WHERE (c.oid = 'public.audit_events'::regclass
                OR i.inhparent = 'public.audit_events'::regclass)
           AND a.privilege_type IN ('UPDATE', 'DELETE', 'TRUNCATE')
           AND a.grantee <> c.relowner
           AND a.grantor = c.relowner
    LOOP
        EXECUTE format(
            'REVOKE %s ON %s FROM %s CASCADE',
            grant_row.privilege_type,
            grant_row.relation,
            CASE WHEN grant_row.grantee = 0 THEN 'PUBLIC'
                 ELSE quote_ident(pg_get_userbyid(grant_row.grantee)) END
        );
    END LOOP;
END
$$;
