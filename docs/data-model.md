# HonistEngine V1 data model

Korean version: [data-model.ko.md](data-model.ko.md)

This doc lists what the engine stores and the rules that keep that data correct. It builds on [requirements.md](requirements.md).

## Entities

| Entity | What it holds | Notes |
|---|---|---|
| Game | Name, payout wallet, webhook address, API key, webhook secret | Every other row belongs to exactly one game, and every query is scoped to one game. |
| Item | Game item id, name, price, on/off | Prices are stored in the token's smallest unit. |
| Token | Chain, contract address, decimal count | V1 holds one row, USDC on Base Sepolia. |
| Wallet link | Game, player id, wallet address, when it was proven | One player can link a wallet once and use it for many orders. |
| Order | Kind (purchase or send), player id, receiver, token, exact amount, deadline, engine signature, status, the request id that created it | Purchases add an item and a quantity. Sends add a receiving player id. |
| Order history | Order, old status, new status, the chain record that caused the change, time | Rows are never edited or deleted. |
| Outgoing message | Order, message type, event id, delivery attempts, delivered or not | Written in the same transaction as the status change it reports. |
| Payment record | Chain, block number, block hash, transaction id, position in the block, the decoded payment fields, dropped or not | One row per record seen. Records are never deleted, and the engine marks them dropped when their block is replaced. |
| Block fingerprint | Chain, block number, block hash, parent hash | Covers the blocks from the last finalized one up to the newest. Older rows are deleted. |

## Order states

An order is always in one of four states: waiting, paid, finalized, or expired. Only facts from the chain move it, and deadlines are judged by block time.

| From | To | When |
|---|---|---|
| waiting | paid | The engine sees a valid payment record for the order. |
| waiting | expired | The newest block's time is past the deadline and no payment was seen. |
| paid | waiting | The payment's block is replaced and the deadline hasn't passed. |
| paid | expired | The payment's block is replaced and the deadline has passed. |
| expired | paid | The chain shows a payment made before the deadline. |
| paid | finalized | Ethereum finalizes the block holding the payment. |

Finalized is the end. "Reversed" is a message and a history row, not a state.

## Rules that keep the data correct

- **One write path.** Every status change goes through one function. It updates the status, adds a history row, and adds an outgoing message in one transaction, so the three never disagree and a crash can't swallow a payment.
- **Valid rows only.** The database refuses a purchase without an item and quantity, and a send without a receiving player. The Rust order type has the same two cases.
- **No repeats.** A game's request id creates at most one order. A payment record is stored once per block and position, however often the engine sees it.
- **Exact money.** Amounts are whole numbers in the token's smallest unit, up to 78 digits, matching what the chain stores.
- **Reorg recovery.** When a new block's parent doesn't match the stored fingerprint, the engine walks back to where the chains split. It marks the replaced payment records dropped, moves its reading position back to the split point, and reads forward again.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | Purchases and sends | One order table with a kind | Chain matching, history, and messages exist once, and the database can check every link. |
| 2 | Money storage | Exact 78-digit numbers in the smallest unit | They hold any amount the chain can hold, with no rounding. |
| 3 | Order states | Waiting, paid, finalized, expired, moved only by chain facts | The engine never strands a payment the contract accepted. |
| 4 | Permanent record | Status plus never-edited history, saved with the outgoing message | Fast status reads, a full audit trail, and no lost messages. |
| 5 | Chain data | Payment records plus recent block fingerprints | It catches payments that disappear and payments that appear after a reorg. |
| 6 | Order ids | Time-ordered UUIDs (version 7) | Unguessable, standard, and kept in creation order in the index. |

## Appendix: Implementation Notes (Claude reference only)

- Postgres types: amounts `NUMERIC(78,0)`, mapped to `alloy::primitives::U256` through a newtype with sqlx encode/decode. Test at 0, `U256::MAX`, and `i64::MAX + 1`. Ids are `uuid` (v7, RFC 9562), generated in Rust. Check the generator's counter usage and record the effective random bits. Addresses are `bytea(20)` or checked hex, and hashes are `bytea(32)`.
- `orders`: `kind` enum with CHECK constraints (`purchase` requires `item_id` and `quantity > 0` and `recipient_player_id IS NULL`, `send` the reverse). Add UNIQUE (`game_id`, `request_id`) and an index on (`game_id`, `player_id`, `created_at`).
- `order_events`: FK to `orders`, plus a trigger that rejects UPDATE and DELETE. `outbox` rows are inserted in the same transaction. Delivery mechanics are deferred to the deep dive.
- `payment_logs`: UNIQUE (`chain_id`, `block_hash`, `log_index`), with a `dropped_at` column set once.
- `block_headers`: PK (`chain_id`, `number`) holding `hash` and `parent_hash`. Prune below the finalized number. Resume check on restart: the stored tip hash must match the node's block at that number.
- Order id in bytes32: decide left or right padding once, and share fixed test vectors between the Rust and Foundry tests.
- The status transition function is a pure `fn(State, ChainFact) -> Result<State, IllegalTransition>` with exhaustive tests over the transition table above.
