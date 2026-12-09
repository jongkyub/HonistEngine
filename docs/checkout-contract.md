# HonistEngine V1 checkout contract and signed order

Status: draft for review. Nothing here is implemented yet.

This doc fixes the one shape every other part of the engine depends on: the terms the engine signs for an order, the contract that checks them and moves the money, and the event the engine reads back. It builds on [requirements.md](requirements.md) and [data-model.md](data-model.md).

## What the contract does

A user pays an order by calling the checkout contract from their own wallet. The contract does one thing. It moves the exact amount of the token from the caller to the receiver named in the order, once, before the deadline, and only when the engine signed those terms. Everything else it refuses.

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

## What the contract refuses

The contract runs these checks in this order, on both ways to pay. Every check runs before the contract touches the token, so on the permit path every check also runs before the permit. The contract therefore refuses an expired order with a stale permit as expired, not as a failed permit, and the checkout page shows the real reason.

1. Retired. The retire switch has been flipped.
2. Already paid. The order id has a payer recorded on this contract.
3. Expired. The block time is past the deadline. The boundary is inclusive. With deadline 1700000000, block time 1699999999 pays, 1700000000 pays, 1700000001 is refused.
4. Zero amount. The signed amount is zero. Paying it moves no money, yet the engine would report the order as paid. The engine already refuses a zero amount when an app server asks for an order ([requirements.md](requirements.md)). The contract checks again, so that an engine bug cannot produce such a payment.
5. Caller is receiver. The wallet that calls the contract is the order's receiver. A payment from that wallet to itself moves no money, yet the engine would report it as a purchase or a send.
6. Bad signature. The signature does not recover to the engine's signing address over these terms, this chain, and this contract. A wrong key, a tampered field, a wrong chain, and malformed bytes all fail the same way.

When every check passes, the contract records the payer. On the permit path it then tries the permit. Last, it moves the money.

A caller cannot change the amount, the receiver, or the token, because the contract reads them from the signed terms only. Apart from the zero check and the receiver check above, they need no check of their own.

## How a user gives permission

Three paths from requirements decision 3, two ways to call the contract.

| Path | Wallet action | Contract call |
|---|---|---|
| 1. One confirmation | Wallet batches an exact approval and the payment in one atomic transaction (EIP-5792). | Plain pay call |
| 2. Permit | User signs a one-time permission (EIP-2612). The page sends it with the payment. | Permit pay call |
| 3. Plain approval | User sends an exact approval as its own transaction, then pays. | Plain pay call |

Both calls run every check in the refusal list first. Only then does the permit pay call try the permit, check that the allowance covers the amount, and move the money. The permit is fully determined by the order. Its owner is the caller, its spender is the contract, its value is the order amount, and its deadline is the order deadline. If someone copies the permit out of the mempool and submits it first, the permission is already in place when the payment arrives, so the payment still goes through. If the permit fails and the allowance does not cover the amount, the contract refuses the call as a failed permit. The contract never spends a permission granted by anyone other than the caller.

## What the engine reads back

The contract emits one event per paid order, in the same transaction as the transfer. The event repeats all five signed fields plus the payer. The engine reads every block from two node providers and uses a block only when both return the same contents. It keeps each such event as a payment record, but only when the event comes from one of its own checkout contracts, because any contract can emit an event with the same shape. It dedupes payment records by the log's own position, chain id, block hash and log index, as [data-model.md](data-model.md) already requires.

A payment record matches an order when all three of these hold.

1. The record comes from the checkout contract the order was signed for.
2. The record's terms digest equals the order's stored terms digest. The engine recomputes that digest from the event's five fields and the emitting contract's address and chain.
3. The same transaction holds a transfer log from the token contract that moves exactly the order's amount from the payer to the receiver. Each transfer log counts for one payment record only.

Only a matching payment record pays an order. The contract's event alone does not prove that money moved. A contract bug could emit it on a path that skips the transfer, and a token upgrade could start taking a fee on transfers. Three kinds of mismatch have their own outcomes.

- Other terms under a known order id. A record from the order's own checkout contract carries the order's id, but its terms digest differs. The signing key signed terms the engine never stored, so the key is misused. The contract has marked that order id paid, so the real payment can never go through. Once the record's block is safe, the engine marks the waiting order expired with the reason "order id used" and alerts the operator.
- No matching transfer. The terms digest matches, but the transaction holds no transfer log that moves the order's amount from the payer to the receiver. The engine alerts the operator and sends the app a `payment_held` message. The order is not paid, and it does not expire for its deadline while that record is live, so the app never offers the user a second order for money that may already have moved.
- Known order id on another contract. A record from a different checkout contract of the engine carries a known order id. The order's own contract has not marked that id paid, so the order can still be paid. The engine alerts the operator and changes nothing.

