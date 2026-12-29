-- The engine's schema: docs/data-model.md and its appendix. Runs as honist_owner, which owns
-- every object here. roles.sql has made honist_http and honist_worker already.
--
-- The database itself refuses the rows the data model forbids, so a bug in the engine's code
-- cannot store them. Each check that reads another row is a trigger, and every such trigger runs
-- with the rights of the role whose statement fired it: row-level security binds honist_owner, so
-- a function running as the owner would see no app's rows in a worker transaction. Each check
-- raises check_violation and names its rule in the error's constraint field.
--
-- Every function pins its search_path, with pg_temp last, so no name in its body resolves to an
-- object a run-time role made: a temporary table, or a table in a schema named after the role,
-- which the default search_path ("$user", public) would otherwise find first.

-- Values the chain defines. Postgres has no fixed-length bytea, so a domain checks the length.
CREATE DOMAIN evm_address AS bytea
    CONSTRAINT evm_address_length CHECK (octet_length(VALUE) = 20);
-- An address the engine writes from its own choice or a user's proof, never the zero address.
-- The fields of a checkout contract's log stay evm_address, because the contract can emit zero.
CREATE DOMAIN nonzero_address AS evm_address
    CONSTRAINT nonzero_address_check CHECK (VALUE <> '\x0000000000000000000000000000000000000000'::bytea);
CREATE DOMAIN bytes32 AS bytea
    CONSTRAINT bytes32_length CHECK (octet_length(VALUE) = 32);
-- A numeric with a precision, such as numeric(78,0), rounds 1.5 to 2 before any check sees it,
-- so the two unsigned integers below take plain numeric and refuse a fraction themselves. A value
-- written with digits after the point is refused even when they are zeros, so every stored value
-- prints as the integer it is.
-- An exact amount in the token's base units: above zero and at most 2^256 - 1, the largest uint256.
CREATE DOMAIN token_amount AS numeric
    CONSTRAINT token_amount_whole CHECK (scale(VALUE) = 0)
    CONSTRAINT token_amount_range CHECK (
        VALUE > 0
        AND VALUE <= 115792089237316195423570985008687907853269984665640564039457584007913129639935
    );
-- A uint64, such as a deadline or a block time in unix seconds: 0 to 2^64 - 1.
CREATE DOMAIN uint64 AS numeric
    CONSTRAINT uint64_whole CHECK (scale(VALUE) = 0)
    CONSTRAINT uint64_range CHECK (VALUE >= 0 AND VALUE <= 18446744073709551615);
-- A chain id, block number, log index, or sequence.
CREATE DOMAIN nonnegative_bigint AS bigint
    CONSTRAINT nonnegative_bigint_check CHECK (VALUE >= 0);

CREATE TYPE order_kind AS ENUM ('purchase', 'send');
CREATE TYPE order_status AS ENUM ('waiting', 'unsafe', 'finalized', 'expired');
CREATE TYPE order_history_event AS ENUM (
    'status_change',
    'record_dropped',
    'record_restored',
    'duplicate_payment',
    'payment_held',
    'order_id_used',
    'illegal'
);
CREATE TYPE message_kind AS ENUM (
    'unsafe',
    'finalized',
    'reversed',
    'expired',
    'duplicate_payment',
    'payment_held',
    'wallet_linked'
);

-- The message an order history row calls for, or null when it calls for none.
CREATE FUNCTION order_message_kind(
    event order_history_event,
    old_status order_status,
    new_status order_status
) RETURNS message_kind
LANGUAGE sql IMMUTABLE
SET search_path = pg_catalog, public, pg_temp
RETURN CASE
    WHEN event = 'status_change' AND new_status = 'unsafe' THEN 'unsafe'::message_kind
    WHEN event = 'status_change' AND new_status = 'finalized' THEN 'finalized'::message_kind
    WHEN event = 'status_change' AND new_status = 'expired' THEN 'expired'::message_kind
    WHEN event = 'status_change' AND old_status = 'unsafe' AND new_status = 'waiting' THEN 'reversed'::message_kind
    WHEN event = 'duplicate_payment' THEN 'duplicate_payment'::message_kind
    WHEN event = 'payment_held' THEN 'payment_held'::message_kind
END;

-- Engine-wide tables. They belong to no app.

CREATE TABLE tokens (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chain_id nonnegative_bigint NOT NULL,
    address nonzero_address NOT NULL,
    -- ERC-20 decimals is a uint8.
    decimals smallint NOT NULL CONSTRAINT tokens_decimals_check CHECK (decimals BETWEEN 0 AND 255),
    UNIQUE (chain_id, address)
);

