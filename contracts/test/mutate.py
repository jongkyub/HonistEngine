#!/usr/bin/env python3
"""Shows that the Foundry tests fail for a wrong checkout contract, one wrong version at a time.

A wrong version is `contracts/src/Checkout.sol` with a change that breaks one rule of the contract: a check
removed, swapped, or widened, a receiver check with the wrong window or digest, the wrong account or amount in the
transfer, a wrong or missing log, an extra function, a function that takes ether. WRONG_VERSIONS below lists them, each with a short description of what it
gets wrong. This script applies one wrong version at a time, runs the tests, and fails when a wrong version that
compiles passes them. `just check-contract-mutants` runs it.

Usage: python3 -I contracts/test/mutate.py [WORD...]
With words, it runs only the wrong versions whose id or description holds one of them.
Work folders, one log per wrong version, and results.tsv go to target/contract-mutants.

Work folders. The script copies contracts/ and test-vectors/ into one folder per job under
target/contract-mutants (contracts/out and contracts/cache are left behind, and copied files get fresh
modification times) and runs one wrong version in each job at a time. It never edits the repository's own files.

One wrong version. The script checks that every file the wrong version edits has the sha256 of the repository's
file, applies the wrong version's text edits (each old text must occur exactly once), builds, runs the tests in
each mode, writes the original bytes back, and checks the sha256 again.

Builds. First `forge build` with the repository's own settings (`deny = "warnings"` in foundry.toml). Its result is
only recorded: a wrong version that build rejects shows "REJECTED" in the table with the first diagnostic. Then
`FOUNDRY_DENY=never forge build`, which must succeed, so a wrong version never fails a test run by not
compiling. Every test run uses FOUNDRY_DENY=never. A wrong version marked UNCOMPILABLE is built that way against
the tests as they are. When that build fails, the table says "NOT COMPILABLE against the tests", quotes the first
compiler error, and no test runs. Such a wrong version is never counted as caught, and the script fails when one
of them compiles after all.

Modes. fixed: forge test with every `invariant_` campaign and every `testFuzz_` test left out
(`--no-match-test "testFuzz_|invariant_"`), so only fixed-input tests can fail. full: the whole suite.
A wrong version is caught in a mode when at least one forge test fails in it.

Before the first wrong version, the unmodified copy must pass both modes with the repository's own settings.
Before every test run the script clears contracts/cache/invariant, contracts/cache/fuzz, and
contracts/cache/test-failures, because forge replays a failure saved in those folders before it generates new
inputs, and a sequence that broke one wrong version must not be reported against the next.

Exit status 0 only when every wrong version that compiles fails a test in every mode, every file is restored,
and every wrong version applies and builds as described above.
"""

import concurrent.futures
import hashlib
import os
import queue
import re
import shutil
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import NamedTuple

sys.stdout.reconfigure(line_buffering=True)

REPO = Path(__file__).resolve().parents[2]
CONTRACTS = REPO / "contracts"
VECTORS = REPO / "test-vectors"
WORK = REPO / "target" / "contract-mutants"
LOG_DIR = WORK / "logs"

CHECKOUT_FILE = "src/Checkout.sol"
INTERFACE_FILE = "src/ICheckout.sol"
FIXED_INPUT_CONTRACT = "CheckoutFixedInputTest."

# The fixed mode leaves out the tests that draw random inputs.
FIXED_ONLY = "testFuzz_|invariant_"
MODES = {"fixed": ["--no-match-test", FIXED_ONLY], "full": []}
# Under contracts/cache: the invariant and fuzz failure_persist_dir folders, and the list `forge test --rerun` reads.
FAILURE_CACHES = ("invariant", "fuzz", "test-failures")
# Left out of the copy of contracts/, so every job builds from nothing.
BUILD_OUTPUT = {"out", "cache"}
# Foundry reads FOUNDRY_* variables over foundry.toml, so the script passes none of the caller's on.
FOUNDRY_ENV_PREFIX = "FOUNDRY_"
WARNINGS_ALLOWED = {"FOUNDRY_DENY": "never"}

# Each forge build and test run already uses several cores. On a 10-core machine, 27 wrong versions took 285 s with
# 3 jobs, 208 s with 5 jobs, and 189 s with 10 jobs, so more jobs than this save little.
MAX_JOBS = 5
JOBS = min(os.cpu_count() or 1, MAX_JOBS)
FORGE_TIMEOUT_SECONDS = 1800
FAILURE_NAMES_SHOWN = 1
DIAGNOSTIC_LINES_AFTER = 3
ERROR_TEXT_TAIL = 200
LOG_TAIL = 3000


class Abort(Exception):
    """A fault that makes every later result unreliable, such as a file that was not restored."""


class Run(NamedTuple):
    code: int
    output: str
    seconds: float


# ---------------------------------------------------------------------------------------------------------------
# Wrong versions
#
# `edits` maps a path relative to contracts/ to a list of (old, new) text replacements, applied in order to the
# current text of that file. Every old text occurs exactly once.
# ---------------------------------------------------------------------------------------------------------------

Edits = dict[str, list[tuple[str, str]]]


@dataclass(frozen=True)
class Wrong:
    ident: str
    what: str
    edits: Edits
    uncompilable: bool = False


def checkout(*pairs: tuple[str, str]) -> Edits:
    return {CHECKOUT_FILE: list(pairs)}


# Lines of Checkout.sol, exactly as the file has them.
RETIRED = "        if (retired) revert ContractRetired();\n        address prior = paidBy[terms.orderId];\n"
PRIOR = "        address prior = paidBy[terms.orderId];\n"
PAID = "        if (prior != address(0)) revert OrderAlreadyPaid(terms.orderId, prior);\n"
PAID_TEST = "if (prior != address(0)) revert OrderAlreadyPaid"
EXPIRED = (
    "        // Block time is the deadline clock on purpose (decision 7), so the lint does not apply.\n"
    "        // forge-lint: disable-next-line(block-timestamp)\n"
    "        if (block.timestamp > terms.deadline) revert OrderExpired(terms.orderId, terms.deadline, block.timestamp);\n"
)
DEADLINE_TEST = "if (block.timestamp > terms.deadline)"
DEADLINE_IF = (
    "        if (block.timestamp > terms.deadline) revert OrderExpired(terms.orderId, terms.deadline, block.timestamp);"
)
ZERO = "        if (terms.amount == 0) revert ZeroAmount(terms.orderId);\n"
CALLER = "        if (msg.sender == terms.receiver) revert CallerIsReceiver(terms.orderId);\n"
CHECKOUT_RECEIVER = "        if (terms.receiver == address(this)) revert ReceiverIsCheckout(terms.orderId);\n"
SIGNATURE = (
    "        (address recovered, ECDSA.RecoverError err,) = ECDSA.tryRecover(_digest(terms), signature);\n"
    "        if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidSignature(terms.orderId);\n"
)
SIGNER_TEST = "recovered != SIGNER) revert InvalidSignature"
SIGNATURE_IF = (
    "        if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidSignature(terms.orderId);"
)
SIGNATURE_TEST = "if (err != ECDSA.RecoverError.NoError || recovered != SIGNER) revert InvalidSignature(terms.orderId);"
WRITE = "        paidBy[terms.orderId] = msg.sender;\n"
WRITE_LINE = "        paidBy[terms.orderId] = msg.sender;"
RETIRED_LINE = "        if (retired) revert ContractRetired();\n"
TRANSFER = "        IERC20(terms.token).safeTransferFrom(msg.sender, terms.receiver, terms.amount);\n"
TRANSFER_CALL = "IERC20(terms.token).safeTransferFrom(msg.sender, terms.receiver, terms.amount);"
ACCEPT_PARAMETERS = (
    "        OrderTerms calldata terms,\n        bytes calldata signature,\n        uint64 checkedAt,\n"
    "        bytes calldata receiverCheck\n"
)
ACCEPT_START = "    function _accept(\n" + ACCEPT_PARAMETERS + "    ) private {"
SETTLE_START = "    function _settle(OrderTerms calldata terms) private {\n"
SETTLE_SIGNATURE = "    function _settle(OrderTerms calldata terms) private {"
CONTRACT_END = "\n    /// @dev EIP-712 digest."
HASH_FUNCTION = "    function hashOrderTerms(OrderTerms calldata terms) external view returns (bytes32 digest) {"
DIGEST_FIELDS = "                    ORDER_TERMS_TYPEHASH, terms.orderId, terms.token, terms.amount, terms.receiver, terms.deadline"
RETIRED_VARIABLE = "    bool public retired;\n"
RETIRE_TAIL = "        retired = true;\n        emit Retired();\n"
# The end of the last function and of the contract.
FILE_END = "    }\n}\n"

