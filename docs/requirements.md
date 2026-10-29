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

1. **Games.** The operator registers a game with a name, a payout wallet, and a webhook URL. The engine issues the game an API key and a webhook secret. One deployment serves many games, and each game sees only its own data.
2. **Items.** A developer lists items, each with a game item id (the id the game already uses, such as `sword_01`), a name, a price in USDC, and an on/off switch. An order keeps the price it was created with, so later price changes never touch an open order. A bundle such as "Starter Pack" is an ordinary item, and the game decides what it grants.
3. **Accepted tokens.** The engine keeps a list of accepted tokens by chain and contract address. V1 accepts only USDC on Base Sepolia.
4. **Orders.** Only the game server creates orders, using its API key and a unique request id. Retrying a request with the same id returns the same order. An order holds one item and a quantity for one player id. The engine replies with the order, the exact amount, the receiver, a deadline, a checkout page link, and the engine's signature over those terms.
5. **Checkout contract.** The player pays through a small contract. Before moving any money, the contract checks the engine's signature, the exact amount, the receiver, the token, the deadline, and that the order is not already paid. It then moves USDC from the player straight to the developer in the same transaction and records the order id on the chain. The contract never holds money and has no admin key or upgrade switch. Each deployment uses its own copy of the contract.
6. **Checkout page.** The checkout page shows the price and the estimated network fee, then asks the player's wallet to approve and pay in one confirmation. Wallets that can't do that sign a one-time permission and pay in one transaction. Tokens without that permission feature fall back to a separate exact-amount approval. The player pays the gas in V1.
7. **Wallet linking.** A player links a wallet to their player id by signing a one-time message, which proves they own it.
8. **Player-to-player sends.** The game server can ask for "player A sends player B some USDC." The send goes through the same contract, with player B's linked wallet as the receiver. Trading an item for USDC between players is not part of V1.
9. **Payment checking.** The engine reads the chain through its own node connection and matches contract records to orders. It re-checks blocks so that a wrong or lagging node answer can't confirm a payment.
10. **Messages to the game.** The engine sends a "paid" message when the payment lands in a Base block, a "finalized" message when Ethereum finalizes it, a "reversed" message if a paid payment disappears first, and an "expired" message when the deadline passes in block time with no payment. A "paid" message can still follow "expired" or "reversed" when the chain shows a valid on-time payment, and "paid" always wins. Each message is signed with the game's webhook secret and carries a unique event id. The engine retries until the game server accepts, so a game may see a message more than once and must ignore repeats by event id. Our docs recommend granting normal items on "paid" and expensive ones on "finalized".
11. **History.** The engine keeps a permanent, append-only record of every payment it saw on the chain and every change to every order. The game can look up an order and list a player's orders.

## Non-functional requirements

- **Non-custodial.** The engine never holds player or developer money or wallet keys. The only secret it holds that can affect money is the order-signing key.
- **No duplicate effects.** Retried order requests return the same order. The contract accepts each order once. Repeated messages share an event id.
- **Chain failures.** Reversals produce a "reversed" message. A chain halt can never cause a late payment, because the contract refuses payments after the deadline.
- **Auditability.** Every state change is recorded and never edited.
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

## Appendix: Implementation Notes (Claude reference only)

- Signed order: EIP-712 typed data over order id (bytes32), token, amount (base units, USDC 6 decimals), receiver, deadline, chain id, and contract address. Same struct for purchases and player sends. Precedent: the Coinbase Commerce onchain payment protocol, where the operator signs each transfer intent and `Transfers.sol` verifies it.
- Contract: `pay` pulls only from `msg.sender`. Keep a paid-order mapping. The signer address is immutable, so key rotation means redeploying. A permit path must tolerate permit front-running (try `permit`, then check the allowance) and never pull from an arbitrary owner.
- Checkout: EIP-5792 `wallet_getCapabilities` and `wallet_sendCalls` with atomic batching of exact `approve` plus `pay`. Fallback EIP-2612 permit plus pay. Last resort exact approve, then pay. Do not use Base Pay directly, because its `pay()` takes only an amount and a recipient.
- Wallet linking: EIP-4361 (Sign-In with Ethereum) with a one-time nonce. Smart-contract wallets verify via EIP-1271 (decide in deep dive).
- Finality: OP Stack safety levels. "paid" at `latest` (unsafe head, about 2s). "finalized" at the `finalized` tag (L1 finality, about 13 minutes after batch inclusion; measure the end-to-end time on Base Sepolia). Track `safe` internally. Store the block hash per observed event and re-verify on every poll, because load-balanced RPC providers can disagree.
- Webhooks: HMAC-SHA256 over timestamp and body, event id header, exponential backoff, at-least-once delivery.
- Names: "item" and "game item id" (never "sku"), "player id" (never "player_ref").