The contract also stores who paid each order id. The engine uses that stored payer for one check only. Before it marks an order expired, it reads the stored payer for that order id at the safe block that would expire the order, from both node providers. If a payer is set but the engine holds no live payment record for that order id from that contract, a node provider has hidden the event. The engine then does not mark the order expired, and fetches the contract's events up to that safe block again. If that second fetch still shows no payment event, the engine keeps the order waiting and alerts the operator.

The stored payer never confirms a payment by itself. It shows that someone paid the order id, but not on which terms. With a leaked signing key, an attacker can pay the order id on other terms and set the stored payer that way.

## What the contract never does

- Hold tokens. The only transfer is from the caller to the receiver. There is no function that receives money. Tokens sent to the contract address by mistake are stuck.
- Change. There is no owner, no admin, no proxy, no upgrade. The one exception is a one-way retire switch. A call carrying the signing key's retire signature makes every later payment revert. It cannot move money and cannot be undone. The contract emits an event when the switch is flipped. The engine reads that event together with the payment events, marks the contract row retired so that it signs no new orders for that contract, and alerts the operator. A retire the engine did not send, for example by someone who stole the signing key, is therefore noticed as soon as the engine reads its block. The signing address is fixed at deployment. Rotating the signing key means deploying a new contract. Each order records the contract it was signed for ([data-model.md](data-model.md)), so orders signed for an old contract still settle there.
- Judge tokens. The contract trusts the signer's choice of token. The engine's accepted-token list is the policy. Tokens that take a fee on transfer or call back into the sender would break "exact amount" and must never be accepted.
- Accept a payment that moves no money. The contract itself refuses a zero amount and a caller who is the receiver (refusals 4 and 5). It does not rely on the engine never signing a zero amount.

## How the engine checks a new checkout contract

The operator adds a checkout contract row for a key rotation, a contract bug fix, or a new chain. A mistyped address in that row would let the engine sign orders for a contract that is not the engine's own, and that contract could report payments that never happened. So a row goes into use only after the engine checks the deployed contract on chain.

1. The contract's signing address equals the engine's signing address.
2. The contract's digest of a fixed probe order equals the engine's own digest of it. One equal result shows that the domain name, version, chain id, contract address, type string, and field encoding all agree.
3. The hash of the contract's code equals the one expected for this engine release and this deployment.
4. The contract's retire switch has not been flipped.

The engine runs these checks when a row is added, before it signs any order for that row. It runs the first three again at every start, against every row in use, and refuses to start when one fails. A row in use whose retire switch was flipped while the engine was down does not stop the start. The engine marks that row retired, alerts the operator, and signs no orders on that chain until a new row is in use.

## Contract interface

This section is the source for the first implementation PR. Nobody has compiled the code in it yet.

### Where the contract and engine code live

| Place | Owns |
|---|---|
| `contracts/src/ICheckout.sol` | The protocol shape only: structs, events, errors, function signatures. No imports. |
| `contracts/src/Checkout.sol` | The rules: retire switch, pay-once, deadline, zero amount, caller is not receiver, signature, pull from caller only, permit tolerance. |
| `crates/honist-checkout` | The engine's half: signing orders and the retire data, the order id encoding, the terms digest, log decoding, the deadline rule. Signing goes through one signer interface that only this crate uses. By default the key stays inside a cloud key service ([requirements.md](requirements.md)). No app, order, or database concept. |
| `test-vectors/` | Expected bytes both sides must agree on, generated by a third tool (`cast`), checked by both test suites. |

Rust reads the shape straight from `ICheckout.sol` at build time, so the two sides cannot drift on field names, order, or types. Four strings are still written by hand: the two type strings in `Checkout.sol`, and the domain name and version on both sides. The shared vectors pin all four, so an edit to one side fails the other side's tests.

### ICheckout.sol declarations

