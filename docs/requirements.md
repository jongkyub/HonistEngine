# HonistEngine V1 requirements

Korean version: [requirements.ko.md](requirements.ko.md)

HonistEngine is an open-source payment engine that lets developers take in-app payments from users in USDC on Base. The user pays from their own wallet, the money goes straight to the developer, and the engine checks the payment on the chain and tells the app server. A game selling a sword and a ride app charging a fare use the engine the same way. The engine handles payments only. Prices, what a user owns, and the app's own rules stay in the app.

V1 runs on the Base Sepolia testnet with USDC. Everything is keyed by chain and token, so other EVM chains and ERC-20 tokens can follow.

## Who is involved

| Actor | Role |
|---|---|
| Operator | Runs one engine deployment and registers the apps on it. |
| Developer | Owns an app. Holds the app's API key, webhook secret, and payout wallet. |
| App server | Creates orders, receives the engine's messages, and delivers what the user bought. |
| User | Pays from their own wallet. Can also send USDC to other users. |

## Functional requirements

### One purchase from start to finish

This is a summary of how the 11 items below fit together. The numbers in brackets point to the items.

1. The app server asks the engine to create an order. (4)
2. The engine signs the order terms and returns them with a checkout page link. (4)
3. The user pays from their own wallet on the checkout page. (6)
4. The checkout contract checks the order terms, then moves USDC from the user's wallet straight to the developer's payout wallet. (5)
5. The engine reads the chain and checks the payment. (9)
6. The engine sends the app server a message, and the app delivers what the user bought. (10)

### Items

1. **Apps.** The operator registers apps on the engine.
   - An app is registered with a name, a payout wallet, and a webhook URL.
   - The engine accepts a payout wallet only after the developer connects that wallet on an engine-hosted page and signs a one-time message with it. Nobody types the address.
   - Only the operator can change a payout wallet, and the new wallet has to sign the same way. An app's API key can never change it.
   - The engine issues each app an API key and a webhook secret.
   - One deployment serves many apps, and each app sees only its own data.

2. **Purchase amounts.** The app server states the exact amount of every purchase.
   - The engine keeps no item list and no prices. Each app keeps its own.
   - The amount is above zero and exact to the token's smallest unit. The engine refuses an order request whose amount breaks either rule.
   - A purchase request names the token together with the amount, even while V1 accepts one token, so an amount is never read with another token's decimals.
   - An order's amount never changes after the order is created.

3. **Accepted tokens.** The engine keeps a list of the tokens it accepts.
   - A token is identified by chain and contract address.
   - V1 accepts only USDC on Base Sepolia.
   - V1's USDC address for each chain is fixed in the engine's code. The operator never types it.
   - At start the engine reads the token's decimals from the chain and refuses to start when they differ from its own record.

4. **Orders.** Only the app server creates orders.
   - The app server sends its API key and a unique request id. Retrying a request with the same id returns the same order. Reusing an id for a different request is refused.
   - A purchase order holds one exact amount for one user id.
   - The request id can be the app's own order id. The engine stores it on the order and sends it back in every message about that order.
   - The engine saves the order before the signed terms leave it.
   - The engine replies with the order, the exact amount, the receiver, a deadline, a checkout page link, and the engine's signature over those terms.
   - The deadline is the time of the newest block the engine has processed plus the order lifetime, not the server clock plus the lifetime. The order lifetime is a deployment setting, 15 minutes by default.
   - The engine refuses a new order with 503 `chain_reader_behind` while the newest block it has stored from the token's chain is more than 30 seconds old. A newest block that old means the engine is not reading that chain and would not see the order's payment. The app server sends the request again with the same request id.

