# HonistEngine V1 checkout contract and signed order

Status: implemented. The contract is in `contracts/`, and the engine's half is in `crates/honist-checkout`. Nothing is deployed yet.

This doc fixes the one shape every other part of the engine depends on: the terms the engine signs for an order, the receiver check the engine signs just before each payment, the contract that checks both and moves the money, and the event the engine reads back. It builds on [requirements.md](requirements.md) and [data-model.md](data-model.md).

## What the contract does

A user pays an order by calling the checkout contract from their own wallet. The contract does one thing. It moves the exact amount of the token from the caller to the receiver named in the order, once, before the deadline, and only when the engine signed those terms. The engine must also have signed a receiver check, dated at most 120 seconds before the payment's block, saying that this receiver is still the order's receiver. Everything else the contract refuses.

The contract knows nothing about apps or users. A purchase and a user-to-user send are the same call. For a purchase the engine signs the app's payout wallet as the receiver. For a send it signs the receiving user's linked wallet.

## The signed terms

The engine signs five fields, and the contract checks exactly those five.

| Field | Meaning | Type on chain |
|---|---|---|
| order id | The order's UUIDv7 from the data model. | 16 bytes, the UUID's bytes unchanged |
| token | The ERC-20 to pay in. USDC on Base Sepolia in V1. | address |
| amount | Exact amount in the token's smallest unit, above zero. | 256-bit whole number |
| receiver | Payout wallet for a purchase, linked wallet for a send. | address |
| deadline | Last second at which the payment is accepted. | 64-bit unix seconds |

The signature also covers the chain id and the contract address, through the EIP-712 domain. A signature made for one deployment is dead on every other chain and every other contract.

Before it signs, the engine stores the order's terms and their digest, the terms digest. It stores the deadline in whole seconds, the unit the contract compares. It then signs that stored digest, and the signed terms leave the engine only after the order is saved. So the stored terms and the signed terms cannot differ, and the engine can match a payment by its terms digest.

There is no payer field. Whoever holds the signed terms can pay from their own wallet, unless that wallet is the receiver. They pay only with their own tokens and only to the signed receiver. The contract reports who paid in its event, and the engine passes that address to the app in its `paid` and `finalized` messages.

## The receiver check

A receiver can change after the engine signed an order. For example, a user whose wallet was stolen links a new one. The signed terms still name the stolen wallet, and they stay valid until their deadline. So the contract takes a payment only together with a receiver check. The receiver check is a second signature of the engine, made just before the payment. It says that the order's receiver was still current at a given chain time.

| Field | Meaning | Type on chain |
|---|---|---|
| order id | The order's id, the same as in the signed terms. | 16 bytes |
| receiver | The receiver the engine held as current, the same as in the signed terms. | address |
| checked at | The chain time the check is dated. The engine takes the time of the newest block it has stored when it reads the receiver, less 10 seconds. | 64-bit unix seconds |

The engine signs the receiver check with the key that signs the terms, in the same EIP-712 domain. So a receiver check made for one deployment is dead on every other chain and every other contract. A pay call carries only the check time and the signature. The contract takes the order id and the receiver from the terms it pays. So a receiver check made for another order or for another receiver does not recover the engine's signing address, and the contract refuses it.

The contract takes the payment only in a block whose time lies from the check time to 120 seconds after it. Both ends are inclusive. With check time 1700000000, block time 1699999999 is refused, 1700000000 pays, 1700000120 pays, and 1700000121 is refused. The contract refuses a check time later than the block time. The engine dates the check from a block it already has, so an honest check time is never later than the block that holds the payment. It dates the check 10 seconds before the newest block it has stored, because the checkout page's node and the wallet's node run the payment at their own newest block, and each node can be up to 10 seconds behind the engine's newest stored block. A check time in the future could only stretch the window.

The 120 seconds are the contract's constant `RECEIVER_CHECK_LIFETIME`. At Base's five blocks a second, 120 seconds of chain time are about 600 blocks. They are long enough for a user to read and confirm the wallet's request. They are short enough to bound how long a replaced receiver can still be paid. A payment that lands later reverts and costs the payer only its gas fee.

### What the receiver check closes and what it leaves open

Without the receiver check, a payment confirmed minutes after a receiver change still reaches the old receiver, because the signed terms stay valid until their deadline. With it, a payment reaches the old receiver only when its block lies at most 120 seconds after the check time. The check time lies 10 seconds before the newest block the engine had stored when it read the receiver, so that is at most 110 seconds after that block.

Two things stay open.