CREATE TABLE checkout_contracts (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chain_id nonnegative_bigint NOT NULL,
    address nonzero_address NOT NULL,
    signer nonzero_address NOT NULL,
    deployed_block nonnegative_bigint NOT NULL,
    -- The expected keccak256 of the runtime code.
    code_hash bytes32 NOT NULL,
    -- Null until the checks pass. Set once.
    verified_at timestamptz,
    -- Null while not retired. Set once.
    retired_at timestamptz,
    UNIQUE (chain_id, address),
    -- At most one contract in use per chain, checked at commit, so a rotation can verify the new
    -- row and retire the old one in either order inside one transaction.
    CONSTRAINT checkout_contracts_one_in_use EXCLUDE USING btree (chain_id WITH =)
        WHERE (verified_at IS NOT NULL AND retired_at IS NULL)
        DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE payment_records (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chain_id nonnegative_bigint NOT NULL,
    checkout_contract_id bigint NOT NULL REFERENCES checkout_contracts (id),
    block_number nonnegative_bigint NOT NULL,
    block_hash bytes32 NOT NULL,
    tx_hash bytes32 NOT NULL,
    log_index nonnegative_bigint NOT NULL,
    -- The decoded OrderPaid fields, which hold whatever the contract emitted. order_id has no
    -- foreign key, because a record whose order id the database does not hold is kept too.
    order_id uuid NOT NULL,
    payer evm_address NOT NULL,
    receiver evm_address NOT NULL,
    token evm_address NOT NULL,
    amount token_amount NOT NULL,
    deadline uint64 NOT NULL,
    -- The EIP-712 digest the engine computes from the fields above under the emitting
    -- contract's domain (honist_checkout::PaymentRecord::terms_digest).
    terms_digest bytes32 NOT NULL,
    -- The matching token Transfer log in the same transaction, null when none was found.
    transfer_log_index nonnegative_bigint,
    dropped_at timestamptz,
    applied_at timestamptz,
    UNIQUE (chain_id, block_hash, log_index),
    -- Each transfer log counts for one payment record only.
    UNIQUE (chain_id, block_hash, transfer_log_index),
    -- What an order's reference to its payment record names, so the order's payer and terms
    -- digest equal the record's.
    UNIQUE (id, payer, terms_digest),
    -- The matching Transfer log follows the OrderPaid log.
    CONSTRAINT payment_records_transfer_after_payment CHECK (transfer_log_index > log_index)
);

-- The records that carry an order's terms, which an order's expiry looks up
-- (orders_expired_no_live_record).
CREATE INDEX payment_records_terms_digest_idx ON payment_records (terms_digest);

-- The highest number per chain is the reading position. Each new row extends the chain by one
-- block (block_fingerprints_check_new), and a delete leaves no hole (block_fingerprints_no_gap).
CREATE TABLE block_fingerprints (
    chain_id nonnegative_bigint NOT NULL,
    number nonnegative_bigint NOT NULL,
    hash bytes32 NOT NULL,
    parent_hash bytes32 NOT NULL,
    -- The block's timestamp in unix seconds. Order creation counts the deadline from it.
    block_time uint64 NOT NULL,
    PRIMARY KEY (chain_id, number)
);

-- App-owned tables. Every row carries its app, and a row points only at rows of the same app,
-- through a composite foreign key that includes app_id, or at engine-wide rows.

CREATE TABLE apps (
    id uuid PRIMARY KEY,
    name text NOT NULL,
    payout_wallet nonzero_address NOT NULL,
    payout_wallet_proven_at timestamptz NOT NULL,
    webhook_url text NOT NULL,
    -- SHA-256 of the API key. The key itself is shown once and never stored.
    api_key_hash bytes32 NOT NULL UNIQUE,
    -- AES-256-GCM ciphertext and its nonce. The key lives outside the database.
    webhook_secret bytea NOT NULL,
    webhook_secret_nonce bytea NOT NULL
);

-- At most one per user per app (docs/adr/0001-one-wallet-link-per-user.md).
CREATE TABLE wallet_links (
    app_id uuid NOT NULL REFERENCES apps (id),
    user_id text NOT NULL,
    address nonzero_address NOT NULL,
    proven_at timestamptz NOT NULL,
    PRIMARY KEY (app_id, user_id)
);

CREATE TABLE link_pages (
    -- SHA-256 of the page token.
    token_hash bytes32 PRIMARY KEY,
    app_id uuid NOT NULL REFERENCES apps (id),
    user_id text NOT NULL,
    -- The message a wallet signs on the page states both times.
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    -- Set once, when the page links a wallet, and only before expires_at.
    used_at timestamptz,
    -- The proofs the page has taken. Each is counted before the engine reads the chain for it,
    -- and the engine takes no proof once the count reaches its limit.
    proof_attempts smallint NOT NULL DEFAULT 0,
    CONSTRAINT link_pages_used_before_expiry CHECK (expires_at > used_at)
);

-- A page that waits for a payout wallet proof (docs/requirements.md item 1, decision 12): the
-- registration of a new app, which holds the new app's row until a wallet proves itself on the
-- page, or a payout wallet change of an existing app. Only honist_worker reads and writes it: no
-- app is known before the page token is checked, and the HTTP role sees one app per transaction.
-- app_id has no foreign key, because a registration's app has no row until the proof.
CREATE TABLE payout_pages (
    -- SHA-256 of the page token. The token itself is shown once and never stored.
    token_hash bytes32 PRIMARY KEY,
    -- The new app's id for a registration, the existing app's id for a change.
    app_id uuid NOT NULL,
    -- The message a wallet signs on the page states both times.
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    -- Set once, when a wallet proves itself on the page, and only before expires_at.
    -- A later payout wallet change of the same app sets it too, on a page that is neither used nor
    -- expired, which closes that page.
    used_at timestamptz,
    -- The proofs the page has taken. Each is counted before the engine reads the chain for it,
    -- and the engine takes no proof once the count reaches its limit.
    proof_attempts smallint NOT NULL DEFAULT 0,
    -- The new app's columns of a registration, all null for a change.
    name text,
    webhook_url text,
    api_key_hash bytes32,
    webhook_secret bytea,
    webhook_secret_nonce bytea,
    CONSTRAINT payout_pages_used_before_expiry CHECK (used_at < expires_at),
    -- A registration holds every column of the new app, and a change none.
    CONSTRAINT payout_pages_registration_whole CHECK (
        (name IS NULL) = (webhook_url IS NULL)
        AND (name IS NULL) = (api_key_hash IS NULL)
        AND (name IS NULL) = (webhook_secret IS NULL)
        AND (name IS NULL) = (webhook_secret_nonce IS NULL)
    )
);

CREATE TABLE orders (
    id uuid PRIMARY KEY,
    app_id uuid NOT NULL REFERENCES apps (id),
    kind order_kind NOT NULL,
    user_id text NOT NULL,
    receiving_user_id text,
    receiver nonzero_address NOT NULL,
    token_id bigint NOT NULL REFERENCES tokens (id),
    amount token_amount NOT NULL,
    -- Unix seconds, exactly the signed uint64.
    deadline uint64 NOT NULL,
    checkout_contract_id bigint NOT NULL REFERENCES checkout_contracts (id),
    terms_digest bytes32 NOT NULL,
    signature bytea NOT NULL,
    status order_status NOT NULL DEFAULT 'waiting',
    request_id text NOT NULL,
    -- A hash of the creating request's payload, to refuse a request id reused with another body.
    request_hash bytes32 NOT NULL,
    -- The highest stored block fingerprint number of the chain when the order was created.
    created_block nonnegative_bigint NOT NULL,
    payment_record_id bigint,
    -- Copied from the payment record, which the HTTP role cannot read.
    payer evm_address,
    -- The number of updates so far. Update n has the order_history row of sequence n, and
    -- messages carry it too.
    sequence nonnegative_bigint NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (app_id, id),
    UNIQUE (app_id, request_id),
    -- The terms digest covers the order id, so two orders never share one. A payment record
    -- matches an order by its digest, so one payment matches one order only.
    CONSTRAINT orders_one_per_terms_digest UNIQUE (terms_digest),
    -- A send names its receiving user, and a purchase names none.
    CONSTRAINT orders_receiving_user_id_check CHECK ((kind = 'send') = (receiving_user_id IS NOT NULL)),
    -- Unsafe and finalized are the statuses with a payment record, and the payer comes with it.
    CONSTRAINT orders_unsafe_has_record CHECK (
        (status IN ('unsafe', 'finalized')) = (payment_record_id IS NOT NULL)
    ),
    CONSTRAINT orders_payer_with_record CHECK ((payer IS NULL) = (payment_record_id IS NULL)),
    -- The record's payer and terms digest are the order's. Checked only when the order has a
    -- record, since the three columns are then all set.
    CONSTRAINT orders_payment_record_fkey FOREIGN KEY (payment_record_id, payer, terms_digest)
        REFERENCES payment_records (id, payer, terms_digest)
);

CREATE INDEX orders_app_id_user_id_created_at_idx ON orders (app_id, user_id, created_at);

CREATE TABLE order_history (
    app_id uuid NOT NULL,
    order_id uuid NOT NULL,
    sequence nonnegative_bigint NOT NULL,
    event order_history_event NOT NULL,
    old_status order_status NOT NULL,
    new_status order_status NOT NULL,
    -- The payment record or the block that caused the row.
    payment_record_id bigint REFERENCES payment_records (id),
    block_number nonnegative_bigint,
    created_at timestamptz NOT NULL DEFAULT now(),
    message_kind message_kind GENERATED ALWAYS AS (order_message_kind(event, old_status, new_status)) STORED,
    PRIMARY KEY (order_id, sequence),
    FOREIGN KEY (app_id, order_id) REFERENCES orders (app_id, id),
    -- What a message's reference to its history row names, so the message's kind is the one the
    -- row calls for.
    UNIQUE (app_id, order_id, sequence, message_kind),
    -- An order starts at sequence 0, and its first update writes history row 1.
    CONSTRAINT order_history_sequence_positive CHECK (sequence >= 1),
    CONSTRAINT order_history_cause_check CHECK (payment_record_id IS NOT NULL OR block_number IS NOT NULL),
    CONSTRAINT order_history_status_change_check CHECK ((event = 'status_change') = (old_status <> new_status))
);

-- Rows are never edited or deleted. A statement trigger refuses the statement even when it
-- matches no row, and TRUNCATE, which skips row triggers, is refused too.
CREATE FUNCTION order_history_refuse_change() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    RAISE EXCEPTION 'order_history rows are never edited or deleted (% refused)', TG_OP
        USING ERRCODE = 'restrict_violation';
END
$$;

CREATE TRIGGER order_history_append_only
    BEFORE UPDATE OR DELETE OR TRUNCATE ON order_history
    FOR EACH STATEMENT EXECUTE FUNCTION order_history_refuse_change();

CREATE TABLE messages (
    event_id uuid PRIMARY KEY,
    app_id uuid NOT NULL REFERENCES apps (id),
    order_id uuid,
    -- The sequence of the order_history row the message reports.
    sequence nonnegative_bigint,
    kind message_kind NOT NULL,
    -- Written once at insert and sent unchanged on every retry.
    body text NOT NULL,
    attempts integer NOT NULL DEFAULT 0 CONSTRAINT messages_attempts_check CHECK (attempts >= 0),
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    delivered_at timestamptz,
    UNIQUE (order_id, sequence),
    -- An order message reports an existing history row of its own app, with the kind that row
    -- calls for.
    CONSTRAINT messages_order_history_fkey FOREIGN KEY (app_id, order_id, sequence, kind)
        REFERENCES order_history (app_id, order_id, sequence, message_kind),
    -- An order message names its order and sequence. A wallet_linked message has neither.
    CONSTRAINT messages_order_check CHECK (
        CASE
            WHEN kind = 'wallet_linked' THEN order_id IS NULL AND sequence IS NULL
            ELSE order_id IS NOT NULL AND sequence IS NOT NULL
        END
    )
);

-- The dispatcher's claim reads the undelivered messages that are due. Delivered rows stay in the
-- table for good, so this index holds the undelivered ones only.
CREATE INDEX messages_due_idx ON messages (next_attempt_at) WHERE delivered_at IS NULL;

-- Checks that read other rows. Each check is one IF whose condition holds only for a refused row,
-- followed by its RAISE, so the mutation script (tests/mutate.py) can remove each check alone.

-- A checkout contract row is inserted unverified and not retired, and verified_at and retired_at
-- are each set once and never cleared or changed.
CREATE FUNCTION checkout_contracts_check_change() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF TG_OP = 'INSERT' AND NEW.verified_at IS NOT NULL THEN
        RAISE EXCEPTION 'checkout contract % is inserted verified', NEW.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'checkout_contracts_inserted_unverified';
    END IF;
    IF TG_OP = 'INSERT' AND NEW.retired_at IS NOT NULL THEN
        RAISE EXCEPTION 'checkout contract % is inserted retired', NEW.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'checkout_contracts_inserted_unretired';
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.verified_at IS NOT NULL AND NEW.verified_at IS DISTINCT FROM OLD.verified_at THEN
        RAISE EXCEPTION 'checkout contract % was verified at %', OLD.id, OLD.verified_at
            USING ERRCODE = 'check_violation', CONSTRAINT = 'checkout_contracts_verified_once';
    END IF;
    IF TG_OP = 'UPDATE' AND OLD.retired_at IS NOT NULL AND NEW.retired_at IS DISTINCT FROM OLD.retired_at THEN
        RAISE EXCEPTION 'checkout contract % was retired at %', OLD.id, OLD.retired_at
            USING ERRCODE = 'check_violation', CONSTRAINT = 'checkout_contracts_retired_once';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER checkout_contracts_check_change
    BEFORE INSERT OR UPDATE ON checkout_contracts
    FOR EACH ROW EXECUTE FUNCTION checkout_contracts_check_change();

-- Inserts and deletes of one chain's fingerprints run one at a time: the insert check and the
-- delete check below each take a transaction-level advisory lock on the chain before they read
-- it, so a second transaction waits until the first ends and then reads the chain as the first
-- left it. The lock takes Postgres's two-key form, whose keys never equal a lock of the one-key
-- form, such as the chain reader's lock on the chain id (docs/data-model.md, "One reader per
-- chain"). The first key is the hash of the name 'block_fingerprints', and the second the hash of
-- the chain id. Two chains whose hashes are equal wait for each other, which costs time and
-- nothing else. Both checks refuse a transaction at REPEATABLE READ or SERIALIZABLE
-- (block_fingerprints_read_committed): such a transaction reads with the one snapshot it took at
-- its first statement, so after the lock wait it would not see what the other transaction
-- stored. At READ COMMITTED each statement of a check reads with a new snapshot.

-- A new fingerprint is the next number after the chain's highest stored one, and its parent hash
-- is that highest row's hash. The first row of a chain may have any number. A BEFORE trigger sees
-- the rows an earlier part of the same INSERT statement wrote.
CREATE FUNCTION block_fingerprints_check_new() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    tip block_fingerprints;
BEGIN
    IF current_setting('transaction_isolation') IN ('repeatable read', 'serializable') THEN
        RAISE EXCEPTION 'block fingerprints change only at read committed, not at %', current_setting('transaction_isolation')
            USING ERRCODE = 'check_violation', CONSTRAINT = 'block_fingerprints_read_committed';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(NEW.chain_id));
    SELECT * INTO tip FROM block_fingerprints
    WHERE chain_id = NEW.chain_id
    ORDER BY number DESC
    LIMIT 1;
    IF FOUND AND NEW.number <> tip.number + 1 THEN
        RAISE EXCEPTION 'block % of chain % does not follow the stored tip %', NEW.number, NEW.chain_id, tip.number
            USING ERRCODE = 'check_violation', CONSTRAINT = 'block_fingerprints_next_number';
    END IF;
    IF FOUND AND NEW.parent_hash <> tip.hash THEN
        RAISE EXCEPTION 'block % of chain % names a parent other than stored block %', NEW.number, NEW.chain_id, tip.number
            USING ERRCODE = 'check_violation', CONSTRAINT = 'block_fingerprints_parent_hash';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER block_fingerprints_check_new
    BEFORE INSERT ON block_fingerprints
    FOR EACH ROW EXECUTE FUNCTION block_fingerprints_check_new();