```solidity
// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

/// @title ICheckout
/// @notice The whole checkout protocol shape in one file: the signed structs, the event, the errors,
/// and the external functions. Two compilers read this file. solc compiles it into Checkout.sol,
/// and the Rust crate `honist-checkout` reads it with `alloy_sol_types::sol!("../../contracts/src/ICheckout.sol")`.
/// `sol!` resolves no imports and no inheritance, so this file must stay import-free and self-contained.
/// Changing a field here changes the Rust types on the next `cargo build`, and the shared test vectors
/// in `test-vectors/checkout.json` fail both test suites until they are regenerated.
interface ICheckout {
    // The terms the engine signs for one order. Purchases and sends between users use this same
    // struct, because the contract does the same thing for both: move `amount` of `token` from the
    // caller to `receiver` once, before `deadline`.
    // EIP-712 primary type. The type string is
    // "OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)".
    // The domain is {name: "HonistCheckout", version: "1", chainId, verifyingContract}, so chain id and
    // contract address are in the signature scope through the domain separator.
    // Nothing about apps, user ids, or order kind appears here. The engine keeps those.
    struct OrderTerms {
        // The order's UUIDv7, its 16 bytes in RFC 9562 order. ABI and EIP-712 encoding put these bytes
        // in the high-order half of the 32-byte word and zero the low half (right padding).
        // Example: uuid 018f3a2c-7b1e-7000-8000-000000000001 is bytes16 0x018f3a2c7b1e70008000000000000001
        // and its 32-byte word is 0x018f3a2c7b1e7000800000000000000100000000000000000000000000000000.
        bytes16 orderId;
        // The ERC-20 the payer pays in. V1 signs only USDC on Base Sepolia.
        address token;
        // Exact amount in the token's base units (USDC has 6 decimals, so 1 USDC is 1_000_000).
        // Above zero. A zero amount reverts ZeroAmount.
        uint256 amount;
        // The developer's payout wallet for a purchase, or the receiving user's linked wallet for a send.
        // A pay call from this address reverts CallerIsReceiver.
        address receiver;
        // Last unix second at which payment is accepted. The contract accepts a payment when
        // block.timestamp <= deadline. The engine marks an order expired for its deadline only when the
        // newest safe block it has processed has a timestamp > deadline. Both sides use this one comparison.
        // With deadline 1_700_000_000: block time 1_699_999_999 pays, 1_700_000_000 pays, 1_700_000_001 reverts.
        uint64 deadline;
    }

    // What the signing key signs to retire this contract. EIP-712 primary type in the same domain as
    // OrderTerms, so a retire signature is dead on every other chain and contract. The type string is
    // "Retire(address checkout)". The contract fills `checkout` with address(this) itself, so a caller
    // passes only the signature. The field repeats the domain's verifyingContract so that whoever
    // reviews the signing request sees which contract it stops.
    struct Retire {
        address checkout;
    }

    /// @notice Emitted once per paid order, in the transaction that moves the money, just before the token transfer.
    /// @dev The event repeats every signed field so the engine can recompute the terms digest and compare it
    /// with the digest it stored for the order. The event alone does not prove the money moved, so the engine
    /// also requires a token Transfer log in the same transaction that moves `amount` from `payer` to `receiver`.
    /// The dedupe key (chain_id, block_hash, log_index) comes from the log's own metadata, not from event fields.
    /// The engine must also check the log's emitting address, since any contract can emit this signature.
    /// @param orderId The order paid. Indexed so a page or explorer can filter by order.
    /// @param payer msg.sender of the pay call, the wallet the money came from.
    /// @param receiver Same as terms.receiver. Indexed so a developer can filter by payout wallet.
    event OrderPaid(
        bytes16 indexed orderId,
        address indexed payer,
        address indexed receiver,
        address token,
        uint256 amount,
        uint64 deadline
    );

    /// @notice Emitted once, in the transaction that flips the retire switch.
    /// @dev The engine reads this log with the same request as OrderPaid. It marks the contract row retired,
    /// signs no new orders for it, and alerts the operator. This is how the engine notices a retire it did
    /// not send itself.
    event Retired();

    /// @notice Constructor got address(0) as the signer. A zero signer would accept every malformed
    /// signature, because ECDSA recovery returns address(0) on failure.
    error ZeroSigner();
    /// @notice The retire switch has been flipped. Every pay call reverts with this, and so does a second
    /// retire call. The checkout page tells the user this order can no longer be paid and sends them back
    /// to the app.
    error ContractRetired();
    /// @notice This order id was already settled by `payer`. The checkout page shows "already paid" and stops retrying.
    error OrderAlreadyPaid(bytes16 orderId, address payer);
    /// @notice block.timestamp is past terms.deadline. The checkout page sends the user back to the app for a new order.
    error OrderExpired(bytes16 orderId, uint64 deadline, uint256 blockTime);
    /// @notice terms.amount is zero. Paying it would move no money, yet the engine would report the order paid.
    error ZeroAmount(bytes16 orderId);
    /// @notice msg.sender is terms.receiver. A payment from the receiver to itself moves no money, yet the
    /// engine would report a purchase or a send.
    error CallerIsReceiver(bytes16 orderId);
    /// @notice The signature does not recover to SIGNER over these terms, this chain, and this contract.
    /// Wrong key, wrong chain or contract, tampered terms, and malformed bytes all look the same on purpose.
    error InvalidSignature(bytes16 orderId);
    /// @notice The permit call reverted and the caller's allowance to this contract is still below terms.amount.
    error PermitFailed(bytes16 orderId);
    /// @notice The signature does not recover to SIGNER over Retire{checkout: address(this)} on this chain.
    error InvalidRetireSignature();

    /// @notice Pay an order using an allowance the caller already granted to this contract.
    /// Used by two checkout paths:
    /// (1) EIP-5792 atomic batch, where the wallet runs `token.approve(checkout, amount)` and this call together.
    /// (3) Last resort, where the user first sends `token.approve(checkout, amount)` as its own transaction.
    /// @dev Pulls only from msg.sender. Reverts with ContractRetired, OrderAlreadyPaid, OrderExpired, ZeroAmount,
    /// CallerIsReceiver, or InvalidSignature, checked in that order, before any token call.
    function pay(OrderTerms calldata terms, bytes calldata signature) external;

    /// @notice Pay an order with an EIP-2612 permit signed by the caller. Checkout path (2).
    /// @dev Runs the same checks as `pay`, in the same order, before any token call, the permit included.
    /// So an expired order with a stale permit reverts OrderExpired, not PermitFailed.
    /// The permit is fully determined by the order: owner = msg.sender, spender = this contract,
    /// value = terms.amount, deadline = terms.deadline. The page must sign exactly that permit.
    /// Tolerates permit front-running: if `permit` reverts (for example because someone already
    /// submitted the same permit and used its nonce), the call continues when the allowance is
    /// already >= terms.amount, and reverts with PermitFailed otherwise.
    function payWithPermit(OrderTerms calldata terms, bytes calldata signature, uint8 v, bytes32 r, bytes32 s)
        external;

    /// @notice Flip the one-way retire switch. Afterwards every pay and payWithPermit call reverts
    /// ContractRetired, and nothing can undo it. Anyone may submit the call, but only with SIGNER's
    /// EIP-712 signature over Retire{checkout: address(this)}. Moves no tokens. Emits Retired.
    /// @dev Reverts ContractRetired when already retired, and InvalidRetireSignature when the signature is wrong.
    function retire(bytes calldata signature) external;

    /// @notice True once `retire` has succeeded. Never goes back to false.
    function retired() external view returns (bool);

    /// @notice Who paid `orderId`. address(0) means unpaid.
    /// @dev Same single storage slot as a bool. The engine reads it for one check only: before it marks an
    /// order expired, it reads this at the safe block that would expire the order. A set payer with no live
    /// payment record for the id means a node provider hid the OrderPaid log, so the engine fetches the logs
    /// again instead. This value never confirms a payment, because it does not say on which terms the id was
    /// paid. With a leaked signing key, an attacker can pay the id on other terms and set it.
    function paidBy(bytes16 orderId) external view returns (address);

    /// @notice The engine's signing address. Set once at deployment and never changeable.
    function SIGNER() external view returns (address);

    /// @notice keccak256 of the OrderTerms EIP-712 type string.
    function ORDER_TERMS_TYPEHASH() external view returns (bytes32);

    /// @notice The EIP-712 digest the engine signs for `terms` on this chain and this contract.
    /// @dev The engine calls this with a probe order before a contract row goes into use and at every start,
    /// and compares it to its own digest. One equal result proves name, version, chain id, contract address,
    /// type string, and field encoding all agree between Rust and Solidity.
    function hashOrderTerms(OrderTerms calldata terms) external view returns (bytes32 digest);
}
```

