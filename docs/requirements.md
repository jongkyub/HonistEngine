# HonistEngine V1 requirements

Korean version: [requirements.ko.md](requirements.ko.md)

HonistEngine is an open-source payment engine that lets game developers sell in-game items to players for USDC on Base. The player pays from their own wallet, the money goes straight to the developer, and the engine checks the payment on the chain and tells the game server. The engine handles payments only. Inventory and gameplay stay in the game.

V1 runs on the Base Sepolia testnet with USDC. Everything is keyed by chain and token, so other EVM chains and ERC-20 tokens can follow.

## Who is involved

| Actor | Role |
|---|---|
| Operator | Runs one engine deployment and registers the games on it. |
| Developer | Owns a game. Holds the game's API key, webhook secret, and payout wallet. |
| Game server | Creates orders, receives the engine's messages, and grants items. |
| Player | Pays from their own wallet. Can also send USDC to other players. |

## Functional requirements

### Buying one item

This is a summary of how the 11 items below fit together. The numbers in brackets point to the items.

1. The game server asks the engine to create an order. (4)
2. The engine signs the order terms and returns them with a checkout page link. (4)
3. The player pays from their own wallet on the checkout page. (6)
4. The checkout contract checks the order terms, then moves USDC from the player's wallet straight to the developer's payout wallet. (5)
5. The engine reads the chain and checks the payment. (9)
6. The engine sends the game server a message, and the game grants the item. (10)

### Items

1. **Games.** The operator registers games on the engine.
   - A game is registered with a name, a payout wallet, and a webhook URL.
   - The engine issues each game an API key and a webhook secret.
   - One deployment serves many games, and each game sees only its own data.

2. **Items.** A developer lists the items for sale.
   - Each item has a game item id (the id the game already uses, such as `sword_01`), a name, a price in USDC, and an on/off switch.
   - An order keeps the price it was created with, so later price changes never touch an open order.
   - A bundle such as "Starter Pack" is an ordinary item, and the game decides what it grants.

3. **Accepted tokens.** The engine keeps a list of the tokens it accepts.
   - A token is identified by chain and contract address.
   - V1 accepts only USDC on Base Sepolia.

4. **Orders.** Only the game server creates orders.
   - The game server sends its API key and a unique request id. Retrying a request with the same id returns the same order. Reusing an id for a different request is refused.
   - An order holds one item and a quantity for one player id.
   - The engine replies with the order, the exact amount, the receiver, a deadline, a checkout page link, and the engine's signature over those terms.
   - The deadline is a deployment setting, 15 minutes after the order is created by default.

5. **Checkout contract.** The player pays through a small contract.
   - Before moving any money, the contract checks the engine's signature, the exact amount, the receiver, the token, the deadline, and that the order is not already paid.
   - It then moves USDC from the player straight to the developer in the same transaction and records the order id on the chain.
   - The contract never holds money and has no admin key or upgrade switch.
   - Each deployment uses its own copy of the contract.

6. **Checkout page.** The checkout page shows the price and the estimated network fee, then asks the player's wallet to pay. It uses the first of these methods that works.
   1. **Batch transaction.** The token approval and the payment are bundled, so the player confirms once in their wallet.
   2. **Permit.** For wallets that can't batch. The player signs a permit (a one-time approval signature for this payment) and pays in one transaction.
   3. **Exact-amount approval.** For tokens without permit. The player approves exactly the payment amount, then pays.

   The player pays the gas in V1.

7. **Wallet linking.** A player can link one wallet to their player id in each game.
   - The game server asks the engine for a link page, and the player opens it.
   - On that page the player signs a one-time link challenge, which proves they own the wallet. Smart-contract wallets work too.
   - Linking a new wallet replaces the old one.

8. **Player-to-player sends.** The game server can ask for "player A sends player B some USDC."
   - The send goes through the same contract as a purchase, with player B's linked wallet as the receiver.
   - If player B has no linked wallet, the request is refused.
   - The receiver is fixed when the order is signed. Player B linking a new wallet later doesn't change it.
   - A player can't send to themselves.
   - Trading an item for USDC between players is not part of V1.

9. **Payment checking.** The engine reads the chain through its own node connection and matches contract records to orders.
   - It re-checks blocks it has already seen, so that a wrong or lagging node answer can't confirm a payment.

10. **Messages to the game.** The engine sends the game server a message whenever an order's status changes.

    There are four messages.

    | Message | When it is sent | Recommendation |
    |---|---|---|
    | `paid` | The payment lands in a Base block | Grant normal items here |
    | `finalized` | Ethereum finalizes the payment, so it can no longer be reversed | Grant expensive items here |
    | `reversed` | A paid payment disappears from the chain before it is finalized | |
    | `expired` | The deadline passes with no payment, measured in block time | |

    The order can flip.
    - A `paid` message can still follow `expired` or `reversed` when the chain shows a valid on-time payment. For example, a reorg (the chain replacing its recent blocks) drops the block holding the payment, so `reversed` goes out, and then the same payment lands in a new block before the deadline.
    - `paid` always wins.

    Delivery rules:
    - Each message is signed with the game's webhook secret and carries a unique event id.
    - The engine retries on a backoff schedule over about three days, then once a day, until the game server accepts. So a game may see a message more than once.
    - The game must ignore repeats by event id.
    - Messages can arrive out of order. Each one carries the order's current status and a per-order sequence number, so the game keeps the highest number it has seen.

11. **History.** The engine records every payment it saw on the chain and every change to every order.
    - The record is permanent and append-only.
    - The game can look up an order and list a player's orders.

## Non-functional requirements