-- At commit, a deleted fingerprint whose number is not stored again has no stored block of its
-- chain both below it and above it, so the stored chain has no hole. A reorg deletes from the tip
-- down and a prune from the lowest block up, in any statement order inside the transaction, and
-- deleting a whole chain leaves nothing on either side.
CREATE FUNCTION block_fingerprints_check_delete() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF current_setting('transaction_isolation') IN ('repeatable read', 'serializable') THEN
        RAISE EXCEPTION 'block fingerprints change only at read committed, not at %', current_setting('transaction_isolation')
            USING ERRCODE = 'check_violation', CONSTRAINT = 'block_fingerprints_read_committed';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(OLD.chain_id));
    IF NOT EXISTS (SELECT FROM block_fingerprints WHERE chain_id = OLD.chain_id AND number = OLD.number)
        AND EXISTS (SELECT FROM block_fingerprints WHERE chain_id = OLD.chain_id AND number < OLD.number)
        AND EXISTS (SELECT FROM block_fingerprints WHERE chain_id = OLD.chain_id AND number > OLD.number)
    THEN
        RAISE EXCEPTION 'deleting block % of chain % leaves stored blocks on both sides of it', OLD.number, OLD.chain_id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'block_fingerprints_no_gap';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER block_fingerprints_no_gap
    AFTER DELETE ON block_fingerprints
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION block_fingerprints_check_delete();