### Checkout.sol storage and check order

```solidity
// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {EIP712} from "@openzeppelin/contracts/utils/cryptography/EIP712.sol";
import {ECDSA} from "@openzeppelin/contracts/utils/cryptography/ECDSA.sol";
import {IERC20} from "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import {IERC20Permit} from "@openzeppelin/contracts/token/ERC20/extensions/IERC20Permit.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {ICheckout} from "./ICheckout.sol";

/// @title HonistEngine checkout
/// @notice Accepts one payment per engine-signed order and moves the tokens from the caller straight to
/// the order's receiver in the same call. Copy invariants I1 to I6 from docs/checkout-contract.md here.
contract Checkout is ICheckout, EIP712 {
    using SafeERC20 for IERC20;

    bytes32 public constant ORDER_TERMS_TYPEHASH =
        keccak256("OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)");
    bytes32 private constant RETIRE_TYPEHASH = keccak256("Retire(address checkout)");

    /// @notice The engine's signing address. Set in the constructor, never changeable.
    address public immutable SIGNER;

    // Storage: slots 0 and 1 are EIP712's name and version fallbacks, left empty because "HonistCheckout"
    // and "1" fit a ShortString. Slot 2 is paidBy, slot 3 is retired. Nothing else is ever written.

    /// @notice Who paid each order id. address(0) means unpaid. Written only by _accept.
    mapping(bytes16 orderId => address payer) public paidBy;

    /// @notice Written only by retire, from false to true.
    bool public retired;

    constructor(address signer) EIP712("HonistCheckout", "1") {
        if (signer == address(0)) revert ZeroSigner();
        SIGNER = signer;
    }

    function pay(OrderTerms calldata terms, bytes calldata signature) external {
        _accept(terms, signature);
        _settle(terms);
    }

    function payWithPermit(OrderTerms calldata terms, bytes calldata signature, uint8 v, bytes32 r, bytes32 s)
        external
    {
        _accept(terms, signature);
        try IERC20Permit(terms.token).permit(msg.sender, address(this), terms.amount, terms.deadline, v, r, s) {}
        catch {
            // A reverted permit is fine when its effect is already there. The common cause is someone
            // submitting the user's permit first, which uses the nonce but still sets the allowance.
            if (IERC20(terms.token).allowance(msg.sender, address(this)) < terms.amount) {
                revert PermitFailed(terms.orderId);
            }
        }
        _settle(terms);
    }

    function retire(bytes calldata signature) external {
        if (retired) revert ContractRetired();
        bytes32 digest = _hashTypedDataV4(keccak256(abi.encode(RETIRE_TYPEHASH, address(this))));
        (address recovered, ECDSA.RecoverError err,) = ECDSA.tryRecover(digest, signature);
        if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidRetireSignature();
        retired = true;
        emit Retired();
    }

    function hashOrderTerms(OrderTerms calldata terms) external view returns (bytes32 digest) {
        return _digest(terms);
    }

    /// @dev Every check, then the one storage write, before any external call. A token that calls back into
    /// this contract finds the order already marked paid, so I1 holds without a reentrancy guard. The check
    /// order is fixed so a page simulating the call shows the most useful error first: an already-paid order
    /// reports OrderAlreadyPaid even after its deadline.
    function _accept(OrderTerms calldata terms, bytes calldata signature) private {
        if (retired) revert ContractRetired();
        address prior = paidBy[terms.orderId];
        if (prior != address(0)) revert OrderAlreadyPaid(terms.orderId, prior);
        if (block.timestamp > terms.deadline) revert OrderExpired(terms.orderId, terms.deadline, block.timestamp);
        if (terms.amount == 0) revert ZeroAmount(terms.orderId);
        if (msg.sender == terms.receiver) revert CallerIsReceiver(terms.orderId);
        (address recovered, ECDSA.RecoverError err,) = ECDSA.tryRecover(_digest(terms), signature);
        if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidSignature(terms.orderId);
        paidBy[terms.orderId] = msg.sender;
    }

    /// @dev The only token movement in the contract. The payer is always msg.sender.
    function _settle(OrderTerms calldata terms) private {
        emit OrderPaid(terms.orderId, msg.sender, terms.receiver, terms.token, terms.amount, terms.deadline);
        IERC20(terms.token).safeTransferFrom(msg.sender, terms.receiver, terms.amount);
    }

    /// @dev EIP-712 digest. abi.encode right-pads bytes16 and left-pads uint64, which matches EIP-712
    /// encodeData. EIP712._hashTypedDataV4 rebuilds the domain separator if block.chainid changes, so
    /// a chain fork cannot replay signatures across chain ids.
    function _digest(OrderTerms calldata terms) private view returns (bytes32) {
        return _hashTypedDataV4(
            keccak256(
                abi.encode(ORDER_TERMS_TYPEHASH, terms.orderId, terms.token, terms.amount, terms.receiver, terms.deadline)
            )
        );
    }
}
```

