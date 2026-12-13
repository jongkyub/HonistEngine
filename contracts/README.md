# Checkout contract

The HonistEngine checkout contract. `docs/checkout-contract.md` is its spec.

## What the contract checks

Before any token call, `pay` and `payWithPermit` refuse, in this order: a retired contract, an order id already
paid, a block time past the deadline, a zero amount, a caller who is the receiver, a receiver that is this
contract, a signature that is not the engine's over these terms, a receiver check whose time lies after the block
time or more than 120 seconds before it (`ReceiverCheckOutsideWindow`), and a receiver check that is not the
engine's signature over this order id, this receiver, and that time (`InvalidReceiverCheckSignature`). The receiver
check is a second engine signature, made just before the payment, that the order's receiver is still current.
`payWithPermit` then refuses a failed permit when the caller's allowance does not cover the amount. After the
transfer, both refuse the payment unless the receiver's balance of the token rose by exactly the order amount
(`ReceivedAmountMismatch`), so a token that keeps a fee or moves nothing cannot leave an order marked paid.
`src/Checkout.sol` lists invariants I1 to I8.

Run every command from this folder (`contracts/`).

## Install dependencies

```sh
forge soldeer install
```

This downloads OpenZeppelin Contracts 5.7.0 and forge-std 1.17.0 into `dependencies/` and checks each
download against the checksum in `soldeer.lock`. `dependencies/` is not in git.

## Build and test

```sh
forge build
forge fmt --check
forge test
```

`foundry.toml` pins solc 0.8.28, the EVM version, and the optimizer, so the bytecode does not move with a
Foundry upgrade. `forge build` fails on any compiler or lint warning.

Settings are not the only thing that moves the bytecode. Its last bytes are the IPFS hash of solc's metadata,
and the metadata holds the keccak256 of every source file the contract is compiled from: `src/Checkout.sol`,
`src/ICheckout.sol`, and the OpenZeppelin files they import. So any edit to one of those files, a comment or
whitespace included, changes the expected code hash below.

## Test vectors

`../test-vectors/checkout.json` holds the bytes this contract and the Rust crate `honist-checkout` must
both agree on. `../test-vectors/generate.sh` builds it from `../test-vectors/checkout.inputs.json` with
`cast` alone. After changing the inputs or a type string, rerun it and commit the new file.
`test/Vectors.t.sol` checks the contract against it.

## Mutation check

`just check-contract-mutants` applies one wrong version of `src/Checkout.sol` at a time (`test/mutate.py` lists 180,
each with a line on what it gets wrong) and runs `forge test` on it twice, without and with the fuzz and invariant
tests. It exits non-zero when a wrong version that compiles passes the tests, so a passing run shows the suite fails
for each of them. It takes 30 to 45 minutes on this machine and is not part of `just check`.

## Expected code hash

```sh
script/expected-codehash.sh <chain_id> <checkout_address> <signer_address>
script/check-codehash-anvil.sh
```

The first prints the keccak256 of the runtime code a deployment with those values has, built from this
build's bytecode with the deployment's immutables written in. The engine compares the same value with
keccak256 of `eth_getCode` before it uses a checkout contract. The second deploys to a local anvil and
checks that the two hashes are equal.
