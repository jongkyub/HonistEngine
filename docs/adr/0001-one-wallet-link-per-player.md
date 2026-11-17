# One wallet link per player

Korean version: [0001-one-wallet-link-per-player.ko.md](0001-one-wallet-link-per-player.ko.md)

A player has at most one wallet link per game, and linking a new wallet replaces the old one. This deliberately departs from the common pattern of many wallets with one primary per currency or chain (Stripe external accounts with `default_for_currency`, Farcaster verified addresses with a primary, Dynamic multi-wallet). In V1 a wallet link is used only as the receiver of a send, and a payer can pay from any wallet without linking it, so one link gives every send exactly one receiver with no primary-selection rule.

## Consequences

- A send's receiver is fixed when the order is signed. Linking a new wallet afterwards does not change open orders.
- Moving to many wallets plus a primary later means dropping the one-per-player uniqueness and adding a rule for choosing the primary.