### Checkout contract invariants

Each invariant gets a Foundry fuzz or invariant test in `contracts/test`.

- **I1 Once per id.** `paidBy[id] != address(0)` exactly when one non-reverted pay call emitted `OrderPaid(id, ...)`. A later call with the same id reverts `OrderAlreadyPaid`.
- **I2 Zero balance.** For every token, `token.balanceOf(address(this))` is unchanged by every function. No path names `address(this)` as a transfer destination. There is no `receive`, no `fallback`, and no `payable` function. Tokens sent here by mistake are stuck forever.
- **I3 Signed terms only.** Every transfer is `transferFrom(msg.sender, terms.receiver, terms.amount)` on `terms.token`, with `terms` under a valid `SIGNER` signature, `terms.amount > 0`, and `msg.sender != terms.receiver`. The caller never chooses the amount, receiver, or token, and tokens leave only the caller. An allowance granted to this contract can only be spent by a transaction its owner sends, against a signed order.
- **I4 Two storage writes.** After construction the contract writes only `paidBy` and `retired`. `retired` goes from false to true at most once and never back. `SIGNER` is immutable. There is no owner, proxy, selfdestruct, pause, or upgrade path. The retire switch is the only control, and it can only stop payments for good. Key rotation is a new deployment.
- **I5 One deployment per signature.** The EIP-712 domain holds `block.chainid` and `address(this)`, so an order signature and a retire signature are dead on every other chain and contract. A payment after `terms.deadline` (by `block.timestamp`) never succeeds, so a chain halt cannot produce a late payment.
- **I6 Retired is final.** Once `retire` succeeds, every `pay` and `payWithPermit` call reverts `ContractRetired`, whatever its terms and signature. `Retired` is emitted exactly once, in the transaction that flips the switch.