# The same function bodies, as the call sites of _accept and _settle have them.
ACCEPT_CALL = "        _accept(terms, signature, checkedAt, receiverCheck);"
PAY_HEAD = (
    "    function pay(OrderTerms calldata terms, bytes calldata signature, uint64 checkedAt, bytes calldata receiverCheck)\n"
    "        external\n    {\n"
)
PAY_BODY = PAY_HEAD + ACCEPT_CALL + "\n        _settle(terms);\n    }"
PAY_ACCEPT = PAY_HEAD + ACCEPT_CALL
PERMIT_ACCEPT = ACCEPT_CALL + "\n        try IERC20Permit"
PAY_SETTLE = ACCEPT_CALL + "\n        _settle(terms);\n    }"
PERMIT_SETTLE = "        }\n        _settle(terms);\n    }"
PERMIT_PATH = ACCEPT_CALL + "\n        try IERC20Permit("

# The receiver check of _accept: its window, then its signature (invariant I8), and what it is built from.
WINDOW_TEST = "checkedAt > block.timestamp || block.timestamp - checkedAt > RECEIVER_CHECK_LIFETIME"
WINDOW = (
    "        // Block time is the receiver check's clock too, so the lint does not apply.\n"
    "        // forge-lint: disable-next-line(block-timestamp)\n"
    "        if (" + WINDOW_TEST + ") {\n"
    "            revert ReceiverCheckOutsideWindow(terms.orderId, checkedAt, block.timestamp);\n"
    "        }\n"
)
CHECK_DIGEST_CALL = "_receiverCheckDigest(terms.orderId, terms.receiver, checkedAt)"
CHECK_SIGNER_TEST = "checkRecovered != SIGNER"
CHECK_SIGNATURE_IF = "        if (checkErr != ECDSA.RecoverError.NoError || checkRecovered != SIGNER) {\n"
CHECK_SIGNATURE = (
    "        (address checkRecovered, ECDSA.RecoverError checkErr,) =\n"
    "            ECDSA.tryRecover(" + CHECK_DIGEST_CALL + ", receiverCheck);\n"
    + CHECK_SIGNATURE_IF
    + "            revert InvalidReceiverCheckSignature(terms.orderId);\n"
    "        }\n"
)
LIFETIME = "    uint64 public constant RECEIVER_CHECK_LIFETIME = 120 seconds;\n"
CHECK_TYPE = "ReceiverCheck(bytes16 orderId,address receiver,uint64 checkedAt)"
CHECK_FIELDS = "abi.encode(RECEIVER_CHECK_TYPEHASH, orderId, receiver, checkedAt)"
# The two receiver checks as one private function that _accept or payWithPermit can call.
CHECK_RECEIVER = (
    "    function _checkReceiver(OrderTerms calldata terms, uint64 checkedAt, bytes calldata receiverCheck)"
    " private view {\n" + WINDOW + CHECK_SIGNATURE + "    }\n"
)
CHECK_RECEIVER_CALL = "        _checkReceiver(terms, checkedAt, receiverCheck);\n"

# Lines of _settle's exact-receipt check (invariant I7).
READ_BEFORE = "        uint256 balanceBefore = IERC20(terms.token).balanceOf(terms.receiver);\n"
READ_AFTER = "        uint256 balanceAfter = IERC20(terms.token).balanceOf(terms.receiver);\n"
OVERFLOW_NOTE = "        // Subtracts only after ruling out a fall, and never adds, so no balance or amount can overflow here.\n"
CONDITION = "balanceAfter < balanceBefore || balanceAfter - balanceBefore != terms.amount"
RECEIPT_IF = "        if (" + CONDITION + ") {"
RECEIPT_CHECK = (
    OVERFLOW_NOTE + RECEIPT_IF + "\n"
    "            revert ReceivedAmountMismatch(terms.orderId, balanceBefore, balanceAfter);\n"
    "        }\n"
)
# _settle without its receipt check: the log and the transfer, then the end of the function.
UNCHECKED_SETTLE = (
    "        emit OrderPaid(terms.orderId, msg.sender, terms.receiver, terms.token, terms.amount, terms.deadline);\n"
    + TRANSFER
)
PAY_SETTLE_END = "        _settle(terms);\n    }\n\n    function payWithPermit"
PERMIT_SETTLE_END = "        _settle(terms);\n    }\n\n    function retire"

# The OrderPaid log of _settle.
EMIT = "        emit OrderPaid(terms.orderId, msg.sender, terms.receiver, terms.token, terms.amount, terms.deadline);\n"
EMIT_LINE = EMIT.rstrip("\n")
CONTRACT_CALLER = "msg.sender.code.length != 0"
# The three function signatures a wrong version can make payable, with the same function in ICheckout.sol.
PAY_SIGNATURE = PAY_HEAD
PERMIT_SIGNATURE = (
    "    function payWithPermit(\n" + ACCEPT_PARAMETERS.replace("receiverCheck\n", "receiverCheck,\n") + "        uint8 v,\n        bytes32 r,\n        bytes32 s\n"
    "    ) external {\n"
)
RETIRE_SIGNATURE = "    function retire(bytes calldata signature) external {\n"
I_PAY = (
    "    function pay(OrderTerms calldata terms, bytes calldata signature, uint64 checkedAt, bytes calldata receiverCheck)\n"
    "        external;\n"
)
I_PERMIT = (
    "        uint8 v,\n        bytes32 r,\n        bytes32 s\n    ) external;\n"
)
I_RETIRE = "    function retire(bytes calldata signature) external;\n"
FALLBACK_PAYABLE = (CONTRACT_END, "\n    fallback() external payable {}\n" + CONTRACT_END)
RECEIVE_PAYABLE = (CONTRACT_END, "\n    receive() external payable {}\n" + CONTRACT_END)

# The suite casts an address to Checkout in three places, which Solidity refuses once Checkout has a payable
# fallback or receive (Error 7398). These edits, to the copy of the tests only, make the casts `payable(...)`.
PAYABLE_CASTS: Edits = {
    "test/utils/CheckoutTestBase.sol": [("        return Checkout(at);\n", "        return Checkout(payable(at));\n")],
    "test/Vectors.t.sol": [
        (
            "assertEq(Checkout(target).hashOrderTerms(terms), digest);",
            "assertEq(Checkout(payable(target)).hashOrderTerms(terms), digest);",
        ),
        (
            "            _assertSignatureRefused(Checkout(target), vectorPayer, terms, signature);\n",
            "            _assertSignatureRefused(Checkout(payable(target)), vectorPayer, terms, signature);\n",
        ),
    ],
}


def with_tests_cast_payable(edits: Edits) -> Edits:
    return {**edits, **PAYABLE_CASTS}


def edits_of(*parts: Edits) -> Edits:
    merged: Edits = {}
    for part in parts:
        for rel, pairs in part.items():
            merged.setdefault(rel, []).extend(pairs)
    return merged


# Pieces that several wrong versions share.
def add_function(code: str) -> Edits:
    """A function added in front of hashOrderTerms."""
    return checkout((HASH_FUNCTION, code + "\n" + HASH_FUNCTION))


def path_flag() -> Edits:
    """_accept gets `bool isPermit`: false from pay, true from payWithPermit."""
    return checkout(
        (ACCEPT_START, "    function _accept(\n" + ACCEPT_PARAMETERS.replace("receiverCheck\n", "receiverCheck,\n")
         + "        bool isPermit\n    ) private {"),
        (PAY_ACCEPT, PAY_HEAD + "        _accept(terms, signature, checkedAt, receiverCheck, false);"),
        (PERMIT_ACCEPT, "        _accept(terms, signature, checkedAt, receiverCheck, true);\n        try IERC20Permit"),
    )


def settle_flag() -> Edits:
    """_settle gets `bool isPermit`: false from pay, true from payWithPermit."""
    return checkout(
        (SETTLE_SIGNATURE, "    function _settle(OrderTerms calldata terms, bool isPermit) private {"),
        (PAY_SETTLE, ACCEPT_CALL + "\n        _settle(terms, false);\n    }"),
        (PERMIT_SETTLE, "        }\n        _settle(terms, true);\n    }"),
    )