-- A link page's used_at goes from null to a time once and never changes again.
CREATE FUNCTION link_pages_check_update() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF OLD.used_at IS NOT NULL AND NEW.used_at IS DISTINCT FROM OLD.used_at THEN
        RAISE EXCEPTION 'link page was used at %', OLD.used_at
            USING ERRCODE = 'check_violation', CONSTRAINT = 'link_pages_used_once';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER link_pages_check_update
    BEFORE UPDATE ON link_pages
    FOR EACH ROW EXECUTE FUNCTION link_pages_check_update();

-- A payout page's used_at goes from null to a time once and never changes again.
CREATE FUNCTION payout_pages_check_update() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF OLD.used_at IS NOT NULL AND NEW.used_at IS DISTINCT FROM OLD.used_at THEN
        RAISE EXCEPTION 'payout page was used at %', OLD.used_at
            USING ERRCODE = 'check_violation', CONSTRAINT = 'payout_pages_used_once';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER payout_pages_check_update
    BEFORE UPDATE ON payout_pages
    FOR EACH ROW EXECUTE FUNCTION payout_pages_check_update();

-- The two rows a new order reads that the HTTP role may not lock: the checkout contract row and
-- the app row, each locked FOR SHARE until the order's transaction ends, so a retire or a payout
-- wallet change either commits before the order reads the row, and the order sees it, or waits
-- for the order's transaction to end. FOR SHARE needs an UPDATE privilege the HTTP role does not
-- hold, so these functions run as their owner and name each table with its schema.
-- checkout_contracts has no row-level security. apps has, and it binds the owner too, so the
-- owner sees only the app the transaction set.
CREATE FUNCTION checkout_contract_for_new_order(contract_id bigint) RETURNS checkout_contracts
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
    SELECT * FROM public.checkout_contracts WHERE id = contract_id FOR SHARE;