## Decisions

| # | Decision | Choice | Why |
|---|---|---|---|
| 1 | Who may pay an order | Anyone holding the signed terms, from their own wallet, unless that wallet is the receiver. Purchases and sends alike. The engine passes the payer's address to the app. | The engine does not know the paying wallet when the app creates the order. Binding a payer would force wallet linking before every purchase and every send. A payer check on sends cannot stop two users working together, because the sender can link a wallet the receiver controls. Paying someone else's order only benefits the receiver. |
| 2 | Order id on chain | 16 bytes, the UUID unchanged | The type holds exactly one UUID, so there is no padding rule to get wrong. The hex reads as the UUID without dashes on an explorer. |
| 3 | Purchases and sends | One struct, one pair of pay functions | The contract does the same thing for both. Kind stays on the engine's order. |
| 4 | Permit handling | Run every order check first, then try the permit, then check the allowance | Survives a copied permit. Never pulls from anyone but the caller. The contract refuses an expired order with a stale permit as expired, so the checkout page shows the real reason. |
| 5 | Event contents | All five signed fields plus payer | The engine recomputes the terms digest from the event and compares it with the stored one. A misused key cannot mark a real order paid for 1 unit. |
| 6 | Paid record | Payer address per order id | Same storage cost as a yes/no flag. It lets the engine refuse to mark an order expired when a node provider hid its payment. It never confirms a payment, because it does not say on which terms the order id was paid. |
| 7 | Deadline clock | Block time, inclusive boundary | Works during a chain halt with no outside clock. Engine and contract use the same comparison. |
| 8 | Shape source | Rust reads the Solidity interface file | One source for field names, order, and types. |
| 9 | Permit name and version | At each payment the checkout page reads the token's name and version with read-only calls, and uses the permit path only when the domain built from them equals the token's own domain separator. Otherwise it uses plain approval. | Nothing for the operator to type, the values stay current after a token upgrade, and the page never asks for a permit signature built from wrong values. |
| 10 | Retiring a contract | A one-way retire switch on the contract, flipped with the signing key. For a bug or a leaked key the operator flips it at once; for a planned key rotation, after the old contract's last deadline is finalized. The contract emits an event when the switch is flipped, and the engine marks the contract row retired from that event and alerts the operator. Open orders never move to the new contract. | A retired contract stops taking payments on chain, so a bug cannot keep pulling USDC from users who left an approval on it. Moving an order would give it two live signatures, so a user could pay twice. A key thief who flips the switch only blocks payments, which a stolen key can already do. |
| 11 | Payments that move no money | The contract refuses a zero amount and a caller who is the receiver | The engine would report either payment to the app as a purchase or a send while no money changed hands. Each check is one comparison on chain. |

## Open questions