- A receiver replaced after the engine read it is still paid by a payment whose block lies at most 120 seconds after the check time. The engine read the receiver before the change, and the contract cannot see the change.
- Every payment needs a fresh signature from the engine. While the engine cannot answer, it signs no receiver check, so no payment lands more than 120 seconds after the check time of the last check it signed, even for an order whose terms are signed and whose deadline has not passed. While the engine's chain reader is stopped, the engine dates its receiver checks from the last block it stored, so the contract refuses every payment more than 110 seconds after that block.

## What the contract refuses

The contract runs these checks in this order, on both ways to pay. Every check runs before the contract touches the token, so on the permit path every check also runs before the permit. The contract therefore refuses an expired order with a stale permit as expired, not as a failed permit, and the checkout page shows the real reason.

1. Retired. The retire switch has been flipped.
2. Already paid. The order id has a payer recorded on this contract.
3. Expired. The block time is past the deadline. The boundary is inclusive. With deadline 1700000000, block time 1699999999 pays, 1700000000 pays, 1700000001 is refused.
4. Zero amount. The signed amount is zero. Paying it moves no money, yet the engine would report the order as paid. The engine already refuses a zero amount when an app server asks for an order ([requirements.md](requirements.md)). The contract checks again, so that an engine bug cannot produce such a payment.
5. Caller is receiver. The wallet that calls the contract is the order's receiver. A payment from that wallet to itself moves no money, yet the engine would report it as a purchase or a send.
6. Receiver is the contract. The order's receiver is the checkout contract itself. Such a payment would succeed, and the tokens could never leave the contract.
7. Bad signature. The signature does not recover to the engine's signing address over these terms, this chain, and this contract. A wrong key, a tampered field, a wrong chain, and malformed bytes all fail the same way.
8. Receiver check outside its window. The check time is later than the block time, or more than 120 seconds before it.
9. Bad receiver check. The receiver check does not recover to the engine's signing address over this order id, this receiver, this check time, this chain, and this contract. A wrong key, the terms signature, another order's check, another receiver's check, another check time, and malformed bytes all fail the same way.

When every check passes, the contract records the payer. On the permit path it then tries the permit. Then it reads the receiver's token balance, moves the money, and reads that balance again. Unless the balance rose by exactly the order amount, the contract undoes the whole payment, and the order stays unpaid.

A caller cannot change the amount, the receiver, or the token, because the contract reads them from the signed terms only. Apart from refusals 4, 5, 6, and 9 above, they need no check of their own.

## How a user gives permission

Three paths from requirements decision 3, two ways to call the contract.

| Path | Wallet action | Contract call |
|---|---|---|
| 1. One confirmation | Wallet batches an exact approval and the payment in one atomic transaction (EIP-5792). | Plain pay call |
| 2. Permit | User signs a one-time permission (EIP-2612). The page sends it with the payment. | Permit pay call |
| 3. Plain approval | User sends an exact approval as its own transaction, then pays. | Plain pay call |

Both calls run every check in the refusal list first. Only then does the permit pay call try the permit and move the money. When the permit call fails, the contract first checks that the caller's allowance already covers the amount. The permit is fully determined by the order. Its owner is the caller, its spender is the contract, its value is the order amount, and its deadline is the order deadline. If someone copies the permit out of the mempool and submits it first, the permission is already in place when the payment arrives, so the payment still goes through. If the permit fails and the allowance does not cover the amount, the contract refuses the call as a failed permit. The contract never spends a permission granted by anyone other than the caller.

## What the engine reads back

The contract emits one event per paid order, in the same transaction as the transfer. The event repeats all five signed fields plus the payer. The engine reads every block from two node providers and uses a block only when both return the same contents. It keeps each such event as a payment record, but only when the event comes from one of its own checkout contracts, because any contract can emit an event with the same shape. It dedupes payment records by the log's own position, chain id, block hash and log index, as [data-model.md](data-model.md) already requires.

A payment record matches an order when all three of these hold.

1. The record comes from the checkout contract the order was signed for.
2. The record's terms digest equals the order's stored terms digest. The engine recomputes that digest from the event's five fields and the emitting contract's address and chain.
3. The same transaction holds a transfer log from the token contract that moves exactly the order's amount from the payer to the receiver. Each transfer log counts for one payment record only.

Only a matching payment record pays an order. The engine does not take the contract's event alone as proof that money moved. The contract undoes a payment whose receiver did not get the exact amount, and the engine checks the transfer log on its own as well, so a contract bug would have to pass both checks. Three kinds of mismatch have their own outcomes.

