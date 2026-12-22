// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {Checkout} from "../../src/Checkout.sol";

/// @notice A checkout contract that is not this release's: it answers every read that `honist contract add`
/// checks exactly as `Checkout` does, and its code holds one more function.
contract ImpostorCheckout is Checkout {
    constructor(address signer) Checkout(signer) {}

    function impostor() external pure returns (bool) {
        return true;
    }
}
