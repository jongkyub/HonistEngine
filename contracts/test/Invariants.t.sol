// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Checkout} from "../src/Checkout.sol";
import {ICheckout} from "../src/ICheckout.sol";
import {CheckoutHandler} from "./utils/CheckoutHandler.sol";
import {CheckoutSpec} from "./utils/CheckoutSpec.sol";
import {CheckoutTestBase} from "./utils/CheckoutTestBase.sol";

/// @notice Invariants I1, I2, I3, I4, and I7 from docs/checkout-contract.md, checked after every random call the
/// handler makes. The handler's refusal check covers I8 in the same calls. I5, I8, and a second check of I3 and I6 are
/// fuzz tests in CheckoutInvariantFuzzTest.
abstract contract CheckoutCampaign is CheckoutTestBase {
    CheckoutHandler internal handler;
    bytes32 internal codehashAtStart;

    function _setUpCampaign(bool mayRetire) internal {
        handler = new CheckoutHandler(checkout, token, SIGNER_KEY, WRONG_KEY, mayRetire);
        codehashAtStart = address(checkout).codehash;
        targetContract(address(handler));
    }

    /// I1 Once per id.
    function invariant_I1_OncePerId() public view {
        assertFalse(handler.oncePerIdBroken(), "a payment did not set paidBy with exactly one OrderPaid");
        assertFalse(
            handler.alreadyPaidRefusalWrong(), "a paid id was refused with something other than OrderAlreadyPaid"
        );
    }

    /// I2 Zero balance.
    function invariant_I2_ZeroBalance() public view {
        assertEq(token.balanceOf(address(checkout)), handler.tokensSentByMistake(), "checkout token balance moved");
        assertEq(handler.feeToken().balanceOf(address(checkout)), 0, "checkout holds the fee-keeping token");
        assertEq(address(checkout).balance, 0, "checkout holds ether");
        assertFalse(handler.etherAccepted(), "a call with ether succeeded");
    }

    /// I3 Signed terms only.
    function invariant_I3_SignedTermsOnly() public view {
        assertFalse(handler.refusalSkipped(), "a payment went through that a check should have refused");
        assertFalse(handler.refusalWrong(), "a refusal came back with another error than the check order gives");
        assertFalse(
            handler.transferNotAsSigned(), "a payment moved something other than amount from caller to receiver"
        );
        assertEq(token.balanceOf(handler.victim()), handler.VICTIM_FUNDS(), "an allowance was spent without its owner");
        assertEq(
            handler.feeToken().balanceOf(handler.victim()),
            handler.VICTIM_FUNDS(),
            "a fee-keeping token allowance was spent without its owner"
        );
    }

    /// I4 Two storage writes.
    function invariant_I4_TwoStorageWrites() public view {
        assertFalse(handler.unexpectedSlotWritten(), "a call wrote a slot other than its own paidBy or retired");
        assertFalse(handler.retiredWentBack(), "retired went back to false");
        assertFalse(handler.retireAcceptedWrongly(), "retire succeeded twice or without the signer");
        assertEq(checkout.SIGNER(), signer, "SIGNER changed");
        assertEq(address(checkout).codehash, codehashAtStart, "code changed");
    }

    /// I7 Exact receipt.
    function invariant_I7_ExactReceipt() public view {
        assertFalse(handler.receiptNotExact(), "a payment went through without the receiver getting exactly amount");
        assertFalse(
            handler.receiptRefusalWrong(),
            "ReceivedAmountMismatch came from the honest token or with other balances than the fee gives"
        );
    }
}

/// @notice I1 to I4 and I7 against a contract that keeps taking payments. Retire calls in this campaign never carry
/// the engine's signature, and most pay attempts name a new order id.
contract CheckoutInvariantTest is CheckoutCampaign {
    function setUp() public override {
        super.setUp();
        _setUpCampaign(false);
    }

    /// Runs at the end of every run, so each run has paid on both paths and refused, including an attempt
    /// that named the checkout itself as receiver and a fee-token payment that reached the receipt check.
    /// Assumes the depth in foundry.toml: at a lower depth a run can lack one of these with no fault in the contract.
    function afterInvariant() public view {
        assertFalse(checkout.retired(), "the contract was retired");
        assertGt(handler.payPathPayments(), 0, "no payment through pay");
        assertGt(handler.permitPathPayments(), 0, "no payment through payWithPermit");
        assertGt(handler.refusals(), 0, "no pay attempt was refused");
        assertGt(handler.checkoutReceiverAttempts(), 0, "no pay attempt named the checkout as receiver");
        assertGt(handler.shortReceiptRefusals(), 0, "no fee-token payment reached the receipt check");
        assertGt(handler.receiverCheckRefusals(), 0, "no pay attempt was refused for its receiver check");
    }
}

