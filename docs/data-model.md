# HonistEngine V1 data model

Korean version: [data-model.ko.md](data-model.ko.md)

This doc lists what the engine stores and the rules that keep that data correct. It builds on [requirements.md](requirements.md).

## Entities

| Entity | What it holds | Notes |
|---|---|---|
| Game | Name, payout wallet, webhook address, API key, webhook secret | Every other row belongs to exactly one game, and every query is scoped to one game. |
| Item | Game item id, name, price, on/off | Prices are stored in the token's smallest unit. |
| Token | Chain, contract address, decimal count | V1 holds one row, USDC on Base Sepolia. |
| Wallet link | Game, player id, wallet address, when it was proven | A player has at most one per game. Linking a new wallet replaces it. |
| Order | Kind (purchase or send), player id, receiver, token, exact amount, deadline, engine signature, status, the request id that created it | Purchases add an item and a quantity. Sends add a receiving player id. |
| Order history | Order, old status, new status, the chain record that caused the change, time | Rows are never edited or deleted. |
| Message | Order, message type, event id, sequence number within the order, delivery attempts, delivered or not | Written in the same transaction as the status change it reports. |
| Payment record | Chain, block number, block hash, transaction id, position in the block, the decoded payment fields, dropped or not | One row per record seen. Records are never deleted, and the engine marks them dropped when their block is replaced. |
| Block fingerprint | Chain, block number, block hash, parent hash | Covers the blocks from the last finalized one up to the newest. Older rows are deleted. |

## Order status

An order always has one of four statuses: waiting, paid, finalized, or expired. Only facts from the chain move it, and deadlines are judged by block time.

| From | To | When |
|---|---|---|
| waiting | paid | The engine sees a valid payment record for the order. |
| waiting | expired | The newest block's time is past the deadline and no payment was seen. |
| paid | waiting | The payment's block is replaced and the deadline hasn't passed. |
| paid | expired | The payment's block is replaced and the deadline has passed. |
| expired | paid | The chain shows a payment made before the deadline. |
| paid | finalized | Ethereum finalizes the block holding the payment. |

Finalized is the end. "Reversed" is a message and a history row, not a status.

## Rules that keep the data correct

- **One write path.** Every status change goes through one function. It updates the status, adds a history row, and adds a message in one transaction, so the three never disagree and a crash can't swallow a payment.
- **Valid rows only.** The database refuses a purchase without an item and quantity, and a send without a receiving player. The Rust order type has the same two cases.
- **No repeats.** A game's request id creates at most one order. A payment record is stored once per block and position, however often the engine sees it.
- **Exact money.** Amounts are whole numbers in the token's smallest unit, up to 78 digits, matching what the chain stores.
- **Reorg recovery.** When a new block's parent doesn't match the stored fingerprint, the engine walks back to where the chains split. It marks the replaced payment records dropped, moves its reading position back to the split point, and reads forward again.
- **Game isolation.** Every row carries its game, and a row can only point at rows of the same game. On every HTTP request the database itself hides other games' rows. Only chain reading and message delivery, which work across games, see every game.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | Purchases and sends | One order table with a kind | Chain matching, history, and messages exist once, and the database can check every link. |
| 2 | Money storage | Exact 78-digit numbers in the smallest unit | They hold any amount the chain can hold, with no rounding. |
| 3 | Order status | Waiting, paid, finalized, expired, moved only by chain facts | The engine never strands a payment the contract accepted. |
| 4 | Permanent record | Status plus never-edited history, saved with the message | Fast status reads, a full audit trail, and no lost messages. |
| 5 | Chain data | Payment records plus recent block fingerprints | It catches payments that disappear and payments that appear after a reorg. |
| 6 | Order ids | Time-ordered UUIDs (version 7) | Unguessable, standard, and kept in creation order in the index. |
| 7 | Game isolation | Same-game references, game-scoped queries, and row-level security on the HTTP path ([ADR 0002](adr/0002-row-level-security-on-http-path-only.md)) | A forgotten filter in a request handler can't leak another game's data, and background chain work still sees every game. |
| 8 | Wallet links | At most one per player per game ([ADR 0001](adr/0001-one-wallet-link-per-player.md)) | Every send has exactly one receiver. |

## Appendix: Implementation Notes (Claude reference only)

- Postgres types: amounts `NUMERIC(78,0)`, mapped to `alloy::primitives::U256` through a newtype with sqlx encode/decode. Test at 0, `U256::MAX`, and `i64::MAX + 1`. Ids are `uuid` (v7, RFC 9562), generated in Rust. Check the generator's counter usage and record the effective random bits. Addresses are `bytea(20)` or checked hex, and hashes are `bytea(32)`.
- Table and type names follow [GLOSSARY.md](../GLOSSARY.md).
- Game isolation ([ADR 0002](adr/0002-row-level-security-on-http-path-only.md)): every game-owned table has `game_id`. Parents carry UNIQUE (`game_id`, `id`), and children reference them with composite FKs. Three roles: the owner runs migrations. `honist_http` is a non-owner role on tables with `FORCE ROW LEVEL SECURITY` and the policy `game_id = current_setting('app.game_id', true)::uuid`, set with `SET LOCAL` inside each transaction so pooled connections never carry it over. `honist_worker` has `BYPASSRLS` for the indexer and dispatcher. Checkout and wallet-link page URLs include the game id, so they also run as `honist_http`.
- `orders`: `kind` enum with CHECK constraints (`purchase` requires `item_id` and `quantity > 0` and `recipient_player_id IS NULL`, `send` the reverse). Add UNIQUE (`game_id`, `request_id`), a hash of the creating request's payload for the 422 check, and an index on (`game_id`, `player_id`, `created_at`).
- `order_history`: FK to `orders`, plus a trigger that rejects UPDATE and DELETE.
- `messages`: inserted in the same transaction as the `order_history` row. Columns include `event_id`, per-order `sequence`, `attempts`, `next_attempt_at`, and `delivered_at`. The dispatcher polls due rows with `FOR UPDATE SKIP LOCKED`.
- `payment_records`: UNIQUE (`chain_id`, `block_hash`, `log_index`), with a `dropped_at` column set once. Fetch logs per block with `eth_getLogs` by `blockHash` (EIP-234), so the logs always belong to the fingerprinted block.
- `block_fingerprints`: PK (`chain_id`, `number`) holding `hash` and `parent_hash`. Prune below the finalized number. Resume check on restart: the stored tip hash must match the node's block at that number.
- `wallet_links`: UNIQUE (`game_id`, `player_id`). Relinking upserts the address and `proven_at`.
- Order id on chain: `bytes16`, the UUID's 16 bytes ([ADR 0003](adr/0003-bytes16-onchain-order-id.md)). Share fixed EIP-712 digest test vectors between the Rust and Foundry tests.
- The status transition function is a pure `fn(OrderStatus, ChainFact) -> Result<OrderStatus, IllegalTransition>` with exhaustive tests over the transition table above.
