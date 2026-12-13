// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

import {ERC20} from "@openzeppelin/contracts/token/ERC20/ERC20.sol";
import {ERC20Permit} from "@openzeppelin/contracts/token/ERC20/extensions/ERC20Permit.sol";
import {ICheckout} from "../../src/ICheckout.sol";

/// @notice Stands in for USDC: an ERC-20 with EIP-2612 permit and 6 decimals that anyone can mint.
contract MockERC20Permit is ERC20, ERC20Permit {
    uint8 private constant USDC_DECIMALS = 6;

    constructor() ERC20("USDC", "USDC") ERC20Permit("USDC") {}

    function decimals() public pure override returns (uint8) {
        return USDC_DECIMALS;
    }

    function mint(address to, uint256 amount) external {
        _mint(to, amount);
    }
}

/// @notice Reverts on every call. Terms naming this token show whether the checkout called the token
/// before a refusal: a refusal that comes back unchanged means no token call ran first.
contract UntouchableToken {
    error TokenTouched();

    fallback() external {
        revert TokenTouched();
    }
}

/// @notice Calls back into the checkout from inside `transferFrom` or `permit`, replaying the order being
/// paid, and records what the checkout answered. Then it runs the token call as usual.
contract ReentrantToken is MockERC20Permit {
    /// The token call that re-enters the checkout.
    enum Hook {
        None,
        TransferFrom,
        Permit
    }

    ICheckout private checkout;
    ICheckout.OrderTerms private replayTerms;
    bytes private replaySignature;
    uint64 private replayCheckedAt;
    bytes private replayReceiverCheck;
    Hook private armedOn;

    bool public reentrySucceeded;
    bytes public reentryError;

    function arm(
        ICheckout target,
        ICheckout.OrderTerms calldata terms,
        bytes calldata signature,
        uint64 checkedAt,
        bytes calldata receiverCheck,
        Hook hook
    ) external {
        checkout = target;
        replayTerms = terms;
        replaySignature = signature;
        replayCheckedAt = checkedAt;
        replayReceiverCheck = receiverCheck;
        armedOn = hook;
    }

    function transferFrom(address from, address to, uint256 value) public override returns (bool) {
        _reenterOn(Hook.TransferFrom);
        return super.transferFrom(from, to, value);
    }

    function permit(address owner, address spender, uint256 value, uint256 deadline, uint8 v, bytes32 r, bytes32 s)
        public
        override
    {
        _reenterOn(Hook.Permit);
        super.permit(owner, spender, value, deadline, v, r, s);
    }

    function _reenterOn(Hook hook) private {
        if (armedOn != hook) return;
        armedOn = Hook.None;
        try checkout.pay(replayTerms, replaySignature, replayCheckedAt, replayReceiverCheck) {
            reentrySucceeded = true;
        } catch (bytes memory err) {
            reentryError = err;
        }
    }
}

/// @notice Returns false from `transferFrom` and moves nothing, as some ERC-20 tokens do instead of reverting.
contract FalseReturningToken is MockERC20Permit {
    function transferFrom(address, address, uint256) public pure override returns (bool) {
        return false;
    }
}

// How far SkewedToken moves the receiver's balance off the value: one base unit, the smallest skew there is, so a
// check that is off by one still fails a test.
uint256 constant SKEW = 1;

/// @notice Returns true from `transferFrom` while the receiver's balance changes by something other than the
/// value: the four ways a token breaks an exact payment. Every way but MovesNothing first spends the
/// allowance and moves the value from the payer, as a real transfer does.
contract SkewedToken is MockERC20Permit {
    enum Skew {
        // Keeps SKEW of every transfer, so the receiver gets value - SKEW.
        KeepsFee,
        // Moves nothing at all.
        MovesNothing,
        // Credits the receiver value + SKEW.
        CreditsMore,
        // Takes value + SKEW back from the receiver after paying it, so its balance ends SKEW lower.
        LowersReceiver
    }

    Skew public immutable skew;

    constructor(Skew skew_) {
        skew = skew_;
    }

    function transferFrom(address from, address to, uint256 value) public override returns (bool) {
        if (skew == Skew.MovesNothing) return true;
        super.transferFrom(from, to, value);
        if (skew == Skew.KeepsFee) _transfer(to, address(this), SKEW);
        else if (skew == Skew.CreditsMore) _mint(to, SKEW);
        else _burn(to, value + SKEW);
        return true;
    }
}

/// @notice Every call succeeds and returns nothing, so a call that expects a return value cannot decode one.
contract AcceptingFallbackToken {
    fallback() external {}
}

/// @notice An ERC-20 with permit whose `balanceOf` always reverts.
contract BalanceOfRevertingToken is MockERC20Permit {
    error BalanceOfBlocked();

    function balanceOf(address) public pure override returns (uint256) {
        revert BalanceOfBlocked();
    }
}

/// @notice A token whose balances wrap at 2^256 instead of reverting, because `transferFrom` moves them with
/// unchecked arithmetic. Tests write balances directly, so a receiver can start next to the 2^256 limit. The
/// allowance is always the maximum and there is no `permit`, so on the permit path the checkout's permit call
/// reverts and its allowance check passes.
contract WrappingToken {
    mapping(address account => uint256 balance) public balanceOf;

    function setBalance(address account, uint256 balance) external {
        balanceOf[account] = balance;
    }

    function allowance(address, address) external pure returns (uint256) {
        return type(uint256).max;
    }

    function transferFrom(address from, address to, uint256 value) external returns (bool) {
        unchecked {
            balanceOf[from] -= value;
            balanceOf[to] += value;
        }
        return true;
    }
}
