// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Vm} from "forge-std/Vm.sol";
import {ICheckout} from "../../src/ICheckout.sol";

/// @notice EIP-712 digests and signatures built from docs/checkout-contract.md, without calling the
/// contract, so a test's expected value never comes from the code under test.
library CheckoutSpec {
    Vm private constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    string internal constant DOMAIN_NAME = "HonistCheckout";
    string internal constant DOMAIN_VERSION = "1";
    bytes32 internal constant EIP712_DOMAIN_TYPEHASH =
        keccak256("EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)");
    bytes32 internal constant ORDER_TERMS_TYPEHASH =
        keccak256("OrderTerms(bytes16 orderId,address token,uint256 amount,address receiver,uint64 deadline)");
    bytes32 internal constant RETIRE_TYPEHASH = keccak256("Retire(address checkout)");
    bytes32 internal constant RECEIVER_CHECK_TYPEHASH =
        keccak256("ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)");
    // A receiver check pays from its checkedAt until this many seconds after it, both ends included.
    uint64 internal constant RECEIVER_CHECK_LIFETIME = 120;
    bytes32 internal constant PERMIT_TYPEHASH =
        keccak256("Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)");

    // From `forge inspect Checkout storageLayout`. Slots 0 and 1 are EIP712's empty string fallbacks.
    uint256 internal constant PAID_BY_SLOT = 2;
    uint256 internal constant RETIRED_SLOT = 3;

    function domainSeparator(uint256 chainId, address verifyingContract) internal pure returns (bytes32) {
        return keccak256(
            abi.encode(
                EIP712_DOMAIN_TYPEHASH,
                keccak256(bytes(DOMAIN_NAME)),
                keccak256(bytes(DOMAIN_VERSION)),
                chainId,
                verifyingContract
            )
        );
    }

    function typedDigest(bytes32 separator, bytes32 structHash) internal pure returns (bytes32) {
        return keccak256(abi.encodePacked("\x19\x01", separator, structHash));
    }

    function orderStructHash(ICheckout.OrderTerms memory terms) internal pure returns (bytes32) {
        return keccak256(
            abi.encode(ORDER_TERMS_TYPEHASH, terms.orderId, terms.token, terms.amount, terms.receiver, terms.deadline)
        );
    }

    function orderDigest(ICheckout.OrderTerms memory terms, uint256 chainId, address verifyingContract)
        internal
        pure
        returns (bytes32)
    {
        return typedDigest(domainSeparator(chainId, verifyingContract), orderStructHash(terms));
    }

    function retireDigest(uint256 chainId, address target) internal pure returns (bytes32) {
        return typedDigest(domainSeparator(chainId, target), keccak256(abi.encode(RETIRE_TYPEHASH, target)));
    }

    function receiverCheckDigest(
        bytes16 orderId,
        address receiver,
        uint64 checkedAt,
        uint256 chainId,
        address verifyingContract
    ) internal pure returns (bytes32) {
        return typedDigest(
            domainSeparator(chainId, verifyingContract),
            keccak256(abi.encode(RECEIVER_CHECK_TYPEHASH, orderId, receiver, checkedAt))
        );
    }

    /// @dev Whether the contract takes a payment in a block at `blockTime` with a receiver check of `checkedAt`.
    function receiverCheckAdmits(uint64 checkedAt, uint256 blockTime) internal pure returns (bool) {
        return checkedAt <= blockTime && blockTime - checkedAt <= RECEIVER_CHECK_LIFETIME;
    }

    /// @dev The EIP-2612 permit digest for exactly the permit the checkout page asks the payer to sign.
    function permitDigest(
        bytes32 tokenDomainSeparator,
        address owner,
        address spender,
        ICheckout.OrderTerms memory terms,
        uint256 nonce
    ) internal pure returns (bytes32) {
        return typedDigest(
            tokenDomainSeparator,
            keccak256(abi.encode(PERMIT_TYPEHASH, owner, spender, terms.amount, nonce, terms.deadline))
        );
    }

    /// @dev 65 bytes, r || s || v, as the engine stores it.
    function sign(uint256 key, bytes32 digest) internal pure returns (bytes memory) {
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(key, digest);
        return abi.encodePacked(r, s, v);
    }

    function paidBySlot(bytes16 orderId) internal pure returns (bytes32) {
        return keccak256(abi.encode(orderId, PAID_BY_SLOT));
    }
}