5. **Checkout contract.** The user pays through a small contract.
   - Before moving any money, the contract checks that it is not retired, that the order is not already paid, the deadline, that the amount is above zero, that the caller is not the receiver, that the receiver is not the contract itself, and the engine's signature over the terms. [checkout-contract.md](checkout-contract.md) lists the same checks.
   - The amount, the receiver, and the token come from the signed terms, so a caller cannot change them.
   - It then moves USDC from the user straight to the developer in the same transaction and records the order id on the chain. The contract undoes the payment unless the receiver's USDC balance rose by exactly the order amount.
   - The contract never holds money and has no admin key or upgrade switch. Its one control is a one-way retire switch, flipped with the engine's signing key, after which every payment reverts. On every poll the engine reads, at a safe block and from both node providers, the switch of each contract it has not marked retired and that was deployed by that block. When both show the switch flipped, the engine marks the contract retired and alerts the operator, so a retire the engine did not send is noticed too. The engine never moves open orders to a new contract.
   - Each deployment uses its own copy of the contract.

6. **Checkout page.** The checkout page shows the amount, the app's name, and the estimated network fee, then asks the user's wallet to pay. It uses the first of these methods that works.
   1. **Batch transaction.** The token approval and the payment are bundled and run atomically: both happen or neither does. The user confirms once in their wallet. When the wallet cannot promise atomic execution, the page uses permit instead.
   2. **Permit.** For wallets that can't batch. The user signs a permit (a one-time approval signature for this payment) and pays in one transaction.
   3. **Exact-amount approval.** For tokens without permit. The user approves exactly the payment amount, then pays. If the user stops after the approve step, that approval stays in place.

   The user pays the gas in V1.

   The checkout page stops offering payment a margin before the deadline, so a click just before the deadline does not cost the user gas for a payment the contract will refuse. The margin is a deployment setting. Until the time from click to block is measured, the margin is zero and the page offers payment up to the deadline.

   Right before asking the wallet to pay, the checkout page checks with the engine that the order's receiver is still current. For a purchase that is the app's payout wallet, and for a send it is the receiving user's linked wallet. If the receiver has changed since the order was signed, the checkout page refuses to pay and sends the user back to the app for a new order. The old order expires at its deadline.

   Before asking the wallet to pay, the checkout page also reads the chain to see whether the payment can go through: the order is not already paid, USDC is not paused, Circle has not blacklisted the payer's wallet, the receiver, or the checkout contract, and the contract is not retired. When one of these fails, the page shows the reason and does not ask the wallet to pay, so the user pays no gas for a payment that is sure to revert.

7. **Wallet linking.** A user can link one wallet to their user id in each app.
   - The app server asks the engine for a link page, and the user opens it.
   - A link page works for one app and one user id, works once, and expires. Its lifetime is a deployment setting from 1 second to 24 hours, 15 minutes by default.
   - On that page the user signs a one-time link challenge, which proves they own the wallet. Smart-contract wallets work too.
   - Linking a new wallet replaces the old one.
   - The engine sends the app server a `wallet_linked` message on every link change, with the old and the new address.

8. **User-to-user sends.** The app server can ask for "user A sends user B some USDC."
   - The send goes through the same contract as a purchase, with user B's linked wallet as the receiver.
   - The checkout page for a send shows the receiver's address before the user pays.
   - If user B has no linked wallet, the request is refused.
   - The receiver is fixed when the order is signed. User B linking a new wallet later doesn't change it. The checkout page then refuses to pay that order (item 6).
   - If user B links another wallet while the order is being created, the engine stores no order and answers 503 `wallet_link_changed`. The app server sends the request again with the same request id.
   - A user can't send to themselves.
   - Trading goods for USDC between users is not part of V1.