END;

CREATE FUNCTION payout_wallet_for_new_order(app uuid) RETURNS nonzero_address
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, pg_temp
BEGIN ATOMIC
    SELECT payout_wallet FROM public.apps WHERE id = app FOR SHARE;
END;

-- A new order pays a token through a checkout contract on the token's chain, the contract is in
-- use, and the receiver is the app's current payout wallet for a purchase or the receiving
-- user's current wallet link for a send, and is no checkout contract or token. The contract row,
-- the app row, and the wallet link row are each locked FOR SHARE until the order's transaction
-- ends, so the order is checked against each row as it stands once any transaction that changes
-- the row has ended. An AFTER trigger runs once row-level security and the foreign keys have
-- accepted the row.
CREATE FUNCTION orders_check_new() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    contract checkout_contracts;
    token_chain_id bigint;
    current_receiver bytea;
BEGIN
    contract := checkout_contract_for_new_order(NEW.checkout_contract_id);
    SELECT chain_id INTO token_chain_id FROM tokens WHERE id = NEW.token_id;
    current_receiver := CASE NEW.kind
        WHEN 'purchase' THEN payout_wallet_for_new_order(NEW.app_id)
        WHEN 'send' THEN (
            SELECT address FROM wallet_links
            WHERE app_id = NEW.app_id AND user_id = NEW.receiving_user_id
            FOR SHARE
        )
    END;
    IF token_chain_id <> contract.chain_id THEN
        RAISE EXCEPTION 'order % pays a token of chain % through a checkout contract of chain %',
                NEW.id, token_chain_id, contract.chain_id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_one_chain';
    END IF;
    IF contract.verified_at IS NULL THEN
        RAISE EXCEPTION 'order % names checkout contract %, which is not verified', NEW.id, contract.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_contract_in_use';
    END IF;
    IF contract.retired_at IS NOT NULL THEN
        RAISE EXCEPTION 'order % names checkout contract %, which is retired', NEW.id, contract.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_contract_in_use';
    END IF;
    IF NEW.receiver IS DISTINCT FROM current_receiver THEN
        RAISE EXCEPTION 'order % pays %, not the current % wallet', NEW.id, NEW.receiver, NEW.kind
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_current_receiver';
    END IF;
    IF EXISTS (SELECT FROM checkout_contracts WHERE address = NEW.receiver) THEN
        RAISE EXCEPTION 'order % pays a checkout contract', NEW.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_receiver_is_wallet';
    END IF;
    IF EXISTS (SELECT FROM tokens WHERE address = NEW.receiver) THEN
        RAISE EXCEPTION 'order % pays a token contract', NEW.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_receiver_is_wallet';
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER orders_check_new
    AFTER INSERT ON orders
    FOR EACH ROW EXECUTE FUNCTION orders_check_new();