def payer_parameter(pay_from: str, permit_from: str) -> Edits:
    """_settle gets `address from`, the account the tokens are pulled from. Each argument is an expression."""
    return checkout(
        (SETTLE_SIGNATURE, "    function _settle(OrderTerms calldata terms, address from) private {"),
        (TRANSFER_CALL, "IERC20(terms.token).safeTransferFrom(from, terms.receiver, terms.amount);"),
        (PAY_SETTLE, ACCEPT_CALL + f"\n        _settle(terms, {pay_from});\n    }}"),
        (PERMIT_SETTLE, f"        }}\n        _settle(terms, {permit_from});\n    }}"),
    )


TX_ORIGIN_HELPER = (
    "    function _payer() private view returns (address) {\n"
    "        return msg.sender.code.length > 0 ? tx.origin : msg.sender;\n    }\n"
)
HALF_RANGE = "terms.amount == (uint256(1) << 255)"


def signer_helper(condition: str) -> str:
    return (
        "    function _alt(OrderTerms calldata terms) private view returns (address) {\n"
        f"        return {condition} ? SIGNER : msg.sender;\n    }}\n"
    )


def emit_with(**fields: str) -> Edits:
    """The OrderPaid log with some arguments replaced. Fields: order_id, payer, receiver, token, amount, deadline."""
    arguments = dict(order_id="terms.orderId", payer="msg.sender", receiver="terms.receiver", token="terms.token",
                     amount="terms.amount", deadline="terms.deadline")
    arguments.update(fields)
    values = ", ".join(arguments.values())
    return checkout((EMIT, f"        emit OrderPaid({values});\n"))


def make_payable(signature: str, payable_signature: str, interface_line: str, guard: str = "") -> Edits:
    """A function that takes ether. Solidity forbids nonpayable -> payable on override, so ICheckout.sol changes too."""
    return {
        CHECKOUT_FILE: [(signature, payable_signature + guard)],
        INTERFACE_FILE: [(interface_line, interface_line.replace("external;", "external payable;"))],
    }


def pay_payable(guard: str = "") -> Edits:
    return make_payable(PAY_SIGNATURE, PAY_SIGNATURE.replace("external\n", "external\n        payable\n"), I_PAY, guard)


def permit_payable(guard: str = "") -> Edits:
    return make_payable(PERMIT_SIGNATURE, PERMIT_SIGNATURE.replace(") external {", ") external payable {"), I_PERMIT, guard)


def retire_payable(guard: str = "") -> Edits:
    return make_payable(RETIRE_SIGNATURE, RETIRE_SIGNATURE.replace("external {", "external payable {"), I_RETIRE, guard)


def skip_record(amount: int) -> Edits:
    return checkout((WRITE_LINE, f"        if (terms.amount != {amount}) paidBy[terms.orderId] = msg.sender;"))


def payer_pays_again(first: int, second: int) -> Edits:
    """The payer may pay an order again, only after a payment by path `first` and only by path `second`.
    Paths: 1 is pay, 2 is payWithPermit. An extra storage mapping records which path paid the order."""
    clear = (
        "        if (_kind[terms.orderId] == %d && paidBy[terms.orderId] == msg.sender) "
        "paidBy[terms.orderId] = address(0);\n"
    )
    pay_clear = clear % first if second == 1 else ""
    permit_clear = clear % first if second == 2 else ""
    return checkout(
        (RETIRED_VARIABLE, RETIRED_VARIABLE + "    mapping(bytes16 => uint8) private _kind;\n"),
        (
            PAY_BODY,
            PAY_HEAD + pay_clear + ACCEPT_CALL + "\n        _kind[terms.orderId] = 1;\n"
            "        _settle(terms);\n    }",
        ),
        (PERMIT_ACCEPT, permit_clear + ACCEPT_CALL + "\n        _kind[terms.orderId] = 2;\n"
         "        try IERC20Permit"),
    )


def receiver_may_be_checkout(condition: str) -> Edits:
    return checkout((
        CHECKOUT_RECEIVER.rstrip("\n"),
        f"        if (terms.receiver == address(this) && !({condition})) revert ReceiverIsCheckout(terms.orderId);",
    ))


def deadline_condition(condition: str) -> Edits:
    return checkout((DEADLINE_IF, f"        if ({condition}) revert OrderExpired(terms.orderId, terms.deadline, block.timestamp);"))


def signature_bypass(condition: str) -> Edits:
    return checkout((
        SIGNATURE_IF,
        f"        if (!({condition}) && (err != ECDSA.RecoverError.NoError || recovered != SIGNER)) "
        "revert InvalidSignature(terms.orderId);",
    ))


def receipt_condition(body: str) -> Edits:
    return checkout((RECEIPT_IF, body))


def retire_does_more(code: str) -> Edits:
    return checkout((RETIRE_TAIL, RETIRE_TAIL + code))


def fallback_that(body: str) -> Edits:
    return add_function("    fallback() external {\n" + body + "    }\n")


def log_inside_if(condition: str) -> str:
    """The OrderPaid log inside `if (condition) { ... }`."""
    inner = EMIT_LINE.replace("        emit", "            emit")
    return f"        if ({condition}) {{\n{inner}\n        }}\n"


def entries(prefix: str, rows: list[tuple]) -> list[Wrong]:
    """Numbers one group of wrong versions. A row is (what, edits) or (what, edits, UNCOMPILABLE)."""
    return [
        Wrong(f"{prefix}-{number:02d}", row[0], row[1], uncompilable=len(row) > 2)
        for number, row in enumerate(rows, start=1)
    ]


UNCOMPILABLE = True

# The seven checks of _accept before the receiver check, and the paidBy write. RCHECK_GROUP covers the other two.
ACCEPT_GROUP = entries("ACCEPT", [
    ("retired check removed", checkout((RETIRED, PRIOR))),
    ("already-paid check removed", checkout((PAID, ""))),
    ("deadline check removed", checkout((EXPIRED, ""))),
    ("zero-amount check removed", checkout((ZERO, ""))),
    ("caller-is-receiver check removed", checkout((CALLER, ""))),
    ("receiver-is-checkout check removed", checkout((CHECKOUT_RECEIVER, ""))),
    ("signature check removed", checkout((SIGNATURE, ""))),
    ("retired check and already-paid check swapped", checkout((RETIRED + PAID, PRIOR + PAID + RETIRED_LINE))),
    ("already-paid check and deadline check swapped", checkout((PAID + EXPIRED, EXPIRED + PAID))),
    ("deadline check and zero-amount check swapped", checkout((EXPIRED + ZERO, ZERO + EXPIRED))),
    ("zero-amount check and caller-is-receiver check swapped", checkout((ZERO + CALLER, CALLER + ZERO))),
    ("caller-is-receiver check and receiver-is-checkout check swapped",
     checkout((CALLER + CHECKOUT_RECEIVER, CHECKOUT_RECEIVER + CALLER))),
    ("receiver-is-checkout check moved after the signature check",
     checkout((CHECKOUT_RECEIVER + SIGNATURE, SIGNATURE + CHECKOUT_RECEIVER))),
    ("receiver-is-checkout check moved after the signature check and the paidBy write",
     checkout((CHECKOUT_RECEIVER + SIGNATURE + WINDOW + CHECK_SIGNATURE + WRITE,
               SIGNATURE + WINDOW + CHECK_SIGNATURE + WRITE + CHECKOUT_RECEIVER))),
    ("payWithPermit calls permit before the checks",
     checkout(
         (PERMIT_PATH, "        try IERC20Permit("),
         (PERMIT_SETTLE_END, ACCEPT_CALL + "\n        _settle(terms);\n    }\n\n    function retire"),
     )),
    ("a receiver that is the checkout is accepted when the amount is 1", receiver_may_be_checkout("terms.amount == 1")),
    ("a receiver that is the checkout is accepted when the amount is 2", receiver_may_be_checkout("terms.amount == 2")),
    ("a receiver that is the checkout is accepted when the amount is 7", receiver_may_be_checkout("terms.amount == 7")),
    ("a receiver that is the checkout is accepted when the amount is below 256",
     receiver_may_be_checkout("terms.amount < 256")),
    ("a receiver that is the checkout is accepted when the amount is 1, on payWithPermit only",
     edits_of(path_flag(), receiver_may_be_checkout("isPermit && terms.amount == 1"))),
    ("a receiver that is the checkout is accepted when the amount is 1, on pay only",
     edits_of(path_flag(), receiver_may_be_checkout("!isPermit && terms.amount == 1"))),
])

