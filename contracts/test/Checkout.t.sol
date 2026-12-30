// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {IERC5267} from "@openzeppelin/contracts/interfaces/IERC5267.sol";
import {SafeERC20} from "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import {Checkout} from "../src/Checkout.sol";
import {ICheckout} from "../src/ICheckout.sol";
import {CheckoutSpec} from "./utils/CheckoutSpec.sol";
import {CheckoutTestBase} from "./utils/CheckoutTestBase.sol";
import {
    AcceptingFallbackToken,
    BalanceOfRevertingToken,
    FalseReturningToken,
    MockERC20Permit,
    ReentrantToken,
    SKEW,
    SkewedToken,
    UntouchableToken
} from "./utils/Tokens.sol";

contract CheckoutTest is CheckoutTestBase {
    // The refusals as docs/checkout-contract.md lists them, one bit each. When several hold, the first wins.
    uint256 private constant RETIRED = 0;
    uint256 private constant ALREADY_PAID = 1;
    uint256 private constant EXPIRED = 2;
    uint256 private constant ZERO_AMOUNT = 3;
    uint256 private constant CALLER_IS_RECEIVER = 4;
    uint256 private constant RECEIVER_IS_CHECKOUT = 5;
    uint256 private constant BAD_SIGNATURE = 6;
    uint256 private constant REFUSAL_COUNT = 7;

    // secp256k1 group order. s and n - s are the two encodings of one signature.
    uint256 private constant SECP256K1_N = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141;
    uint256 private constant SIGNATURE_LENGTH = 65;
    uint256 private constant R_AND_S_LENGTH = 64;
    uint256 private constant SELECTOR_LENGTH = 4;

    // The ICheckout functions plus EIP-5267's eip712Domain, which OpenZeppelin's EIP712 adds.
    uint256 private constant EXTERNAL_FUNCTION_COUNT = 9;
    string private constant CHECKOUT_ARTIFACT_PATH = "/out/Checkout.sol/Checkout.json";

    bytes32 private constant TRANSFER_TOPIC = keccak256("Transfer(address,address,uint256)");

    // The receiver's balance before each exact-receipt payment, so a token can lower it and a check that adds
    // the amount to it can overflow.
    uint256 private constant RECEIVER_HOLDS = AMOUNT;

    UntouchableToken private untouchable;
    address private priorPayer;

    struct Attempt {
        ICheckout.OrderTerms terms;
        bytes signature;
        address caller;
    }

    function setUp() public override {
        super.setUp();
        untouchable = new UntouchableToken();
        priorPayer = makeAddr("prior payer");
        token.mint(priorPayer, AMOUNT);
        _approve(priorPayer, AMOUNT);
    }

    // ---------------------------------------------------------------------------------------------
    // Refusals and their order
    // ---------------------------------------------------------------------------------------------

    function test_RevertWhen_Retired() public {
        _assertRefusal(1 << RETIRED);
    }

    function test_RevertWhen_AlreadyPaid() public {
        _assertRefusal(1 << ALREADY_PAID);
    }

    function test_RevertWhen_Expired() public {
        _assertRefusal(1 << EXPIRED);
    }

    function test_RevertWhen_ZeroAmount() public {
        _assertRefusal(1 << ZERO_AMOUNT);
    }

    function test_RevertWhen_CallerIsReceiver() public {
        _assertRefusal(1 << CALLER_IS_RECEIVER);
    }

    function test_RevertWhen_ReceiverIsCheckout() public {
        _assertRefusal(1 << RECEIVER_IS_CHECKOUT);
    }

    function test_RevertWhen_BadSignature() public {
        _assertRefusal(1 << BAD_SIGNATURE);
    }

    /// Every one of the 128 combinations of the seven refusals, on both pay calls. The order names a token
    /// that reverts on any call, so getting the refusal back also shows no token call (permit included)
    /// ran before the checks. The empty combination shows the token is reached when nothing refuses.
    function test_RefusalOrder_EveryCombinationOnBothPaths() public {
        for (uint256 refusals = 0; refusals < (1 << REFUSAL_COUNT); refusals++) {
            _assertRefusal(refusals);
        }
    }

    function _assertRefusal(uint256 refusals) private {
        for (uint256 path = 0; path < 2; path++) {
            bool viaPermit = path == 1;
            uint256 snapshot = vm.snapshotState();
            Attempt memory attempt = _arrange(refusals);
            bytes memory err = _payAndCatch(attempt, viaPermit);
            assertEq(
                err,
                _expectedError(refusals),
                string.concat("refusals=", vm.toString(refusals), " viaPermit=", vm.toString(viaPermit))
            );
            vm.revertToState(snapshot);
        }
    }

    /// Makes every refusal in `refusals` hold at once.
    function _arrange(uint256 refusals) private returns (Attempt memory attempt) {
        if (_has(refusals, ALREADY_PAID)) {
            ICheckout.OrderTerms memory prior = _terms(ORDER_ID, AMOUNT);
            _pay(priorPayer, prior, _signOrder(prior));
        }
        if (_has(refusals, RETIRED)) checkout.retire(_retireSignature());
        attempt.terms = ICheckout.OrderTerms({
            orderId: ORDER_ID,
            token: address(untouchable),
            amount: _has(refusals, ZERO_AMOUNT) ? 0 : AMOUNT,
            receiver: _has(refusals, RECEIVER_IS_CHECKOUT) ? address(checkout) : receiver,
            deadline: DEADLINE
        });
        if (_has(refusals, EXPIRED)) vm.warp(uint256(DEADLINE) + 1);
        // With both receiver refusals the caller is the checkout itself, so that both hold at once.
        attempt.caller = _has(refusals, CALLER_IS_RECEIVER) ? attempt.terms.receiver : payer;
        uint256 key = _has(refusals, BAD_SIGNATURE) ? WRONG_KEY : SIGNER_KEY;
        attempt.signature =
            CheckoutSpec.sign(key, CheckoutSpec.orderDigest(attempt.terms, vm.getChainId(), address(checkout)));
    }

    function _expectedError(uint256 refusals) private view returns (bytes memory) {
        if (_has(refusals, RETIRED)) return abi.encodeWithSelector(ICheckout.ContractRetired.selector);
        if (_has(refusals, ALREADY_PAID)) {
            return abi.encodeWithSelector(ICheckout.OrderAlreadyPaid.selector, ORDER_ID, priorPayer);
        }
        if (_has(refusals, EXPIRED)) {
            return abi.encodeWithSelector(ICheckout.OrderExpired.selector, ORDER_ID, DEADLINE, uint256(DEADLINE) + 1);
        }
        if (_has(refusals, ZERO_AMOUNT)) return abi.encodeWithSelector(ICheckout.ZeroAmount.selector, ORDER_ID);
        if (_has(refusals, CALLER_IS_RECEIVER)) {
            return abi.encodeWithSelector(ICheckout.CallerIsReceiver.selector, ORDER_ID);
        }
        if (_has(refusals, RECEIVER_IS_CHECKOUT)) {
            return abi.encodeWithSelector(ICheckout.ReceiverIsCheckout.selector, ORDER_ID);
        }
        if (_has(refusals, BAD_SIGNATURE)) {
            return abi.encodeWithSelector(ICheckout.InvalidSignature.selector, ORDER_ID);
        }
        return abi.encodeWithSelector(UntouchableToken.TokenTouched.selector);
    }

    function _payAndCatch(Attempt memory attempt, bool viaPermit) private returns (bytes memory) {
        vm.prank(attempt.caller);
        if (viaPermit) {
            // A permit nobody signed. Any token call would revert TokenTouched anyway.
            try checkout.payWithPermit(attempt.terms, attempt.signature, 27, bytes32(uint256(1)), bytes32(uint256(1))) {
                return "";
            } catch (bytes memory err) {
                return err;
            }
        }
        try checkout.pay(attempt.terms, attempt.signature) {
            return "";
        } catch (bytes memory err) {
            return err;
        }
    }

    function _has(uint256 refusals, uint256 refusal) private pure returns (bool) {
        return refusals & (1 << refusal) != 0;
    }

    // ---------------------------------------------------------------------------------------------
    // Bad signatures: a wrong key, a changed field, a wrong chain or contract, and malformed bytes
    // ---------------------------------------------------------------------------------------------

    function test_RevertWhen_SignedByAnotherKey() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _assertInvalidSignature(
            terms, CheckoutSpec.sign(WRONG_KEY, CheckoutSpec.orderDigest(terms, CHAIN_ID, CHECKOUT_ADDRESS))
        );
    }

    /// The payer signs the terms it pays. Only the engine's key counts, never the caller's own.
    function test_RevertWhen_SignedByCaller() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _assertInvalidSignature(
            terms, CheckoutSpec.sign(payerKey, CheckoutSpec.orderDigest(terms, CHAIN_ID, CHECKOUT_ADDRESS))
        );
    }

    /// The receiver signs terms that pay itself. Only the engine's key counts, never the receiver's.
    function test_RevertWhen_SignedByReceiver() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _assertInvalidSignature(
            terms, CheckoutSpec.sign(receiverKey, CheckoutSpec.orderDigest(terms, CHAIN_ID, CHECKOUT_ADDRESS))
        );
    }

    function test_RevertWhen_AnySignedFieldIsChanged() public {
        ICheckout.OrderTerms memory signed = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(signed);

        ICheckout.OrderTerms memory changed = _terms(ORDER_ID, AMOUNT);
        changed.orderId = bytes16(uint128(ORDER_ID) + 1);
        _assertInvalidSignature(changed, signature);

        changed = _terms(ORDER_ID, AMOUNT);
        changed.token = makeAddr("other token");
        _assertInvalidSignature(changed, signature);

        changed = _terms(ORDER_ID, AMOUNT + 1);
        _assertInvalidSignature(changed, signature);

        changed = _terms(ORDER_ID, AMOUNT);
        changed.receiver = makeAddr("other receiver");
        _assertInvalidSignature(changed, signature);

        changed = _terms(ORDER_ID, AMOUNT);
        changed.deadline = DEADLINE + 1;
        _assertInvalidSignature(changed, signature);

        // The unchanged terms pay, so each refusal above came from the changed field.
        _approve(payer, AMOUNT);
        _pay(payer, signed, signature);
        assertEq(checkout.paidBy(ORDER_ID), payer);
    }

    function test_RevertWhen_SignedForAnotherChain() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        uint256 mainnet = 1;
        _assertInvalidSignature(
            terms, CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.orderDigest(terms, mainnet, CHECKOUT_ADDRESS))
        );
    }

    function test_RevertWhen_SignedForAnotherContract() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        address other = makeAddr("other checkout");
        _assertInvalidSignature(terms, CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.orderDigest(terms, CHAIN_ID, other)));
    }

    function test_RevertWhen_SignatureBytesMalformed() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes32 digest = CheckoutSpec.orderDigest(terms, CHAIN_ID, CHECKOUT_ADDRESS);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(SIGNER_KEY, digest);

        _assertInvalidSignature(terms, "");
        _assertInvalidSignature(terms, abi.encodePacked(r, s));
        _assertInvalidSignature(terms, abi.encodePacked(r, s, v, uint8(0)));
        _assertInvalidSignature(terms, abi.encodePacked(r, s, v - 27));
        _assertInvalidSignature(terms, abi.encodePacked(r, s, uint8(29)));
        _assertInvalidSignature(terms, abi.encodePacked(bytes32(0), s, v));

        // The high-s twin recovers the signer through the raw precompile, and the contract still refuses it.
        bytes32 highS = bytes32(SECP256K1_N - uint256(s));
        uint8 flippedV = v == 27 ? 28 : 27;
        assertEq(ecrecover(digest, flippedV, r, highS), signer);
        _assertInvalidSignature(terms, abi.encodePacked(r, highS, flippedV));

        assertEq(abi.encodePacked(r, s, v).length, SIGNATURE_LENGTH);
        assertEq(abi.encodePacked(r, s).length, R_AND_S_LENGTH);
    }

    function test_RevertWhen_RetireSignatureGivenForAnOrder() public {
        _assertInvalidSignature(_terms(ORDER_ID, AMOUNT), _retireSignature());
    }

    /// The payer holds the funds and the allowance, so only the signature can stop the payment.
    function _assertInvalidSignature(ICheckout.OrderTerms memory terms, bytes memory signature) private {
        _approve(payer, terms.amount);
        vm.expectRevert(abi.encodeWithSelector(ICheckout.InvalidSignature.selector, terms.orderId));
        _pay(payer, terms, signature);
    }

    // ---------------------------------------------------------------------------------------------
    // pay
    // ---------------------------------------------------------------------------------------------

    function test_Pay_MovesExactAmountFromCallerToReceiver() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _approve(payer, AMOUNT);

        vm.expectEmit(address(checkout));
        emit ICheckout.OrderPaid(ORDER_ID, payer, receiver, address(token), AMOUNT, DEADLINE);
        _pay(payer, terms, _signOrder(terms));

        assertEq(token.balanceOf(payer), PAYER_FUNDS - AMOUNT);
        assertEq(token.balanceOf(receiver), AMOUNT);
        assertEq(token.balanceOf(address(checkout)), 0);
        assertEq(token.allowance(payer, address(checkout)), 0);
        assertEq(checkout.paidBy(ORDER_ID), payer);
    }

    /// The engine pairs each OrderPaid log with a later Transfer log in the same transaction.
    function test_Pay_EmitsOrderPaidThenTheTransfer() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _approve(payer, AMOUNT);

        vm.recordLogs();
        _pay(payer, terms, _signOrder(terms));
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertEq(logs.length, 2);
        assertEq(logs[0].emitter, address(checkout));
        assertEq(logs[0].topics[0], ICheckout.OrderPaid.selector);
        assertEq(logs[1].emitter, address(token));
        assertEq(logs[1].topics[0], TRANSFER_TOPIC);
        assertEq(logs[1].topics[1], bytes32(uint256(uint160(payer))));
        assertEq(logs[1].topics[2], bytes32(uint256(uint160(receiver))));
        assertEq(abi.decode(logs[1].data, (uint256)), AMOUNT);
    }

    function test_Pay_DeadlineIsInclusive() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(terms);
        _approve(payer, AMOUNT);
        uint256 snapshot = vm.snapshotState();

        vm.warp(uint256(DEADLINE) - 1);
        _pay(payer, terms, signature);
        assertEq(checkout.paidBy(ORDER_ID), payer);
        vm.revertToState(snapshot);

        vm.warp(DEADLINE);
        _pay(payer, terms, signature);
        assertEq(checkout.paidBy(ORDER_ID), payer);
        vm.revertToState(snapshot);

        vm.warp(uint256(DEADLINE) + 1);
        vm.expectRevert(
            abi.encodeWithSelector(ICheckout.OrderExpired.selector, ORDER_ID, DEADLINE, uint256(DEADLINE) + 1)
        );
        _pay(payer, terms, signature);
    }

    /// A token that calls back into the checkout during the transfer finds the order already paid.
    function test_Pay_ReentrantPayOfTheSameOrderReverts() public {
        ReentrantToken reentrant = new ReentrantToken();
        reentrant.mint(payer, AMOUNT);
        vm.prank(payer);
        reentrant.approve(address(checkout), AMOUNT);
        ICheckout.OrderTerms memory terms = ICheckout.OrderTerms({
            orderId: ORDER_ID, token: address(reentrant), amount: AMOUNT, receiver: receiver, deadline: DEADLINE
        });
        bytes memory signature = _signOrder(terms);
        reentrant.arm(checkout, terms, signature, ReentrantToken.Hook.TransferFrom);

        vm.recordLogs();
        _pay(payer, terms, signature);

        assertFalse(reentrant.reentrySucceeded());
        assertEq(reentrant.reentryError(), abi.encodeWithSelector(ICheckout.OrderAlreadyPaid.selector, ORDER_ID, payer));
        assertEq(_countOrderPaidLogs(vm.getRecordedLogs()), 1);
        assertEq(reentrant.balanceOf(receiver), AMOUNT);
    }

    /// A token that returns false instead of reverting moved nothing, so neither pay call may go through.
    function test_RevertWhen_TokenTransferReturnsFalse() public {
        FalseReturningToken falseToken = new FalseReturningToken();
        falseToken.mint(payer, AMOUNT);
        vm.prank(payer);
        falseToken.approve(address(checkout), AMOUNT);
        ICheckout.OrderTerms memory terms = ICheckout.OrderTerms({
            orderId: ORDER_ID, token: address(falseToken), amount: AMOUNT, receiver: receiver, deadline: DEADLINE
        });
        bytes memory signature = _signOrder(terms);
        bytes memory failed = abi.encodeWithSelector(SafeERC20.SafeERC20FailedOperation.selector, address(falseToken));

        vm.expectRevert(failed);
        _pay(payer, terms, signature);

        // A permit nobody signed reverts, and the allowance already covers the amount.
        vm.expectRevert(failed);
        vm.prank(payer);
        checkout.payWithPermit(terms, signature, 27, bytes32(uint256(1)), bytes32(uint256(1)));

        assertEq(checkout.paidBy(ORDER_ID), address(0));
    }

    function _countOrderPaidLogs(Vm.Log[] memory logs) private view returns (uint256 count) {
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter == address(checkout) && logs[i].topics[0] == ICheckout.OrderPaid.selector) count++;
        }
    }

    // ---------------------------------------------------------------------------------------------
    // payWithPermit
    // ---------------------------------------------------------------------------------------------

    function test_PayWithPermit_PaysWithTheOrdersPermit() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);

        vm.expectEmit(address(checkout));
        emit ICheckout.OrderPaid(ORDER_ID, payer, receiver, address(token), AMOUNT, DEADLINE);
        vm.prank(payer);
        checkout.payWithPermit(terms, _signOrder(terms), v, r, s);

        assertEq(token.balanceOf(payer), PAYER_FUNDS - AMOUNT);
        assertEq(token.balanceOf(receiver), AMOUNT);
        assertEq(token.allowance(payer, address(checkout)), 0);
        assertEq(token.nonces(payer), 1);
        assertEq(checkout.paidBy(ORDER_ID), payer);
    }

    /// Someone copies the permit from the mempool and submits it first. The nonce is used, so the
    /// contract's own permit call reverts, but the allowance is in place and the payment goes through.
    function test_PayWithPermit_PaysWhenSomeoneSubmittedThePermitFirst() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);

        vm.prank(makeAddr("front-runner"));
        token.permit(payer, address(checkout), AMOUNT, DEADLINE, v, r, s);
        assertEq(token.allowance(payer, address(checkout)), AMOUNT);

        vm.prank(payer);
        checkout.payWithPermit(terms, _signOrder(terms), v, r, s);

        assertEq(token.balanceOf(payer), PAYER_FUNDS - AMOUNT);
        assertEq(token.balanceOf(receiver), AMOUNT);
        assertEq(token.allowance(payer, address(checkout)), 0);
    }

    /// The permit is signed by another wallet that holds funds. The contract applies a permit only for
    /// the caller, so it fails, and the other wallet's tokens and allowance stay untouched.
    function test_PayWithPermit_RevertWhen_PermitFailsAndNoAllowance() public {
        (address other, uint256 otherKey) = makeAddrAndKey("other wallet");
        token.mint(other, AMOUNT);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        (uint8 v, bytes32 r, bytes32 s) = _signPermit(otherKey, terms);
        bytes memory signature = _signOrder(terms);

        vm.expectRevert(abi.encodeWithSelector(ICheckout.PermitFailed.selector, ORDER_ID));
        vm.prank(payer);
        checkout.payWithPermit(terms, signature, v, r, s);

        assertEq(token.balanceOf(other), AMOUNT);
        assertEq(token.allowance(other, address(checkout)), 0);
    }

    function test_PayWithPermit_RevertWhen_PermitFailsAndAllowanceIsShort() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _approve(payer, AMOUNT - 1);
        bytes memory signature = _signOrder(terms);

        vm.expectRevert(abi.encodeWithSelector(ICheckout.PermitFailed.selector, ORDER_ID));
        vm.prank(payer);
        checkout.payWithPermit(terms, signature, 27, bytes32(uint256(1)), bytes32(uint256(1)));
    }

    function test_PayWithPermit_PaysWhen_PermitFailsAndAllowanceIsExact() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _approve(payer, AMOUNT);

        vm.prank(payer);
        checkout.payWithPermit(terms, _signOrder(terms), 27, bytes32(uint256(1)), bytes32(uint256(1)));

        assertEq(token.balanceOf(receiver), AMOUNT);
        assertEq(checkout.paidBy(ORDER_ID), payer);
    }

    /// A token whose permit calls back into the checkout finds the order already paid, because the checkout
    /// records the payer before it calls permit.
    function test_PayWithPermit_ReentrantPayFromPermitReverts() public {
        ReentrantToken reentrant = new ReentrantToken();
        reentrant.mint(payer, AMOUNT);
        ICheckout.OrderTerms memory terms = ICheckout.OrderTerms({
            orderId: ORDER_ID, token: address(reentrant), amount: AMOUNT, receiver: receiver, deadline: DEADLINE
        });
        bytes memory signature = _signOrder(terms);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(
            payerKey,
            CheckoutSpec.permitDigest(
                reentrant.DOMAIN_SEPARATOR(), payer, address(checkout), terms, reentrant.nonces(payer)
            )
        );
        reentrant.arm(checkout, terms, signature, ReentrantToken.Hook.Permit);

        vm.recordLogs();
        vm.prank(payer);
        checkout.payWithPermit(terms, signature, v, r, s);

        assertFalse(reentrant.reentrySucceeded());
        assertEq(reentrant.reentryError(), abi.encodeWithSelector(ICheckout.OrderAlreadyPaid.selector, ORDER_ID, payer));
        assertEq(_countOrderPaidLogs(vm.getRecordedLogs()), 1);
        assertEq(reentrant.balanceOf(receiver), AMOUNT);
    }

    /// The doc's example: an expired order with a stale permit reports the real reason.
    function test_PayWithPermit_ExpiredOrderWithStalePermitRevertsOrderExpired() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);
        bytes memory signature = _signOrder(terms);
        vm.warp(uint256(DEADLINE) + 1);

        vm.expectRevert(
            abi.encodeWithSelector(ICheckout.OrderExpired.selector, ORDER_ID, DEADLINE, uint256(DEADLINE) + 1)
        );
        vm.prank(payer);
        checkout.payWithPermit(terms, signature, v, r, s);
    }

    // ---------------------------------------------------------------------------------------------
    // Exact receipt (I7)
    // ---------------------------------------------------------------------------------------------

    function test_RevertWhen_TokenKeepsAFee() public {
        _assertReceiptRefused(SkewedToken.Skew.KeepsFee, RECEIVER_HOLDS + AMOUNT - SKEW);
    }

    function test_RevertWhen_TokenReturnsTrueAndMovesNothing() public {
        _assertReceiptRefused(SkewedToken.Skew.MovesNothing, RECEIVER_HOLDS);
    }

    function test_RevertWhen_TokenCreditsTheReceiverMore() public {
        _assertReceiptRefused(SkewedToken.Skew.CreditsMore, RECEIVER_HOLDS + AMOUNT + SKEW);
    }

    function test_RevertWhen_TokenLowersTheReceiversBalance() public {
        _assertReceiptRefused(SkewedToken.Skew.LowersReceiver, RECEIVER_HOLDS - SKEW);
    }

    /// A receiver that holds tokens and a receipt of nothing, for the smallest amount whose sum with the
    /// receiver's balance passes 2^256 - 1, and for 2^256 - 1 itself. The refusal is the custom error, not a panic.
    function test_RevertWhen_NothingArrivesForAnAmountNearTheMaximum() public {
        uint256[2] memory amounts = [type(uint256).max - RECEIVER_HOLDS + 1, type(uint256).max];
        SkewedToken nothing = new SkewedToken(SkewedToken.Skew.MovesNothing);
        nothing.mint(receiver, RECEIVER_HOLDS);
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < 2; path++) {
                uint256 snapshot = vm.snapshotState();
                ICheckout.OrderTerms memory terms = _termsIn(address(nothing), amounts[i]);
                (bool ok, bytes memory err, uint256 orderPaidLogs) = _payFromPayer(terms, path == 1);
                assertFalse(ok);
                assertEq(
                    err,
                    abi.encodeWithSelector(
                        ICheckout.ReceivedAmountMismatch.selector, ORDER_ID, RECEIVER_HOLDS, RECEIVER_HOLDS
                    )
                );
                assertEq(orderPaidLogs, 0);
                assertEq(checkout.paidBy(ORDER_ID), address(0));
                vm.revertToState(snapshot);
            }
        }
    }

    /// An honest token pays a receiver that already holds tokens, for amount 1, for 1 USDC, and for the
    /// largest amount the token can still credit it, which leaves the receiver holding 2^256 - 1.
    function test_Pay_ExactReceiptWhenTheReceiverAlreadyHoldsTokens() public {
        uint256[3] memory amounts = [1, AMOUNT, type(uint256).max - RECEIVER_HOLDS];
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < 2; path++) {
                uint256 snapshot = vm.snapshotState();
                MockERC20Permit honest = new MockERC20Permit();
                honest.mint(receiver, RECEIVER_HOLDS);
                honest.mint(payer, amounts[i]);
                ICheckout.OrderTerms memory terms = _termsIn(address(honest), amounts[i]);
                (bool ok, bytes memory err, uint256 orderPaidLogs) = _payFromPayer(terms, path == 1);
                assertTrue(ok);
                assertEq(err.length, 0);
                assertEq(orderPaidLogs, 1);
                assertEq(checkout.paidBy(ORDER_ID), payer);
                assertEq(honest.balanceOf(receiver), RECEIVER_HOLDS + amounts[i]);
                assertEq(honest.balanceOf(payer), 0);
                vm.revertToState(snapshot);
            }
        }
    }

    /// A contract whose fallback accepts every call stands in for the token. Its transferFrom "succeeds" with
    /// no return data, which SafeERC20 accepts, so only the balance reads stop the payment.
    function test_RevertWhen_TokenIsAContractThatAcceptsEveryCall() public {
        AcceptingFallbackToken accepting = new AcceptingFallbackToken();
        ICheckout.OrderTerms memory terms = _termsIn(address(accepting), AMOUNT);
        bytes memory signature = _signOrder(terms);
        bytes[2] memory calls = [
            abi.encodeCall(ICheckout.pay, (terms, signature)),
            abi.encodeCall(ICheckout.payWithPermit, (terms, signature, 27, bytes32(uint256(1)), bytes32(uint256(1))))
        ];
        for (uint256 path = 0; path < calls.length; path++) {
            vm.recordLogs();
            vm.prank(payer);
            (bool ok,) = address(checkout).call(calls[path]);
            assertFalse(ok);
            assertEq(_countOrderPaidLogs(vm.getRecordedLogs()), 0);
            assertEq(checkout.paidBy(ORDER_ID), address(0));
        }
    }

    function test_RevertWhen_TokenBalanceOfReverts() public {
        BalanceOfRevertingToken blocked = new BalanceOfRevertingToken();
        blocked.mint(payer, AMOUNT);
        for (uint256 path = 0; path < 2; path++) {
            uint256 snapshot = vm.snapshotState();
            (bool ok, bytes memory err, uint256 orderPaidLogs) =
                _payFromPayer(_termsIn(address(blocked), AMOUNT), path == 1);
            assertFalse(ok);
            assertEq(err, abi.encodeWithSelector(BalanceOfRevertingToken.BalanceOfBlocked.selector));
            assertEq(orderPaidLogs, 0);
            assertEq(checkout.paidBy(ORDER_ID), address(0));
            vm.revertToState(snapshot);
        }
    }

    /// `skewed` reports success while the receiver's balance goes from RECEIVER_HOLDS to `receivedAfter`. Both
    /// pay calls revert with both balances, record nothing, emit no OrderPaid, and leave every balance as it was.
    function _assertReceiptRefused(SkewedToken.Skew skew, uint256 receivedAfter) private {
        SkewedToken skewed = new SkewedToken(skew);
        skewed.mint(payer, AMOUNT);
        skewed.mint(receiver, RECEIVER_HOLDS);
        for (uint256 path = 0; path < 2; path++) {
            uint256 snapshot = vm.snapshotState();
            (bool ok, bytes memory err, uint256 orderPaidLogs) =
                _payFromPayer(_termsIn(address(skewed), AMOUNT), path == 1);
            assertFalse(ok);
            assertEq(
                err,
                abi.encodeWithSelector(
                    ICheckout.ReceivedAmountMismatch.selector, ORDER_ID, RECEIVER_HOLDS, receivedAfter
                )
            );
            assertEq(orderPaidLogs, 0);
            assertEq(checkout.paidBy(ORDER_ID), address(0));
            assertEq(skewed.balanceOf(payer), AMOUNT);
            assertEq(skewed.balanceOf(receiver), RECEIVER_HOLDS);
            vm.revertToState(snapshot);
        }
    }

    function _termsIn(address orderToken, uint256 amount) private view returns (ICheckout.OrderTerms memory terms) {
        terms = _terms(ORDER_ID, amount);
        terms.token = orderToken;
    }

    /// The payer pays `terms` with an exact approval on the plain path, or with its own signed permit on the
    /// permit path, and this returns what an outside observer sees.
    function _payFromPayer(ICheckout.OrderTerms memory terms, bool viaPermit)
        private
        returns (bool ok, bytes memory err, uint256 orderPaidLogs)
    {
        bytes memory signature = _signOrder(terms);
        bytes memory callData;
        if (viaPermit) {
            (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);
            callData = abi.encodeCall(ICheckout.payWithPermit, (terms, signature, v, r, s));
        } else {
            vm.prank(payer);
            MockERC20Permit(terms.token).approve(address(checkout), terms.amount);
            callData = abi.encodeCall(ICheckout.pay, (terms, signature));
        }
        vm.recordLogs();
        vm.prank(payer);
        (ok, err) = address(checkout).call(callData);
        orderPaidLogs = _countOrderPaidLogs(vm.getRecordedLogs());
    }

    // ---------------------------------------------------------------------------------------------
    // retire
    // ---------------------------------------------------------------------------------------------

    function test_Retire_FlipsOnceAndEmitsRetired() public {
        assertFalse(checkout.retired());
        bytes memory signature = _retireSignature();

        vm.expectEmit(address(checkout));
        emit ICheckout.Retired();
        vm.prank(makeAddr("anyone"));
        checkout.retire(signature);
        assertTrue(checkout.retired());

        vm.expectRevert(ICheckout.ContractRetired.selector);
        checkout.retire(signature);
        assertTrue(checkout.retired());
    }

    function test_Retire_RevertWhen_SignedByAnotherKey() public {
        bytes memory signature = CheckoutSpec.sign(WRONG_KEY, CheckoutSpec.retireDigest(CHAIN_ID, CHECKOUT_ADDRESS));
        vm.expectRevert(ICheckout.InvalidRetireSignature.selector);
        checkout.retire(signature);
        assertFalse(checkout.retired());
    }

    function test_Retire_RevertWhen_OrderSignatureGiven() public {
        vm.expectRevert(ICheckout.InvalidRetireSignature.selector);
        checkout.retire(_signOrder(_terms(ORDER_ID, AMOUNT)));
        assertFalse(checkout.retired());
    }

    // ---------------------------------------------------------------------------------------------
    // Deployment and storage
    // ---------------------------------------------------------------------------------------------

    function test_Constructor_RevertWhen_ZeroSigner() public {
        vm.expectRevert(ICheckout.ZeroSigner.selector);
        new Checkout(address(0));
    }

    function test_Getters_ReturnDeploymentValues() public view {
        assertEq(checkout.SIGNER(), signer);
        assertEq(checkout.ORDER_TERMS_TYPEHASH(), CheckoutSpec.ORDER_TERMS_TYPEHASH);
        assertFalse(checkout.retired());
        assertEq(checkout.paidBy(ORDER_ID), address(0));
    }

    /// The contract's whole external surface. A function added to Checkout.sol, such as one that sweeps a
    /// token balance out, shows up in the build artifact's method list and fails this test.
    function test_Selectors_OnlyTheInterfaceFunctions() public view {
        string memory artifact = vm.readFile(string.concat(vm.projectRoot(), CHECKOUT_ARTIFACT_PATH));
        string[] memory signatures = vm.parseJsonKeys(artifact, ".methodIdentifiers");
        assertEq(signatures.length, EXTERNAL_FUNCTION_COUNT);
        for (uint256 i = 0; i < signatures.length; i++) {
            assertTrue(_isExternalFunction(bytes4(keccak256(bytes(signatures[i])))), signatures[i]);
        }
    }

    /// A call that names no function reverts, with or without ether, so there is no fallback and no receive.
    /// Calldata shorter than a selector reaches the same branch as an unknown selector.
    function testFuzz_RevertWhen_NoFunctionMatches(bytes memory data, uint96 value) public {
        vm.assume(data.length < SELECTOR_LENGTH || !_isExternalFunction(bytes4(data)));
        _assertCallReverts(data, 0);
        _assertCallReverts(data, value);
    }

    function test_RevertWhen_PlainEtherSend() public {
        _assertCallReverts("", 1 ether);
    }

    function _assertCallReverts(bytes memory data, uint256 value) private {
        vm.deal(address(this), value);
        (bool ok,) = address(checkout).call{value: value}(data);
        assertFalse(ok);
        assertEq(address(checkout).balance, 0);
    }

    function _isExternalFunction(bytes4 selector) private pure returns (bool) {
        bytes4[EXTERNAL_FUNCTION_COUNT] memory selectors = [
            ICheckout.pay.selector,
            ICheckout.payWithPermit.selector,
            ICheckout.retire.selector,
            ICheckout.retired.selector,
            ICheckout.paidBy.selector,
            ICheckout.SIGNER.selector,
            ICheckout.ORDER_TERMS_TYPEHASH.selector,
            ICheckout.hashOrderTerms.selector,
            IERC5267.eip712Domain.selector
        ];
        for (uint256 i = 0; i < selectors.length; i++) {
            if (selectors[i] == selector) return true;
        }
        return false;
    }

    /// Settles the storage layout the doc states and the I4 invariant test relies on.
    function test_StorageLayout_PaidByInSlotTwoRetiredInSlotThree() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        _approve(payer, AMOUNT);
        _pay(payer, terms, _signOrder(terms));
        checkout.retire(_retireSignature());

        assertEq(vm.load(address(checkout), CheckoutSpec.paidBySlot(ORDER_ID)), bytes32(uint256(uint160(payer))));
        assertEq(vm.load(address(checkout), bytes32(CheckoutSpec.RETIRED_SLOT)), bytes32(uint256(1)));
        assertEq(vm.load(address(checkout), bytes32(0)), bytes32(0));
        assertEq(vm.load(address(checkout), bytes32(uint256(1))), bytes32(0));
    }
}
