// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Test} from "forge-std/Test.sol";
import {Checkout} from "../../src/Checkout.sol";
import {ICheckout} from "../../src/ICheckout.sol";
import {CheckoutSpec} from "./CheckoutSpec.sol";
import {MockERC20Permit} from "./Tokens.sol";

/// @notice Deploys Checkout the way test-vectors/checkout.inputs.json fixes it: Base Sepolia's chain id,
/// the address anvil account 0 deploys to at nonce 0, and anvil account 0 as the signer.
abstract contract CheckoutTestBase is Test {
    uint256 internal constant CHAIN_ID = 84532;
    address internal constant CHECKOUT_ADDRESS = 0x5FbDB2315678afecb367f032d93F642f64180aa3;
    // Anvil account 0. A public test key.
    uint256 internal constant SIGNER_KEY = 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80;
    uint256 internal constant WRONG_KEY = uint256(keccak256("not the engine's signing key"));

    uint64 internal constant DEADLINE = 1_700_000_000;
    // The default order lifetime in docs/requirements.md. Tests start this long before DEADLINE.
    uint256 internal constant ORDER_LIFETIME = 15 minutes;
    // 1 USDC in base units (6 decimals).
    uint256 internal constant AMOUNT = 1_000_000;
    uint256 internal constant PAYER_FUNDS = 1_000 * AMOUNT;
    bytes16 internal constant ORDER_ID = 0x018f3a2c7b1e70008000000000000001;

    Checkout internal checkout;
    MockERC20Permit internal token;
    address internal signer;
    address internal payer;
    uint256 internal payerKey;
    address internal receiver;
    uint256 internal receiverKey;

    function setUp() public virtual {
        vm.chainId(CHAIN_ID);
        vm.warp(DEADLINE - ORDER_LIFETIME);
        signer = vm.addr(SIGNER_KEY);
        checkout = _deployCheckout(CHECKOUT_ADDRESS);
        token = new MockERC20Permit();
        (payer, payerKey) = makeAddrAndKey("payer");
        (receiver, receiverKey) = makeAddrAndKey("receiver");
        token.mint(payer, PAYER_FUNDS);
    }

    function _deployCheckout(address at) internal returns (Checkout) {
        deployCodeTo("Checkout.sol:Checkout", abi.encode(signer), at);
        return Checkout(at);
    }

    function _terms(bytes16 orderId, uint256 amount) internal view returns (ICheckout.OrderTerms memory) {
        return ICheckout.OrderTerms({
            orderId: orderId, token: address(token), amount: amount, receiver: receiver, deadline: DEADLINE
        });
    }

    /// @dev The engine's signature over `terms` for the checkout under test on the current chain.
    function _signOrder(ICheckout.OrderTerms memory terms) internal view returns (bytes memory) {
        return CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.orderDigest(terms, vm.getChainId(), address(checkout)));
    }

    /// @dev The engine's receiver check of `terms` at `checkedAt` for the checkout under test on the current chain.
    function _signReceiverCheck(ICheckout.OrderTerms memory terms, uint64 checkedAt)
        internal
        view
        returns (bytes memory)
    {
        return CheckoutSpec.sign(
            SIGNER_KEY,
            CheckoutSpec.receiverCheckDigest(
                terms.orderId, terms.receiver, checkedAt, vm.getChainId(), address(checkout)
            )
        );
    }

    /// @dev The checkedAt of a receiver check the engine signs just before a payment: the engine takes the time of the
    /// newest block it stored, and a test pays in the current block, so this is the current block time.
    function _checkedAt() internal view returns (uint64) {
        // forge-lint: disable-next-line(unsafe-typecast)
        return uint64(vm.getBlockTimestamp());
    }

    /// @dev The call data of `pay` with the engine's receiver check signed at the current block time.
    function _payCall(ICheckout.OrderTerms memory terms, bytes memory signature) internal view returns (bytes memory) {
        uint64 checkedAt = _checkedAt();
        return abi.encodeCall(ICheckout.pay, (terms, signature, checkedAt, _signReceiverCheck(terms, checkedAt)));
    }

    /// @dev The call data of `payWithPermit` with the engine's receiver check signed at the current block time.
    function _payWithPermitCall(
        ICheckout.OrderTerms memory terms,
        bytes memory signature,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) internal view returns (bytes memory) {
        uint64 checkedAt = _checkedAt();
        return abi.encodeCall(
            ICheckout.payWithPermit, (terms, signature, checkedAt, _signReceiverCheck(terms, checkedAt), v, r, s)
        );
    }

    function _retireSignature() internal view returns (bytes memory) {
        return CheckoutSpec.sign(SIGNER_KEY, CheckoutSpec.retireDigest(vm.getChainId(), address(checkout)));
    }

    /// @dev `ownerKey` signs the permit the checkout page asks for: the order's token, this checkout, the order's
    /// amount and deadline.
    function _signPermit(uint256 ownerKey, ICheckout.OrderTerms memory terms)
        internal
        view
        returns (uint8 v, bytes32 r, bytes32 s)
    {
        address owner = vm.addr(ownerKey);
        MockERC20Permit permitToken = MockERC20Permit(terms.token);
        bytes32 digest = CheckoutSpec.permitDigest(
            permitToken.DOMAIN_SEPARATOR(), owner, address(checkout), terms, permitToken.nonces(owner)
        );
        return vm.sign(ownerKey, digest);
    }

    function _approve(address owner, uint256 amount) internal {
        vm.prank(owner);
        token.approve(address(checkout), amount);
    }

    /// @dev `caller` pays `terms` through `pay` with the engine's receiver check signed at the current block time.
    function _pay(address caller, ICheckout.OrderTerms memory terms, bytes memory signature) internal {
        uint64 checkedAt = _checkedAt();
        bytes memory receiverCheck = _signReceiverCheck(terms, checkedAt);
        vm.prank(caller);
        checkout.pay(terms, signature, checkedAt, receiverCheck);
    }
}