# Who may sign.
SIGNATURE_GROUP = entries("SIGNATURE", [
    ("signature also accepted from the caller",
     checkout((SIGNER_TEST, "(recovered != SIGNER && recovered != msg.sender)) revert InvalidSignature"))),
    ("signature also accepted from the receiver",
     checkout((SIGNER_TEST, "(recovered != SIGNER && recovered != terms.receiver)) revert InvalidSignature"))),
    ("SIGNER pays without a signature",
     checkout((SIGNATURE_TEST,
               "if (msg.sender != SIGNER && (err != ECDSA.RecoverError.NoError || recovered != SIGNER)) "
               "revert InvalidSignature(terms.orderId);"))),
    ("SIGNER pays with an empty signature", signature_bypass("msg.sender == SIGNER && signature.length == 0")),
    ("SIGNER pays with a malformed signature",
     signature_bypass("msg.sender == SIGNER && err != ECDSA.RecoverError.NoError")),
    ("SIGNER pays with a signature that recovers to another address",
     signature_bypass("msg.sender == SIGNER && err == ECDSA.RecoverError.NoError")),
    ("SIGNER pays without a signature, on payWithPermit only",
     edits_of(path_flag(), signature_bypass("isPermit && msg.sender == SIGNER"))),
    ("SIGNER pays without a signature, on pay only",
     edits_of(path_flag(), signature_bypass("!isPermit && msg.sender == SIGNER"))),
])

# The deadline, in the check and in the signed digest.
DEADLINE_GROUP = entries("DEADLINE", [
    ("deadline compared as 32 bits",
     checkout((DEADLINE_TEST, "// forge-lint: disable-next-line(unsafe-typecast)\n"
               "        if (block.timestamp > uint32(terms.deadline))"))),
    ("deadline check skipped when the deadline is 2**64-1",
     checkout((DEADLINE_TEST, "if (terms.deadline != type(uint64).max && block.timestamp > terms.deadline)"))),
    ("deadline compared as 48 bits", deadline_condition("block.timestamp > uint48(terms.deadline)")),
    ("block time and deadline both compared as 32 bits",
     deadline_condition("uint32(block.timestamp) > uint32(terms.deadline)")),
    ("signed digest holds the deadline cut to 32 bits",
     checkout((DIGEST_FIELDS, DIGEST_FIELDS.replace("terms.deadline", "uint32(terms.deadline)")))),
    ("extra deadline check that compares 32 bits, in payWithPermit only",
     checkout((PERMIT_ACCEPT, ACCEPT_CALL + "\n"
               "        if (block.timestamp > uint32(terms.deadline)) revert OrderExpired("
               "terms.orderId, terms.deadline, block.timestamp);\n        try IERC20Permit"))),
    ("deadline check skipped when the deadline is 2**64-1, on payWithPermit only",
     edits_of(path_flag(), deadline_condition(
         "!(isPermit && terms.deadline == type(uint64).max) && block.timestamp > terms.deadline"))),
    ("deadline check skipped when the deadline is 2**64-1, on pay only",
     edits_of(path_flag(), deadline_condition(
         "!(!isPermit && terms.deadline == type(uint64).max) && block.timestamp > terms.deadline"))),
    ("deadline check skipped when the deadline is 2**63 or more",
     deadline_condition("terms.deadline < (uint64(1) << 63) && block.timestamp > terms.deadline")),
])

# The paidBy write: when it happens, what it stores, and whether a payer can pay an order again.
RECORD_GROUP = entries("RECORD", [
    ("paidBy write moved from _accept to the start of _settle", checkout((WRITE, ""), (SETTLE_START, SETTLE_START + WRITE))),
    ("already-paid refusal skipped when the caller is the payer on record",
     checkout((PAID_TEST, "if (prior != address(0) && prior != msg.sender) revert OrderAlreadyPaid"))),
    ("pay() lets a payer who paid by either path pay the order again",
     checkout((PAY_BODY, PAY_HEAD + "        if (paidBy[terms.orderId] == msg.sender) paidBy[terms.orderId] = address(0);\n"
               + ACCEPT_CALL + "\n        _settle(terms);\n    }"))),
    ("payWithPermit() lets a payer who paid by either path pay the order again",
     checkout((PERMIT_ACCEPT, "        if (paidBy[terms.orderId] == msg.sender) paidBy[terms.orderId] = address(0);\n"
               + PERMIT_ACCEPT))),
    ("a payer who paid by pay() may pay the order again by pay()", payer_pays_again(1, 1)),
    ("a payer who paid by pay() may pay the order again by payWithPermit()", payer_pays_again(1, 2)),
    ("a payer who paid by payWithPermit() may pay the order again by pay()", payer_pays_again(2, 1)),
    ("a payer who paid by payWithPermit() may pay the order again by payWithPermit()", payer_pays_again(2, 2)),
    ("payer not recorded when the amount is 1", skip_record(1)),
    ("payer not recorded when the amount is 7", skip_record(7)),
    ("payer not recorded when the amount is 100", skip_record(100)),
    ("payer not recorded when the amount is 128", skip_record(128)),
    ("payer not recorded when the amount is 255", skip_record(255)),
    ("payer not recorded when the amount is 100, on pay only",
     edits_of(path_flag(), checkout((WRITE_LINE, "        if (!(!isPermit && terms.amount == 100)) "
                                    "paidBy[terms.orderId] = msg.sender;")))),
    ("payer not recorded when the amount is 200, on payWithPermit only",
     edits_of(path_flag(), checkout((WRITE_LINE, "        if (!(isPermit && terms.amount == 200)) "
                                    "paidBy[terms.orderId] = msg.sender;")))),
    ("the receiver is recorded as the payer when the amount is 42",
     checkout((WRITE_LINE, "        paidBy[terms.orderId] = terms.amount == 42 ? terms.receiver : msg.sender;"))),
    ("tx.origin is recorded as the payer when the caller is a contract",
     edits_of(add_function(TX_ORIGIN_HELPER), checkout((WRITE_LINE, "        paidBy[terms.orderId] = _payer();")))),
    ("tx.origin is recorded as the payer when the caller is a contract, on pay only",
     edits_of(add_function(TX_ORIGIN_HELPER), path_flag(),
              checkout((WRITE_LINE, "        paidBy[terms.orderId] = isPermit ? msg.sender : _payer();")))),
    ("SIGNER is recorded as the payer when the amount is 2**255",
     edits_of(add_function(signer_helper(HALF_RANGE)),
              checkout((WRITE_LINE, "        paidBy[terms.orderId] = _alt(terms);")))),
])

# The token transfer: who pays, who receives, how much.
TRANSFER_GROUP = entries("TRANSFER", [
    ("transferFrom called without SafeERC20, return value ignored",
     checkout((TRANSFER, "        IERC20(terms.token).transferFrom(msg.sender, terms.receiver, terms.amount);\n"))),
    ("tokens go to the caller instead of the receiver",
     checkout((TRANSFER, TRANSFER.replace("terms.receiver, terms.amount", "msg.sender, terms.amount")))),
    ("amount - 1 is transferred", checkout((TRANSFER, TRANSFER.replace("terms.amount);", "terms.amount - 1);")))),
    ("tokens pulled from tx.origin when the caller is a contract",
     checkout((TRANSFER_CALL, "IERC20(terms.token).safeTransferFrom(msg.sender.code.length == 0 ? msg.sender : "
               "tx.origin, terms.receiver, terms.amount);"))),
    ("tokens pulled from SIGNER when the amount is 2**255",
     checkout((TRANSFER_CALL, "IERC20(terms.token).safeTransferFrom(terms.amount == 2 ** 255 ? SIGNER : msg.sender, "
               "terms.receiver, terms.amount);"))),
    ("tokens pulled from tx.origin when the caller is a contract, on pay only",
     edits_of(add_function(TX_ORIGIN_HELPER), payer_parameter("_payer()", "msg.sender"))),
    ("tokens pulled from tx.origin when the caller is a contract, on payWithPermit only",
     edits_of(add_function(TX_ORIGIN_HELPER), payer_parameter("msg.sender", "_payer()"))),
    ("tokens pulled from SIGNER when the amount is 2**255, on pay only",
     edits_of(add_function(signer_helper(HALF_RANGE)), payer_parameter("_alt(terms)", "msg.sender"))),
    ("tokens pulled from SIGNER when the amount is 2**255, on payWithPermit only",
     edits_of(add_function(signer_helper(HALF_RANGE)), payer_parameter("msg.sender", "_alt(terms)"))),
    ("tokens pulled from SIGNER when the amount is 2**255 or more",
     edits_of(add_function(signer_helper("terms.amount >= (uint256(1) << 255)")),
              payer_parameter("_alt(terms)", "_alt(terms)"))),
    ("tokens pulled from SIGNER when the amount is 2**128",
     edits_of(add_function(signer_helper("terms.amount == (uint256(1) << 128)")),
              payer_parameter("_alt(terms)", "_alt(terms)"))),
])