- After V1, the operator pays gas for users and charges them an extra USDC fee, set well above the gas cost, paid to the operator. That needs a new deployment whose signed terms carry the fee and its receiver. Paying gas for users may also mean the caller is no longer the user. The pull-from-caller rule then needs a new signed field or a new entry point. Decision 1 should be revisited in that design, and the caller-is-receiver check of decision 11 with it.

## Appendix: Implementation Notes (Claude reference only)

- Synthesis (architect, arena of two candidates, cross-judge skipped because Claude Code has no non-Claude model). Both candidates converged on the same shape: five-field struct, no payer, two entry points over one internal settle step, immutable signer, OpenZeppelin EIP712 and ECDSA, try/catch permit, CEI ordering with no reentrancy guard. Base is candidate 1 (shared `ICheckout.sol` read by `sol!`, `bytes16` order id, `uint64` deadline, event with deadline, explicit `PermitFailed`, `cast`-generated vectors, private `abi` module). Grafted from candidate 2: `paidBy` address mapping instead of a bool, error payloads carrying order id, prior payer and block time, the I1..I5 invariant list with its Foundry test plan, and raw `PaymentRecord` storage before matching. Rejected from candidate 2: `bytes32` order id with a stated left alignment, `uint256` deadline, event without deadline, public `abi` module, Rust-generated vectors (self-consistent only). Updated 2026-12-09 after the safety review: retire switch, `ZeroAmount` and `CallerIsReceiver` refusals, I6, terms digest matching, app and user vocabulary. The sketch's bytes16 example for uuid `018f3a2c-7b1e-7000-8000-000000000001` had 17 bytes. The interface section has the 16-byte value `0x018f3a2c7b1e70008000000000000001`.
- EIP-712: domain `{name: "HonistCheckout", version: "1", chainId, verifyingContract}`. Order type string `OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)`. Retire type string `Retire(address checkout)`, same domain, with `checkout` set by the contract to its own address. Signature is 65 bytes r || s || v, v in {27, 28}, stored as `bytea(65)`.
- Contract storage: slots 0 and 1 are OpenZeppelin EIP712 string fallbacks, empty. Slot 2 is `paidBy`. Slot 3 is `retired`. `SIGNER` and the two typehashes are immutable or constant.
- Check order: `_accept` checks retired, paid, deadline, zero amount, caller is receiver, then signature, then makes the single storage write. `pay` then calls `_settle`. `payWithPermit` runs `_accept`, then `permit(msg.sender, this, amount, deadline, v, r, s)` in try/catch with `allowance(msg.sender, this) >= amount` as the fallback or `PermitFailed`, then `_settle`. `_settle` emits `OrderPaid`, then calls `safeTransferFrom(msg.sender, receiver, amount)`.
- Terms digest: the order row stores the digest `hashOrderTerms` returns (`bytea(32)`) and the deadline as whole unix seconds. The engine signs that stored digest. Matching recomputes the digest in Rust from the decoded `OrderPaid` fields with the emitting contract's domain and compares the bytes.
- Transfer check: for each `OrderPaid` log, the engine reads the transaction's receipt with `eth_getTransactionReceipt` from both providers and looks for `Transfer` logs (topic0 `0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef`) emitted by the order's token, from the payer to the receiver. Each `OrderPaid` log pairs with one Transfer log whose value equals the amount and that no other `OrderPaid` log in the transaction has claimed. `_settle` emits `OrderPaid` before it calls the token, so the paired Transfer log has a higher log index. No pair means an operator alert, a `payment_held` message, no status change, and no deadline expiry while the record is live. Different receipts from the two providers count as a provider disagreement.
- Stored-payer read before an expired status: `eth_call` of `paidBy(orderId)` on the order's contract at the safe block, pinned by block hash (EIP-1898), on both providers. Different answers count as a provider disagreement. A nonzero answer with no live payment record for that order id and contract blocks the expired status. The engine then re-fetches that contract's `OrderPaid` logs with topic 1 equal to the order id's 32-byte word, from both providers, from the block it had processed when it created the order up to the safe block. If that re-fetch still returns no `OrderPaid` log, the order stays waiting and the operator is alerted.
- Retire event: the per-block log request for the checkout contract addresses asks for two topic0 values, `OrderPaid` and `Retired`. On a `Retired` log from a contract row, the engine sets that row's `retired_at` in the same block transaction and alerts the operator.
- Contract row check: `SIGNER()` equals the engine's signing address, `hashOrderTerms(probe)` equals the engine's digest of the same probe, keccak256 of `eth_getCode` equals the expected runtime code hash, and `retired()` returns false. The expected hash comes from the release's compiled runtime bytecode with this deployment's immutables written in at the offsets in solc's `immutableReferences` output: `SIGNER`, and OpenZeppelin EIP712's cached domain separator, chain id, `address(this)`, hashed name, hashed version, and the ShortString name and version. The check runs when a row is inserted, before the row goes into use, and at start against every row in use. At start a `retired()` of true does not fail the check: the engine sets `retired_at`, alerts, and starts without a row in use for that chain.
- Vectors: `test-vectors/checkout.inputs.json` is hand-written. `generate.sh` builds `checkout.json` with `cast` only, and both `forge test` and `cargo test` assert against it.
  - Fixed inputs: chain id 84532 (Base Sepolia), contract address `0x5FbDB2315678afecb367f032d93F642f64180aa3`, and signer anvil account 0 (`0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266`). The contract address is the first contract anvil account 0 deploys, at nonce 0. Both addresses were recomputed on 2026-12-09 from the anvil test key with a local keccak256 and secp256k1 script. The Foundry tests set `vm.chainId(84532)` and place the contract at that address with `deployCodeTo`.
  - Positive cases: order id bytes16 round trip for two UUIDs, the `OrderTerms` type hash, the domain separator, the digest and signature for amount 1 and for amount 2^256 - 1, one `OrderPaid` log, three deadline boundary cases, and the `Retire` type hash, digest, and signature.
  - Negative cases, each of which must fail to recover the signer: the amount-1 signature checked against the digest for chain id 1, against the digest for contract address `0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512` (anvil account 0 at nonce 1), and against the digest for amount 2. The Foundry suite also asserts that `pay` reverts `InvalidSignature` in all three.
  - Zero amount is a Foundry test that expects `ZeroAmount`, not a shared vector, because the engine never builds zero-amount terms.
