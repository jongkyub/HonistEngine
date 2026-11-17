# Order id is bytes16 on chain

Korean version: [0003-bytes16-onchain-order-id.ko.md](0003-bytes16-onchain-order-id.ko.md)

The checkout contract and the signed order carry the order id as `bytes16`, the 16 raw bytes of the UUIDv7, not `bytes32`. A UUID is exactly 16 bytes, so there is no padding direction for the Rust and Solidity code to disagree on. The Coinbase Commerce onchain payment protocol uses the same type for `TransferIntent.id`. The contract is immutable, so changing this means a new deployment.
