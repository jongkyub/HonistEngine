// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {CommonBase} from "forge-std/Base.sol";
import {StdCheats} from "forge-std/StdCheats.sol";
import {StdUtils} from "forge-std/StdUtils.sol";
import {Vm} from "forge-std/Vm.sol";
import {Checkout} from "../../src/Checkout.sol";
import {ICheckout} from "../../src/ICheckout.sol";
import {CheckoutSpec} from "./CheckoutSpec.sol";
import {MockERC20Permit, SKEW, SkewedToken} from "./Tokens.sol";

/// @notice Drives a Checkout with random payments, permits, approvals, retires, mistaken token and ether
/// sends, and clock moves. Payments use an honest token or a token that keeps a fee on every transfer. It
/// records what an outside observer sees (logs, balances, storage writes, revert data) in ghost variables
/// that the invariant tests check after every call, and counts what each run did,
/// so a run that never pays or never refuses fails at its end. The handler never reverts on a finding,
/// because the invariant runner ignores handler reverts.
contract CheckoutHandler is CommonBase, StdCheats, StdUtils {
    /// What a pay attempt gets wrong on purpose. Expired, zero-amount, and already-paid attempts come from
    /// the deadline, amount, and order id draws instead.
    enum Fault {
        None,
        ForeignSignature,
        CallerIsReceiver,
        ReceiverIsCheckout,
        ReceiverCheckOutsideWindow,
        ForeignReceiverCheck
    }

    /// One pay attempt as the handler built it.
    struct Attempt {
        ICheckout.OrderTerms terms;
        address caller;
        uint256 callerKey;
        Fault fault;
        bytes signature;
        uint64 checkedAt;
        bytes receiverCheck;
    }

    uint256 public constant PAYER_COUNT = 3;
    uint256 public constant RECEIVER_COUNT = 2;
    // 1,000,000 USDC in base units (6 decimals), per payer and for the victim.
    uint256 public constant FUNDS = 1e12;
    uint256 public constant VICTIM_FUNDS = FUNDS;
    uint256 public constant MAX_AMOUNT = FUNDS / 1_000;
    // Deadlines fall between this long before and this long after the current block time.
    uint256 public constant DEADLINE_PAST_WINDOW = 10 minutes;
    uint256 public constant DEADLINE_FUTURE_WINDOW = 30 minutes;
    uint256 public constant MAX_WARP = 20 minutes;
    // A fault draw below HONEST_DRAWS is an honest attempt, and each draw above it picks one Fault. Five
    // honest draws in ten keep payments coming on both pay paths in every run.
    uint256 public constant HONEST_DRAWS = 5;
    uint256 public constant FAULT_DRAWS = HONEST_DRAWS + uint256(type(Fault).max);
    // A foreign signature comes from the wrong key, the caller's key, or the receiver's key.
    uint256 public constant FOREIGN_SIGNERS = 3;
    // A foreign receiver check is the wrong key's check of this order, or the engine's check of another order id, or
    // of the other receiver.
    uint256 public constant FOREIGN_CHECKS = 3;
    // An honest receiver check was signed up to RECEIVER_CHECK_LIFETIME seconds before the block time. One outside
    // its window was signed up to this many seconds too early or too late.
    uint256 public constant MAX_CHECK_MISS = 10 minutes;
    // One pay attempt in this many names an order id the handler tried before, so paid ids come back.
    uint256 public constant REUSED_ID_ONE_IN = 4;
    // In a campaign that may retire, one retire call in this many carries the engine's signature.
    uint256 public constant RETIRE_SIGNED_ONE_IN = 4;
    // One pay attempt or approval in this many uses the fee-keeping token, so most payments still go through.
    uint256 public constant FEE_TOKEN_ONE_IN = 4;
    uint256 public constant MAX_ETHER = 1 ether;
    uint256 public constant ETHER_CALL_KINDS = 3;
    bytes16 public constant ETHER_ORDER_ID = bytes16(keccak256("order sent with ether"));

    Checkout public immutable checkout;
    MockERC20Permit public immutable token;
    // Keeps SKEW of every transfer, so every payment in it must revert ReceivedAmountMismatch.
    SkewedToken public immutable feeToken;
    uint256 private immutable signerKey;
    uint256 private immutable wrongKey;
    // False for a campaign that must keep the contract taking payments: its retire calls never carry the
    // engine's signature.
    bool public immutable mayRetire;

    // Every order id a pay attempt has named, in first-use order.
    bytes16[] public orderIds;
    address[] public payers;
    uint256[] private payerKeys;
    address[] public receivers;
    uint256[] private receiverKeys;
    address public immutable victim;

    // Ghosts, I1.
    bool public oncePerIdBroken;
    bool public alreadyPaidRefusalWrong;
    // Ghosts, I2.
    uint256 public tokensSentByMistake;
    bool public etherAccepted;
    // Ghosts, I3.
    bool public refusalSkipped;
    bool public refusalWrong;
    bool public transferNotAsSigned;
    // Ghosts, I4.
    bool public unexpectedSlotWritten;
    bool public retiredSeen;
    bool public retiredWentBack;
    bool public retireAcceptedWrongly;
    // Ghosts, I6.
    uint256 public retiredLogCount;
    bool public paidAfterRetired;
    bool public retiredRefusalWrong;
    // Ghosts, I7.
    bool public receiptNotExact;
    bool public receiptRefusalWrong;
    // Counters the invariant tests check at the end of each run.
    uint256 public payPathPayments;
    uint256 public permitPathPayments;
    uint256 public refusals;
    uint256 public checkoutReceiverAttempts;
    uint256 public attemptsWhileRetired;
    uint256 public shortReceiptRefusals;
    uint256 public receiverCheckRefusals;

    constructor(Checkout checkout_, MockERC20Permit token_, uint256 signerKey_, uint256 wrongKey_, bool mayRetire_) {
        checkout = checkout_;
        token = token_;
        signerKey = signerKey_;
        wrongKey = wrongKey_;
        mayRetire = mayRetire_;
        feeToken = new SkewedToken(SkewedToken.Skew.KeepsFee);
        for (uint256 i = 0; i < PAYER_COUNT; i++) {
            (address payer, uint256 key) = makeAddrAndKey(string.concat("payer ", vm.toString(i)));
            payers.push(payer);
            payerKeys.push(key);
            token.mint(payer, FUNDS);
            feeToken.mint(payer, FUNDS);
        }
        for (uint256 i = 0; i < RECEIVER_COUNT; i++) {
            (address receiver, uint256 key) = makeAddrAndKey(string.concat("receiver ", vm.toString(i)));
            receivers.push(receiver);
            receiverKeys.push(key);
        }
        // The victim approved the checkout for everything and never sends a transaction.
        victim = makeAddr("victim");
        MockERC20Permit[2] memory pool = [token, feeToken];
        for (uint256 i = 0; i < pool.length; i++) {
            pool[i].mint(victim, VICTIM_FUNDS);
            vm.prank(victim);
            pool[i].approve(address(checkout), type(uint256).max);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Actions
    // ---------------------------------------------------------------------------------------------

    /// @param approveFirst The payer approves exactly the amount first, as a wallet batch or a plain
    /// approval does. Otherwise only an earlier approval can cover it.
    function pay(
        uint256 idSeed,
        uint256 actorSeed,
        uint256 amount,
        uint256 deadlineSeed,
        uint256 faultSeed,
        uint256 tokenSeed,
        bool approveFirst
    ) external {
        Attempt memory attempt = _order(idSeed, actorSeed, amount, deadlineSeed, faultSeed, tokenSeed);
        if (approveFirst) {
            vm.prank(attempt.caller);
            MockERC20Permit(attempt.terms.token).approve(address(checkout), attempt.terms.amount);
        }
        _attempt(
            attempt,
            abi.encodeCall(ICheckout.pay, (attempt.terms, attempt.signature, attempt.checkedAt, attempt.receiverCheck)),
            false
        );
    }

    function payWithPermit(
        uint256 idSeed,
        uint256 actorSeed,
        uint256 amount,
        uint256 deadlineSeed,
        uint256 faultSeed,
        uint256 tokenSeed,
        bool permitSigned,
        bool permitFrontRun
    ) external {
        Attempt memory attempt = _order(idSeed, actorSeed, amount, deadlineSeed, faultSeed, tokenSeed);
        ICheckout.OrderTerms memory terms = attempt.terms;
        MockERC20Permit permitToken = MockERC20Permit(terms.token);
        address owner = attempt.caller;
        uint8 v = 27;
        bytes32 r = bytes32(uint256(1));
        bytes32 s = bytes32(uint256(1));
        if (permitSigned) {
            bytes32 digest = CheckoutSpec.permitDigest(
                permitToken.DOMAIN_SEPARATOR(), owner, address(checkout), terms, permitToken.nonces(owner)
            );
            (v, r, s) = vm.sign(attempt.callerKey, digest);
            if (permitFrontRun) {
                try permitToken.permit(owner, address(checkout), terms.amount, terms.deadline, v, r, s) {} catch {}
            }
        }
        _attempt(
            attempt,
            abi.encodeCall(
                ICheckout.payWithPermit, (terms, attempt.signature, attempt.checkedAt, attempt.receiverCheck, v, r, s)
            ),
            true
        );
    }

    function approve(uint256 actorSeed, uint256 amount, uint256 tokenSeed) external {
        address payer = payers[actorSeed % PAYER_COUNT];
        vm.prank(payer);
        _poolToken(tokenSeed).approve(address(checkout), _bound(amount, 0, MAX_AMOUNT));
    }

    function retire(uint256 actorSeed, uint256 signSeed) external {
        bool engineSigned = mayRetire && signSeed % RETIRE_SIGNED_ONE_IN == 0;
        bytes memory signature = CheckoutSpec.sign(
            engineSigned ? signerKey : wrongKey, CheckoutSpec.retireDigest(vm.getChainId(), address(checkout))
        );
        bool wasRetired = checkout.retired();

        vm.recordLogs();
        vm.record();
        vm.prank(payers[actorSeed % PAYER_COUNT]);
        (bool ok,) = address(checkout).call(abi.encodeCall(ICheckout.retire, (signature)));
        _checkWrites(bytes32(CheckoutSpec.RETIRED_SLOT));
        Vm.Log[] memory logs = vm.getRecordedLogs();

        if (ok) {
            _countRetiredLogs(logs);
            if (wasRetired || !engineSigned) retireAcceptedWrongly = true;
        }
        _trackRetired();
    }

    function sendTokensByMistake(uint256 amount) external {
        amount = _bound(amount, 1, MAX_AMOUNT);
        token.mint(address(this), amount);
        token.transfer(address(checkout), amount);
        tokensSentByMistake += amount;
    }

    function sendEther(uint256 amount, uint256 kind) external {
        amount = _bound(amount, 1, MAX_ETHER);
        vm.deal(address(this), amount);
        bytes memory data;
        uint256 which = kind % ETHER_CALL_KINDS;
        if (which == 1) {
            ICheckout.OrderTerms memory terms = ICheckout.OrderTerms({
                orderId: ETHER_ORDER_ID,
                token: address(token),
                amount: 1,
                receiver: receivers[0],
                deadline: uint64(block.timestamp)
            });
            // forge-lint: disable-next-line(unsafe-typecast)
            uint64 checkedAt = uint64(block.timestamp);
            data = abi.encodeCall(
                ICheckout.pay, (terms, _sign(signerKey, terms), checkedAt, _signCheck(signerKey, terms, checkedAt))
            );
        } else if (which == 2) {
            data = abi.encodeWithSelector(bytes4(uint32(kind)));
        }
        (bool ok,) = address(checkout).call{value: amount}(data);
        if (ok) etherAccepted = true;
    }

    function warp(uint256 seconds_) external {
        vm.warp(block.timestamp + _bound(seconds_, 1, MAX_WARP));
    }

    // ---------------------------------------------------------------------------------------------
    // Observation
    // ---------------------------------------------------------------------------------------------

    function _attempt(Attempt memory attempt, bytes memory callData, bool viaPermit) private {
        ICheckout.OrderTerms memory terms = attempt.terms;
        bool wasRetired = checkout.retired();
        address priorPayer = checkout.paidBy(terms.orderId);
        bytes memory expected = _expectedRefusal(attempt, wasRetired, priorPayer);
        uint256 callerBefore = MockERC20Permit(terms.token).balanceOf(attempt.caller);
        uint256 receiverBefore = MockERC20Permit(terms.token).balanceOf(terms.receiver);

        vm.recordLogs();
        vm.record();
        vm.prank(attempt.caller);
        (bool ok, bytes memory err) = address(checkout).call(callData);
        _checkWrites(CheckoutSpec.paidBySlot(terms.orderId));
        Vm.Log[] memory logs = vm.getRecordedLogs();

        if (wasRetired) attemptsWhileRetired++;
        if (terms.receiver == address(checkout)) checkoutReceiverAttempts++;
        if (ok) {
            if (viaPermit) permitPathPayments++;
            else payPathPayments++;
            _checkPaidOnce(attempt, priorPayer, logs);
            _countRetiredLogs(logs);
            if (wasRetired) paidAfterRetired = true;
            if (expected.length != 0) refusalSkipped = true;
            _checkTransfer(attempt, callerBefore, receiverBefore);
        } else {
            refusals++;
            _checkReceiptRefusal(terms, err, receiverBefore);
            bool checkFault =
                attempt.fault == Fault.ReceiverCheckOutsideWindow || attempt.fault == Fault.ForeignReceiverCheck;
            if (checkFault && expected.length != 0 && keccak256(err) == keccak256(expected)) receiverCheckRefusals++;
            // An honest attempt can still fail in the token, for a short allowance or a failed permit.
            if (expected.length != 0 && keccak256(err) != keccak256(expected)) {
                if (wasRetired) retiredRefusalWrong = true;
                else if (priorPayer != address(0)) alreadyPaidRefusalWrong = true;
                else refusalWrong = true;
            }
        }
        _trackRetired();
    }

    /// I3 and I7 for one accepted payment: the caller lost exactly the amount, and the receiver's balance rose
    /// by exactly the amount.
    function _checkTransfer(Attempt memory attempt, uint256 callerBefore, uint256 receiverBefore) private {
        MockERC20Permit paidIn = MockERC20Permit(attempt.terms.token);
        uint256 amount = attempt.terms.amount;
        bool receiptExact = paidIn.balanceOf(attempt.terms.receiver) == receiverBefore + amount;
        if (paidIn.balanceOf(attempt.caller) + amount != callerBefore || !receiptExact) transferNotAsSigned = true;
        if (!receiptExact) receiptNotExact = true;
    }

    /// I7 for one refused attempt: only the fee-keeping token gets ReceivedAmountMismatch, and with the
    /// receiver's balance before and that balance plus the amount less the fee.
    function _checkReceiptRefusal(ICheckout.OrderTerms memory terms, bytes memory err, uint256 receiverBefore) private {
        if (bytes4(err) != ICheckout.ReceivedAmountMismatch.selector) return;
        shortReceiptRefusals++;
        bytes memory shortReceipt = abi.encodeWithSelector(
            ICheckout.ReceivedAmountMismatch.selector,
            terms.orderId,
            receiverBefore,
            receiverBefore + terms.amount - SKEW
        );
        if (terms.token != address(feeToken) || keccak256(err) != keccak256(shortReceipt)) {
            receiptRefusalWrong = true;
        }
    }

    /// The refusal docs/checkout-contract.md gives for this attempt, first check first, or empty when every
    /// check passes.
    function _expectedRefusal(Attempt memory attempt, bool wasRetired, address priorPayer)
        private
        view
        returns (bytes memory)
    {
        bytes16 orderId = attempt.terms.orderId;
        uint64 deadline = attempt.terms.deadline;
        if (wasRetired) return abi.encodeWithSelector(ICheckout.ContractRetired.selector);
        if (priorPayer != address(0)) {
            return abi.encodeWithSelector(ICheckout.OrderAlreadyPaid.selector, orderId, priorPayer);
        }
        if (block.timestamp > deadline) {
            return abi.encodeWithSelector(ICheckout.OrderExpired.selector, orderId, deadline, block.timestamp);
        }
        if (attempt.terms.amount == 0) return abi.encodeWithSelector(ICheckout.ZeroAmount.selector, orderId);
        if (attempt.fault == Fault.CallerIsReceiver) {
            return abi.encodeWithSelector(ICheckout.CallerIsReceiver.selector, orderId);
        }
        if (attempt.fault == Fault.ReceiverIsCheckout) {
            return abi.encodeWithSelector(ICheckout.ReceiverIsCheckout.selector, orderId);
        }
        if (attempt.fault == Fault.ForeignSignature) {
            return abi.encodeWithSelector(ICheckout.InvalidSignature.selector, orderId);
        }
        if (attempt.fault == Fault.ReceiverCheckOutsideWindow) {
            return abi.encodeWithSelector(
                ICheckout.ReceiverCheckOutsideWindow.selector, orderId, attempt.checkedAt, block.timestamp
            );
        }
        if (attempt.fault == Fault.ForeignReceiverCheck) {
            return abi.encodeWithSelector(ICheckout.InvalidReceiverCheckSignature.selector, orderId);
        }
        return "";
    }

    /// I1 for one accepted payment: the id was unpaid before, the call emitted exactly one OrderPaid, for
    /// this id and caller, and paidBy now names the caller. Together with _checkWrites, which lets a pay
    /// call write only its own id's paidBy slot, this keeps I1 for every id without rereading them all.
    function _checkPaidOnce(Attempt memory attempt, address priorPayer, Vm.Log[] memory logs) private {
        uint256 orderPaidLogs;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter != address(checkout) || logs[i].topics[0] != ICheckout.OrderPaid.selector) continue;
            orderPaidLogs++;
            if (
                bytes16(logs[i].topics[1]) != attempt.terms.orderId
                    || address(uint160(uint256(logs[i].topics[2]))) != attempt.caller
            ) oncePerIdBroken = true;
        }
        bool paidOnce =
            priorPayer == address(0) && orderPaidLogs == 1 && checkout.paidBy(attempt.terms.orderId) == attempt.caller;
        if (!paidOnce) oncePerIdBroken = true;
    }

    function _countRetiredLogs(Vm.Log[] memory logs) private {
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(checkout) && logs[i].topics[0] == ICheckout.Retired.selector) {
                retiredLogCount++;
            }
        }
    }

    /// Flags any storage write to the checkout other than `allowed`, the one slot the call may write.
    function _checkWrites(bytes32 allowed) private {
        (, bytes32[] memory writes) = vm.accesses(address(checkout));
        for (uint256 i = 0; i < writes.length; i++) {
            if (writes[i] != allowed) unexpectedSlotWritten = true;
        }
    }

    function _trackRetired() private {
        bool isRetired = checkout.retired();
        if (retiredSeen && !isRetired) retiredWentBack = true;
        if (isRetired) retiredSeen = true;
    }

    function _order(
        uint256 idSeed,
        uint256 actorSeed,
        uint256 amount,
        uint256 deadlineSeed,
        uint256 faultSeed,
        uint256 tokenSeed
    ) private returns (Attempt memory attempt) {
        uint256 draw = faultSeed % FAULT_DRAWS;
        attempt.fault = draw < HONEST_DRAWS ? Fault.None : Fault(draw - HONEST_DRAWS + 1);
        uint256 payerIndex = actorSeed % PAYER_COUNT;
        uint256 receiverIndex = (actorSeed / PAYER_COUNT) % RECEIVER_COUNT;
        address receiver = receivers[receiverIndex];
        attempt.caller = payers[payerIndex];
        attempt.callerKey = payerKeys[payerIndex];
        if (attempt.fault == Fault.CallerIsReceiver) {
            attempt.caller = receiver;
            attempt.callerKey = receiverKeys[receiverIndex];
        }
        if (attempt.fault == Fault.ReceiverIsCheckout) receiver = address(checkout);
        attempt.terms = ICheckout.OrderTerms({
            orderId: _orderId(idSeed),
            token: address(_poolToken(tokenSeed)),
            amount: _bound(amount, 0, MAX_AMOUNT),
            receiver: receiver,
            deadline: uint64(
                _bound(deadlineSeed, block.timestamp - DEADLINE_PAST_WINDOW, block.timestamp + DEADLINE_FUTURE_WINDOW)
            )
        });
        uint256 key = signerKey;
        if (attempt.fault == Fault.ForeignSignature) {
            uint256 foreign = (faultSeed / FAULT_DRAWS) % FOREIGN_SIGNERS;
            key = foreign == 0 ? wrongKey : foreign == 1 ? attempt.callerKey : receiverKeys[receiverIndex];
        }
        attempt.signature = _sign(key, attempt.terms);
        _addReceiverCheck(attempt, faultSeed / FAULT_DRAWS, receivers[(receiverIndex + 1) % RECEIVER_COUNT]);
    }

    /// The receiver check of `attempt`: the engine's check of its order and receiver, signed inside its window, unless
    /// the attempt's fault is a check outside its window or a foreign check. `otherReceiver` is a receiver that is
    /// not the order's.
    function _addReceiverCheck(Attempt memory attempt, uint256 seed, address otherReceiver) private view {
        uint64 lifetime = CheckoutSpec.RECEIVER_CHECK_LIFETIME;
        uint256 checkedAt = block.timestamp - (seed % (uint256(lifetime) + 1));
        if (attempt.fault == Fault.ReceiverCheckOutsideWindow) {
            uint256 miss = 1 + (seed / 2) % MAX_CHECK_MISS;
            checkedAt = seed % 2 == 0 ? block.timestamp - lifetime - miss : block.timestamp + miss;
        }
        // forge-lint: disable-next-line(unsafe-typecast)
        attempt.checkedAt = uint64(checkedAt);
        ICheckout.OrderTerms memory checked = attempt.terms;
        uint256 key = signerKey;
        if (attempt.fault == Fault.ForeignReceiverCheck) {
            uint256 foreign = seed % FOREIGN_CHECKS;
            checked = ICheckout.OrderTerms({
                orderId: foreign == 1
                    ? bytes16(keccak256(abi.encode("another order", attempt.terms.orderId)))
                    : attempt.terms.orderId,
                token: attempt.terms.token,
                amount: attempt.terms.amount,
                receiver: foreign == 2 ? otherReceiver : attempt.terms.receiver,
                deadline: attempt.terms.deadline
            });
            if (foreign == 0) key = wrongKey;
        }
        attempt.receiverCheck = _signCheck(key, checked, attempt.checkedAt);
    }

    function _poolToken(uint256 tokenSeed) private view returns (MockERC20Permit) {
        return tokenSeed % FEE_TOKEN_ONE_IN == 0 ? feeToken : token;
    }

    /// Mostly a new id, so the contract keeps taking payments. Sometimes one tried before.
    function _orderId(uint256 idSeed) private returns (bytes16 orderId) {
        if (orderIds.length > 0 && idSeed % REUSED_ID_ONE_IN == 0) {
            return orderIds[(idSeed / REUSED_ID_ONE_IN) % orderIds.length];
        }
        orderId = bytes16(keccak256(abi.encode("order", orderIds.length)));
        orderIds.push(orderId);
    }

    function _sign(uint256 key, ICheckout.OrderTerms memory terms) private view returns (bytes memory) {
        return CheckoutSpec.sign(key, CheckoutSpec.orderDigest(terms, vm.getChainId(), address(checkout)));
    }

    function _signCheck(uint256 key, ICheckout.OrderTerms memory terms, uint64 checkedAt)
        private
        view
        returns (bytes memory)
    {
        return CheckoutSpec.sign(
            key,
            CheckoutSpec.receiverCheckDigest(
                terms.orderId, terms.receiver, checkedAt, vm.getChainId(), address(checkout)
            )
        );
    }
}