/// @notice I6, and I1 to I4 and I7 again, in a campaign whose retire calls carry the engine's signature one time in
/// CheckoutHandler.RETIRE_SIGNED_ONE_IN, so every run retires the contract and keeps calling it.
contract CheckoutRetireInvariantTest is CheckoutCampaign {
    function setUp() public override {
        super.setUp();
        _setUpCampaign(true);
    }

    /// I6 Retired is final.
    function invariant_I6_RetiredIsFinal() public view {
        assertFalse(handler.paidAfterRetired(), "a payment went through after retire");
        assertFalse(
            handler.retiredRefusalWrong(), "a retired contract refused with something other than ContractRetired"
        );
        assertEq(handler.retiredLogCount(), checkout.retired() ? 1 : 0, "Retired not emitted exactly once");
    }

    /// Runs at the end of every run, so each run has retired the contract and then tried to pay it.
    /// Assumes the depth in foundry.toml: at a lower depth a run can lack a retire with no fault in the contract.
    function afterInvariant() public view {
        assertTrue(checkout.retired(), "the contract was never retired");
        assertGt(handler.attemptsWhileRetired(), 0, "no pay attempt after retire");
    }
}

contract CheckoutInvariantFuzzTest is CheckoutTestBase {
    uint256 private constant ORDER_FIELD_COUNT = 5;

    /// I3 Signed terms only: changing any one signed field after signing makes the signature invalid.
    function testFuzz_I3_ChangedSignedFieldIsRefused(uint256 field, uint256 change) public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(terms);
        field = bound(field, 0, ORDER_FIELD_COUNT - 1);
        if (field == 0) {
            terms.orderId = bytes16(uint128(ORDER_ID) ^ uint128(bound(change, 1, type(uint128).max)));
        } else if (field == 1) {
            terms.token = address(uint160(terms.token) ^ uint160(bound(change, 1, type(uint160).max)));
        } else if (field == 2) {
            terms.amount = AMOUNT + bound(change, 1, type(uint256).max - AMOUNT);
        } else if (field == 3) {
            terms.receiver = address(uint160(terms.receiver) ^ uint160(bound(change, 1, type(uint160).max)));
            vm.assume(terms.receiver != payer);
        } else {
            terms.deadline = DEADLINE + uint64(bound(change, 1, type(uint64).max - DEADLINE));
        }
        _approve(payer, type(uint256).max);

        vm.expectRevert(abi.encodeWithSelector(ICheckout.InvalidSignature.selector, terms.orderId));
        _pay(payer, terms, signature);
    }

    /// I5 One deployment per signature: an order signature made for another chain is refused, and so is
    /// this chain's signature once the chain id changes, as on a fork.
    function testFuzz_I5_OrderSignatureDeadOnOtherChain(uint64 otherChainId, bytes16 orderId, uint256 amount) public {
        vm.assume(otherChainId != CHAIN_ID && otherChainId != 0);
        amount = bound(amount, 1, PAYER_FUNDS);
        ICheckout.OrderTerms memory terms = _terms(orderId, amount);
        _approve(payer, amount);
        bytes memory invalid = abi.encodeWithSelector(ICheckout.InvalidSignature.selector, orderId);

        bytes memory forOtherChain =
            CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.orderDigest(terms, otherChainId, address(checkout)));
        vm.expectRevert(invalid);
        _pay(payer, terms, forOtherChain);

        bytes memory forThisChain = _signOrder(terms);
        vm.chainId(otherChainId);
        vm.expectRevert(invalid);
        _pay(payer, terms, forThisChain);

        vm.chainId(CHAIN_ID);
        _pay(payer, terms, forThisChain);
        assertEq(checkout.paidBy(orderId), payer);
    }

    /// I5 One deployment per signature: a second deployment with the same signer refuses the first one's
    /// order signatures, and the reverse.
    function testFuzz_I5_OrderSignatureDeadOnOtherContract(address otherAddress, bytes16 orderId) public {
        assumeNotPrecompile(otherAddress);
        assumeNotForgeAddress(otherAddress);
        vm.assume(
            otherAddress != address(0) && otherAddress.code.length == 0 && otherAddress != payer
                && otherAddress != receiver
        );
        Checkout other = _deployCheckout(otherAddress);
        ICheckout.OrderTerms memory terms = _terms(orderId, AMOUNT);
        bytes memory invalid = abi.encodeWithSelector(ICheckout.InvalidSignature.selector, orderId);
        _approve(payer, AMOUNT);
        vm.prank(payer);
        token.approve(otherAddress, AMOUNT);
        // The other deployment's own receiver check, so only the terms signature can refuse a call to it.
        uint64 checkedAt = _checkedAt();
        bytes memory otherCheck = CheckoutSpec.sign(
            SIGNER_KEY, CheckoutSpec.receiverCheckDigest(orderId, receiver, checkedAt, CHAIN_ID, otherAddress)
        );

        vm.expectRevert(invalid);
        vm.prank(payer);
        other.pay(terms, _signOrder(terms), checkedAt, otherCheck);

        bytes memory forOther = CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.orderDigest(terms, CHAIN_ID, otherAddress));
        vm.expectRevert(invalid);
        _pay(payer, terms, forOther);

        vm.prank(payer);
        other.pay(terms, forOther, checkedAt, otherCheck);
        assertEq(other.paidBy(orderId), payer);
    }

    /// I5 One deployment per signature, for the retire signature.
    function testFuzz_I5_RetireSignatureDeadOnOtherChainAndContract(uint64 otherChainId, address otherContract) public {
        vm.assume(otherChainId != CHAIN_ID && otherContract != address(checkout));
        bytes memory forOtherChain =
            CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.retireDigest(otherChainId, address(checkout)));
        bytes memory forOtherContract =
            CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.retireDigest(CHAIN_ID, otherContract));

        vm.expectRevert(ICheckout.InvalidRetireSignature.selector);
        checkout.retire(forOtherChain);
        vm.expectRevert(ICheckout.InvalidRetireSignature.selector);
        checkout.retire(forOtherContract);
        assertFalse(checkout.retired());
    }

    /// I5: a payment after the deadline never succeeds, and one at or before it does.
    function testFuzz_I5_NoPaymentAfterDeadline(uint64 deadline, uint256 blockTime) public {
        blockTime = bound(blockTime, 0, uint256(type(uint64).max) + 1);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        terms.deadline = deadline;
        bytes memory signature = _signOrder(terms);
        _approve(payer, AMOUNT);
        vm.warp(blockTime);

        if (blockTime > deadline) {
            vm.expectRevert(abi.encodeWithSelector(ICheckout.OrderExpired.selector, ORDER_ID, deadline, blockTime));
            _pay(payer, terms, signature);
        } else {
            _pay(payer, terms, signature);
            assertEq(checkout.paidBy(ORDER_ID), payer);
        }
    }

    /// I6 Retired is final: after retire, every pay call reverts ContractRetired, whatever its terms, signature,
    /// and receiver check, including the engine's valid signature and receiver check for those terms.
    function testFuzz_I6_RetiredRefusesEveryPayment(
        ICheckout.OrderTerms memory terms,
        bytes memory signature,
        uint64 checkedAt,
        bytes memory receiverCheck,
        bool engineSigned,
        address caller,
        bool viaPermit,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) public {
        checkout.retire(_retireSignature());
        if (engineSigned) {
            signature = _signOrder(terms);
            checkedAt = _checkedAt();
            receiverCheck = _signReceiverCheck(terms, checkedAt);
        }

        vm.expectRevert(ICheckout.ContractRetired.selector);
        vm.prank(caller);
        if (viaPermit) checkout.payWithPermit(terms, signature, checkedAt, receiverCheck, v, r, s);
        else checkout.pay(terms, signature, checkedAt, receiverCheck);
    }

    /// I8 Fresh receiver check: a payment pays when its block time lies from the check's checkedAt to
    /// RECEIVER_CHECK_LIFETIME seconds after it, and reverts ReceiverCheckOutsideWindow otherwise, on both pay calls.
    /// With `near`, the block time lies within twice the lifetime of checkedAt, so both outcomes come up often.
    function testFuzz_I8_ReceiverCheckPaysOnlyInsideItsWindow(
        uint64 checkedAt,
        uint256 blockTime,
        bool near,
        bool viaPermit
    ) public {
        // The order's deadline is the latest one, and every block time below is at or before it, so the deadline
        // never refuses.
        uint256 latest = type(uint64).max;
        uint256 span = 2 * uint256(CheckoutSpec.RECEIVER_CHECK_LIFETIME);
        uint256 lowest = checkedAt > span ? checkedAt - span : 0;
        uint256 highest = uint256(checkedAt) + span < latest ? uint256(checkedAt) + span : latest;
        blockTime = near ? bound(blockTime, lowest, highest) : bound(blockTime, 0, latest);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        terms.deadline = type(uint64).max;
        bytes memory callData = _callAt(terms, checkedAt, viaPermit);
        vm.warp(blockTime);

        vm.prank(payer);
        (bool ok, bytes memory err) = address(checkout).call(callData);
        if (CheckoutSpec.receiverCheckAdmits(checkedAt, blockTime)) {
            assertTrue(ok);
            assertEq(checkout.paidBy(ORDER_ID), payer);
        } else {
            assertFalse(ok);
            assertEq(
                err,
                abi.encodeWithSelector(ICheckout.ReceiverCheckOutsideWindow.selector, ORDER_ID, checkedAt, blockTime)
            );
            assertEq(checkout.paidBy(ORDER_ID), address(0));
        }
    }

    /// I5 One deployment per signature, for the receiver check: a check made for another chain or another contract is
    /// refused, while the terms are signed for this one.
    function testFuzz_I5_ReceiverCheckDeadOnOtherChainAndContract(
        uint64 otherChainId,
        address otherContract,
        bool viaPermit
    ) public {
        vm.assume(otherChainId != CHAIN_ID && otherContract != address(checkout));
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        uint64 checkedAt = _checkedAt();
        bytes[2] memory checks = [
            CheckoutSpec.sign(
                SIGNER_KEY,
                CheckoutSpec.receiverCheckDigest(ORDER_ID, receiver, checkedAt, otherChainId, address(checkout))
            ),
            CheckoutSpec.sign(
                SIGNER_KEY, CheckoutSpec.receiverCheckDigest(ORDER_ID, receiver, checkedAt, CHAIN_ID, otherContract)
            )
        ];
        for (uint256 i = 0; i < checks.length; i++) {
            bytes memory callData = _callWith(terms, checkedAt, checks[i], viaPermit);
            vm.prank(payer);
            (bool ok, bytes memory err) = address(checkout).call(callData);
            assertFalse(ok);
            assertEq(err, abi.encodeWithSelector(ICheckout.InvalidReceiverCheckSignature.selector, ORDER_ID));
        }
        assertEq(checkout.paidBy(ORDER_ID), address(0));
    }

    /// The payer's pay call of `terms` with the engine's receiver check signed at `checkedAt`: through `pay` after an
    /// exact approval, or through `payWithPermit` with the payer's permit.
    function _callAt(ICheckout.OrderTerms memory terms, uint64 checkedAt, bool viaPermit)
        private
        returns (bytes memory)
    {
        return _callWith(terms, checkedAt, _signReceiverCheck(terms, checkedAt), viaPermit);
    }

    function _callWith(ICheckout.OrderTerms memory terms, uint64 checkedAt, bytes memory receiverCheck, bool viaPermit)
        private
        returns (bytes memory)
    {
        bytes memory signature = _signOrder(terms);
        if (viaPermit) {
            (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);
            return abi.encodeCall(ICheckout.payWithPermit, (terms, signature, checkedAt, receiverCheck, v, r, s));
        }
        _approve(payer, terms.amount);
        return abi.encodeCall(ICheckout.pay, (terms, signature, checkedAt, receiverCheck));
    }
}