- Other terms under a known order id. A record from the order's own checkout contract carries the order's id, but its terms digest differs. The signing key signed terms the engine never stored, so the key is misused. The contract has marked that order id paid, so the real payment can never go through. Once the record's block is safe, the engine marks the waiting order expired with the reason "order id used" and alerts the operator.
- No matching transfer. The terms digest matches, but the transaction holds no transfer log that moves the order's amount from the payer to the receiver. The engine alerts the operator and sends the app a `payment_held` message. The order is not paid, and it does not expire for its deadline while that record is live, so the app never offers the user a second order for money that may already have moved.
- Known order id on another contract. A record from a different checkout contract of the engine carries a known order id. The order's own contract has not marked that id paid, so the order can still be paid. The engine alerts the operator and changes nothing.

The contract also stores who paid each order id. The engine uses that stored payer for one check only. Before it marks an order expired, it reads the stored payer for that order id at the safe block that would expire the order, from both node providers. If a payer is set but the engine holds no live payment record for that order id from that contract, a node provider has hidden the event. The engine then does not mark the order expired, and fetches the contract's events for that order id again, up to the last block whose time the deadline admits. If that second fetch still shows no payment event, the engine keeps the order waiting and alerts the operator. An order whose stored payer one provider fails to return, or returns in a form the engine cannot read, does not expire in that poll and is read again in a later poll, and the other orders go on.

The stored payer never confirms a payment by itself. It shows that someone paid the order id, but not on which terms. With a leaked signing key, an attacker can pay the order id on other terms and set the stored payer that way.

## What the contract never does

- Hold tokens. The only transfer is from the caller to the receiver, and the contract refuses an order whose receiver is the contract itself (refusal 6). There is no function that receives money. Tokens sent to the contract address by mistake are stuck.
- Change. There is no owner, no admin, no proxy, no upgrade. The one exception is a one-way retire switch. A call carrying the signing key's retire signature makes every later payment revert. It cannot move money and cannot be undone. The contract emits an event when the switch is flipped, and the engine does not act on that event. On every poll the engine reads the switch itself, at a safe block and from both node providers. When both show it flipped, the engine marks the contract row retired so that it signs no new orders for that contract, and alerts the operator. A retire the engine did not send, for example by someone who stole the signing key, is therefore noticed once its block is safe. The signing address is fixed at deployment. Rotating the signing key means deploying a new contract. Each order records the contract it was signed for ([data-model.md](data-model.md)). So an order of an old contract still settles there while the engine holds that contract's signing key, until its retire switch is flipped. After a key rotation the engine signs no receiver check for the old contract, so its open orders are not paid and run out at their deadlines.
- Keep a token list. The contract trusts the signer's choice of token, and the engine's accepted-token list is the policy. The contract still undoes any payment whose receiver did not get exactly the order amount, so an order in a token that takes a fee on transfer can never be paid. That check reads the balances the token itself reports. The engine must never accept a token that reports false balances or one that calls back into the sender.
- Accept a payment that moves no money. The contract itself refuses a zero amount and a caller who is the receiver (refusals 4 and 5), and it undoes a payment after which the receiver's balance did not rise by the order amount. It does not rely on the engine never signing a zero amount.

## How the engine checks a new checkout contract

The operator adds a checkout contract row for a key rotation, a contract bug fix, or a new chain. A mistyped address in that row would let the engine sign orders for a contract that is not the engine's own, and that contract could report payments that never happened. So a row goes into use only after the engine checks the deployed contract on chain.

1. The contract's signing address equals the engine's signing address.
2. The contract's digest of a fixed probe order equals the engine's own digest of it. One equal result shows that the domain name, version, chain id, contract address, type string, and field encoding all agree.
3. The hash of the contract's code equals the one expected for this engine release and this deployment.
4. The contract's retire switch has not been flipped.

The engine runs these checks when a row is added, before it signs any order for that row. It runs the first three again at every start, against every row in use, and refuses to start when one fails. A row in use whose retire switch was flipped while the engine was down does not stop the start. The engine marks that row retired, alerts the operator, and signs no orders on that chain until a new row is in use.

## Contract interface

The code is the source for the interface: the structs, the events, the errors, and the function signatures are in `contracts/src/ICheckout.sol`, and the rules are in `contracts/src/Checkout.sol`. This doc keeps the rules in plain words and the reasons for them.

The code also does four things that the sections above do not state. The constructor refuses a zero signing address. The contract has a public `eip712Domain()` function (EIP-5267), which it inherits from OpenZeppelin's `EIP712`. A second retire call reverts the same way a payment on a retired contract does. And the contract accepts only a 65-byte signature, for the terms, the receiver check, and the retire data alike.

The receiver check adds these parts to the interface.

