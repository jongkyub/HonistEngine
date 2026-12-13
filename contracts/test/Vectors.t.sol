// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {Checkout} from "../src/Checkout.sol";
import {ICheckout} from "../src/ICheckout.sol";
import {CheckoutSpec} from "./utils/CheckoutSpec.sol";
import {CheckoutTestBase} from "./utils/CheckoutTestBase.sol";
import {MockERC20Permit} from "./utils/Tokens.sol";

/// @notice Checks the contract against test-vectors/checkout.json, which test-vectors/generate.sh builds
/// with `cast` alone. The Rust crate checks the same file, so both sides agree on every byte below.
contract VectorsTest is CheckoutTestBase {
    string private constant VECTORS_PATH = "/../test-vectors/checkout.json";
    uint256 private constant SIGNATURE_LENGTH = 65;
    uint256 private constant ORDER_ID_LENGTH = 16;
    string private json;

    function setUp() public override {
        super.setUp();
        json = vm.readFile(string.concat(vm.projectRoot(), VECTORS_PATH));
        // The vectors name Base Sepolia USDC. A mock with permit stands in at that address.
        deployCodeTo("Tokens.sol:MockERC20Permit", _address(".orders[0].token"));
    }

    function test_Vectors_SignerAndDeploymentMatchTheTestDeployment() public view {
        address vectorSigner = _address(".signer.address");
        assertEq(vm.addr(_uint(".signer.private_key")), vectorSigner);
        assertEq(vectorSigner, signer);
        assertEq(checkout.SIGNER(), vectorSigner);
        assertEq(_uint(".domain.chain_id"), CHAIN_ID);
        assertEq(_address(".domain.verifying_contract"), CHECKOUT_ADDRESS);
    }

    function test_Vectors_Domain() public view {
        (, string memory name, string memory version, uint256 chainId, address verifyingContract,,) =
            checkout.eip712Domain();
        assertEq(name, _string(".domain.name"));
        assertEq(version, _string(".domain.version"));
        assertEq(chainId, _uint(".domain.chain_id"));
        assertEq(verifyingContract, _address(".domain.verifying_contract"));
        bytes32 typeHash = _bytes32(".domain.type_hash");
        assertEq(keccak256(bytes(_string(".domain.type"))), typeHash);
        assertEq(
            keccak256(
                abi.encode(typeHash, keccak256(bytes(name)), keccak256(bytes(version)), chainId, verifyingContract)
            ),
            _bytes32(".domain.separator")
        );
    }

    function test_Vectors_OrderTermsTypeHash() public view {
        bytes32 typeHash = _bytes32(".order_terms.type_hash");
        assertEq(keccak256(bytes(_string(".order_terms.type"))), typeHash);
        assertEq(checkout.ORDER_TERMS_TYPEHASH(), typeHash);
    }

    function test_Vectors_OrderIds() public view {
        for (uint256 i = 0; i < _length(".order_ids"); i++) {
            string memory at = _at(".order_ids", i);
            bytes16 orderId = _bytes16(string.concat(at, ".bytes16"));
            _assertUuidIs(_string(string.concat(at, ".uuid")), orderId);
            assertEq(abi.encode(orderId), _bytes(string.concat(at, ".word")));
        }
    }

    /// Each order's digest equals the contract's, the vector's signature is the signing key's
    /// deterministic signature of it, and the contract accepts the order paid with that signature.
    function test_Vectors_Orders() public {
        bytes32 separator = _bytes32(".domain.separator");
        bytes32 typeHash = _bytes32(".order_terms.type_hash");
        address vectorPayer = _address(".order_paid_log.payer");
        for (uint256 i = 0; i < _length(".orders"); i++) {
            string memory at = _at(".orders", i);
            ICheckout.OrderTerms memory terms = _orderTerms(at);
            bytes32 structHash = _bytes32(string.concat(at, ".struct_hash"));
            bytes32 digest = _bytes32(string.concat(at, ".digest"));
            bytes memory signature = _bytes(string.concat(at, ".signature"));

            _assertUuidIs(_string(string.concat(at, ".uuid")), terms.orderId);
            assertEq(
                keccak256(
                    abi.encode(typeHash, terms.orderId, terms.token, terms.amount, terms.receiver, terms.deadline)
                ),
                structHash
            );
            assertEq(keccak256(abi.encodePacked("\x19\x01", separator, structHash)), digest);
            assertEq(checkout.hashOrderTerms(terms), digest);
            (uint8 v, bytes32 r, bytes32 s) = vm.sign(SIGNER_KEY, digest);
            assertEq(abi.encodePacked(r, s, v), signature);

            uint256 snapshot = vm.snapshotState();
            _fundAndApprove(vectorPayer, terms, address(checkout));
            _pay(vectorPayer, terms, signature);
            assertEq(checkout.paidBy(terms.orderId), vectorPayer);
            vm.revertToState(snapshot);
        }
    }

    function test_Vectors_OrderPaidLog() public {
        string memory order = _orderPath(_string(".order_paid_log.order"));
        ICheckout.OrderTerms memory terms = _orderTerms(order);
        address vectorPayer = _address(".order_paid_log.payer");
        _fundAndApprove(vectorPayer, terms, address(checkout));

        uint64 checkedAt = _checkedAt();
        bytes memory receiverCheck = _signReceiverCheck(terms, checkedAt);
        vm.recordLogs();
        vm.prank(vectorPayer);
        checkout.pay(terms, _bytes(string.concat(order, ".signature")), checkedAt, receiverCheck);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        Vm.Log memory log = logs[0];
        assertEq(log.emitter, _address(".order_paid_log.emitter"));
        assertEq(log.topics, vm.parseJsonBytes32Array(json, ".order_paid_log.topics"));
        assertEq(log.data, _bytes(".order_paid_log.data"));
    }

    function test_Vectors_DeadlineCases() public {
        for (uint256 i = 0; i < _length(".deadline_cases"); i++) {
            string memory at = _at(".deadline_cases", i);
            string memory order = _orderPath(_string(string.concat(at, ".order")));
            ICheckout.OrderTerms memory terms = _orderTerms(order);
            assertEq(terms.deadline, _uint(string.concat(at, ".deadline")));
            uint256 blockTime = _uint(string.concat(at, ".block_time"));
            address vectorPayer = _address(".order_paid_log.payer");

            uint256 snapshot = vm.snapshotState();
            _fundAndApprove(vectorPayer, terms, address(checkout));
            vm.warp(blockTime);
            if (!vm.parseJsonBool(json, string.concat(at, ".pays"))) {
                vm.expectRevert(
                    abi.encodeWithSelector(ICheckout.OrderExpired.selector, terms.orderId, terms.deadline, blockTime)
                );
            }
            _pay(vectorPayer, terms, _bytes(string.concat(order, ".signature")));
            vm.revertToState(snapshot);
        }
    }

    function test_Vectors_Retire() public {
        bytes32 typeHash = _bytes32(".retire.type_hash");
        bytes32 structHash = _bytes32(".retire.struct_hash");
        bytes32 digest = _bytes32(".retire.digest");
        bytes memory signature = _bytes(".retire.signature");
        assertEq(keccak256(bytes(_string(".retire.type"))), typeHash);
        assertEq(_address(".retire.checkout"), address(checkout));
        assertEq(keccak256(abi.encode(typeHash, address(checkout))), structHash);
        assertEq(keccak256(abi.encodePacked("\x19\x01", _bytes32(".domain.separator"), structHash)), digest);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(SIGNER_KEY, digest);
        assertEq(abi.encodePacked(r, s, v), signature);

        vm.recordLogs();
        checkout.retire(signature);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertTrue(checkout.retired());
        assertEq(logs.length, 1);
        assertEq(logs[0].emitter, address(checkout));
        assertEq(logs[0].topics.length, 1);
        assertEq(logs[0].topics[0], _bytes32(".retire.retired_topic0"));
    }

    /// Each case keeps a signed order's signature and changes one input of the digest. The contract
    /// computes that same digest, the signature does not recover the signer over it, and pay refuses it.
    function test_Vectors_NegativeCases() public {
        address vectorPayer = _address(".order_paid_log.payer");
        for (uint256 i = 0; i < _length(".negative_cases"); i++) {
            string memory at = _at(".negative_cases", i);
            ICheckout.OrderTerms memory terms = _orderTerms(at);
            bytes32 digest = _bytes32(string.concat(at, ".digest"));
            bytes memory signature = _bytes(string.concat(at, ".signature"));
            address target = _address(string.concat(at, ".verifying_contract"));

            // Same signature and order as the signed order; only chain id, contract, or amount differ.
            string memory signed = _orderPath(_string(string.concat(at, ".signed_order")));
            ICheckout.OrderTerms memory signedTerms = _orderTerms(signed);
            assertEq(signature, _bytes(string.concat(signed, ".signature")));
            assertEq(terms.orderId, signedTerms.orderId);
            assertEq(terms.token, signedTerms.token);
            assertEq(terms.receiver, signedTerms.receiver);
            assertEq(terms.deadline, signedTerms.deadline);

            uint256 snapshot = vm.snapshotState();
            if (target != address(checkout)) _deployCheckout(target);
            vm.chainId(_uint(string.concat(at, ".chain_id")));

            assertEq(Checkout(target).hashOrderTerms(terms), digest);
            (uint8 v, bytes32 r, bytes32 s) = _split(signature);
            assertNotEq(ecrecover(digest, v, r, s), signer);

            _fundAndApprove(vectorPayer, terms, target);
            _assertSignatureRefused(Checkout(target), vectorPayer, terms, signature);
            vm.revertToState(snapshot);
        }
    }

    /// `payer` pays `terms` on `target` with `signature` and the engine's receiver check for the current chain and
    /// `target`, so only the terms signature can refuse it, and `pay` reverts InvalidSignature.
    function _assertSignatureRefused(
        Checkout target,
        address vectorPayer,
        ICheckout.OrderTerms memory terms,
        bytes memory signature
    ) private {
        uint64 checkedAt = _checkedAt();
        bytes memory receiverCheck = CheckoutSpec.sign(
            SIGNER_KEY,
            CheckoutSpec.receiverCheckDigest(terms.orderId, terms.receiver, checkedAt, block.chainid, address(target))
        );
        vm.expectRevert(abi.encodeWithSelector(ICheckout.InvalidSignature.selector, terms.orderId));
        vm.prank(vectorPayer);
        target.pay(terms, signature, checkedAt, receiverCheck);
    }

    function test_Vectors_ReceiverCheckTypeAndLifetime() public view {
        bytes32 typeHash = _bytes32(".receiver_check.type_hash");
        assertEq(keccak256(bytes(_string(".receiver_check.type"))), typeHash);
        assertEq(checkout.RECEIVER_CHECK_TYPEHASH(), typeHash);
        assertEq(checkout.RECEIVER_CHECK_LIFETIME(), _uint(".receiver_check.lifetime"));
    }

    /// Each receiver check names its order's id and receiver. Its digest equals the contract's, its signature is the
    /// signing key's deterministic signature of it, and the contract takes the order's payment with it in a block at
    /// its checkedAt.
    function test_Vectors_ReceiverChecks() public {
        for (uint256 i = 0; i < _length(".receiver_checks"); i++) {
            string memory at = _at(".receiver_checks", i);
            _assertReceiverCheckDigest(at);

            string memory order = _orderPath(_string(string.concat(at, ".order")));
            ICheckout.OrderTerms memory terms = _orderTerms(order);
            uint64 checkedAt = uint64(_uint(string.concat(at, ".checked_at")));
            address vectorPayer = _address(".order_paid_log.payer");
            uint256 snapshot = vm.snapshotState();
            _fundAndApprove(vectorPayer, terms, address(checkout));
            vm.warp(checkedAt);
            vm.prank(vectorPayer);
            checkout.pay(
                terms, _bytes(string.concat(order, ".signature")), checkedAt, _bytes(string.concat(at, ".signature"))
            );
            assertEq(checkout.paidBy(terms.orderId), vectorPayer);
            vm.revertToState(snapshot);
        }
    }

    /// The check at `at` names its order's id and receiver, and its struct hash, digest, and signature are the ones
    /// EIP-712 and the signing key give.
    function _assertReceiverCheckDigest(string memory at) private view {
        ICheckout.OrderTerms memory terms = _orderTerms(_orderPath(_string(string.concat(at, ".order"))));
        bytes16 orderId = _bytes16(string.concat(at, ".order_id"));
        address checkedReceiver = _address(string.concat(at, ".receiver"));
        uint64 checkedAt = uint64(_uint(string.concat(at, ".checked_at")));
        bytes32 structHash = _bytes32(string.concat(at, ".struct_hash"));
        bytes32 digest = _bytes32(string.concat(at, ".digest"));

        assertEq(orderId, terms.orderId);
        assertEq(checkedReceiver, terms.receiver);
        assertEq(
            keccak256(abi.encode(_bytes32(".receiver_check.type_hash"), orderId, checkedReceiver, checkedAt)),
            structHash
        );
        assertEq(keccak256(abi.encodePacked("\x19\x01", _bytes32(".domain.separator"), structHash)), digest);
        assertEq(checkout.hashReceiverCheck(orderId, checkedReceiver, checkedAt), digest);
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(SIGNER_KEY, digest);
        assertEq(abi.encodePacked(r, s, v), _bytes(string.concat(at, ".signature")));
    }

    /// Block times around one receiver check's window: the contract takes the payment exactly when the case says it
    /// pays, and otherwise reverts ReceiverCheckOutsideWindow with the check's checkedAt and the block time.
    function test_Vectors_ReceiverCheckWindowCases() public {
        address vectorPayer = _address(".order_paid_log.payer");
        for (uint256 i = 0; i < _length(".receiver_check_window_cases"); i++) {
            string memory at = _at(".receiver_check_window_cases", i);
            string memory check = _checkPath(_string(string.concat(at, ".check")));
            ICheckout.OrderTerms memory terms = _orderTerms(_orderPath(_string(string.concat(check, ".order"))));
            uint64 checkedAt = uint64(_uint(string.concat(check, ".checked_at")));
            assertEq(checkedAt, _uint(string.concat(at, ".checked_at")));
            uint256 blockTime = _uint(string.concat(at, ".block_time"));
            bytes memory signature =
                _bytes(string.concat(_orderPath(_string(string.concat(check, ".order"))), ".signature"));

            uint256 snapshot = vm.snapshotState();
            _fundAndApprove(vectorPayer, terms, address(checkout));
            vm.warp(blockTime);
            if (!vm.parseJsonBool(json, string.concat(at, ".pays"))) {
                vm.expectRevert(
                    abi.encodeWithSelector(
                        ICheckout.ReceiverCheckOutsideWindow.selector, terms.orderId, checkedAt, blockTime
                    )
                );
            }
            vm.prank(vectorPayer);
            checkout.pay(terms, signature, checkedAt, _bytes(string.concat(check, ".signature")));
            vm.revertToState(snapshot);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // JSON helpers
    // ---------------------------------------------------------------------------------------------

    function _fundAndApprove(address owner, ICheckout.OrderTerms memory terms, address spender) private {
        MockERC20Permit(terms.token).mint(owner, terms.amount);
        vm.prank(owner);
        MockERC20Permit(terms.token).approve(spender, terms.amount);
    }

    /// @dev r || s || v, 65 bytes, as the vectors store it.
    function _split(bytes memory signature) private pure returns (uint8 v, bytes32 r, bytes32 s) {
        assertEq(signature.length, SIGNATURE_LENGTH);
        assembly ("memory-safe") {
            r := mload(add(signature, 0x20))
            s := mload(add(signature, 0x40))
            v := byte(0, mload(add(signature, 0x60)))
        }
    }

    function _orderTerms(string memory at) private view returns (ICheckout.OrderTerms memory) {
        return ICheckout.OrderTerms({
            orderId: _bytes16(string.concat(at, ".order_id")),
            token: _address(string.concat(at, ".token")),
            amount: _uint(string.concat(at, ".amount")),
            receiver: _address(string.concat(at, ".receiver")),
            deadline: uint64(_uint(string.concat(at, ".deadline")))
        });
    }

    function _orderPath(string memory name) private view returns (string memory) {
        for (uint256 i = 0; i < _length(".orders"); i++) {
            string memory at = _at(".orders", i);
            if (keccak256(bytes(_string(string.concat(at, ".name")))) == keccak256(bytes(name))) return at;
        }
        revert(string.concat("no order named ", name));
    }

    function _checkPath(string memory name) private view returns (string memory) {
        for (uint256 i = 0; i < _length(".receiver_checks"); i++) {
            string memory at = _at(".receiver_checks", i);
            if (keccak256(bytes(_string(string.concat(at, ".name")))) == keccak256(bytes(name))) return at;
        }
        revert(string.concat("no receiver check named ", name));
    }

    function _at(string memory array, uint256 index) private pure returns (string memory) {
        return string.concat(array, "[", vm.toString(index), "]");
    }

    /// @dev Fails on an empty or missing array, so a loop over it cannot pass by running zero times.
    function _length(string memory array) private view returns (uint256 length) {
        while (vm.keyExistsJson(json, _at(array, length))) length++;
        assertGt(length, 0, array);
    }

    function _assertUuidIs(string memory uuid, bytes16 orderId) private pure {
        assertEq(vm.parseBytes(string.concat("0x", vm.replace(uuid, "-", ""))), abi.encodePacked(orderId), uuid);
    }

    function _string(string memory key) private view returns (string memory) {
        return vm.parseJsonString(json, key);
    }

    function _uint(string memory key) private view returns (uint256) {
        return vm.parseJsonUint(json, key);
    }

    function _address(string memory key) private view returns (address) {
        return vm.parseJsonAddress(json, key);
    }

    function _bytes32(string memory key) private view returns (bytes32) {
        return vm.parseJsonBytes32(json, key);
    }

    function _bytes(string memory key) private view returns (bytes memory) {
        return vm.parseJsonBytes(json, key);
    }

    function _bytes16(string memory key) private view returns (bytes16) {
        bytes memory raw = _bytes(key);
        assertEq(raw.length, ORDER_ID_LENGTH, key);
        return bytes16(raw);
    }
}