-- An update raises the sequence by exactly one, moves the status along one step of the grid or
-- keeps it, points the order only at a payment record that names the order and has a matching
-- transfer, and only at a live one when it starts pointing at it, makes an unsafe order finalized
-- only while its payment record is live, and expires a waiting order only while no live payment
-- record carries its terms, with a transfer or without one (a held payment).
CREATE FUNCTION orders_check_update() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    paying payment_records;
BEGIN
    IF NEW.sequence IS DISTINCT FROM OLD.sequence + 1 THEN
        RAISE EXCEPTION 'order % update sets sequence % after %', OLD.id, NEW.sequence, OLD.sequence
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_sequence_step';
    END IF;
    IF NEW.status <> OLD.status AND (OLD.status, NEW.status) NOT IN (
        ('waiting', 'unsafe'),
        ('waiting', 'expired'),
        ('unsafe', 'waiting'),
        ('unsafe', 'finalized'),
        ('expired', 'unsafe')
    ) THEN
        RAISE EXCEPTION 'order % cannot move from % to %', OLD.id, OLD.status, NEW.status
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_status_step';
    END IF;
    -- The record the order points at after the update, locked FOR SHARE until this transaction
    -- ends, so a drop of the record either commits before this read, which then sees it dropped,
    -- or waits for this transaction to end. paying is all null when the order points at no
    -- record, or at one that does not exist, which orders_payment_record_fkey refuses.
    SELECT * INTO paying FROM payment_records WHERE id = NEW.payment_record_id FOR SHARE;
    IF NEW.payment_record_id IS DISTINCT FROM OLD.payment_record_id AND paying.dropped_at IS NOT NULL THEN
        RAISE EXCEPTION 'order % cannot start pointing at dropped payment record %', OLD.id, paying.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_record_live';
    END IF;
    IF FOUND AND paying.transfer_log_index IS NULL THEN
        RAISE EXCEPTION 'order % cannot point at payment record %, which has no transfer', OLD.id, paying.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_record_has_transfer';
    END IF;
    IF paying.order_id <> NEW.id THEN
        RAISE EXCEPTION 'order % cannot point at payment record %, which names order %', OLD.id, paying.id, paying.order_id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_record_names_order';
    END IF;
    IF OLD.status = 'unsafe' AND NEW.status = 'finalized' AND paying.dropped_at IS NOT NULL THEN
        RAISE EXCEPTION 'order % cannot become finalized while payment record % is dropped', OLD.id, paying.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_finalized_record_live';
    END IF;
    IF OLD.status = 'waiting' AND NEW.status = 'expired' AND EXISTS (
        SELECT FROM payment_records WHERE terms_digest = NEW.terms_digest AND dropped_at IS NULL
    ) THEN
        RAISE EXCEPTION 'order % cannot expire while a live payment record carries its terms', OLD.id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_expired_no_live_record';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER orders_check_update
    BEFORE UPDATE ON orders
    FOR EACH ROW EXECUTE FUNCTION orders_check_update();

-- At commit, every update of an order has the history row of its sequence, with the status
-- before and after that update.
CREATE FUNCTION orders_check_history() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM order_history
        WHERE order_id = NEW.id
            AND sequence = NEW.sequence
            AND old_status = OLD.status
            AND new_status = NEW.status
    ) THEN
        RAISE EXCEPTION 'order % update % from % to % has no history row', NEW.id, NEW.sequence, OLD.status, NEW.status
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_update_has_history';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER orders_update_has_history
    AFTER UPDATE ON orders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION orders_check_history();