| Part | What it is |
|---|---|
| `ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)` | The EIP-712 type the engine signs. `RECEIVER_CHECK_TYPEHASH` is the keccak256 of this string. |
| `pay(terms, signature, checkedAt, receiverCheck)` | The plain pay call. `checkedAt` is the check time, and `receiverCheck` is the engine's 65-byte signature. |
| `payWithPermit(terms, signature, checkedAt, receiverCheck, v, r, s)` | The permit pay call, with the same two values before the permit. |
| `RECEIVER_CHECK_LIFETIME` | 120 seconds, the length of the window after the check time. |
| `hashReceiverCheck(orderId, receiver, checkedAt)` | The digest the engine signs for those three values, on this chain and this contract. |
| `ReceiverCheckOutsideWindow(orderId, checkedAt, blockTime)` | Refusal 8. |
| `InvalidReceiverCheckSignature(orderId)` | Refusal 9. It carries no other value, so every bad receiver check looks the same. |

### Where the contract and engine code live

| Place | Owns |
|---|---|
| `contracts/src/ICheckout.sol` | The protocol shape only: structs, events, errors, function signatures. No imports. |
| `contracts/src/Checkout.sol` | The rules: retire switch, pay-once, deadline, zero amount, caller is not receiver, receiver is not the contract, signature, receiver check, pull from caller only, permit tolerance, exact receipt. |
| `contracts/test/` | The Foundry tests: every refusal, the refusal order, both ways to pay, the retire switch, and invariants I1 to I8. |
| `crates/honist-checkout` | The engine's half: signing orders, receiver checks, and the retire data, the order id encoding, the terms digest and the receiver check digest, log decoding, the deadline rule, and the receiver check's window. Signing goes through one signer interface that only this crate uses. By default the key stays inside a cloud key service ([requirements.md](requirements.md)). No app, order, or database concept. |
| `test-vectors/` | Expected bytes both sides must agree on, generated by a third tool (`cast`), checked by both test suites. |

Rust reads the shape straight from `ICheckout.sol` at build time, so the two sides cannot drift on field names, order, or types. Five strings are still written by hand: the three type strings in `Checkout.sol`, and the domain name and version on both sides. The 120-second lifetime is written by hand on both sides too. The shared vectors pin all six values, so an edit to one side fails the other side's tests.

### Checkout contract invariants

Each invariant has a Foundry fuzz or invariant test in `contracts/test`.

- **I1 Once per id.** `paidBy[id] != address(0)` exactly when one non-reverted pay call emitted `OrderPaid(id, ...)`. A later call with the same id reverts `OrderAlreadyPaid`.
- **I2 Zero balance.** No function moves tokens into this contract: the only transfer goes to `terms.receiver`, and a payment whose receiver is this contract is refused. So for every token, `token.balanceOf(address(this))` is unchanged by every function. There is no `receive`, no `fallback`, and no `payable` function. Tokens sent here by mistake are stuck forever.
- **I3 Signed terms only.** Every transfer is `transferFrom(msg.sender, terms.receiver, terms.amount)` on `terms.token`, with `terms` under a valid `SIGNER` signature, `terms.amount > 0`, `msg.sender != terms.receiver`, and `terms.receiver != address(this)`. The caller never chooses the amount, receiver, or token, and tokens leave only the caller. An allowance granted to this contract can only be spent by a transaction its owner sends, against a signed order.
- **I4 Two storage writes.** After construction the contract writes only `paidBy` and `retired`. `retired` goes from false to true at most once and never back. `SIGNER` is immutable. There is no owner, proxy, selfdestruct, pause, or upgrade path. The retire switch is the only control, and it can only stop payments for good. Key rotation is a new deployment.
- **I5 One deployment per signature.** The EIP-712 domain holds `block.chainid` and `address(this)`, so an order signature, a receiver check, and a retire signature are dead on every other chain and contract. A payment after `terms.deadline` (by `block.timestamp`) never succeeds, so a chain halt cannot produce a late payment.
- **I6 Retired is final.** Once `retire` succeeds, every `pay` and `payWithPermit` call reverts `ContractRetired`, whatever its terms, signature, and receiver check. `Retired` is emitted exactly once, in the transaction that flips the switch.
- **I7 Exact receipt.** A pay call succeeds only when `token.balanceOf(terms.receiver)` after the transfer equals its value before the transfer plus `terms.amount`. A token that keeps a fee, moves nothing, or moves a different amount makes the call revert, and nothing is recorded.
- **I8 Fresh receiver check.** A pay call succeeds only with `SIGNER`'s signature over `ReceiverCheck{orderId: terms.orderId, receiver: terms.receiver, checkedAt}` on this chain and contract, and only when `checkedAt <= block.timestamp <= checkedAt + RECEIVER_CHECK_LIFETIME`. A refused receiver check writes no storage and calls no token.