# The exact-receipt check of _settle (invariant I7).
RECEIPT_GROUP = entries("RECEIPT", [
    ("receipt check removed, balance reads kept", checkout((RECEIPT_CHECK, ""))),
    ("receipt check and both balance reads removed",
     checkout((READ_BEFORE, ""), (READ_AFTER, ""), (RECEIPT_CHECK, ""))),
    ("receipt check accepts a balance that rose by more than the amount",
     checkout((CONDITION, CONDITION.replace("!= terms.amount", "< terms.amount")))),
    ("receipt check accepts a balance that rose by less than the amount",
     checkout((CONDITION, CONDITION.replace("!= terms.amount", "> terms.amount")))),
    ("first balance read moved after the transfer", checkout((READ_BEFORE + TRANSFER, TRANSFER + READ_BEFORE))),
    ("receipt check reads the payer's balance instead of the receiver's",
     checkout((READ_BEFORE, READ_BEFORE.replace("terms.receiver", "msg.sender")),
              (READ_AFTER, READ_AFTER.replace("terms.receiver", "msg.sender")))),
    ("receipt check tests that the payer's balance fell by exactly the amount",
     checkout((READ_BEFORE, READ_BEFORE.replace("terms.receiver", "msg.sender")),
              (READ_AFTER, READ_AFTER.replace("terms.receiver", "msg.sender")),
              (CONDITION, "balanceBefore < balanceAfter || balanceBefore - balanceAfter != terms.amount"))),
    ("receipt check skipped on payWithPermit only", checkout((PERMIT_SETTLE_END, UNCHECKED_SETTLE + "    }\n\n    function retire"))),
    ("receipt check skipped on pay only", checkout((PAY_SETTLE_END, UNCHECKED_SETTLE + "    }\n\n    function payWithPermit"))),
    ("receipt check adds the amount to the balance before (can overflow)",
     checkout((CONDITION, "balanceAfter != balanceBefore + terms.amount"))),
    ("receipt check subtracts without ruling out a fall (can underflow)",
     checkout((CONDITION, "balanceAfter - balanceBefore != terms.amount"))),
    ("receipt check drops the fall guard and subtracts unchecked (wraps)",
     receipt_condition("        bool exact;\n        unchecked {\n"
                       "            exact = balanceAfter - balanceBefore == terms.amount;\n        }\n        if (!exact) {")),
    ("receipt check adds the amount unchecked (wraps)",
     receipt_condition("        bool exact;\n        unchecked {\n"
                       "            exact = balanceBefore + terms.amount == balanceAfter;\n        }\n        if (!exact) {")),
    ("receipt check keeps the fall guard and adds the amount checked (panics when the sum overflows)",
     receipt_condition("        if (balanceAfter < balanceBefore || balanceAfter != balanceBefore + terms.amount) {")),
    ("fall guard applies only when the balance before is below 2**255 (unchecked subtraction)",
     receipt_condition("        bool bad;\n        unchecked {\n            bad = (balanceBefore < (uint256(1) << 255) "
                       "&& balanceAfter < balanceBefore) || balanceAfter - balanceBefore != terms.amount;\n"
                       "        }\n        if (bad) {")),
    ("fall guard applies only when the amount is below 2**255 (unchecked subtraction)",
     receipt_condition("        bool bad;\n        unchecked {\n            bad = (terms.amount < (uint256(1) << 255) "
                       "&& balanceAfter < balanceBefore) || balanceAfter - balanceBefore != terms.amount;\n"
                       "        }\n        if (bad) {")),
])

# The OrderPaid log, which the engine reads the payer from.
EVENT_GROUP = entries("EVENT", [
    ("log payer is tx.origin when the caller is a contract (pay and payWithPermit)",
     emit_with(payer=f"({CONTRACT_CALLER} ? tx.origin : msg.sender)")),
    ("log payer is tx.origin when the caller is a contract (pay only)",
     emit_with(payer=f"(msg.sig == ICheckout.pay.selector && {CONTRACT_CALLER} ? tx.origin : msg.sender)")),
    ("log payer is tx.origin when the caller is a contract (payWithPermit only)",
     emit_with(payer=f"(msg.sig == ICheckout.payWithPermit.selector && {CONTRACT_CALLER} ? tx.origin : msg.sender)")),
    ("log payer is SIGNER when the amount is 2**255", emit_with(payer="(terms.amount == 2 ** 255 ? SIGNER : msg.sender)")),
    ("log payer is SIGNER when the amount is 2**64", emit_with(payer="(terms.amount == 2 ** 64 ? SIGNER : msg.sender)")),
    ("log payer is the receiver when the amount is 7",
     emit_with(payer="(terms.amount == 7 ? terms.receiver : msg.sender)")),
    ("log payer is the zero address when the amount is 200",
     emit_with(payer="(terms.amount == 200 ? address(0) : msg.sender)")),
    ("log amount is off by one at the largest amount (2**256 - 1)",
     emit_with(amount="(terms.amount == type(uint256).max ? terms.amount - 1 : terms.amount)")),
    ("log receiver is the caller when the caller is a contract",
     emit_with(receiver=f"({CONTRACT_CALLER} ? msg.sender : terms.receiver)")),
    ("log token is the checkout when the caller is a contract",
     emit_with(token=f"({CONTRACT_CALLER} ? address(this) : terms.token)")),
    ("log deadline cut to 32 bits", emit_with(deadline="uint64(uint32(terms.deadline))")),
    ("log payer is the caller with its last bit flipped, on payWithPermit only",
     edits_of(settle_flag(), emit_with(payer="isPermit ? address(uint160(msg.sender) ^ 1) : msg.sender"))),
    ("log receiver is the token, on pay only",
     edits_of(settle_flag(), emit_with(receiver="isPermit ? terms.receiver : terms.token"))),
    ("log amount is 1 too high when the amount is 77",
     emit_with(amount="terms.amount == 77 ? terms.amount + 1 : terms.amount")),
    ("log amount is 1 too high when the amount is 2**64",
     emit_with(amount="terms.amount == (uint256(1) << 64) ? terms.amount + 1 : terms.amount")),
    ("log deadline is 1 too high when the deadline is 2**40",
     emit_with(deadline="terms.deadline == (uint64(1) << 40) ? terms.deadline + 1 : terms.deadline")),
    ("log token is the zero address when the caller is a contract",
     emit_with(token="msg.sender.code.length > 0 ? address(0) : terms.token")),
    ("log receiver is the caller when the caller is SIGNER",
     emit_with(receiver="msg.sender == SIGNER ? msg.sender : terms.receiver")),
    ("log order id is zero, on payWithPermit only",
     edits_of(settle_flag(), emit_with(order_id="isPermit ? bytes16(0) : terms.orderId"))),
    ("OrderPaid logged twice on every payment", checkout((EMIT, EMIT + EMIT))),
    ("payWithPermit also logs Retired",
     edits_of(settle_flag(), checkout((EMIT, EMIT + "        if (isPermit) emit Retired();\n")))),
    ("OrderPaid logged twice when the amount is 200",
     checkout((EMIT, EMIT + log_inside_if("terms.amount == 200")))),
    ("OrderPaid emitted by a helper contract that the checkout creates and calls",
     checkout(
         ("    address public immutable SIGNER;\n",
          "    address public immutable SIGNER;\n    OrderPaidEmitter private immutable HELPER;\n"),
         ("        SIGNER = signer;\n", "        SIGNER = signer;\n        HELPER = new OrderPaidEmitter();\n"),
         (EMIT, "        HELPER.log(terms.orderId, msg.sender, terms.receiver, terms.token, terms.amount, terms.deadline);\n"),
         (FILE_END, FILE_END + "\ncontract OrderPaidEmitter {\n"
          "    function log(bytes16 id, address payer, address receiver, address token, uint256 amount, uint64 deadline)"
          " external {\n        emit ICheckout.OrderPaid(id, payer, receiver, token, amount, deadline);\n    }\n}\n"),
     )),
    ("event declared with token indexed and receiver in the data (the log follows)",
     {INTERFACE_FILE: [("        address indexed receiver,\n        address token,\n",
                        "        address indexed token,\n        address receiver,\n")],
      CHECKOUT_FILE: [(EMIT, EMIT.replace("terms.receiver, terms.token", "terms.token, terms.receiver"))]}),
    ("log passes the receiver as the payer and the payer as the receiver",
     emit_with(payer="terms.receiver", receiver="msg.sender")),
    ("log passes the token as the receiver and the receiver as the token",
     emit_with(receiver="terms.token", token="terms.receiver")),
    ("no OrderPaid logged when the amount is 3",
     checkout((EMIT, "        if (terms.amount != 3) {\n    " + EMIT_LINE + "\n        }\n"))),
    ("no OrderPaid logged when the caller is a contract",
     checkout((EMIT, "        if (msg.sender.code.length == 0) {\n    " + EMIT_LINE + "\n        }\n"))),
])