- Unverified, to settle by prototype in the first implementation step:
  - Nothing in the interface section has been compiled. Foundry is not installed on the machine that wrote it.
  - Whether `SIGNER` (public immutable), `paidBy` and `retired` (public state), and `ORDER_TERMS_TYPEHASH` (public constant) implement the interface's getters without an `override` keyword under solc 0.8.28.
  - The storage slots above (`forge inspect Checkout storageLayout`).
  - The retire type `Retire(address checkout)`, chosen for this doc without review, and whether `sol!` accepts a struct that no function takes and derives that type string from it.
  - The expected code hash built from the compiled runtime bytecode with the immutables filled in.
  - `sol!` on a file path with a struct declared inside an interface yields the EIP-712 name `OrderTerms`.
  - Cargo rebuild tracking for that file (fallback `build.rs` with `rerun-if-changed`).
  - `Arc<dyn alloy_signer::Signer>` object safety (fallback: generic `S: Signer`).
  - The per-field event gas (guess 256 gas per data word, unmeasured).
- Base Sepolia USDC, checked 2026-11-26: address `0x036CbD53842c5426634e7929541eC2318f3dCF7e` (Circle's USDC contract address list), chain id 84532. On chain: `name()` is `USDC`, `version()` is `2`, `decimals()` is 6. The EIP-712 domain built from `USDC` and `2` equals `DOMAIN_SEPARATOR()` (`0x71f17a3b…9818`); `USD Coin`/`2` and `USDC`/`1` do not. `eip712Domain()` (EIP-5267) reverts. The token sits behind an upgradeable proxy (implementation slot `keccak256("org.zeppelinos.proxy.implementation")` is set), so its name or version can change.
- Permit domain read (decision 9): put `name()`, `version()` and `DOMAIN_SEPARATOR()` in the same JSON-RPC batch as the fee estimate the page sends on load, and read `nonces(owner)` in one batch when the wallet connects, so no RPC round trip sits between the pay click and the signature popup. Measured 2026-11-26 in headless Chrome 158 from Seoul to `https://sepolia.base.org` (node in US East), 30 paired rounds: adding the three reads to the fee batch changed its median by +3 ms on an open connection and +0 ms on a new one, inside noise (fee batch alone 214 ms median). A separate request at click time costs 441 ms median, because the endpoint sends no `Access-Control-Max-Age` and Chrome drops the CORS preflight after 5 s (+211 ms). Three requests one after another cost 692 ms median. The scripts and raw data sat in a session scratchpad and were not kept.
- First implementation step: write `ICheckout.sol` from the interface section, `generate.sh` with its first `checkout.json`, and the two vector tests, so both suites fail red against a `Checkout.sol` whose bodies revert `NotImplemented`. Then fill in the bodies from the interface section.
