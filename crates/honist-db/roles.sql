-- The engine's three database roles (docs/adr/0002-row-level-security-on-http-path-only.md).
--
-- Roles belong to the whole Postgres server, while migrations run once per database, so the
-- migrations only grant to these roles and never create them. An admin runs this file once per
-- server before the first migration, as a superuser, or as a role with CREATEROLE and BYPASSRLS
-- (a role can hand out BYPASSRLS only when it holds it). Running it again changes nothing. Then:
--
--   CREATE DATABASE honist OWNER honist_owner;
--   ALTER ROLE honist_owner PASSWORD '...';  -- and the same for honist_http and honist_worker
--
-- honist_owner  owns the database and runs the migrations. Row-level security binds it too.
-- honist_http   serves every HTTP request. Row-level security shows it one app per transaction.
-- honist_worker reads the chain and delivers messages, which work across apps.
--
-- Two sessions that create the same role at once: the later one waits for the earlier one and
-- then fails on the role catalog's unique index (unique_violation), not with duplicate_object, so
-- a check for an existing role before CREATE ROLE is not enough when tests run in parallel.

DO $$
BEGIN
    CREATE ROLE honist_owner LOGIN;
EXCEPTION
    WHEN duplicate_object OR unique_violation THEN NULL;
END
$$;

DO $$
BEGIN
    CREATE ROLE honist_http LOGIN;
EXCEPTION
    WHEN duplicate_object OR unique_violation THEN NULL;
END
$$;

DO $$
BEGIN
    CREATE ROLE honist_worker LOGIN BYPASSRLS;
EXCEPTION
    WHEN duplicate_object OR unique_violation THEN NULL;
END
$$;