9. **Payment checking.** The engine reads the chain through two independent node providers and matches contract records to orders.
   - A payment record counts for an order only when it matches: it comes from the checkout contract the order was signed for, it carries the order's signed terms, and the same transaction moves exactly the order's amount of the token from the payer to the receiver. When the terms match but that token transfer is missing, the engine alerts the operator and sends the app a `payment_held` message. The order is not paid, and it does not expire for its deadline while that payment record stands, so the user is never asked to pay again for money that may already have moved. A payment record from the order's own checkout contract that carries the order's id with other terms ends the order instead (item 10).
   - A matching payment whose block time is past the deadline still counts, and the engine alerts the operator, because the contract should have refused it.
   - It re-checks blocks it has already seen, so that a wrong or lagging node answer can't confirm a payment.
   - Before the engine marks an order expired, it reads the contract's paid record for that order id at that safe block from both providers. If a payer is set and the engine holds no live payment record for that order id from that contract, the engine does not expire the order and fetches that contract's events again. If the second fetch still shows no payment event, the order stays waiting and the operator is alerted. A provider that left a payment out of its answer then can't make the order expire. An order whose paid record one provider fails to return, or returns in a form the engine cannot read, does not expire in that poll and is read again in a later poll, and the other orders go on.
   - The engine stores each block as soon as both providers agree on it. When a stored block's header says the block may hold a payment from a checkout contract, but neither provider's events for the block held one, the engine remembers the block, up to the newest 100 such blocks, and asks both providers for its events again 1, 3, and 10 seconds later. A payment both providers then show is stored and applied like any other. The engine keeps those blocks in memory only, so a restart forgets them, and the paid-record check before expiry is what still finds such a payment.
   - The engine sends `paid`, `finalized`, or `expired` only when both providers show the same block contents. While they disagree, or while one is unreachable, the message waits and the operator is alerted.

10. **Messages to the app.** The engine sends the app server a message whenever an order's status changes, when a second payment shows up for a paid order, when a payment is held, and whenever a wallet link changes (item 7).

    There are six order messages, plus one wallet message, `wallet_linked` (item 7).

    | Message | When it is sent | Recommendation |
    |---|---|---|
    | `paid` | A matching payment lands in a Base block. This comes within seconds of the payment. | Deliver normal purchases here, to the order's user. Never deliver to the payer address in the message, because anyone holding the signed terms may pay an order |
    | `finalized` | Ethereum finalizes the block holding the payment, so it can no longer be reversed. This comes about 21 minutes after the payment in our Base Sepolia samples. | Deliver expensive purchases here, after looking the order up through the API with the app's API key |
    | `reversed` | A reorg drops a paid order's payment before it is finalized, and no other payment matches the order. The order goes back to waiting. | |
    | `expired` | Sent with one of two reasons. Deadline: the deadline passes with no live payment that carries the order's terms, and a block past the deadline is safe, meaning its data is posted to Ethereum. Time is measured in block time. In one Base Sepolia sample this came about 40 seconds after the deadline. Order id used: a payment in a safe block on the order's own checkout contract carries the order's id with other terms, so that contract will refuse the real payment. The operator is alerted too. | Offer the user a new order only after this message |
    | `duplicate_payment` | A second payment for an already paid order shows up on the chain. The message names both payments. | Refund one of the two payments by hand |
    | `payment_held` | The checkout contract reported a payment for the order, but the token did not move the exact amount from the payer to the receiver. The order is not paid, and it does not expire for its deadline while that payment stands. The operator is alerted too. | Don't deliver, and don't offer the user a new order. Check the transaction and what reached the receiver, then settle it with the user by hand |

    The order can flip.
    - A `paid` message can still follow `expired` or `reversed` when a matching payment shows up on the chain. For example, a reorg (the chain replacing its recent blocks) drops the block holding the payment and the new blocks don't hold it, so `reversed` goes out. The same payment then lands in a later block before the deadline, and `paid` goes out again.

    Delivery rules:
    - Each message is signed with the app's webhook secret and carries a unique event id.
    - Every order message carries the order's request id, so the app can match it to its own record.
    - A message's body is fixed when the message is created, so every retry sends the same body.
    - The engine retries on a backoff schedule over about three days, then once a day, until the app server accepts. So an app may see a message more than once.
    - The event id only drops repeated deliveries of the same message. The app ignores a message whose event id it has already handled.
    - Messages can arrive out of order. Each order message carries the order's status and a per-order sequence number. The app stores the status from the message with the highest sequence number it has seen for that order.
    - The app keeps, per order, whether it has delivered. When the stored status is paid or finalized and the app has not delivered, it delivers once. A later `paid` or `finalized` for the same order delivers nothing more.
    - After a `reversed` message that has the highest sequence number for its order, the app decides whether to take the purchase back. If it does, it marks the order as not delivered, so a later `paid` delivers again.
    - A leaked webhook secret lets someone forge a message. Before an expensive delivery, the app confirms the order's status by looking the order up through the API with its API key.
    - A `wallet_linked` message carries the user id, the old address, the new address, and the time the new wallet was proven. The app keeps the one with the latest time.
    - `paid` and `finalized` messages carry the address of the wallet that paid. Anyone holding the checkout link can pay, so an app that cares who paid compares this address itself.

