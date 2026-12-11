// SPDX-License-Identifier: UNLICENSED
pragma solidity 0.8.28;

/// A wallet for the wallet proof tests that answers every call as its mode says, to try how the
/// engine reads an EIP-1271 answer. `OddMode` in tests/api/chain.rs lists the modes in the same
/// order.
contract OddWallet {
    enum Mode {
        /// The magic word, exactly.
        Magic,
        /// The call data, echoed back: its first four bytes are the magic value, which is the
        /// selector of `isValidSignature`.
        Echo,
        /// The magic word to a caller that is the zero address, as an `eth_call` with no `from`
        /// is, and a zero word to any other.
        MagicToZeroCaller,
        /// The magic word to a caller that is a contract, and a zero word to any other.
        MagicToContractCaller,
        /// The magic word on an even block number, and a zero word on an odd one.
        MagicOnEvenBlock,
        /// Burns all gas.
        BurnGas,
        /// The invalid opcode.
        Invalid,
        /// A revert with a reason.
        RevertWithReason
    }

    bytes32 internal constant MAGIC_WORD = 0x1626ba7e00000000000000000000000000000000000000000000000000000000;

    Mode public mode;

    function setMode(Mode newMode) external {
        mode = newMode;
    }

    fallback() external {
        Mode m = mode;
        if (m == Mode.Magic) {
            answer(MAGIC_WORD);
        } else if (m == Mode.Echo) {
            assembly {
                calldatacopy(0, 0, calldatasize())
                return(0, calldatasize())
            }
        } else if (m == Mode.MagicToZeroCaller) {
            answer(msg.sender == address(0) ? MAGIC_WORD : bytes32(0));
        } else if (m == Mode.MagicToContractCaller) {
            answer(msg.sender.code.length > 0 ? MAGIC_WORD : bytes32(0));
        } else if (m == Mode.MagicOnEvenBlock) {
            answer(block.number % 2 == 0 ? MAGIC_WORD : bytes32(0));
        } else if (m == Mode.BurnGas) {
            while (true) {}
        } else if (m == Mode.Invalid) {
            assembly {
                invalid()
            }
        } else {
            revert("the odd wallet refuses");
        }
    }

    /// Returns `word`.
    function answer(bytes32 word) internal pure {
        assembly {
            mstore(0, word)
            return(0, 32)
        }
    }
}