I7 rests on the two balances the token returns. A token whose code returns a false balance could pass the check without moving money, so the invariants hold for a token that behaves as an ERC-20 should. The engine's accepted-token list decides which tokens those are, and in V1 the engine signs orders in USDC only.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | Who may pay an order | Anyone holding the signed terms, from their own wallet, unless that wallet is the receiver. Purchases and sends alike. The engine passes the payer's address to the app. | The engine does not know the paying wallet when the app creates the order. Binding a payer would force wallet linking before every purchase and every send. A payer check on sends cannot stop two users working together, because the sender can link a wallet the receiver controls. Someone who pays another user's order spends their own money: the receiver is paid once, and the user's own payment then fails and costs only its gas fee. A second look on 2026-12-09 kept this choice over naming the payer in terms signed at the pay click. Anyone with the order link could use that signing step, so a fake page could request terms that name its victim, and a named payer would not stop that theft. |
| 2 | Order id on chain | 16 bytes, the UUID unchanged | The type holds exactly one UUID, so there is no padding rule to get wrong. The hex reads as the UUID without dashes on an explorer. |
| 3 | Purchases and sends | One struct, one pair of pay functions | The contract does the same thing for both. Kind stays on the engine's order. |
| 4 | Permit handling | Run every order check first, then try the permit, then check the allowance | Survives a copied permit. Never pulls from anyone but the caller. The contract refuses an expired order with a stale permit as expired, so the checkout page shows the real reason. |
| 5 | Event contents | All five signed fields plus payer | The engine recomputes the terms digest from the event and compares it with the stored one. A misused key cannot mark a real order paid for 1 unit. |
| 6 | Paid record | Payer address per order id | Same storage cost as a yes/no flag. It lets the engine refuse to mark an order expired when a node provider hid its payment. It never confirms a payment, because it does not say on which terms the order id was paid. |
| 7 | Deadline clock | Block time, inclusive boundary | Works during a chain halt with no outside clock. Engine and contract use the same comparison. |
| 8 | Shape source | Rust reads the Solidity interface file | One source for field names, order, and types. |
| 9 | Permit name and version | At each payment the checkout page reads the token's name and version with read-only calls, and uses the permit path only when the domain built from them equals the token's own domain separator. Otherwise it uses plain approval. | Nothing for the operator to type, the values stay current after a token upgrade, and the page never asks for a permit signature built from wrong values. |
| 10 | Retiring a contract | A one-way retire switch on the contract, flipped with the signing key. For a bug or a leaked key the operator flips it at once; for a planned key rotation, after the old contract's last deadline is finalized. The engine reads the switch at a safe block on every poll, and marks the contract row retired and alerts the operator when both node providers show it flipped. Open orders never move to the new contract. | A retired contract stops taking payments on chain, so a bug cannot keep pulling USDC from users who left an approval on it. Moving an order would give it two live signatures, so a user could pay twice. A key thief who flips the switch only blocks payments, which a stolen key can already do. |
| 11 | Payments that move no money | The contract refuses a zero amount and a caller who is the receiver | The engine would report either payment to the app as a purchase or a send while no money changed hands. Each check is one comparison on chain. |
| 12 | An order whose receiver is the contract itself | The contract refuses it. The engine also refuses to sign an order whose receiver is the checkout contract or the order's token contract. | The payment would succeed and the tokens would be stuck, because the checkout contract has no function that sends tokens out. Tokens at a token contract's own address are out of the user's and the developer's reach in the same way. The contract itself accepts a receiver equal to the token contract or to the zero address. The engine signs neither, because its wallet address type refuses the zero address and its signer refuses the token contract. USDC on Base Sepolia also refuses a transfer to the zero address and to its own address (checked 2026-12-09 with read-only calls). |
| 13 | Whether the contract checks what the receiver got | The contract reads the receiver's token balance before and after the transfer, and undoes the payment unless the balance rose by exactly the order amount. | A token that keeps a fee or moves nothing can't leave an order marked paid on chain. The check adds 3,984 gas to a payment, which is 2.4% to 4.3% of the call. That was measured with the real USDC contract on a fork of Base Sepolia at block 69,353,624. |
| 14 | A receiver that changes after the order was signed | The contract takes a payment only with a receiver check whose check time lies at most 120 seconds before the payment's block. The check names the order id, the receiver, and the check time. | Signed terms stay valid until their deadline, so a payment confirmed minutes after a stolen wallet was replaced would still reach the stolen wallet. A check of the receiver on the checkout page runs before the wallet's confirmation, and a wallet can hold that confirmation open for minutes. The receiver check in the contract bounds the gap to 120 seconds. It costs a signature of the engine at every check of the checkout page, so no payment starts while the engine cannot answer. |

## Open questions