11. **History.** The engine records every payment it saw on the chain and every change to every order.
    - The record is permanent and append-only.
    - The app can look up an order and list a user's orders.

## Non-functional requirements

- **Non-custodial.** The engine never holds user or developer money or wallet keys. Two kinds of secret it holds can still affect money: the signing key, and each app's webhook secret. A leaked webhook secret lets someone forge messages to that app, so the app could deliver for a payment that never happened. Webhook secrets are stored encrypted, with the encryption key kept outside the database.
- **Signing key storage.** By default the signing key lives in a cloud key service and never reaches the engine's server. The engine sends each order's digest to the service and gets a signature back. An operator without a cloud account can use an encrypted key file that the engine unlocks at start. The engine accepts a plain-text key only on a test chain, which means a local anvil chain or Base Sepolia. No setting widens that.
- **No duplicate effects.** The same request or message arriving more than once has its effect once. Retried order requests return the same order. The contract accepts each order once. A status change applies once, even when two engine processes try it. Repeated messages share an event id.
- **Provider failures.** No single node provider can make the engine send a false message, because every `paid`, `finalized`, and `expired` needs two providers to agree. One unreachable provider pauses those messages until it is back or the operator replaces it.
- **Chain failures.** Reversals produce a "reversed" message. A chain halt can never cause a late payment, because the contract refuses payments after the deadline.
- **Auditability.** Every status change is recorded and never edited.
- **App isolation.** Each app sees only its own data. On every HTTP request the database enforces this itself, not only the engine's queries.
- **Extensibility.** Chain and token are explicit everywhere, so adding a chain or token is configuration plus a contract deployment.
- **Separation.** Chain reading and contract code never depend on app-specific logic.
- **Tests.** Contract tests with Foundry, including fuzz tests. Integration tests against a local chain that can force reorgs. Tests that prove one app can never read another app's data. Tests of the scripts of the pages the engine hosts.
- **Operator runbook.** What the operator sees and does when USDC is paused, Circle blacklists an address, the node providers disagree, the signing key leaks, or the engine raises an alert is in [runbook.md](runbook.md).

## Out of scope for V1