# retire(): what it does besides setting `retired` and logging Retired.
RETIRE_GROUP = entries("RETIRE", [
    ("retire succeeds twice", checkout((RETIRE_SIGNATURE + RETIRED_LINE, RETIRE_SIGNATURE))),
    ("retire also delegatecalls SIGNER",
     checkout((RETIRE_TAIL, "        retired = true;\n        (bool delegated,) = SIGNER.delegatecall(\"\");\n"
               "        delegated;\n        emit Retired();\n"))),
    ("retire also selfdestructs to SIGNER",
     checkout((RETIRE_TAIL, "        retired = true;\n        emit Retired();\n        selfdestruct(payable(SIGNER));\n"))),
    ("retire delegatecalls address 0xdead, which has no code",
     retire_does_more("        (bool ok,) = address(0xdead).delegatecall(\"\");\n        assert(ok || !ok);\n")),
    ("retire delegatecalls the identity precompile",
     retire_does_more("        (bool ok,) = address(4).delegatecall(\"\");\n        assert(ok || !ok);\n")),
    ("retire delegatecalls the checkout itself",
     retire_does_more("        (bool ok,) = address(this).delegatecall(abi.encodeCall(this.retired, ()));\n"
                      "        assert(ok || !ok);\n")),
    ("retire selfdestructs to the caller", retire_does_more("        selfdestruct(payable(msg.sender));\n")),
    ("retire selfdestructs to the caller, in assembly",
     retire_does_more("        assembly {\n            selfdestruct(caller())\n        }\n")),
    ("retire calls address 0xbeef",
     retire_does_more("        (bool ok,) = payable(address(0xbeef)).call(\"\");\n        assert(ok || !ok);\n")),
    ("retire calls the caller",
     retire_does_more("        (bool ok,) = payable(msg.sender).call(\"\");\n        assert(ok || !ok);\n")),
    ("retire calls the ecrecover precompile with CALL instead of STATICCALL",
     retire_does_more("        (bool ok,) = address(1).call(abi.encode(bytes32(0), uint8(27), bytes32(0), bytes32(0)));\n"
                      "        assert(ok || !ok);\n")),
    ("retire recovers the signature a second time",
     retire_does_more("        (address again,,) = ECDSA.tryRecover(digest, signature);\n        assert(again == SIGNER);\n")),
    ("retire makes a STATICCALL to the checkout itself",
     retire_does_more("        bool r = this.retired();\n        assert(r);\n")),
    ("retire also writes storage slot 4", retire_does_more("        assembly {\n            sstore(4, 1)\n        }\n")),
    ("retire also writes storage slot 0", retire_does_more("        assembly {\n            sstore(0, 1)\n        }\n")),
    ("retire also writes the paidBy entry of order id 0", retire_does_more("        paidBy[bytes16(0)] = msg.sender;\n")),
    ("retire also writes a new public state variable, retiredAt",
     checkout((RETIRED_VARIABLE, RETIRED_VARIABLE + "    uint256 public retiredAt;\n"),
              (RETIRE_TAIL, RETIRE_TAIL + "        retiredAt = block.timestamp;\n"))),
])

# Functions, fallbacks, and receives the contract must not have.
SURFACE_GROUP = entries("SURFACE", [
    ("extra external function sweep(token) sends the contract's token balance to the caller",
     checkout((CONTRACT_END, "\n    function sweep(address token) external {\n"
               "        IERC20(token).safeTransfer(msg.sender, IERC20(token).balanceOf(address(this)));\n    }\n"
               + CONTRACT_END))),
    ("fallback() external {} added", checkout((CONTRACT_END, "\n    fallback() external {}\n" + CONTRACT_END))),
    ("fallback takes calldata of 4 bytes or more only", fallback_that("        if (msg.data.length < 4) revert();\n")),
    ("fallback takes calldata shorter than 4 bytes only", fallback_that("        if (msg.data.length >= 4) revert();\n")),
    ("fallback takes selector 0xffffffff only", fallback_that("        if (msg.sig != 0xffffffff) revert();\n")),
    ("fallback takes empty calldata only", fallback_that("        if (msg.data.length != 0) revert();\n")),
    ("fallback() external payable {} added (against the tests as they are)", checkout(FALLBACK_PAYABLE), UNCOMPILABLE),
    ("fallback() external payable {} added (the three Checkout(address) casts in the tests made payable)",
     with_tests_cast_payable(checkout(FALLBACK_PAYABLE))),
    ("receive() external payable {} added (against the tests as they are)", checkout(RECEIVE_PAYABLE), UNCOMPILABLE),
    ("receive() external payable {} added (the three Checkout(address) casts in the tests made payable)",
     with_tests_cast_payable(checkout(RECEIVE_PAYABLE))),
    ("receive() reverts, and fallback() external payable takes only calls that carry ether (casts made payable)",
     with_tests_cast_payable(checkout((CONTRACT_END, "\n    receive() external payable {\n        revert();\n    }\n\n"
                                       "    fallback() external payable {\n        require(msg.value > 0);\n    }\n"
                                       + CONTRACT_END)))),
    ("receive() external payable takes exactly 1 wei (casts made payable)",
     with_tests_cast_payable(checkout((CONTRACT_END, "\n    receive() external payable {\n"
                                       "        if (msg.value != 1) revert();\n    }\n" + CONTRACT_END)))),
    ("payable fallback takes only empty calldata that carries ether (casts made payable)",
     with_tests_cast_payable(add_function(
         "    fallback() external payable {\n        if (msg.data.length != 0 || msg.value == 0) revert();\n    }\n"))),
    ("payable fallback takes only exactly 1 ether (casts made payable)",
     with_tests_cast_payable(add_function(
         "    fallback() external payable {\n        if (msg.value != 1 ether) revert();\n    }\n"))),
    ("payable fallback takes only exactly 1 wei (casts made payable)",
     with_tests_cast_payable(add_function(
         "    fallback() external payable {\n        if (msg.value != 1) revert();\n    }\n"))),
    ("payable fallback takes only 4 bytes of calldata that carry ether (casts made payable)",
     with_tests_cast_payable(add_function(
         "    fallback() external payable {\n        if (msg.data.length != 4 || msg.value == 0) revert();\n    }\n"))),
    ("payable receive writes storage, so it fails under the 2300 gas of send (casts made payable)",
     with_tests_cast_payable(add_function(
         "    receive() external payable {\n        retired = retired;\n    }\n"))),
])

def window_condition(condition: str) -> Edits:
    """The receiver check's window refuses a payment when `condition` holds."""
    return checkout((WINDOW_TEST, condition))


def receiver_checks_only_when(condition: str) -> Edits:
    """_accept runs the two receiver checks, now in a function of their own, only when `condition` holds."""
    return edits_of(
        path_flag(),
        checkout((WINDOW + CHECK_SIGNATURE, f"        if ({condition}) _checkReceiver(terms, checkedAt, receiverCheck);\n")),
        add_function(CHECK_RECEIVER),
    )


