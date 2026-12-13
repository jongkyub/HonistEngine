// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {ICheckout} from "../../src/ICheckout.sol";
import {MockERC20Permit} from "./Tokens.sol";

/// @notice A smart-contract wallet that approves the checkout and pays in one call, as an EIP-5792 batch does.
/// The payer the checkout sees is this contract, while `tx.origin` is whoever started the transaction.
contract SmartWallet {
    function approveAndPay(
        MockERC20Permit token,
        ICheckout checkout,
        ICheckout.OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck
    ) external {
        token.approve(address(checkout), terms.amount);
        checkout.pay(terms, signature, checkedAt, receiverCheck);
    }

    /// The permit a contract wallet hands over is one nobody signed, so the checkout's permit call fails and the
    /// allowance this wallet just granted is what pays.
    function approveAndPayWithPermit(
        MockERC20Permit token,
        ICheckout checkout,
        ICheckout.OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck
    ) external {
        token.approve(address(checkout), terms.amount);
        checkout.payWithPermit(terms, signature, checkedAt, receiverCheck, 27, bytes32(uint256(1)), bytes32(uint256(1)));
    }
}