- User-to-user marketplace, trading, and auctions.
- Custom in-app coin, our own chain, MEV protection, and ZK proofs.
- Random loot and probability systems.
- Custodial balances and wallets.
- Inventory, the record of what each user owns.
- Item lists, prices, and carts. Each app keeps its own and sends the engine one amount per purchase.
- Subscriptions and scheduled charges. Every payment needs the user to confirm it in their wallet.
- Paying gas for users. This is the first planned upgrade after V1. The operator pays the gas up front, and the user pays an extra USDC fee to the operator, set well above that gas cost.
- Public sign-up, billing, and platform fees.
- Refunds, since the engine never holds money.
- Payments sent straight to a developer's wallet outside the contract.
- Apps with no server at all.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | What "users send USDC to each other" means | Engine-assisted sends, wallet to wallet | Reuses the purchase flow and never holds money. |
| 2 | How a payment is tied to its order | A small checkout contract that records the order id | Exact matching on the chain, still non-custodial. |
| 3 | How the user gives permission, and who pays gas | One-confirmation batching that runs atomically, then permit, then exact approval. User pays gas. | It needs the fewest clicks. Batching and permit leave no permission behind when the payment goes through. If someone else pays the order first, a permit that was already submitted leaves the order amount approved, and only a transaction from the user's own wallet can spend it. Plain approval leaves the order amount approved if the user stops after the approve step. |
| 4 | When a payment counts as done | "paid", "finalized", "reversed", and "expired" messages | Normal purchases are delivered within seconds, and expensive ones can wait for a stronger guarantee. |
| 5 | Who creates orders | Only the app server | Only a server can keep a secret, and the app keeps its own rules. |
| 6 | Wrong, late, and duplicate payments | The contract refuses them using an engine-signed order | A refused payment never moves money, so there is normally nothing to refund. If a contract bug lets a second payment or a short payment through, the engine reports it and the developer refunds by hand. |
| 7 | Who runs the engine | Built for many apps, self-hosted | It gets the data model right from day one and leaves running a public service for later. |
| 8 | What a purchase carries | An exact amount, the user id, and the app's own id as the request id. The engine keeps no item list. | Prices and catalogs belong to the app, and the engine handles payments only. |
| 9 | Wallets per user | One linked wallet per app, replaced on relink ([ADR 0001](adr/0001-one-wallet-link-per-user.md)) | Every send has exactly one receiver. |
| 10 | Message order | Not guaranteed. Each message carries the order's status and a sequence number. | Same as Stripe and Standard Webhooks, and a failing message never holds back later ones. |
| 11 | When the engine sends "expired" | Once a block past the deadline is safe, meaning its data is posted to Ethereum | A reorg of the newest blocks can't bring back an on-time payment after the app told the user to buy again. |
| 12 | How the engine trusts a payout wallet | The wallet signs a one-time message. Only the operator can change it. | A typo or a leaked API key can't send purchases to an address the developer doesn't control. |
| 13 | Who can use a wallet-link page | One app, one user id, one use, 15 minutes by default. Every link change sends the app a message, and the send checkout page shows the receiver's address. | A leaked page address stops working within minutes, and a wrong link can't stay unnoticed. |
| 14 | An open order whose receiver has changed wallets | The checkout page checks the receiver right before paying and refuses when it is no longer current | A user who replaced a stolen wallet stops receiving sends into it, with no change to the contract. |
| 15 | How many node providers the engine trusts | Two independent providers, which must agree before any `paid`, `finalized`, or `expired` | One provider that hides or invents a payment can't cost a user or a developer money. The measured delay between healthy providers is zero in the median. |
| 16 | Where the signing key lives | A cloud key service by default, with an encrypted key file as the fallback. A plain-text key only on a test chain. | The key never sits on the engine's server, so a break-in there can't copy it. |
| 17 | What the docs and the API call the tenant and the people in it | App, app server, user, user id | The engine serves any app that takes in-app payments, and a game is one kind of app. |

## Appendix: Implementation Notes (Claude reference only)