-- At commit, an order that went back to waiting left a dropped payment record, so one live
-- payment never pays an order twice. A reorg drops the record in an earlier transaction, or in
-- the same one before or after it moves the order back to waiting. The update may come before
-- the drop, so the check runs at commit and reads the record as it stands then. Only an unsafe
-- order points at a record and moves to waiting (orders_unsafe_has_record, orders_status_step), so
-- the record the update left names that case.
CREATE FUNCTION orders_check_reversal() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF NEW.status = 'waiting' AND EXISTS (
        SELECT FROM payment_records WHERE id = OLD.payment_record_id AND dropped_at IS NULL
    ) THEN
        RAISE EXCEPTION 'order % went back to waiting from payment record %, which is live', NEW.id, OLD.payment_record_id
            USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_reversed_record_dropped';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER orders_reversed_record_dropped
    AFTER UPDATE ON orders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION orders_check_reversal();

-- A history row carries its order's current sequence and status. An AFTER trigger runs once the
-- foreign key to the order has accepted the row.
CREATE FUNCTION order_history_check_new() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    current_order orders;
BEGIN
    SELECT * INTO current_order FROM orders WHERE id = NEW.order_id;
    IF NEW.sequence <> current_order.sequence THEN
        RAISE EXCEPTION 'history row % of order % does not carry its sequence %', NEW.sequence, NEW.order_id, current_order.sequence
            USING ERRCODE = 'check_violation', CONSTRAINT = 'order_history_current_sequence';
    END IF;
    IF NEW.new_status <> current_order.status THEN
        RAISE EXCEPTION 'history row % of order % does not carry its status %', NEW.sequence, NEW.order_id, current_order.status
            USING ERRCODE = 'check_violation', CONSTRAINT = 'order_history_current_status';
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER order_history_check_new
    AFTER INSERT ON order_history
    FOR EACH ROW EXECUTE FUNCTION order_history_check_new();

-- At commit, every history row that calls for a message has it. messages_order_history_fkey
-- makes its kind the one the row calls for.
CREATE FUNCTION order_history_check_message() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF NEW.message_kind IS NOT NULL AND NOT EXISTS (
        SELECT FROM messages WHERE order_id = NEW.order_id AND sequence = NEW.sequence
    ) THEN
        RAISE EXCEPTION 'history row % of order % has no % message', NEW.sequence, NEW.order_id, NEW.message_kind
            USING ERRCODE = 'check_violation', CONSTRAINT = 'order_history_has_message';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER order_history_has_message
    AFTER INSERT ON order_history
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION order_history_check_message();

-- At commit, no unsafe order points at a dropped payment record: a reorg that drops an unsafe
-- order's record moves the order back to waiting, or to a live replacement record, in the same
-- transaction. The check reads the record and the orders as they stand at commit, so the drop
-- and the order update may come in either order, and a record dropped and restored in one
-- transaction passes. A finalized order whose record is dropped is the grid's illegal case, which
-- the engine records and commits, so only unsafe is checked. An order starts pointing only at a
-- live record (orders_record_live), so an update of the record is the one way an unsafe order comes
-- to point at a dropped one. An order update that points at the record locks it FOR SHARE, so the
-- drop waits for that transaction to end, and a transaction at REPEATABLE READ or SERIALIZABLE
-- that drops a record is refused (payment_records_drop_read_committed): its one snapshot would
-- not show the unsafe order the other transaction committed while the drop waited.
CREATE FUNCTION payment_records_check_unsafe_order() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp
AS $$
BEGIN
    IF EXISTS (SELECT FROM payment_records WHERE id = NEW.id AND dropped_at IS NOT NULL) THEN
        IF current_setting('transaction_isolation') IN ('repeatable read', 'serializable') THEN
            RAISE EXCEPTION 'payment record % is dropped only at read committed, not at %', NEW.id, current_setting('transaction_isolation')
                USING ERRCODE = 'check_violation', CONSTRAINT = 'payment_records_drop_read_committed';
        END IF;
        IF EXISTS (SELECT FROM orders WHERE payment_record_id = NEW.id AND status = 'unsafe') THEN
            RAISE EXCEPTION 'an unsafe order points at dropped payment record %', NEW.id
                USING ERRCODE = 'check_violation', CONSTRAINT = 'orders_unsafe_record_live';
        END IF;
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER orders_unsafe_record_live
    AFTER UPDATE ON payment_records
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION payment_records_check_unsafe_order();

-- Row-level security (docs/adr/0002-row-level-security-on-http-path-only.md). Each policy shows
-- a row only when its app equals the app the transaction set with SET LOCAL. FORCE makes the
-- policies bind the owner too. honist_worker bypasses them.

ALTER TABLE apps ENABLE ROW LEVEL SECURITY;
ALTER TABLE apps FORCE ROW LEVEL SECURITY;
CREATE POLICY apps_app_isolation ON apps
    USING (id = current_setting('app.app_id', true)::uuid);

ALTER TABLE wallet_links ENABLE ROW LEVEL SECURITY;
ALTER TABLE wallet_links FORCE ROW LEVEL SECURITY;
CREATE POLICY wallet_links_app_isolation ON wallet_links
    USING (app_id = current_setting('app.app_id', true)::uuid);

ALTER TABLE link_pages ENABLE ROW LEVEL SECURITY;
ALTER TABLE link_pages FORCE ROW LEVEL SECURITY;
CREATE POLICY link_pages_app_isolation ON link_pages
    USING (app_id = current_setting('app.app_id', true)::uuid);