- After V1, the operator pays gas for users and charges them an extra USDC fee, set well above the gas cost, paid to the operator. That needs a new deployment whose signed terms carry the fee and its receiver. Paying gas for users may also mean the caller is no longer the user. The pull-from-caller rule then needs a new signed field or a new entry point. Decision 1 should be revisited in that design, and the caller-is-receiver check of decision 11 with it.

## Appendix: Implementation Notes (Claude reference only)

- Synthesis (architect, arena of two candidates, cross-judge skipped because Claude Code has no non-Claude model). Both candidates converged on the same shape: five-field struct, no payer, two entry points over one internal settle step, immutable signer, OpenZeppelin EIP712 and ECDSA, try/catch permit, CEI ordering with no reentrancy guard. Base is candidate 1 (shared `ICheckout.sol` read by `sol!`, `bytes16` order id, `uint64` deadline, event with deadline, explicit `PermitFailed`, `cast`-generated vectors, private `abi` module). Grafted from candidate 2: `paidBy` address mapping instead of a bool, error payloads carrying order id, prior payer and block time, the I1..I5 invariant list with its Foundry test plan, and raw `PaymentRecord` storage before matching. Rejected from candidate 2: `bytes32` order id with a stated left alignment, `uint256` deadline, event without deadline, public `abi` module, Rust-generated vectors (self-consistent only). Updated 2026-12-09 after the safety review: retire switch, `ZeroAmount` and `CallerIsReceiver` refusals, I6, terms digest matching, app and user vocabulary. Updated 2026-12-09 after the review of the built contract: `ReceiverIsCheckout` refusal and the exact receipt check (I7, error `ReceivedAmountMismatch`). The sketch's bytes16 example for uuid `018f3a2c-7b1e-7000-8000-000000000001` had 17 bytes. The interface section has the 16-byte value `0x018f3a2c7b1e70008000000000000001`.
- EIP-712: domain `{name: "HonistCheckout", version: "1", chainId, verifyingContract}`. Order type string `OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)`. Retire type string `Retire(address checkout)`, same domain, with `checkout` set by the contract to its own address. Receiver check type string `ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)`, same domain, with `orderId` and `receiver` set by the contract from the terms it pays. Signature is 65 bytes r || s || v, v in {27, 28}, stored as `bytea(65)`.
- Contract storage: slots 0 and 1 are OpenZeppelin EIP712 string fallbacks, empty. Slot 2 is `paidBy`. Slot 3 is `retired`. `SIGNER`, the three typehashes, and `RECEIVER_CHECK_LIFETIME` are immutable or constant.
- Check order: `_accept` checks retired, paid, deadline, zero amount, caller is receiver, receiver is the contract, then signature, then the receiver check's window, then the receiver check's signature, then makes the single storage write. The window comes before the receiver check's signature because a comparison costs less than a signature recovery, so a stale check makes no `ecrecover` call. The window test is `checkedAt > block.timestamp || block.timestamp - checkedAt > RECEIVER_CHECK_LIFETIME`; the subtraction runs only when `checkedAt <= block.timestamp`, so it never underflows, and nothing is added, so a `checkedAt` near 2^64 cannot overflow. The receiver check's signature goes through OpenZeppelin 5.7.0 `ECDSA.tryRecover(bytes32, bytes)`: a length other than 65 bytes returns `InvalidSignatureLength` (no EIP-2098 64-byte form), an s above half the group order returns `InvalidSignatureS`, and a v of 0 or 1 reaches the `ecrecover` precompile unchanged, which returns address zero, so `InvalidSignature`. Each of these, and a recovered address other than `SIGNER`, reverts `InvalidReceiverCheckSignature`. `pay` then calls `_settle`. `payWithPermit` runs `_accept`, then `permit(msg.sender, this, amount, deadline, v, r, s)` in try/catch with `allowance(msg.sender, this) >= amount` as the fallback or `PermitFailed`, then `_settle`. `_settle` emits `OrderPaid`, reads `balanceOf(receiver)`, calls `safeTransferFrom(msg.sender, receiver, amount)`, reads `balanceOf(receiver)` again, and reverts `ReceivedAmountMismatch(orderId, balanceBefore, balanceAfter)` unless the second value is the first plus `amount`. The comparison subtracts only after it has ruled out a lower balance, so no input ends in an arithmetic panic.
- Terms digest: the order row stores the digest `hashOrderTerms` returns (`bytea(32)`) and the deadline as whole unix seconds. The engine signs that stored digest. Matching recomputes the digest in Rust from the decoded `OrderPaid` fields with the emitting contract's domain and compares the bytes.
- Transfer check: for each `OrderPaid` log, the engine looks among the block's logs with the same transaction hash for `Transfer` logs (topic0 `0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef`) emitted by the order's token, from the payer to the receiver. The block's log request lists the token addresses beside the checkout contract addresses, so these logs arrive with the block and the engine makes no receipt request. Each `OrderPaid` log pairs with one Transfer log whose value equals the amount and that no other `OrderPaid` log in the transaction has claimed. `_settle` emits `OrderPaid` before it calls the token, so the paired Transfer log has a higher log index. No pair means an operator alert, a `payment_held` message, no status change, and no deadline expiry while the record is live. Different logs from the two providers count as a provider disagreement.
- Stored-payer read before an expired status: `eth_call` of `paidBy(orderId)` on the order's contract at the safe block, pinned by block hash (EIP-1898), on both providers. Each order's answers stand alone: an order whose call one provider failed, or answered with bytes that are not exactly the ABI encoding of one address, stays waiting in that poll, raises `provider_unreachable` or `stored_payer_unreadable`, and is read again in a later poll, and the other orders go on. Different answers count as a provider disagreement. A nonzero answer with no live payment record for that order id and contract blocks the expired status. The engine then re-fetches that contract's `OrderPaid` logs with topic 1 equal to the order id's 32-byte word, from both providers, from the block it had processed when it created the order up to the last stored block whose time the deadline admits, in windows of `REFETCH_WINDOW_BLOCKS` (1,000 blocks). One poll re-fetches for at most `MAX_REFETCH_ORDERS_PER_POLL` (20) orders and `MAX_REFETCH_WINDOWS_PER_POLL` (100) windows, except that it always takes its first order, so an order whose range alone needs more than that many windows is fetched in a poll of its own. The engine keeps a found block only when both providers found the same blocks and the block's stored hash is the found hash, and it reads that block's logs again by its hash from both providers before it stores anything. If that re-fetch still returns no `OrderPaid` log, the order stays waiting and the operator is alerted.
- Retire event: the per-block log request has no topic filter, so it returns a checkout contract's `Retired` log like its `OrderPaid` logs, and the reader skips that log. The reader reads the switch instead. Each poll it calls `retired()` on both providers, by the hash of the safe block the expiry uses (EIP-1898), for every contract row whose `retired_at` is null and whose `deployed_block` is at or below that block. When both answer `true`, the reader sets that row's `retired_at` once, in a transaction of its own, and raises `checkout_contract_retired_on_chain`. Different answers raise `providers_disagree`, and the row stays as it is. An answer that is not exactly the ABI encoding of one `bool`, such as the empty answer of an address with no code at that block, raises `checkout_contract_unreadable`, and that row stays as it is while the other rows go on.
- Contract row check: `SIGNER()` equals the engine's signing address, `hashOrderTerms(probe)` equals the engine's digest of the same probe, keccak256 of `eth_getCode` equals the expected runtime code hash, and `retired()` returns false. The expected hash comes from the release's compiled runtime bytecode with this deployment's immutables written in at the offsets in solc's `immutableReferences` output: `SIGNER`, and OpenZeppelin EIP712's cached domain separator, chain id, `address(this)`, hashed name, hashed version, and the ShortString name and version. `contracts/script/expected-codehash.sh` builds that hash, and `contracts/script/check-codehash-anvil.sh` compares it with the code of a contract deployed on anvil. Any edit to a source file, a comment included, changes the hash, because the compiler writes a hash of the sources into the runtime code. The check runs when a row is inserted, before the row goes into use, and at start against every row in use. At start a `retired()` of true does not fail the check: the engine sets `retired_at`, alerts, and starts without a row in use for that chain.
- Vectors: `test-vectors/checkout.inputs.json` is hand-written. `generate.sh` builds `checkout.json` with `cast` only, and both `forge test` and `cargo test` assert against it.
  - Fixed inputs: chain id 84532 (Base Sepolia), contract address `0x5FbDB2315678afecb367f032d93F642f64180aa3`, and signer anvil account 0 (`0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266`). The contract address is the first contract anvil account 0 deploys, at nonce 0. Both addresses were recomputed on 2026-12-09 from the anvil test key with a local keccak256 and secp256k1 script. The Foundry tests set `vm.chainId(84532)` and place the contract at that address with `deployCodeTo`.
  - Positive cases: order id bytes16 round trip for two UUIDs, the `OrderTerms` type hash, the domain separator, the digest and signature for amount 1 and for amount 2^256 - 1, one `OrderPaid` log, three deadline boundary cases, and the `Retire` type hash, digest, and signature.
  - Receiver check: the `ReceiverCheck` type hash and the 120-second lifetime, then the struct hash, digest, and signature of three checks (the amount-1 order at check time 1700000000, and the amount-2^256 - 1 order at 1700000000 and at 2^64 - 1), and four window cases on the amount-2^256 - 1 check at 1700000000: block times 1699999999 and 1700000121 are refused, 1700000000 and 1700000120 pay. The window cases use that order because its deadline is 2^64 - 1, so the deadline never refuses them. The Foundry suite pays each check at its own check time and each window case at its block time.
  - Negative cases, each of which must fail to recover the signer: the amount-1 signature checked against the digest for chain id 1, against the digest for contract address `0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512` (anvil account 0 at nonce 1), and against the digest for amount 2. The Foundry suite also asserts that `pay` reverts `InvalidSignature` in all three.
  - Zero amount is a Foundry test that expects `ZeroAmount`, not a shared vector, because the engine never builds zero-amount terms.
