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
        // A pay call from this address reverts CallerIsReceiver. Terms naming the checkout contract itself
        // revert ReceiverIsCheckout.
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

    // What the engine signs just before a payment to say that, at chain time `checkedAt`, it held `receiver` as the
    // current receiver of order `orderId`. EIP-712 primary type in the same domain as OrderTerms, signed by the same key. The
    // type string is "ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)". A pay call passes only
    // `checkedAt` and the signature. The contract fills `orderId` and `receiver` from the terms it pays, so a caller
    // cannot pair a check with another order or another receiver.
    struct ReceiverCheck {
        // The order's id, the same bytes16 as OrderTerms.orderId.
        bytes16 orderId;
        // The receiver the engine held as current, the same address as OrderTerms.receiver.
        address receiver;
        // Unix second at which the engine checked the receiver: the timestamp of the newest block it had stored, which
        // is never ahead of the block that holds the payment. The contract accepts a payment when
        // checkedAt <= block.timestamp and block.timestamp - checkedAt <= RECEIVER_CHECK_LIFETIME.
        // With checkedAt 1_700_000_000: block time 1_699_999_999 reverts, 1_700_000_000 pays, 1_700_000_120 pays,
        // 1_700_000_121 reverts.
        uint64 checkedAt;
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
    /// @notice terms.receiver is this checkout contract. The contract has no function that moves tokens out,
    /// so a payment to it would leave the tokens stuck forever.
    error ReceiverIsCheckout(bytes16 orderId);
    /// @notice The signature does not recover to SIGNER over these terms, this chain, and this contract.
    /// Wrong key, wrong chain or contract, tampered terms, and malformed bytes all look the same on purpose.
    error InvalidSignature(bytes16 orderId);
    /// @notice The permit call reverted and the caller's allowance to this contract is still below terms.amount.
    error PermitFailed(bytes16 orderId);
    /// @notice The receiver's balance of terms.token did not rise by exactly terms.amount across the transfer:
    /// the token kept a fee, moved nothing, or moved another amount. The whole call reverts, so the order stays
    /// unpaid. The two balances are the receiver's, read just before and just after the transferFrom call.
    error ReceivedAmountMismatch(bytes16 orderId, uint256 balanceBefore, uint256 balanceAfter);
    /// @notice The signature does not recover to SIGNER over Retire{checkout: address(this)} on this chain.
    error InvalidRetireSignature();
    /// @notice The receiver check lies outside its window: `checkedAt` is after the block time, or more than
    /// RECEIVER_CHECK_LIFETIME seconds before it.
    error ReceiverCheckOutsideWindow(bytes16 orderId, uint64 checkedAt, uint256 blockTime);
    /// @notice The receiver check's signature does not recover to SIGNER over
    /// ReceiverCheck{orderId: terms.orderId, receiver: terms.receiver, checkedAt}, this chain, and this contract.
    /// Wrong key, another order's check, another receiver, another checkedAt, and malformed bytes all look the same
    /// on purpose.
    error InvalidReceiverCheckSignature(bytes16 orderId);

    /// @notice Pay an order using an allowance the caller already granted to this contract.
    /// Used by two checkout paths:
    /// (1) EIP-5792 atomic batch, where the wallet runs `token.approve(checkout, amount)` and this call together.
    /// (3) Last resort, where the user first sends `token.approve(checkout, amount)` as its own transaction.
    /// @dev Pulls only from msg.sender. Before any token call, checks in this order and reverts with the first that
    /// fails: ContractRetired, OrderAlreadyPaid, OrderExpired, ZeroAmount, CallerIsReceiver, ReceiverIsCheckout,
    /// InvalidSignature, ReceiverCheckOutsideWindow, InvalidReceiverCheckSignature. Then it records the payer.
    /// After the transfer, reverts ReceivedAmountMismatch unless the receiver's balance rose by exactly terms.amount.
    /// @param signature SIGNER's EIP-712 signature over `terms`, 65 bytes r || s || v.
    /// @param checkedAt The `checkedAt` of the engine's receiver check for this order.
    /// @param receiverCheck SIGNER's EIP-712 signature over
    /// ReceiverCheck{orderId: terms.orderId, receiver: terms.receiver, checkedAt}, 65 bytes r || s || v.
    function pay(OrderTerms calldata terms, bytes calldata signature, uint64 checkedAt, bytes calldata receiverCheck)
        external;

    /// @notice Pay an order with an EIP-2612 permit signed by the caller. Checkout path (2).
    /// @dev Runs the same nine checks as `pay`, in the same order, before any token call, the permit included.
    /// So an expired order with a stale permit reverts OrderExpired, not PermitFailed.
    /// The permit is fully determined by the order: owner = msg.sender, spender = this contract,
    /// value = terms.amount, deadline = terms.deadline. The page must sign exactly that permit.
    /// Tolerates permit front-running: if `permit` reverts (for example because someone already
    /// submitted the same permit and used its nonce), the call continues when the allowance is
    /// already >= terms.amount, and reverts with PermitFailed otherwise.
    function payWithPermit(
        OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) external;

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

    /// @notice keccak256 of the ReceiverCheck EIP-712 type string.
    function RECEIVER_CHECK_TYPEHASH() external view returns (bytes32);

    /// @notice How many seconds after its `checkedAt` a receiver check still pays: 120.
    function RECEIVER_CHECK_LIFETIME() external view returns (uint64);

    /// @notice The EIP-712 digest the engine signs for a receiver check on this chain and this contract.
    /// @dev One result equal to the engine's own digest of the same three values proves that the type string and
    /// field encoding agree between Rust and Solidity, as `hashOrderTerms` does for the terms.
    function hashReceiverCheck(bytes16 orderId, address receiver, uint64 checkedAt)
        external
        view
        returns (bytes32 digest);
}
