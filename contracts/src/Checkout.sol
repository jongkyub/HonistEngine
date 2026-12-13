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
/// the order's receiver in the same call.
///
/// Invariants, from docs/checkout-contract.md. Each has a fuzz or invariant test in contracts/test.
/// I1 Once per id. `paidBy[id] != address(0)` exactly when one non-reverted pay call emitted
///    `OrderPaid(id, ...)`. A later call with the same id reverts `OrderAlreadyPaid`.
/// I2 Zero balance. No function moves tokens into this contract: the only transfer goes to `terms.receiver`,
///    and a payment whose receiver is this contract is refused. So for every token,
///    `token.balanceOf(address(this))` is unchanged by every function. There is no `receive`, no `fallback`,
///    and no `payable` function. Tokens sent here by mistake are stuck forever.
/// I3 Signed terms only. Every transfer is `transferFrom(msg.sender, terms.receiver, terms.amount)` on
///    `terms.token`, with `terms` under a valid `SIGNER` signature, `terms.amount > 0`,
///    `msg.sender != terms.receiver`, and `terms.receiver != address(this)`. The caller never chooses the
///    amount, receiver, or token, and tokens leave only the caller. An allowance granted to this contract
///    can only be spent by a transaction its owner sends, against a signed order.
/// I4 Two storage writes. After construction the contract writes only `paidBy` and `retired`. `retired`
///    goes from false to true at most once and never back. `SIGNER` is immutable. There is no owner, proxy,
///    selfdestruct, pause, or upgrade path. The retire switch is the only control, and it can only stop
///    payments for good. Key rotation is a new deployment.
/// I5 One deployment per signature. The EIP-712 domain holds `block.chainid` and `address(this)`, so an
///    order signature and a retire signature are dead on every other chain and contract. A payment after
///    `terms.deadline` (by `block.timestamp`) never succeeds, so a chain halt cannot produce a late payment.
/// I6 Retired is final. Once `retire` succeeds, every `pay` and `payWithPermit` call reverts
///    `ContractRetired`, whatever its terms and signature. `Retired` is emitted exactly once, in the
///    transaction that flips the switch.
/// I7 Exact receipt. A pay call succeeds only when `token.balanceOf(terms.receiver)` after the transfer equals
///    its value before the transfer plus `terms.amount`. A token that keeps a fee, moves nothing, or moves a
///    different amount makes the call revert, and nothing is recorded.
/// I8 Fresh receiver check. A pay call succeeds only with `SIGNER`'s signature over
///    `ReceiverCheck{orderId: terms.orderId, receiver: terms.receiver, checkedAt}` on this chain and contract, and
///    only when `checkedAt <= block.timestamp <= checkedAt + RECEIVER_CHECK_LIFETIME`.
contract Checkout is ICheckout, EIP712 {
    using SafeERC20 for IERC20;

    bytes32 public constant ORDER_TERMS_TYPEHASH =
        keccak256("OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)");
    bytes32 private constant RETIRE_TYPEHASH = keccak256("Retire(address checkout)");
    bytes32 public constant RECEIVER_CHECK_TYPEHASH =
        keccak256("ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)");

    /// @notice How many seconds after its `checkedAt` a receiver check still pays. About two minutes: long enough
    /// to read and confirm a wallet request, short enough to bound how long a replaced receiver can still be paid.
    uint64 public constant RECEIVER_CHECK_LIFETIME = 120 seconds;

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

    function pay(OrderTerms calldata terms, bytes calldata signature, uint64 checkedAt, bytes calldata receiverCheck)
        external
    {
        _accept(terms, signature, checkedAt, receiverCheck);
        _settle(terms);
    }

    function payWithPermit(
        OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) external {
        _accept(terms, signature, checkedAt, receiverCheck);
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

    function hashReceiverCheck(bytes16 orderId, address receiver, uint64 checkedAt)
        external
        view
        returns (bytes32 digest)
    {
        return _receiverCheckDigest(orderId, receiver, checkedAt);
    }

    /// @dev The nine checks, then the one storage write, before any external call. A token that calls back
    /// into this contract finds the order already marked paid, so I1 holds without a reentrancy guard. The
    /// check order is fixed so a page simulating the call shows the most useful error first: an already-paid
    /// order reports OrderAlreadyPaid even after its deadline.
    function _accept(
        OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck
    ) private {
        if (retired) revert ContractRetired();
        address prior = paidBy[terms.orderId];
        if (prior != address(0)) revert OrderAlreadyPaid(terms.orderId, prior);
        // Block time is the deadline clock on purpose (decision 7), so the lint does not apply.
        // forge-lint: disable-next-line(block-timestamp)
        if (block.timestamp > terms.deadline) revert OrderExpired(terms.orderId, terms.deadline, block.timestamp);
        if (terms.amount == 0) revert ZeroAmount(terms.orderId);
        if (msg.sender == terms.receiver) revert CallerIsReceiver(terms.orderId);
        if (terms.receiver == address(this)) revert ReceiverIsCheckout(terms.orderId);
        (address recovered, ECDSA.RecoverError err,) = ECDSA.tryRecover(_digest(terms), signature);
        if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidSignature(terms.orderId);
        // Block time is the receiver check's clock too, so the lint does not apply.
        // forge-lint: disable-next-line(block-timestamp)
        if (checkedAt > block.timestamp || block.timestamp - checkedAt > RECEIVER_CHECK_LIFETIME) {
            revert ReceiverCheckOutsideWindow(terms.orderId, checkedAt, block.timestamp);
        }
        (address checkRecovered, ECDSA.RecoverError checkErr,) =
            ECDSA.tryRecover(_receiverCheckDigest(terms.orderId, terms.receiver, checkedAt), receiverCheck);
        if (checkErr != ECDSA.RecoverError.NoError || checkRecovered != SIGNER) {
            revert InvalidReceiverCheckSignature(terms.orderId);
        }
        paidBy[terms.orderId] = msg.sender;
    }

    /// @dev The only token movement in the contract. The payer is always msg.sender. The receiver's balance
    /// must rise by exactly terms.amount (I7), or the whole call reverts and the order stays unpaid.
    function _settle(OrderTerms calldata terms) private {
        // On the permit path this emit follows the permit call. A reentrant call from the token finds the
        // order already marked paid, and the engine pairs each OrderPaid with its own Transfer log, so the
        // lint does not apply.
        // forge-lint: disable-next-line(reentrancy-events)
        emit OrderPaid(terms.orderId, msg.sender, terms.receiver, terms.token, terms.amount, terms.deadline);
        uint256 balanceBefore = IERC20(terms.token).balanceOf(terms.receiver);
        IERC20(terms.token).safeTransferFrom(msg.sender, terms.receiver, terms.amount);
        uint256 balanceAfter = IERC20(terms.token).balanceOf(terms.receiver);
        // Subtracts only after ruling out a fall, and never adds, so no balance or amount can overflow here.
        if (balanceAfter < balanceBefore || balanceAfter - balanceBefore != terms.amount) {
            revert ReceivedAmountMismatch(terms.orderId, balanceBefore, balanceAfter);
        }
    }

    /// @dev EIP-712 digest. abi.encode right-pads bytes16 and left-pads uint64, which matches EIP-712
    /// encodeData. EIP712._hashTypedDataV4 rebuilds the domain separator if block.chainid changes, so
    /// a chain fork cannot replay signatures across chain ids.
    function _digest(OrderTerms calldata terms) private view returns (bytes32) {
        return _hashTypedDataV4(
            keccak256(
                abi.encode(
                    ORDER_TERMS_TYPEHASH, terms.orderId, terms.token, terms.amount, terms.receiver, terms.deadline
                )
            )
        );
    }

    /// @dev EIP-712 digest of ReceiverCheck{orderId, receiver, checkedAt} in the same domain as the terms.
    function _receiverCheckDigest(bytes16 orderId, address receiver, uint64 checkedAt) private view returns (bytes32) {
        return _hashTypedDataV4(keccak256(abi.encode(RECEIVER_CHECK_TYPEHASH, orderId, receiver, checkedAt)));
    }
}