- Settled by the first implementation (2026-12-09). The list of open points that stood here is closed:
  - The contract compiles with solc 0.8.28, optimizer on with 200 runs, EVM version cancun, and OpenZeppelin Contracts 5.7.0, with warnings treated as errors.
  - `SIGNER`, `paidBy`, `retired`, and `ORDER_TERMS_TYPEHASH` implement the interface's getters without an `override` keyword.
  - `forge inspect Checkout storageLayout` gives slot 0 `_nameFallback`, slot 1 `_versionFallback`, slot 2 `paidBy`, slot 3 `retired`.
  - `sol!` reads `ICheckout.sol` by path, accepts the `Retire` struct that no function takes, and yields the EIP-712 names `OrderTerms` and `Retire`. The Rust vector tests assert both type hashes.
  - Cargo rebuilds `honist-checkout` when `ICheckout.sol` changes, with no `build.rs`.
  - `Arc<dyn alloy_signer::Signer + Send + Sync>` works as the key type.
  - For the vector deployment (chain id 84532, contract `0x5FbDB2315678afecb367f032d93F642f64180aa3`, signer anvil account 0), the expected code hash equals `keccak256` of `eth_getCode` on anvil.
  - Compiler version: solc 0.8.28 has ten entries in `docs/bugs_by_version.json` of the Solidity repository (read 2026-12-09), and solc 0.8.39 has one. Built with solc 0.8.39, the contract's runtime code equals the 0.8.28 build byte for byte, apart from the 53-byte metadata tail. So none of those entries changes this contract's code, and the pin stays at 0.8.28.
  - Gas of one pay call with the real USDC contract, on a fork of Base Sepolia at block 69,353,624, each call as its own transaction, before refunds, measured before the receiver check: plain pay 96,826 to a receiver that holds USDC and 113,926 to a receiver that never held any; permit pay 153,178 and 170,278. The exact receipt check is 3,984 of each number.