- Signed order: EIP-712 typed data over order id (`bytes16`, the raw UUID bytes, see [ADR 0003](adr/0003-bytes16-onchain-order-id.md)), token, amount (base units, USDC 6 decimals), receiver, and deadline. Chain id and contract address sit in the standard EIP-712 domain (`name`, `version`, `chainId`, `verifyingContract`). Same struct for purchases and user sends. Precedent: the Coinbase Commerce onchain payment protocol, where the operator signs each transfer intent and `Transfers.sol` verifies it.
- Deadline: the `timestamp` of the newest block the engine has processed (the highest stored block fingerprint of the chain) plus `ORDER_TTL`, default 15 minutes, stored as whole unix seconds. Never the server clock. The contract accepts `block.timestamp <= deadline`. The engine expires an order for its deadline when the newest processed block at or below the lower of the two providers' `safe` tag numbers has a time `> deadline`, no live payment record carries the order's terms, and the stored-payer check passes: `paidBy(orderId)` read with `eth_call` at that block from both providers returns the zero address, or the engine holds a live payment record for that order id from that contract. Each order's answers stand alone. An order whose `paidBy` call one provider failed, or answered with bytes that are not exactly the ABI encoding of one address, raises `provider_unreachable` or `stored_payer_unreadable`, does not expire in that poll, and is read again in a later poll, while the other due orders go on. Two different payers raise `providers_disagree`, and the order does not expire. When both providers return the same nonzero payer and the engine holds no such record, the engine does not expire the order and fetches that contract's `OrderPaid` logs again, from the order's creation block up to the last stored block whose time the deadline admits. That second fetch asks in windows of `REFETCH_WINDOW_BLOCKS` (1,000 blocks), for at most `MAX_REFETCH_ORDERS_PER_POLL` (20) orders and `MAX_REFETCH_WINDOWS_PER_POLL` (100) windows per poll. It always takes the first order of a poll, so an order whose range alone needs more than that many windows is fetched in a poll of its own, and the next poll goes on from the first order the second fetch left out. It keeps a found block only when both providers found the same blocks and the block's stored hash is the found hash, and it reads that block's logs again by its hash from both providers before it stores anything. If the re-fetch returns none, the order stays waiting and the operator is alerted. The `stored_payer_without_payment_event` alert says whether the second fetch found and stored the payment, and it repeats in every poll in which the check runs while the payment is not found. An order whose deadline has passed and whose id was also used with other terms can expire with either reason, `deadline` or `order_id_used`. The engine raises the `order_id_used_with_other_terms` alert in the poll in which it handles the payment record that carries that order id with other terms.
- Checkout cutoff: `PAY_CUTOFF_SECONDS`, the margin before the deadline after which the checkout page stops offering payment. Default 0 until the click-to-block time is measured, so until then the page offers payment up to the deadline.
- Order creation: the request id travels in the IETF `Idempotency-Key` header (draft-ietf-httpapi-idempotency-key-header). Reply 400 when it is missing and 422 when it is reused with a different payload. A second request with the same id that arrives while the first is still in flight waits until the first has stored its order and then returns that order, so no reply is a 409. A retry returns the stored order as it is now: after a payment its `status` and `payer` differ from the first reply, and its id, terms, and signature are the same. The engine checks the API key before it reads the body and again after it, and refuses a body above 16 KiB with 413. A purchase request carries `user_id`, `token` (its `chain_id` and contract `address`), and `amount`, the amount as a base-unit integer string above zero. A send request names its token the same way. The engine refuses a token that is not on its accepted list and an amount of zero. It replies 503, and the app sends the request again, when the chain has no checkout contract in use, when the engine holds no block of the chain yet, when the newest block it holds of the chain is more than 30 seconds old by the database's clock (`chain_reader_behind`), when the signer gives no signature, and when the app's payout wallet changed while the order was being signed. The engine reads that block's age twice: in the transaction that reads the order's terms, before it calls the signer, and in the insert's transaction, after the order row's insert and its lock waits. A block over the limit at the second read makes the engine roll the row back. A retry of a request whose order is stored gets that order at any block age. A block time ahead of the database's clock counts as age 0. A chain that makes no block for more than 30 seconds gets no new order from then until the engine stores its next block. An order signed before the refusal starts can still be paid while the engine is not reading the chain. The order row commits before the response that carries the signature is sent. That transaction sets `synchronous_commit` to `on`, so the commit is on disk first, whatever the database or the role defaults to.
- API keys: prefixed (`hk_`) high-entropy tokens, shown once. Store only the SHA-256 hash.
- Contract: `pay` pulls only from `msg.sender`. Keep a paid-order mapping. The signer address is immutable, so key rotation means redeploying. A permit path must tolerate permit front-running (try `permit`, then check the allowance) and never pull from an arbitrary owner. The full interface and the refusal order are in [checkout-contract.md](checkout-contract.md).
- Signing key: the engine signs through one signer interface with two implementations. Default: AWS KMS, key spec `ECC_SECG_P256K1`, algorithm `ECDSA_SHA_256`, through `alloy-signer-aws`. Fallback: a Web3 Secret Storage keystore file through `alloy-signer-local` with its `keystore` feature, passphrase from the environment. The crate opens a key for one checkout deployment and returns only the order signer for that deployment, never a bare key. A raw private key is accepted only when that deployment's chain id is 31337 (anvil) or 84532 (Base Sepolia), from a constant list in `crates/honist-keys` that no setting widens. The crate refuses any key whose address is not the deployment's signer. A KMS key whose key spec is not `ECC_SECG_P256K1` is refused when it is opened, and one KMS call, retries included, ends within `KMS_CALL_TIMEOUT` (5 seconds). The passphrase and the raw key sit in a type that prints no secret, and no error text quotes anything read from a key file. A key file that is cut, altered, or not a key file gives an error at start. The engine runs the key derivation with the cost the file itself names and reads the whole file into memory, so the key file must be a regular file that only the operator can write. AWS prices checked 2026-12-09: $1 per key per month and $0.15 per 10,000 signing requests, with no free tier for asymmetric keys. The shared ECC quota is 1,000 requests per second per region. The added round trip per order creation is unmeasured.
- Checkout: EIP-5792 `wallet_getCapabilities` and `wallet_sendCalls` with `atomicRequired: true`, batching exact `approve` plus `pay`. The page takes this path only when `wallet_getCapabilities` reports the `atomic` capability as `supported` or `ready`. When it reports `unsupported`, or `wallet_sendCalls` fails with error 5760 (atomicity not supported), the page falls through to EIP-2612 permit plus pay. Last resort exact approve, then pay. Do not use Base Pay directly, because its `pay()` takes only an amount and an address to pay. Receiver check: at the pay click the page calls the engine, which compares the order's stored receiver with the current `wallet_links` address (send) or the app's payout wallet (purchase) and answers pay or refuse. The answer is computed per request, with no stored cancel flag. Pre-pay reads, in one JSON-RPC batch before the wallet is asked: the contract's `paidBy(orderId)`, USDC `paused()`, `isBlacklisted` for the payer, the receiver, and the checkout contract, and the contract's `retired()`.
- Wallet linking: EIP-4361 (Sign-In with Ethereum) with a one-time nonce, on an engine-hosted page, because the SIWE `domain` must match the origin that asks for the signature. Verify EOAs, EIP-1271, and ERC-6492 (counterfactual smart wallets such as Coinbase Smart Wallet). If alloy has no ERC-6492 helper, call the deployless UniversalSigValidator with `eth_call`. The link page token is single-use and bound to one (`app_id`, `user_id`), with lifetime `LINK_PAGE_TTL`, default 15 minutes, the same default as `ORDER_TTL`.
- Payout wallet: the wallet-linking flow (EIP-4361, one-time nonce, engine-hosted page, with the EOA, EIP-1271, and ERC-6492 checks) applied to the app's payout wallet at registration and on every change. No endpoint that authenticates with an app API key writes the payout wallet. The operator opens the payout page, for a time from 1 second to 24 hours. The payout page's two routes take no API key and read a body of at most 1 KiB (the request for the one-time message to sign) and 64 KiB (the proof).
- Page scripts: `just check-pages` runs the tests of the link page's and the payout page's scripts with Node.js's built-in test runner (`node --test`). It is part of `just check`, so a full check needs Node.js. Version 20 is the one in use.
- Finality: OP Stack safety levels. "paid" at `latest` (unsafe head). "finalized" at the `finalized` tag (L1 finality), and only when the record's block hash equals the hash both providers return for that height. "expired" at the `safe` tag (batch data posted to L1). For `safe` and for `finalized` the engine uses the lower of the two providers' numbers. It acts at the safe level, for both expiry reasons and the `retired()` read, only in a poll in which both providers return the stored hash at the block it acts at. It raises `level_behind` when the highest stored block lies more than `MAX_SAFE_LAG_BLOCKS` (9,000 blocks, 30 minutes of Base blocks) above the lower `safe` number or more than `MAX_FINALIZED_LAG_BLOCKS` (18,000 blocks, 60 minutes) above the lower `finalized` number, and `safe_below_finalized` when the lower `safe` number is below the lower `finalized` number. Measured on Base Sepolia: one block every 0.2 s (2026-11-26, and 2026-12-03 over 450 blocks); `safe` 38 s behind `latest` (one sample, 2026-11-26); `finalized` about 21 minutes behind `latest` (two samples, 2026-11-26). A full-day measurement of the `safe` and `finalized` lag is still open. A reorg of unsafe blocks can then no longer bring back an on-time payment after the app was told the order expired. Store the block hash per observed event and re-verify on every poll, because load-balanced RPC providers can disagree. Two providers: the engine fetches each block's fingerprint and `OrderPaid` logs from both and compares hashes and decoded logs. A block counts as seen only when both match. Measured 2026-12-03 on Base Sepolia over 450 blocks: the public Coinbase, PublicNode, and Tenderly endpoints showed a new block within 0 ms of each other in the median and at most 0.5 s apart, while dRPC lagged 1.3 s in the median, up to 10.5 s, and failed 25 of 95 requests. Pick the second provider for reliability, not price.
- Log recheck: the reader stores every block both providers agree on at once. A stored block whose `logsBloom` may hold a `checkout_contracts` row's address and the `OrderPaid` topic, while neither provider's log answer held an `OrderPaid` log of a row, goes on an in-memory list of at most `MAX_RECHECKED_BLOCKS` (100, twice the 50 blocks Base makes in 10 seconds), and a full list forgets its oldest block. After each delay of `LOG_RECHECK_DELAYS` (1, 3, and 10 seconds, counted from the first answer), the reader asks both providers for that block's logs again by its hash. When both return the same logs and they hold an `OrderPaid` log of a row, the reader stores the block's missing payment records and applies them in a transaction of its own. A block whose number holds another stored hash, or none, is forgotten. A restart empties the list, and the stored-payer check at the deadline is what still finds such a payment.
- Webhooks: the Standard Webhooks spec. Headers `webhook-id` (the event id), `webhook-timestamp`, and `webhook-signature: v1,<base64>`, with HMAC-SHA256 over `{id}.{timestamp}.{body}`. Secret `whsec_` plus 24 to 64 random bytes, stored encrypted as [data-model.md](data-model.md) describes. Only 2xx counts as accepted, with a 15-second timeout. The dispatcher treats a redirect as a failure and does not follow it, never reads the reply's body, and ignores the environment's proxy settings. One dispatcher runs at most 64 attempts at once and at most 8 for one app, so one app server that hangs holds at most 8 of the 64. Retry immediately, then after 5s, 5m, 30m, 2h, 5h, 10h, 14h, 20h, and 24h, then every 24h with jitter, never giving up. The body is built once, when the message row is written, and stored in that row, so every retry sends the same body. The order payload is an order snapshot with the order's request id, `status`, and per-order `sequence`. `paid` and `finalized` add the payer address. `expired` adds `reason`, `deadline` or `order_id_used`. `duplicate_payment` adds both payment records' transaction ids and payers. `payment_held` adds the payment record's transaction id and payer. The `wallet_linked` payload is the user id, the old address (null on the first link), the new address, and `proven_at`.
- Names: see [GLOSSARY.md](../GLOSSARY.md). "user id" (never "user_ref").
