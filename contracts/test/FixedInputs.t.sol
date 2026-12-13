// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Vm, VmSafe} from "forge-std/Vm.sol";
import {ICheckout} from "../src/ICheckout.sol";
import {CheckoutSpec} from "./utils/CheckoutSpec.sol";
import {CheckoutTestBase} from "./utils/CheckoutTestBase.sol";
import {MockERC20Permit, WrappingToken} from "./utils/Tokens.sol";
import {SmartWallet} from "./utils/Wallets.sol";

/// @notice Fixed-input tests for behavior that the invariant campaigns and the `testFuzz_` tests also reach, but only by
/// chance. Each test here runs the same inputs on every run, so a wrong version of Checkout.sol that those random
/// tests miss on an unlucky seed still fails here. Every test names the wrong version it exists for. Every test that
/// makes a payment also checks that payment's `OrderPaid` log, because the engine reads the payer from the log.
contract CheckoutFixedInputTest is CheckoutTestBase {
    // A pay call goes through `pay` (path 0) or `payWithPermit` (path 1).
    uint256 private constant PATH_COUNT = 2;
    uint256 private constant PERMIT_PATH = 1;

    // Every amount that fits in one byte, so a wrong version that treats one small amount differently is hit.
    uint256 private constant SMALL_AMOUNT_MAX = type(uint8).max;

    // The ecrecover precompile, the only account `retire` may call.
    address private constant ECRECOVER_PRECOMPILE = address(1);

    // A refused receiver check: made one second after the block time, made one second before its window starts, or
    // signed by another key.
    uint256 private constant CHECK_FROM_THE_FUTURE = 0;
    uint256 private constant CHECK_TOO_OLD = 1;
    uint256 private constant CHECK_BY_ANOTHER_KEY = 2;
    uint256 private constant BAD_CHECK_COUNT = 3;

    // The smallest ether amount, in wei. Calls that carry ether use this and one ether.
    uint256 private constant ONE_WEI = 1;

    // ---------------------------------------------------------------------------------------------
    // Who is recorded and who pays
    // ---------------------------------------------------------------------------------------------

    /// A payer who pays an order again is refused, even though it is the payer already on record. The second call has
    /// funds and an allowance or a fresh permit, so only the already-paid check can stop it. Every pair of paths:
    /// pay then pay, pay then payWithPermit, payWithPermit then pay, payWithPermit twice.
    function test_RevertWhen_PayerPaysItsOwnOrderAgain_OnEveryPairOfPaths() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(terms);
        for (uint256 first = 0; first < PATH_COUNT; first++) {
            for (uint256 second = 0; second < PATH_COUNT; second++) {
                uint256 snapshot = vm.snapshotState();
                string memory label = string.concat("first=", _pathName(first), " second=", _pathName(second));

                vm.recordLogs();
                (bool paid,) = _payAsPayer(first, terms, signature);
                assertTrue(paid, label);
                _assertOrderPaid(terms, payer, label);
                _assertSecondPaymentRefused(second, terms, signature, label);
                vm.revertToState(snapshot);
            }
        }
    }

    function _assertSecondPaymentRefused(
        uint256 path,
        ICheckout.OrderTerms memory terms,
        bytes memory signature,
        string memory label
    ) private {
        uint256 payerBalance = token.balanceOf(payer);
        uint256 receiverBalance = token.balanceOf(receiver);

        (bool paidAgain, bytes memory err) = _payAsPayer(path, terms, signature);
        assertFalse(paidAgain, label);
        assertEq(err, abi.encodeWithSelector(ICheckout.OrderAlreadyPaid.selector, ORDER_ID, payer), label);
        assertEq(token.balanceOf(payer), payerBalance, label);
        assertEq(token.balanceOf(receiver), receiverBalance, label);
        assertEq(checkout.paidBy(ORDER_ID), payer, label);
    }

    /// A payment of any amount from 1 to 255 records its payer, on both pay calls, and its `OrderPaid` log names that
    /// payer. A wrong version that skips the record for one small amount (7, say) takes the tokens and leaves the
    /// order open for a second payment, and one that logs another payer at one small amount shows the engine a wrong
    /// payer.
    function test_Pay_RecordsThePayerForEverySmallAmount() public {
        for (uint256 path = 0; path < PATH_COUNT; path++) {
            for (uint256 amount = 1; amount <= SMALL_AMOUNT_MAX; amount++) {
                bytes16 orderId = _orderIdAt(path * SMALL_AMOUNT_MAX + amount);
                ICheckout.OrderTerms memory terms = _terms(orderId, amount);
                uint256 receiverBefore = token.balanceOf(receiver);
                string memory label = string.concat(_pathName(path), " amount=", vm.toString(amount));

                vm.recordLogs();
                (bool ok,) = _send(payer, _callData(path, payer, payerKey, terms, _signOrder(terms)));
                assertTrue(ok, label);
                _assertOrderPaid(terms, payer, label);
                assertEq(checkout.paidBy(orderId), payer, label);
                assertEq(token.balanceOf(receiver), receiverBefore + amount, label);
            }
        }
    }

    /// The payer is the caller when the caller is a contract, in the storage record, in the token transfer, and in the
    /// `OrderPaid` log. The EOA that started the transaction holds funds and an allowance for the checkout, so a wrong
    /// version that pulls from `tx.origin` would take its tokens, and one that logs `tx.origin` as the payer would
    /// show the engine a wrong payer while the money moves right.
    function test_Pay_ContractCallerPaysFromItsOwnBalanceNotTxOrigin() public {
        SmartWallet wallet = new SmartWallet();
        address origin = makeAddr("origin of the transaction");
        token.mint(origin, AMOUNT);
        _approve(origin, AMOUNT);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(terms);

        for (uint256 path = 0; path < PATH_COUNT; path++) {
            uint256 snapshot = vm.snapshotState();
            token.mint(address(wallet), AMOUNT);
            uint256 receiverBefore = token.balanceOf(receiver);

            string memory label = _pathName(path);
            uint64 checkedAt = _checkedAt();
            bytes memory receiverCheck = _signReceiverCheck(terms, checkedAt);
            vm.recordLogs();
            vm.prank(origin, origin);
            if (path == PERMIT_PATH) {
                wallet.approveAndPayWithPermit(token, checkout, terms, signature, checkedAt, receiverCheck);
            } else {
                wallet.approveAndPay(token, checkout, terms, signature, checkedAt, receiverCheck);
            }

            _assertOrderPaid(terms, address(wallet), label);
            assertEq(checkout.paidBy(ORDER_ID), address(wallet), label);
            assertEq(token.balanceOf(address(wallet)), 0, label);
            assertEq(token.balanceOf(origin), AMOUNT, label);
            assertEq(token.balanceOf(receiver), receiverBefore + AMOUNT, label);
            assertEq(token.balanceOf(address(checkout)), 0, label);
            vm.revertToState(snapshot);
        }
    }

    /// The caller pays at amounts at and next to 2^63, 2^64, 2^128 and 2^255, and at the two largest amounts. The
    /// engine's signing address holds the rest of each token's supply and has approved the checkout, so a wrong
    /// version that pulls from it at one of these amounts takes the wrong tokens (or reverts, and fails the same).
    /// A wrong version that logs the signing address as the payer, or an amount off by one, at one of these amounts
    /// fails on the `OrderPaid` log.
    function test_Pay_CallerPaysAtAmountsNextToPowersOfTwo() public {
        uint256 max = type(uint256).max;
        uint256[8] memory amounts = [
            uint256(1) << 63,
            uint256(1) << 64,
            uint256(1) << 128,
            (uint256(1) << 255) - 1,
            uint256(1) << 255,
            (uint256(1) << 255) + 1,
            max - 1,
            max
        ];
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                uint256 snapshot = vm.snapshotState();
                uint256 amount = amounts[i];
                MockERC20Permit big = new MockERC20Permit();
                big.mint(payer, amount);
                big.mint(signer, max - amount);
                vm.prank(signer);
                big.approve(address(checkout), max);
                ICheckout.OrderTerms memory terms = _terms(ORDER_ID, amount);
                terms.token = address(big);
                string memory label = string.concat(_pathName(path), " amount=", vm.toString(amount));

                vm.recordLogs();
                (bool ok,) = _send(payer, _callData(path, payer, payerKey, terms, _signOrder(terms)));
                assertTrue(ok, label);
                _assertOrderPaid(terms, payer, label);
                assertEq(checkout.paidBy(ORDER_ID), payer, label);
                assertEq(big.balanceOf(payer), 0, label);
                assertEq(big.balanceOf(receiver), amount, label);
                assertEq(big.balanceOf(signer), max - amount, label);
                assertEq(big.balanceOf(address(checkout)), 0, label);
                vm.revertToState(snapshot);
            }
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Refusals at their edges
    // ---------------------------------------------------------------------------------------------

    /// An order whose receiver is the checkout is refused at every amount, the smallest included.
    function test_RevertWhen_ReceiverIsCheckout_AtEveryKindOfAmount() public {
        uint256[7] memory amounts = [uint256(1), 2, 7, SMALL_AMOUNT_MAX, AMOUNT, uint256(1) << 64, uint256(1) << 255];
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                uint256 snapshot = vm.snapshotState();
                token.mint(payer, amounts[i]);
                ICheckout.OrderTerms memory terms = _terms(ORDER_ID, amounts[i]);
                terms.receiver = address(checkout);
                string memory label = string.concat(_pathName(path), " amount=", vm.toString(amounts[i]));

                (bool ok, bytes memory err) = _send(payer, _callData(path, payer, payerKey, terms, _signOrder(terms)));
                assertFalse(ok, label);
                assertEq(err, abi.encodeWithSelector(ICheckout.ReceiverIsCheckout.selector, ORDER_ID), label);
                assertEq(checkout.paidBy(ORDER_ID), address(0), label);
                assertEq(token.balanceOf(address(checkout)), 0, label);
                vm.revertToState(snapshot);
            }
        }
    }

    /// The deadline is a 64-bit number and is read in full. At each deadline below, from just under 2^32 to 2^64 - 1,
    /// the order pays in the deadline's last second and is refused one second later, with the deadline and the
    /// block time in the error. A wrong version that cuts the deadline to 32 bits refuses the payment in its last
    /// second, and one that skips the check at 2^64 - 1 takes the payment one second late.
    function test_Pay_DeadlineHoldsInFullUntilItsLastSecond() public {
        uint64[7] memory deadlines = [
            type(uint32).max,
            uint64(1) << 32,
            (uint64(1) << 32) + 1,
            uint64(1) << 40,
            uint64(1) << 48,
            uint64(1) << 63,
            type(uint64).max
        ];
        for (uint256 i = 0; i < deadlines.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
                terms.deadline = deadlines[i];
                bytes memory signature = _signOrder(terms);
                string memory label = string.concat(_pathName(path), " deadline=", vm.toString(uint256(deadlines[i])));

                uint256 snapshot = vm.snapshotState();
                vm.warp(deadlines[i]);
                vm.recordLogs();
                (bool ok,) = _send(payer, _callData(path, payer, payerKey, terms, signature));
                assertTrue(ok, string.concat("last second: ", label));
                _assertOrderPaid(terms, payer, label);
                assertEq(checkout.paidBy(ORDER_ID), payer, label);
                vm.revertToState(snapshot);

                snapshot = vm.snapshotState();
                uint256 oneLater = uint256(deadlines[i]) + 1;
                vm.warp(oneLater);
                // The allowance covers the amount, so a wrong version that lets the call through would pay.
                _approve(payer, AMOUNT);
                bytes memory callData = _callData(path, payer, payerKey, terms, signature);
                bytes memory err;
                (ok, err) = _send(payer, callData);
                assertFalse(ok, string.concat("one second later: ", label));
                assertEq(
                    err,
                    abi.encodeWithSelector(ICheckout.OrderExpired.selector, ORDER_ID, deadlines[i], oneLater),
                    label
                );
                assertEq(checkout.paidBy(ORDER_ID), address(0), label);
                vm.revertToState(snapshot);
            }
        }
    }

    /// The engine's signing address pays like any other caller: with no valid signature for these terms the call is
    /// refused. It holds the funds and has approved the checkout, so only the signature check can stop it.
    function test_RevertWhen_SignerPaysWithoutAValidSignature() public {
        token.mint(signer, AMOUNT);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes[4] memory signatures = [
            bytes(""),
            CheckoutSpec.sign(WRONG_KEY, CheckoutSpec.orderDigest(terms, CHAIN_ID, CHECKOUT_ADDRESS)),
            new bytes(65),
            _signOrder(_terms(ORDER_ID, AMOUNT + 1))
        ];
        for (uint256 i = 0; i < signatures.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                uint256 snapshot = vm.snapshotState();
                string memory label = string.concat(_pathName(path), " signature #", vm.toString(i));

                (bool ok, bytes memory err) = _send(signer, _callData(path, signer, SIGNER_KEY, terms, signatures[i]));
                assertFalse(ok, label);
                assertEq(err, abi.encodeWithSelector(ICheckout.InvalidSignature.selector, ORDER_ID), label);
                assertEq(checkout.paidBy(ORDER_ID), address(0), label);
                assertEq(token.balanceOf(signer), AMOUNT, label);
                vm.revertToState(snapshot);
            }
        }
    }

    /// With the engine's valid signature the signing address is just a payer, so the refusals above come from the
    /// signature and not from who the caller is.
    function test_Pay_SignerWithAValidSignaturePaysAndIsRecorded() public {
        token.mint(signer, AMOUNT);
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        for (uint256 path = 0; path < PATH_COUNT; path++) {
            uint256 snapshot = vm.snapshotState();
            vm.recordLogs();
            (bool ok,) = _send(signer, _callData(path, signer, SIGNER_KEY, terms, _signOrder(terms)));
            assertTrue(ok, _pathName(path));
            _assertOrderPaid(terms, signer, _pathName(path));
            assertEq(checkout.paidBy(ORDER_ID), signer, _pathName(path));
            assertEq(token.balanceOf(signer), 0, _pathName(path));
            vm.revertToState(snapshot);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // The exact-receipt check at the 256-bit limit
    // ---------------------------------------------------------------------------------------------

    /// A token whose receiver balance wraps past 2^256 moved nothing the receiver can use, and the call refuses it
    /// with both balances. The pairs are (balance before, amount): 2^256 - 1 plus 1, 5 plus 2^256 - 3, and two with
    /// the largest amount. In each, balance plus amount wraps, so a check that subtracts or adds without ruling out a
    /// fall sees the amount arrive.
    function test_RevertWhen_TokenBalanceWrapsPastTwoToThe256() public {
        uint256 max = type(uint256).max;
        uint256[4] memory receiverBefores = [max, 5, max, 1];
        uint256[4] memory amounts = [1, max - 2, max, max];
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                uint256 snapshot = vm.snapshotState();
                WrappingToken wrapping = new WrappingToken();
                wrapping.setBalance(payer, amounts[i]);
                wrapping.setBalance(receiver, receiverBefores[i]);
                ICheckout.OrderTerms memory terms = _terms(ORDER_ID, amounts[i]);
                terms.token = address(wrapping);
                uint256 receiverAfter;
                unchecked {
                    receiverAfter = receiverBefores[i] + amounts[i];
                }
                string memory label = string.concat(_pathName(path), " pair #", vm.toString(i));

                vm.recordLogs();
                (bool ok, bytes memory err) = _send(payer, _callWithoutAllowance(path, terms, _signOrder(terms)));
                assertFalse(ok, label);
                assertEq(
                    err,
                    abi.encodeWithSelector(
                        ICheckout.ReceivedAmountMismatch.selector, ORDER_ID, receiverBefores[i], receiverAfter
                    ),
                    label
                );
                assertEq(vm.getRecordedLogs().length, 0, label);
                assertEq(checkout.paidBy(ORDER_ID), address(0), label);
                assertEq(wrapping.balanceOf(payer), amounts[i], label);
                assertEq(wrapping.balanceOf(receiver), receiverBefores[i], label);
                vm.revertToState(snapshot);
            }
        }
    }

    /// The same token pays when the receiver's balance ends exactly at 2^256 - 1 without wrapping, so the refusals
    /// above come from the wrap and not from a balance near the limit.
    function test_Pay_ReceiverBalanceEndsAtExactlyTwoToThe256Minus1() public {
        uint256 max = type(uint256).max;
        uint256[3] memory receiverBefores = [max - 5, 0, max - 1];
        uint256[3] memory amounts = [5, max, 1];
        for (uint256 i = 0; i < amounts.length; i++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                uint256 snapshot = vm.snapshotState();
                WrappingToken wrapping = new WrappingToken();
                wrapping.setBalance(payer, amounts[i]);
                wrapping.setBalance(receiver, receiverBefores[i]);
                ICheckout.OrderTerms memory terms = _terms(ORDER_ID, amounts[i]);
                terms.token = address(wrapping);
                string memory label = string.concat(_pathName(path), " pair #", vm.toString(i));

                vm.recordLogs();
                (bool ok,) = _send(payer, _callWithoutAllowance(path, terms, _signOrder(terms)));
                assertTrue(ok, label);
                _assertOrderPaid(terms, payer, label);
                assertEq(checkout.paidBy(ORDER_ID), payer, label);
                assertEq(wrapping.balanceOf(receiver), max, label);
                assertEq(wrapping.balanceOf(payer), 0, label);
                vm.revertToState(snapshot);
            }
        }
    }

    // ---------------------------------------------------------------------------------------------
    // What retire does
    // ---------------------------------------------------------------------------------------------

    /// `retire` calls nothing but the ecrecover precompile, creates nothing, destroys nothing, moves no ether, and
    /// writes one storage slot: `retired`, from 0 to 1. The recorder lists every call, creation, self-destruct and
    /// storage access of the transaction, so a DELEGATECALL or SELFDESTRUCT added to `retire` shows up as an access
    /// this test does not allow. Reads of balances, code size and the like are not calls, so they are not judged.
    function test_Retire_MakesNoCallOutAndWritesOnlyTheRetiredFlag() public {
        bytes memory signature = _retireSignature();

        vm.startStateDiffRecording();
        checkout.retire(signature);
        Vm.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        uint256 callsIntoCheckout;
        uint256 callsToEcrecover;
        uint256 storageWrites;
        for (uint256 i = 0; i < accesses.length; i++) {
            Vm.AccountAccess memory access = accesses[i];
            string memory label = string.concat("access #", vm.toString(i), " kind=", vm.toString(uint256(access.kind)));
            assertEq(access.value, 0, string.concat("ether sent: ", label));
            assertEq(access.newBalance, access.oldBalance, string.concat("balance changed: ", label));
            assertFalse(access.reverted, label);

            if (_isCallLike(access.kind)) {
                if (_isCall(access, address(this), address(checkout))) {
                    callsIntoCheckout++;
                } else if (_isStaticCall(access, address(checkout), ECRECOVER_PRECOMPILE)) {
                    callsToEcrecover++;
                } else {
                    fail(string.concat("a call, creation or self-destruct that retire must not make: ", label));
                }
            }

            for (uint256 j = 0; j < access.storageAccesses.length; j++) {
                VmSafe.StorageAccess memory slot = access.storageAccesses[j];
                if (!slot.isWrite) continue;
                storageWrites++;
                assertEq(slot.account, address(checkout), label);
                assertEq(slot.slot, bytes32(CheckoutSpec.RETIRED_SLOT), label);
                assertEq(slot.previousValue, bytes32(0), label);
                assertEq(slot.newValue, bytes32(uint256(1)), label);
            }
        }
        assertEq(callsIntoCheckout, 1, "the one call into the checkout is this test's call to retire");
        assertEq(callsToEcrecover, 1, "signature recovery is the only call retire makes");
        assertEq(storageWrites, 1, "retired is the only slot written");
        assertTrue(checkout.retired());
    }

    // ---------------------------------------------------------------------------------------------
    // What a refused receiver check leaves behind
    // ---------------------------------------------------------------------------------------------

    /// A pay call whose receiver check is refused writes no storage slot, not even one the revert then undoes, calls
    /// no token (permit included), and emits nothing. Balances, the allowance, and the permit nonce stay as they were.
    /// The payer has the funds, an exact allowance or its own permit, and the engine's terms signature, so only the
    /// check stops it. For a wrong version that checks the receiver check after it records the payer, or that calls
    /// permit before it checks the receiver check.
    function test_RevertWhen_ReceiverCheckRefused_NoWriteNoTokenCallNoLog() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        for (uint256 path = 0; path < PATH_COUNT; path++) {
            for (uint256 bad = 0; bad < BAD_CHECK_COUNT; bad++) {
                uint256 snapshot = vm.snapshotState();
                _assertCheckRefusedUntouched(terms, path, bad);
                vm.revertToState(snapshot);
            }
        }
    }

    function _assertCheckRefusedUntouched(ICheckout.OrderTerms memory terms, uint256 path, uint256 bad) private {
        string memory label = string.concat("path ", vm.toString(path), " bad check ", vm.toString(bad));
        uint64 now_ = _checkedAt();
        uint64 checkedAt = now_;
        if (bad == CHECK_FROM_THE_FUTURE) checkedAt = now_ + 1;
        if (bad == CHECK_TOO_OLD) checkedAt = now_ - CheckoutSpec.RECEIVER_CHECK_LIFETIME - 1;
        bytes memory check = CheckoutSpec.sign(
            bad == CHECK_BY_ANOTHER_KEY ? WRONG_KEY : SIGNER_KEY,
            CheckoutSpec.receiverCheckDigest(ORDER_ID, receiver, checkedAt, CHAIN_ID, address(checkout))
        );
        bytes memory callData = _callWithCheck(path, terms, checkedAt, check);
        uint256 nonce = token.nonces(payer);
        uint256 allowance = token.allowance(payer, address(checkout));

        vm.recordLogs();
        vm.startStateDiffRecording();
        vm.prank(payer);
        (bool ok, bytes memory err) = address(checkout).call(callData);
        Vm.AccountAccess[] memory accesses = vm.stopAndReturnStateDiff();

        assertFalse(ok, label);
        assertEq(
            err,
            bad == CHECK_BY_ANOTHER_KEY
                ? abi.encodeWithSelector(ICheckout.InvalidReceiverCheckSignature.selector, ORDER_ID)
                : abi.encodeWithSelector(ICheckout.ReceiverCheckOutsideWindow.selector, ORDER_ID, checkedAt, now_),
            label
        );
        uint256 callsToEcrecover;
        for (uint256 i = 0; i < accesses.length; i++) {
            Vm.AccountAccess memory access = accesses[i];
            string memory at = string.concat(label, " access #", vm.toString(i));
            if (_isCallLike(access.kind)) {
                if (_isStaticCall(access, address(checkout), ECRECOVER_PRECOMPILE)) {
                    callsToEcrecover++;
                } else {
                    assertTrue(
                        _isCall(access, payer, address(checkout)), string.concat("a call it must not make: ", at)
                    );
                }
            }
            for (uint256 j = 0; j < access.storageAccesses.length; j++) {
                assertFalse(access.storageAccesses[j].isWrite, string.concat("a storage write: ", at));
            }
        }
        // Recovery of the terms signature, and of the check only once its window holds.
        assertEq(callsToEcrecover, bad == CHECK_BY_ANOTHER_KEY ? 2 : 1, label);
        assertEq(vm.getRecordedLogs().length, 0, label);
        assertEq(checkout.paidBy(ORDER_ID), address(0), label);
        assertEq(token.balanceOf(payer), PAYER_FUNDS, label);
        assertEq(token.balanceOf(receiver), 0, label);
        assertEq(token.allowance(payer, address(checkout)), allowance, label);
        assertEq(token.nonces(payer), nonce, label);
    }

    /// The payer's pay call of `terms` with everything but the receiver check in order: for `pay` an exact approval,
    /// for `payWithPermit` the payer's own permit at its current nonce.
    function _callWithCheck(uint256 path, ICheckout.OrderTerms memory terms, uint64 checkedAt, bytes memory check)
        private
        returns (bytes memory)
    {
        bytes memory signature = _signOrder(terms);
        if (path == PERMIT_PATH) {
            (uint8 v, bytes32 r, bytes32 s) = _signPermit(payerKey, terms);
            return abi.encodeCall(ICheckout.payWithPermit, (terms, signature, checkedAt, check, v, r, s));
        }
        _approve(payer, terms.amount);
        return abi.encodeCall(ICheckout.pay, (terms, signature, checkedAt, check));
    }

    // ---------------------------------------------------------------------------------------------
    // Calls that match no function
    // ---------------------------------------------------------------------------------------------

    /// With no ether, a call whose selector matches no function reverts, and so does a call with empty calldata and
    /// one with fewer than four bytes (including the first bytes of a real selector). A wrong version with a
    /// `fallback` that accepts them takes the call and returns.
    function test_RevertWhen_CallMatchesNoFunction_WithNoEther() public {
        bytes[7] memory calls = _callsMatchingNoFunction();
        for (uint256 i = 0; i < calls.length; i++) {
            (bool ok,) = address(checkout).call(calls[i]);
            assertFalse(ok, string.concat("call #", vm.toString(i)));
        }
        assertEq(address(checkout).balance, 0);
    }

    /// The same calls with ether attached revert too, with one wei and with one ether, and the checkout keeps no
    /// ether. The list holds a call with ether and empty calldata, and one with ether and an unknown selector. A wrong
    /// version with a payable `fallback` or `receive` takes the ether and returns.
    function test_RevertWhen_CallMatchesNoFunction_WithEther() public {
        bytes[7] memory calls = _callsMatchingNoFunction();
        uint256[2] memory values = [ONE_WEI, 1 ether];
        for (uint256 i = 0; i < calls.length; i++) {
            for (uint256 j = 0; j < values.length; j++) {
                string memory label = string.concat("call #", vm.toString(i), " value=", vm.toString(values[j]));
                vm.deal(address(this), values[j]);

                (bool ok,) = address(checkout).call{value: values[j]}(calls[i]);
                assertFalse(ok, label);
                assertEq(address(checkout).balance, 0, label);
                assertEq(address(this).balance, values[j], label);
            }
        }
    }

    /// A plain ether send, with `send` (which forwards 2,300 gas), fails and moves no ether. A wrong version with a
    /// payable `receive` takes the ether.
    function test_RevertWhen_PlainEtherIsSent() public {
        uint256[2] memory values = [ONE_WEI, 1 ether];
        for (uint256 i = 0; i < values.length; i++) {
            string memory label = string.concat("value=", vm.toString(values[i]));
            vm.deal(address(this), values[i]);

            assertFalse(payable(address(checkout)).send(values[i]), label);
            assertEq(address(checkout).balance, 0, label);
            assertEq(address(this).balance, values[i], label);
        }
    }

    /// `pay`, `payWithPermit` and `retire` revert when ether comes with the call, with one wei and with one ether.
    /// Each call is otherwise valid: without the ether it goes through (the payment with its `OrderPaid` log, the
    /// retire with its flag), so the ether alone stops it. A wrong version with a payable `pay`, `payWithPermit` or
    /// `retire` takes the ether and the payment, or the retire.
    function test_RevertWhen_PayCallsAndRetireCarryEther() public {
        ICheckout.OrderTerms memory terms = _terms(ORDER_ID, AMOUNT);
        bytes memory signature = _signOrder(terms);
        address anyone = makeAddr("anyone who calls retire");
        bytes memory retireCall = abi.encodeCall(ICheckout.retire, (_retireSignature()));
        uint256[2] memory values = [ONE_WEI, 1 ether];
        for (uint256 j = 0; j < values.length; j++) {
            for (uint256 path = 0; path < PATH_COUNT; path++) {
                string memory label = string.concat(_pathName(path), " value=", vm.toString(values[j]));
                bytes memory callData = _callData(path, payer, payerKey, terms, signature);

                uint256 snapshot = vm.snapshotState();
                vm.recordLogs();
                (bool ok,) = _send(payer, callData);
                assertTrue(ok, string.concat("without ether: ", label));
                _assertOrderPaid(terms, payer, label);
                vm.revertToState(snapshot);

                _assertCallWithEtherReverts(payer, callData, values[j], label);
                assertEq(checkout.paidBy(ORDER_ID), address(0), label);
                assertEq(token.balanceOf(payer), PAYER_FUNDS, label);
                assertEq(token.balanceOf(receiver), 0, label);
            }

            string memory retireLabel = string.concat("retire value=", vm.toString(values[j]));
            uint256 retireSnapshot = vm.snapshotState();
            (bool retired,) = _send(anyone, retireCall);
            assertTrue(retired, string.concat("without ether: ", retireLabel));
            assertTrue(checkout.retired(), retireLabel);
            vm.revertToState(retireSnapshot);

            _assertCallWithEtherReverts(anyone, retireCall, values[j], retireLabel);
            assertFalse(checkout.retired(), retireLabel);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------------------------

    function _isCallLike(VmSafe.AccountAccessKind kind) private pure returns (bool) {
        return kind == VmSafe.AccountAccessKind.Call || kind == VmSafe.AccountAccessKind.DelegateCall
            || kind == VmSafe.AccountAccessKind.CallCode || kind == VmSafe.AccountAccessKind.StaticCall
            || kind == VmSafe.AccountAccessKind.Create || kind == VmSafe.AccountAccessKind.SelfDestruct;
    }

    function _isCall(Vm.AccountAccess memory access, address from, address to) private pure returns (bool) {
        return access.kind == VmSafe.AccountAccessKind.Call && access.accessor == from && access.account == to;
    }

    function _isStaticCall(Vm.AccountAccess memory access, address from, address to) private pure returns (bool) {
        return access.kind == VmSafe.AccountAccessKind.StaticCall && access.accessor == from && access.account == to;
    }

    /// The calls that match no function: unknown selectors, empty calldata, and calldata shorter than a selector.
    function _callsMatchingNoFunction() private pure returns (bytes[7] memory) {
        return [
            abi.encodePacked(bytes4(0xdeadbeef)),
            abi.encodePacked(bytes4(0xdeadbeef), bytes32(uint256(1))),
            abi.encodePacked(bytes4(0xffffffff)),
            bytes(""),
            hex"01",
            hex"0102",
            abi.encodePacked(bytes3(ICheckout.pay.selector))
        ];
    }

    /// `callData` from `caller` reverts with `value` wei attached. The checkout ends with no ether, and `caller`
    /// keeps all of it.
    function _assertCallWithEtherReverts(address caller, bytes memory callData, uint256 value, string memory label)
        private
    {
        vm.deal(caller, value);
        vm.prank(caller);
        (bool ok,) = address(checkout).call{value: value}(callData);
        assertFalse(ok, string.concat("with ether: ", label));
        assertEq(address(checkout).balance, 0, label);
        assertEq(caller.balance, value, label);
    }

    /// The one log the checkout emitted since `vm.recordLogs()` is an `OrderPaid` with the order id, receiver, token,
    /// amount and deadline of `terms` and `expectedPayer` as payer. The engine reads the payer from this log, so a
    /// payer that is right in storage and in the token transfer but wrong here is a wrong payer to the engine.
    function _assertOrderPaid(ICheckout.OrderTerms memory terms, address expectedPayer, string memory label)
        private
        view
    {
        Vm.Log[] memory logs = vm.getRecordedLogs();
        uint256 checkoutLogs;
        Vm.Log memory emitted;
        for (uint256 i = 0; i < logs.length; i++) {
            if (logs[i].emitter != address(checkout)) continue;
            checkoutLogs++;
            emitted = logs[i];
        }
        assertEq(checkoutLogs, 1, string.concat("logs from the checkout: ", label));
        if (checkoutLogs != 1) return;

        assertEq(emitted.topics.length, 4, string.concat("OrderPaid topics: ", label));
        assertEq(emitted.topics[0], ICheckout.OrderPaid.selector, string.concat("OrderPaid selector: ", label));
        assertEq(emitted.topics[1], bytes32(terms.orderId), string.concat("OrderPaid orderId: ", label));
        assertEq(emitted.topics[2], _topic(expectedPayer), string.concat("OrderPaid payer: ", label));
        assertEq(emitted.topics[3], _topic(terms.receiver), string.concat("OrderPaid receiver: ", label));
        assertEq(
            emitted.data,
            abi.encode(terms.token, terms.amount, terms.deadline),
            string.concat("OrderPaid token, amount, deadline: ", label)
        );
    }

    function _topic(address account) private pure returns (bytes32) {
        return bytes32(uint256(uint160(account)));
    }

    function _pathName(uint256 path) private pure returns (string memory) {
        return path == PERMIT_PATH ? "payWithPermit" : "pay";
    }

    function _orderIdAt(uint256 index) private pure returns (bytes16) {
        return bytes16(uint128(ORDER_ID) + uint128(index));
    }

    /// The call data of one pay call by `owner`, with what the call needs to succeed: for `pay` an approval of exactly
    /// the amount, for `payWithPermit` a permit that `owner`'s key signs at its current nonce. Both carry the engine's
    /// receiver check signed at the current block time.
    function _callData(
        uint256 path,
        address owner,
        uint256 ownerKey,
        ICheckout.OrderTerms memory terms,
        bytes memory signature
    ) private returns (bytes memory) {
        if (path == PERMIT_PATH) {
            (uint8 v, bytes32 r, bytes32 s) = _signPermit(ownerKey, terms);
            return _payWithPermitCall(terms, signature, v, r, s);
        }
        vm.prank(owner);
        MockERC20Permit(terms.token).approve(address(checkout), terms.amount);
        return _payCall(terms, signature);
    }

    /// The call data of one pay call for a token that grants every allowance and has no `permit`. The permit values are
    /// ones nobody signed.
    function _callWithoutAllowance(uint256 path, ICheckout.OrderTerms memory terms, bytes memory signature)
        private
        view
        returns (bytes memory)
    {
        if (path == PERMIT_PATH) {
            return _payWithPermitCall(terms, signature, 27, bytes32(uint256(1)), bytes32(uint256(1)));
        }
        return _payCall(terms, signature);
    }

    function _payAsPayer(uint256 path, ICheckout.OrderTerms memory terms, bytes memory signature)
        private
        returns (bool ok, bytes memory err)
    {
        return _send(payer, _callData(path, payer, payerKey, terms, signature));
    }

    function _send(address caller, bytes memory callData) private returns (bool ok, bytes memory err) {
        vm.prank(caller);
        (ok, err) = address(checkout).call(callData);
    }
}