ALTER TABLE orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE orders FORCE ROW LEVEL SECURITY;
CREATE POLICY orders_app_isolation ON orders
    USING (app_id = current_setting('app.app_id', true)::uuid);

ALTER TABLE order_history ENABLE ROW LEVEL SECURITY;
ALTER TABLE order_history FORCE ROW LEVEL SECURITY;
CREATE POLICY order_history_app_isolation ON order_history
    USING (app_id = current_setting('app.app_id', true)::uuid);

ALTER TABLE messages ENABLE ROW LEVEL SECURITY;
ALTER TABLE messages FORCE ROW LEVEL SECURITY;
CREATE POLICY messages_app_isolation ON messages
    USING (app_id = current_setting('app.app_id', true)::uuid);

-- Grants. Each role gets what its path does and nothing more. A column list limits a statement
-- to the columns that path writes or reads.

-- The database. A run-time role connects and creates nothing: no schema, which only the owner may
-- create, and no temporary table or function, which Postgres lets every role create unless the
-- database revokes it from PUBLIC.
DO $$ BEGIN EXECUTE format('REVOKE TEMPORARY ON DATABASE %I FROM PUBLIC', current_database()); END $$;

-- Functions. Postgres lets every role execute a new function, so each is revoked and granted to
-- the role that calls it. A trigger function needs no EXECUTE to fire. The worker computes
-- order_history.message_kind on insert, and order creation reads the two rows it locks through
-- the functions that run as their owner.
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA public FROM PUBLIC;
GRANT EXECUTE ON FUNCTION order_message_kind(order_history_event, order_status, order_status) TO honist_worker;
GRANT EXECUTE ON FUNCTION checkout_contract_for_new_order(bigint), payout_wallet_for_new_order(uuid)
    TO honist_http;

-- The HTTP path: order creation and lookup, wallet linking through link pages, and the
-- checkout page's reads. It never reads payment records, which hold every app's payers, or
-- messages. It reads only a block fingerprint's chain, number, and time, which order creation
-- needs for the newest block. It inserts a new order's columns only, so the order starts waiting
-- at sequence 0 with no payment record and no payer, and only wallet_linked messages, because an
-- order message needs the order and sequence columns.
GRANT SELECT ON tokens, checkout_contracts, wallet_links, link_pages, orders, order_history TO honist_http;
GRANT SELECT (id, name, payout_wallet, payout_wallet_proven_at, webhook_url, api_key_hash) ON apps
    TO honist_http;
GRANT SELECT (chain_id, number, block_time) ON block_fingerprints TO honist_http;
GRANT INSERT ON wallet_links TO honist_http;
GRANT INSERT (token_hash, app_id, user_id, created_at, expires_at) ON link_pages TO honist_http;
GRANT INSERT (id, app_id, kind, user_id, receiving_user_id, receiver, token_id, amount, deadline,
    checkout_contract_id, terms_digest, signature, request_id, request_hash, created_block) ON orders
    TO honist_http;
GRANT INSERT (event_id, app_id, kind, body) ON messages TO honist_http;
GRANT UPDATE (address, proven_at) ON wallet_links TO honist_http;
GRANT UPDATE (used_at, proof_attempts) ON link_pages TO honist_http;

-- Chain reading, message delivery, operator commands, and payout wallet proofs. Wallet links and
-- link pages belong to the HTTP path alone, and payout pages to the worker alone. An identity
-- column takes the next value of its sequence, so the worker inserts every other column of its
-- table and never an id of its own (OVERRIDING SYSTEM VALUE). A payout page is inserted unused.
GRANT SELECT ON apps, tokens, checkout_contracts, payment_records, block_fingerprints, orders,
    order_history, messages, payout_pages
    TO honist_worker;
GRANT INSERT (token_hash, app_id, created_at, expires_at, name, webhook_url, api_key_hash,
    webhook_secret, webhook_secret_nonce) ON payout_pages
    TO honist_worker;
GRANT UPDATE (used_at, proof_attempts) ON payout_pages TO honist_worker;
GRANT INSERT ON apps, block_fingerprints, order_history, messages TO honist_worker;
GRANT INSERT (chain_id, address, decimals) ON tokens TO honist_worker;
GRANT INSERT (chain_id, address, signer, deployed_block, code_hash, verified_at, retired_at)
    ON checkout_contracts TO honist_worker;
GRANT INSERT (chain_id, checkout_contract_id, block_number, block_hash, tx_hash, log_index, order_id,
    payer, receiver, token, amount, deadline, terms_digest, transfer_log_index, dropped_at, applied_at)
    ON payment_records TO honist_worker;
GRANT UPDATE ON apps TO honist_worker;
GRANT UPDATE (verified_at, retired_at) ON checkout_contracts TO honist_worker;
GRANT UPDATE (dropped_at, applied_at) ON payment_records TO honist_worker;
GRANT UPDATE (status, sequence, payment_record_id, payer) ON orders TO honist_worker;
GRANT UPDATE (attempts, next_attempt_at, delivered_at) ON messages TO honist_worker;
GRANT DELETE ON block_fingerprints TO honist_worker;
