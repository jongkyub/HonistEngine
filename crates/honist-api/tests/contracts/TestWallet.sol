// SPDX-License-Identifier: UNLICENSED
pragma solidity 0.8.28;

/// A smart wallet for the wallet proof tests (EIP-1271): it accepts a signature that its owner's
/// key made over the hash. A test may set it to answer any bytes instead, or to revert.
contract TestWallet {
    bytes4 internal constant MAGIC_VALUE = 0x1626ba7e;
    bytes4 internal constant REFUSED = 0xffffffff;

    enum Mode {
        Owner,
        Answer,
        Revert
    }

    address public immutable owner;
    Mode public mode;
    bytes public answer;

    constructor(address walletOwner) {
        owner = walletOwner;
    }

    /// From now on `isValidSignature` returns exactly `raw`, whatever it is asked.
    function setAnswer(bytes calldata raw) external {
        mode = Mode.Answer;
        answer = raw;
    }

    /// From now on `isValidSignature` reverts.
    function setRevert() external {
        mode = Mode.Revert;
    }

    function isValidSignature(bytes32 hash, bytes calldata signature) external view returns (bytes4) {
        if (mode == Mode.Revert) {
            revert("the test wallet refuses");
        }
        if (mode == Mode.Answer) {
            bytes memory raw = answer;
            assembly {
                return(add(raw, 32), mload(raw))
            }
        }
        if (signature.length != 65) {
            return REFUSED;
        }
        bytes32 r = bytes32(signature[0:32]);
        bytes32 s = bytes32(signature[32:64]);
        uint8 v = uint8(signature[64]);
        return ecrecover(hash, v, r, s) == owner ? MAGIC_VALUE : REFUSED;
    }
}

/// Deploys a `TestWallet` at an address known before it exists (CREATE2), as a smart wallet's
/// factory does, so a test can sign for a wallet that is not deployed yet (ERC-6492).
contract TestWalletFactory {
    function deploy(address walletOwner, bytes32 salt) external returns (address) {
        return address(new TestWallet{salt: salt}(walletOwner));
    }

    function walletAddress(address walletOwner, bytes32 salt) external view returns (address) {
        bytes32 initCodeHash = keccak256(abi.encodePacked(type(TestWallet).creationCode, abi.encode(walletOwner)));
        return address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, initCodeHash)))));
    }
}