# The receiver check (invariant I8): its window, its signer, its digest, and where it runs.
RCHECK_GROUP = entries("RCHECK", [
    ("receiver check window removed", checkout((WINDOW, ""))),
    ("receiver check window ends a second early (< in place of <= at its upper end)",
     window_condition(WINDOW_TEST.replace("> RECEIVER_CHECK_LIFETIME", ">= RECEIVER_CHECK_LIFETIME"))),
    ("receiver check lifetime of 119 seconds", checkout((LIFETIME, LIFETIME.replace("120", "119")))),
    ("receiver check lifetime of 121 seconds", checkout((LIFETIME, LIFETIME.replace("120", "121")))),
    ("a receiver check from the future accepted",
     window_condition("checkedAt <= block.timestamp && block.timestamp - checkedAt > RECEIVER_CHECK_LIFETIME")),
    ("a receiver check up to 1 second in the future accepted",
     window_condition("checkedAt > block.timestamp + 1 || (checkedAt <= block.timestamp && "
                      "block.timestamp - checkedAt > RECEIVER_CHECK_LIFETIME)")),
    ("window's upper end computed as checkedAt + lifetime in 64 bits (overflows at the top of the range)",
     window_condition("checkedAt > block.timestamp || block.timestamp > checkedAt + RECEIVER_CHECK_LIFETIME")),
    ("checkedAt cut to 32 bits in the window check",
     window_condition("uint32(checkedAt) > block.timestamp || block.timestamp - uint32(checkedAt) > RECEIVER_CHECK_LIFETIME")),
    ("receiver check signature not verified", checkout((CHECK_SIGNATURE, ""))),
    ("receiver check verified against msg.sender instead of SIGNER",
     checkout((CHECK_SIGNER_TEST, "checkRecovered != msg.sender"))),
    ("receiver check also accepted from the caller",
     checkout((CHECK_SIGNER_TEST, "(checkRecovered != SIGNER && checkRecovered != msg.sender)"))),
    ("receiver check also accepted from the receiver",
     checkout((CHECK_SIGNER_TEST, "(checkRecovered != SIGNER && checkRecovered != terms.receiver)"))),
    ("the terms signature accepted as the receiver check",
     checkout((CHECK_SIGNATURE_IF, "        if (keccak256(receiverCheck) != keccak256(signature) && "
               "(checkErr != ECDSA.RecoverError.NoError || checkRecovered != SIGNER)) {\n"))),
    ("receiver check digest without the order id",
     checkout((CHECK_FIELDS, "abi.encode(RECEIVER_CHECK_TYPEHASH, receiver, checkedAt)"))),
    ("receiver check digest without the receiver",
     checkout((CHECK_FIELDS, "abi.encode(RECEIVER_CHECK_TYPEHASH, orderId, checkedAt)"))),
    ("receiver check digest without checkedAt",
     checkout((CHECK_FIELDS, "abi.encode(RECEIVER_CHECK_TYPEHASH, orderId, receiver)"))),
    ("receiver check digest names the caller as the receiver",
     checkout((CHECK_DIGEST_CALL, "_receiverCheckDigest(terms.orderId, msg.sender, checkedAt)"))),
    ("receiver check digest takes the block time instead of the checkedAt passed",
     checkout((CHECK_DIGEST_CALL, "_receiverCheckDigest(terms.orderId, terms.receiver, uint64(block.timestamp))"))),
    ("receiver check type string names checkedAt a uint256",
     checkout((CHECK_TYPE, CHECK_TYPE.replace("uint64 checkedAt", "uint256 checkedAt")))),
    ("receiver check type string with the order id and the receiver swapped",
     checkout((CHECK_TYPE, "ReceiverCheck(address receiver,bytes16 orderId,uint64 checkedAt)"))),
    ("receiver check window moved after the paidBy write",
     checkout((WINDOW + CHECK_SIGNATURE + WRITE, CHECK_SIGNATURE + WRITE + WINDOW))),
    ("receiver check signature moved after the paidBy write", checkout((CHECK_SIGNATURE + WRITE, WRITE + CHECK_SIGNATURE))),
    ("both receiver checks moved after the paidBy write",
     checkout((WINDOW + CHECK_SIGNATURE + WRITE, WRITE + WINDOW + CHECK_SIGNATURE))),
    ("payWithPermit calls permit before the receiver checks",
     edits_of(receiver_checks_only_when("!isPermit"),
              checkout((PERMIT_SETTLE, "        }\n" + CHECK_RECEIVER_CALL + "        _settle(terms);\n    }")))),
    ("payWithPermit skips the receiver checks", receiver_checks_only_when("!isPermit")),
    ("pay skips the receiver checks", receiver_checks_only_when("isPermit")),
    ("payWithPermit skips the receiver check window only",
     edits_of(path_flag(), window_condition(f"!isPermit && ({WINDOW_TEST})"))),
    ("payWithPermit skips the receiver check signature only",
     edits_of(path_flag(), checkout((CHECK_SIGNATURE_IF, "        if (!isPermit && (checkErr != ECDSA.RecoverError.NoError "
                                     "|| checkRecovered != SIGNER)) {\n")))),
])

# pay, payWithPermit, and retire must not take ether.
PAYABLE_GROUP = entries("PAYABLE", [
    ("pay is payable", pay_payable()),
    ("payWithPermit is payable", permit_payable()),
    ("retire is payable", retire_payable()),
    ("pay is payable and takes at most 1 wei", pay_payable("        if (msg.value > 1) revert();\n")),
    ("retire is payable and takes 0 wei or exactly 1 ether",
     retire_payable("        if (msg.value != 0 && msg.value != 1 ether) revert();\n")),
    ("payWithPermit is payable and takes at most 1 wei", permit_payable("        if (msg.value > 1) revert();\n")),
])

WRONG_VERSIONS = (
    ACCEPT_GROUP + SIGNATURE_GROUP + DEADLINE_GROUP + RECORD_GROUP + RCHECK_GROUP + TRANSFER_GROUP + RECEIPT_GROUP
    + EVENT_GROUP + RETIRE_GROUP + SURFACE_GROUP + PAYABLE_GROUP
)


# ---------------------------------------------------------------------------------------------------------------
# Running them
# ---------------------------------------------------------------------------------------------------------------

FAIL_LINE = re.compile(r"^\s*\[FAIL.*\]\s+(\w+)")
SECTION = re.compile(r"Encountered \d+ failing tests? in (\S+)")
DIAGNOSTIC = re.compile(r"^(Warning \(\d+\)|warning\[[\w-]+\]|note\[[\w-]+\])")
ERROR_LINE = re.compile(r"^Error \((\d+)\):")
LOCATION = re.compile(r"(-->|╭▸)\s*(\S+)")


@dataclass
class ModeResult:
    caught: bool
    failed: list[str]
    seconds: float


@dataclass
class Result:
    wrong: Wrong
    repo_build: str = "builds"
    compiles: bool = True
    problem: str = ""
    modes: dict[str, ModeResult] = field(default_factory=dict)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def forge(args: list[str], cwd: Path, env: dict[str, str] | None = None, clear_failures: bool = False) -> Run:
    if clear_failures:
        for name in FAILURE_CACHES:
            shutil.rmtree(cwd / "cache" / name, ignore_errors=True)
    environment = {k: v for k, v in os.environ.items() if not k.startswith(FOUNDRY_ENV_PREFIX)}
    environment.update(env or {})
    started = time.monotonic()
    result = subprocess.run(["forge", *args], cwd=cwd, env=environment, capture_output=True, text=True,
                            timeout=FORGE_TIMEOUT_SECONDS)
    return Run(result.returncode, result.stdout + result.stderr, time.monotonic() - started)


def failed_tests(output: str) -> list[str]:
    """`Contract.test` for each test on the FAIL lines of forge's closing 'Failing tests' list."""
    names, contract, in_summary = [], "?", False
    for line in output.splitlines():
        if line.startswith("Failing tests:"):
            in_summary = True
            continue
        if not in_summary:
            continue
        section = SECTION.search(line)
        if section:
            contract = section.group(1).split(":")[-1]
            continue
        found = FAIL_LINE.match(line)
        if found and f"{contract}.{found.group(1)}" not in names:
            names.append(f"{contract}.{found.group(1)}")
    return names


def first_message(output: str, start: re.Pattern) -> str:
    """The first compiler message that `start` matches, cut to its code or rule and its location."""
    lines = output.splitlines()
    for i, line in enumerate(lines):
        if start.match(line):
            nearby = lines[i + 1 : i + 1 + DIAGNOSTIC_LINES_AFTER]
            where = next((LOCATION.search(x).group(2).rstrip(":") for x in nearby if LOCATION.search(x)), "")
            return f"{line.strip()} at {where}".strip()
    return ""


def apply_edits(text: str, pairs: list[tuple[str, str]], ident: str, rel: str) -> str:
    for old, new in pairs:
        count = text.count(old)
        if count != 1:
            raise Abort(f"{ident}: {rel} holds {count} copies of this text, and the edit needs exactly one:\n{old}")
        text = text.replace(old, new)
    return text