- **Non-custodial.** The engine never holds player or developer money or wallet keys. The only secret it holds that can affect money is the order-signing key.
- **No duplicate effects.** Retried order requests return the same order. The contract accepts each order once. Repeated messages share an event id.
- **Chain failures.** Reversals produce a "reversed" message. A chain halt can never cause a late payment, because the contract refuses payments after the deadline.
- **Auditability.** Every status change is recorded and never edited.
- **Game isolation.** Each game sees only its own data. On every HTTP request the database enforces this itself, not only the engine's queries.
- **Extensibility.** Chain and token are explicit everywhere, so adding a chain or token is configuration plus a contract deployment.
- **Separation.** Chain reading and contract code never depend on game-specific logic.
- **Tests.** Contract tests with Foundry, including fuzz tests. Integration tests against a local chain that can force reorgs. Tests that prove one game can never read another game's data.

## Out of scope for V1

- Player-to-player marketplace, item trading, and auctions.
- Custom game coin, our own chain, MEV protection, and ZK proofs.
- Random loot and probability systems.
- Custodial balances and wallets.
- Game inventory.
- Carts with several different items in one order.
- Paying gas for players. This is the first planned upgrade after V1.
- Public sign-up, billing, and platform fees.
- Refunds, since the engine never holds money.
- Payments sent straight to a developer's wallet outside the contract.
- Games with no server at all.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | What "players send USDC to each other" means | Engine-assisted sends, wallet to wallet | Reuses the purchase flow and never holds money. |
| 2 | How a payment is tied to its order | A small checkout contract that records the order id | Exact matching on the chain, still non-custodial. |
| 3 | How the player gives permission, and who pays gas | One-confirmation batching, then permit, then exact approval. Player pays gas. | It needs the fewest clicks and leaves no permission behind. |
| 4 | When a payment counts as done | "paid", "finalized", "reversed", and "expired" messages | Normal items arrive in about two seconds, and expensive ones can wait for a stronger guarantee. |
| 5 | Who creates orders | Only the game server | Only a server can keep a secret, and the game keeps its own rules. |
| 6 | Wrong, late, and duplicate payments | The contract refuses them using an engine-signed order | Bad payments never move money, so there's nothing to refund. |
| 7 | Who runs the engine | Built for many games, self-hosted | It gets the data model right from day one and leaves running a public service for later. |
| 8 | Items per order | One item and a quantity, with bundles as items | Simple orders, and bundles cover buying several things at once. |
| 9 | Wallets per player | One linked wallet per game, replaced on relink ([ADR 0001](adr/0001-one-wallet-link-per-player.md)) | Every send has exactly one receiver. |
| 10 | Message order | Not guaranteed. Each message carries the order's status and a sequence number. | Same as Stripe and Standard Webhooks, and a failing message never holds back later ones. |

## Appendix: Implementation Notes (Claude reference only)

- Signed order: EIP-712 typed data over order id (`bytes16`, the raw UUID bytes, see [ADR 0003](adr/0003-bytes16-onchain-order-id.md)), token, amount (base units, USDC 6 decimals), receiver, and deadline. Chain id and contract address sit in the standard EIP-712 domain (`name`, `version`, `chainId`, `verifyingContract`). Same struct for purchases and player sends. Precedent: the Coinbase Commerce onchain payment protocol, where the operator signs each transfer intent and `Transfers.sol` verifies it.
- Deadline: `ORDER_TTL`, default 15 minutes. The contract accepts `block.timestamp <= deadline`. The engine expires an order when the newest block's time is `> deadline`.
- Order creation: the request id travels in the IETF `Idempotency-Key` header (draft-ietf-httpapi-idempotency-key-header). Reply 400 when it is missing, 422 when it is reused with a different payload, and 409 while the first request is still in flight.
- API keys: prefixed (`hk_`) high-entropy tokens, shown once. Store only the SHA-256 hash.
- Contract: `pay` pulls only from `msg.sender`. Keep a paid-order mapping. The signer address is immutable, so key rotation means redeploying. A permit path must tolerate permit front-running (try `permit`, then check the allowance) and never pull from an arbitrary owner.
- Checkout: EIP-5792 `wallet_getCapabilities` and `wallet_sendCalls` with atomic batching of exact `approve` plus `pay`. Fallback EIP-2612 permit plus pay. Last resort exact approve, then pay. Do not use Base Pay directly, because its `pay()` takes only an amount and a recipient.
- Wallet linking: EIP-4361 (Sign-In with Ethereum) with a one-time nonce, on an engine-hosted page, because the SIWE `domain` must match the origin that asks for the signature. Verify EOAs, EIP-1271, and ERC-6492 (counterfactual smart wallets such as Coinbase Smart Wallet). If alloy has no ERC-6492 helper, call the deployless UniversalSigValidator with `eth_call`.
- Finality: OP Stack safety levels. "paid" at `latest` (unsafe head, about 2s). "finalized" at the `finalized` tag (L1 finality, about 13 minutes after batch inclusion; measure the end-to-end time on Base Sepolia). Track `safe` internally. Store the block hash per observed event and re-verify on every poll, because load-balanced RPC providers can disagree.
- Webhooks: the Standard Webhooks spec. Headers `webhook-id` (the event id), `webhook-timestamp`, and `webhook-signature: v1,<base64>`, with HMAC-SHA256 over `{id}.{timestamp}.{body}`. Secret `whsec_` plus 24 to 64 random bytes. Only 2xx counts as accepted, with a 15-second timeout. Retry immediately, then after 5s, 5m, 30m, 2h, 5h, 10h, 14h, 20h, and 24h, then every 24h with jitter, never giving up. The payload is an order snapshot plus a per-order `sequence`.
- Names: see [GLOSSARY.md](../GLOSSARY.md). "item" and "game item id" (never "sku"), "player id" (never "player_ref").
