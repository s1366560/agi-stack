DO $$
DECLARE
    target_schema text := COALESCE(pg_catalog.current_schema(), 'public');
    rec record;
BEGIN
    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'm'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP MATERIALIZED VIEW IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'v'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP VIEW IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'f'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP FOREIGN TABLE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind IN ('r', 'p')
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP TABLE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT c.relname AS obj_name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = target_schema
          AND c.relkind = 'S'
          AND pg_catalog.pg_has_role(current_user, c.relowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass
                AND d.objid = c.oid
                AND d.deptype = 'e'
          )
        ORDER BY c.relname
    LOOP
        EXECUTE format('DROP SEQUENCE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT p.proname AS obj_name,
               p.prokind AS kind,
               pg_catalog.pg_get_function_identity_arguments(p.oid) AS identity_args
        FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = target_schema
          AND p.prokind IN ('f', 'p', 'a', 'w')
          AND pg_catalog.pg_has_role(current_user, p.proowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_proc'::regclass
                AND d.objid = p.oid
                AND d.deptype = 'e'
          )
        ORDER BY p.proname, p.oid
    LOOP
        IF rec.kind = 'p' THEN
            EXECUTE format('DROP PROCEDURE IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        ELSIF rec.kind = 'a' THEN
            EXECUTE format('DROP AGGREGATE IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        ELSE
            EXECUTE format('DROP FUNCTION IF EXISTS %I.%I(%s) CASCADE', target_schema, rec.obj_name, rec.identity_args);
        END IF;
    END LOOP;

    FOR rec IN
        SELECT t.typname AS obj_name
        FROM pg_catalog.pg_type t
        JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
        WHERE n.nspname = target_schema
          AND t.typtype = 'd'
          AND pg_catalog.pg_has_role(current_user, t.typowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_type'::regclass
                AND d.objid = t.oid
                AND d.deptype = 'e'
          )
        ORDER BY t.typname
    LOOP
        EXECUTE format('DROP DOMAIN IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;

    FOR rec IN
        SELECT t.typname AS obj_name
        FROM pg_catalog.pg_type t
        JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
        WHERE n.nspname = target_schema
          AND (
              t.typtype IN ('e', 'r', 'm')
              OR (
                  t.typtype = 'c'
                  AND EXISTS (
                      SELECT 1 FROM pg_catalog.pg_class c
                      WHERE c.oid = t.typrelid AND c.relkind = 'c'
                  )
              )
          )
          AND pg_catalog.pg_has_role(current_user, t.typowner, 'MEMBER')
          AND NOT EXISTS (
              SELECT 1 FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_type'::regclass
                AND d.objid = t.oid
                AND d.deptype = 'e'
          )
        ORDER BY t.typname
    LOOP
        EXECUTE format('DROP TYPE IF EXISTS %I.%I CASCADE', target_schema, rec.obj_name);
    END LOOP;
END $$;