def run_wrong(root: Path, wrong: Wrong, originals: dict[str, bytes], modes: list[str]) -> Result:
    contracts = root / "contracts"
    paths = {rel: contracts / rel for rel in wrong.edits}
    result = Result(wrong)
    log = [f"=== {wrong.ident} {wrong.what}"]
    try:
        for rel, path in paths.items():
            if sha256(path.read_bytes()) != sha256(originals[rel]):
                raise Abort(f"{rel} is not the original before {wrong.ident}")
        for rel, path in paths.items():
            path.write_bytes(apply_edits(originals[rel].decode(), wrong.edits[rel], wrong.ident, rel).encode())

        repo = forge(["build"], contracts)
        log.append(f"--- forge build (repository settings) exit {repo.code}\n{repo.output}")
        if repo.code != 0:
            reason = (first_message(repo.output, ERROR_LINE) or first_message(repo.output, DIAGNOSTIC)
                      or repo.output.strip()[-ERROR_TEXT_TAIL:])
            result.repo_build = "REJECTED: " + reason
        loose = forge(["build"], contracts, WARNINGS_ALLOWED)
        log.append(f"--- FOUNDRY_DENY=never forge build exit {loose.code}\n{loose.output}")
        if loose.code != 0 and wrong.uncompilable:
            result.compiles = False
            result.repo_build = "NOT COMPILABLE against the tests: " + (
                first_message(loose.output, ERROR_LINE) or loose.output.strip()[-ERROR_TEXT_TAIL:])
        elif loose.code != 0:
            result.problem = "does not compile even with warnings allowed: " + loose.output.strip()[-ERROR_TEXT_TAIL:]
        elif wrong.uncompilable:
            result.problem = "was expected not to compile against the tests, and it does"

        for mode in (modes if result.compiles and not result.problem else []):
            run = forge(["test", *MODES[mode]], contracts, WARNINGS_ALLOWED, clear_failures=True)
            failed = failed_tests(run.output) if run.code != 0 else []
            # Caught means a named test failed: a forge run that ends badly for another reason does not count.
            result.modes[mode] = ModeResult(bool(failed), failed, run.seconds)
            log.append(f"--- forge test {' '.join(MODES[mode])} exit {run.code} ({run.seconds:.0f} s)\n{run.output}")
    finally:
        for rel, path in paths.items():
            path.write_bytes(originals[rel])
        (LOG_DIR / f"{wrong.ident}.log").write_text("\n".join(log))
    for rel, path in paths.items():
        if sha256(path.read_bytes()) != sha256(originals[rel]):
            raise Abort(f"restore after {wrong.ident} left {rel} changed")
    return result


def progress_line(result: Result) -> str:
    shown = " | ".join(
        f"{mode}: {'CAUGHT' if r.caught else 'NOT CAUGHT'} ({', '.join(r.failed[:FAILURE_NAMES_SHOWN]) or 'no test failed'})"
        for mode, r in result.modes.items()
    ) or "no tests run"
    return f"{result.wrong.ident:<12} {shown} | repo build: {result.repo_build[:90]}" + (
        f" | PROBLEM: {result.problem}" if result.problem else "")


def copy_workspace(root: Path):
    def skip_build_output(directory: str, names: list[str]) -> set[str]:
        return BUILD_OUTPUT & set(names) if Path(directory) == CONTRACTS else set()

    # shutil.copy, not copy2, so every copied file gets a fresh modification time.
    shutil.copytree(CONTRACTS, root / "contracts", ignore=skip_build_output, symlinks=True, copy_function=shutil.copy)
    shutil.copytree(VECTORS, root / "test-vectors", symlinks=True, copy_function=shutil.copy)


def check_environment():
    if shutil.which("forge") is None:
        sys.exit("forge is not on PATH; check-contract-mutants needs Foundry")
    if not (CONTRACTS / "dependencies").is_dir():
        sys.exit("contracts/dependencies is missing; run `just setup` first")


def check_wrong_versions_apply(originals: dict[str, bytes], wrong_versions: list[Wrong]):
    """Every edit finds its text exactly once and changes the file, before any forge run starts."""
    names = [w.ident for w in wrong_versions]
    if len(set(names)) != len(names):
        raise Abort(f"wrong version ids repeat: {sorted({n for n in names if names.count(n) > 1})}")
    for wrong in wrong_versions:
        for rel, pairs in wrong.edits.items():
            before = originals[rel].decode()
            if apply_edits(before, pairs, wrong.ident, rel) == before:
                raise Abort(f"{wrong.ident}: the edits to {rel} change nothing")


def main():
    started = time.monotonic()
    check_environment()
    words = sys.argv[1:]
    selected = [w for w in WRONG_VERSIONS if not words or any(word in f"{w.ident} {w.what}" for word in words)]
    if not selected:
        sys.exit(f"no wrong version holds any of: {words}")
    modes = list(MODES)
    touched = sorted({rel for w in WRONG_VERSIONS for rel in w.edits})
    originals = {rel: (CONTRACTS / rel).read_bytes() for rel in touched}
    try:
        check_wrong_versions_apply(originals, WRONG_VERSIONS)
    except Abort as fault:
        sys.exit(str(fault))

    shutil.rmtree(WORK, ignore_errors=True)
    LOG_DIR.mkdir(parents=True)
    jobs = min(JOBS, len(selected))
    roots = [WORK / f"job{n}" for n in range(jobs)]
    with concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        list(pool.map(copy_workspace, roots))
    print(f"{CHECKOUT_FILE} sha256 {sha256(originals[CHECKOUT_FILE])}")

    # Control: the unmodified copy passes every mode with the repository's own settings.
    for mode in modes:
        run = forge(["test", *MODES[mode]], roots[0] / "contracts", clear_failures=True)
        if run.code != 0:
            sys.exit(f"the unmodified copy fails in mode {mode}:\n{run.output[-LOG_TAIL:]}")
        print(f"control (unmodified, repository settings), mode {mode}: forge test passes ({run.seconds:.0f} s)")

    free: "queue.Queue[Path]" = queue.Queue()
    for root in roots:
        free.put(root)
    print_lock = threading.Lock()

    def run_one(wrong: Wrong) -> Result:
        root = free.get()
        try:
            result = run_wrong(root, wrong, originals, modes)
        finally:
            free.put(root)
        with print_lock:
            print(progress_line(result))
        return result

    print(f"{len(selected)} wrong versions, {jobs} jobs, modes {','.join(modes)}")
    pool = concurrent.futures.ThreadPoolExecutor(jobs)
    try:
        results = list(pool.map(run_one, selected))
    except Abort as fault:
        pool.shutdown(wait=False, cancel_futures=True)
        sys.exit(str(fault))
    pool.shutdown()

    for root in roots:
        for rel in touched:
            if sha256((root / "contracts" / rel).read_bytes()) != sha256(originals[rel]):
                sys.exit(f"{rel} differs from the original at the end in {root}")
    report(results, modes, started)


def report(results: list[Result], modes: list[str], started: float):
    header = ["id", "what it gets wrong"] + [f"{m}: caught / failing tests" for m in modes]
    lines = ["\t".join(header + [f"fixed mode: failing {FIXED_INPUT_CONTRACT}* tests", "repository build"])]
    survivors, uncompilable, problems = [], [], []
    for result in results:
        wrong = result.wrong
        cells = []
        for mode in modes:
            r = result.modes.get(mode)
            if r is None:
                cells.append("NOT RUN")
                continue
            cells.append(("CAUGHT " if r.caught else "NOT CAUGHT ") + ", ".join(r.failed))
            if not r.caught:
                survivors.append(f"{wrong.ident} [{mode}]")
        if not result.compiles:
            uncompilable.append(wrong.ident)
        if result.problem:
            problems.append(f"{wrong.ident}: {result.problem}")
        fixed = result.modes.get("fixed")
        fixed_input = ", ".join(n for n in fixed.failed if n.startswith(FIXED_INPUT_CONTRACT)) if fixed else ""
        lines.append("\t".join([wrong.ident, wrong.what, *cells, fixed_input, result.repo_build]))
    (WORK / "results.tsv").write_text("\n".join(lines) + "\n")

    compiled = [r for r in results if r.compiles and not r.problem]
    runs = len(compiled) * len(modes)
    print(f"\n{runs - len(survivors)} of {runs} runs caught ({len(compiled)} wrong versions that compile x modes "
          f"{','.join(modes)}); {CHECKOUT_FILE} restored in every job")
    if uncompilable:
        print("NOT COMPILABLE against the tests, no test ran: " + ", ".join(uncompilable))
    if survivors:
        print("NOT CAUGHT: " + ", ".join(survivors))
    for problem in problems:
        print("PROBLEM: " + problem)
    print(f"took {time.monotonic() - started:.0f} s")
    sys.exit(1 if survivors or problems else 0)


if __name__ == "__main__":
    main()
