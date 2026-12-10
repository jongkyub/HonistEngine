// SPDX-License-Identifier: MIT
pragma solidity 0.8.28;

/// @notice A test stand-in for the checkout contract that emits whatever `OrderPaid` log it is told
/// to and moves tokens it was approved to move, in any order, within one transaction. The chain
/// reader tests use it for the payments the real contract refuses: a second payment of one order,
/// a payment past its deadline, and a payment whose transfer does not match it.
contract FakeCheckout {
    event OrderPaid(
        bytes16 indexed orderId,
        address indexed payer,
        address indexed receiver,
        address token,
        uint256 amount,
        uint64 deadline
    );

    enum Kind {
        OrderPaid,
        Transfer,
        RawLog
    }

    /// One step of `run`. `OrderPaid` emits the event with the step's fields. `Transfer` calls
    /// `token.transferFrom(payer, receiver, amount)`. `RawLog` emits a log with topic `topic` and
    /// data `data`.
    struct Step {
        Kind kind;
        bytes16 orderId;
        address payer;
        address receiver;
        address token;
        uint256 amount;
        uint64 deadline;
        bytes32 topic;
        bytes data;
    }

    function run(Step[] calldata steps) external {
        for (uint256 i = 0; i < steps.length; i++) {
            Step calldata step = steps[i];
            if (step.kind == Kind.OrderPaid) {
                emit OrderPaid(step.orderId, step.payer, step.receiver, step.token, step.amount, step.deadline);
            } else if (step.kind == Kind.Transfer) {
                (bool ok, bytes memory answer) = step.token.call(
                    abi.encodeWithSignature("transferFrom(address,address,uint256)", step.payer, step.receiver, step.amount)
                );
                require(ok && (answer.length == 0 || abi.decode(answer, (bool))), "transfer failed");
            } else {
                bytes memory data = step.data;
                bytes32 topic = step.topic;
                assembly {
                    log1(add(data, 32), mload(data), topic)
                }
            }
        }
    }
}