- Receiver check gas, from `forge test --gas-report` with the test token `MockERC20Permit` and a contract deployed with `new`, one call each: plain pay 99,719 without the receiver check and 107,529 with it (+7,810); permit pay 148,401 and 156,295 (+7,894).
- Receiver check from the engine: the checkout page's receiver route ([requirements.md](requirements.md), appendix) signs it through `OrderSigner::for_deployment` for the order's own `checkout_contracts` row, with `checkedAt` set to the newest stored `block_fingerprints.block_time` of the order's chain minus `RECEIVER_CHECK_BACKDATE` (10 seconds). For a row whose `signer` is not the engine's key, the route answers 409 `signing_key_rotated` and signs nothing.
- Base Sepolia USDC, checked 2026-11-26: address `0x036CbD53842c5426634e7929541eC2318f3dCF7e` (Circle's USDC contract address list), chain id 84532. On chain: `name()` is `USDC`, `version()` is `2`, `decimals()` is 6. The EIP-712 domain built from `USDC` and `2` equals `DOMAIN_SEPARATOR()` (`0x71f17a3b…9818`); `USD Coin`/`2` and `USDC`/`1` do not. `eip712Domain()` (EIP-5267) reverts. The token sits behind an upgradeable proxy (implementation slot `keccak256("org.zeppelinos.proxy.implementation")` is set), so its name or version can change.
- Permit domain read (decision 9): the checkout page reads `name()`, `version()`, `DOMAIN_SEPARATOR()`, and `nonces(owner)` in the node batch of every check, which it sends at the pay click and again right before each request that sends, so the permit signature needs no request of its own. Measured 2026-11-26 in headless Chrome 158 from Seoul to `https://sepolia.base.org` (node in US East), 30 paired rounds: adding the three reads to the fee batch changed its median by +3 ms on an open connection and +0 ms on a new one, inside noise (fee batch alone 214 ms median). A separate request at click time costs 441 ms median, because the endpoint sends no `Access-Control-Max-Age` and Chrome drops the CORS preflight after 5 s (+211 ms). Three requests one after another cost 692 ms median. The scripts and raw data sat in a session scratchpad and were not kept.
