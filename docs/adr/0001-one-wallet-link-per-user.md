# One wallet link per user

Korean version: [0001-one-wallet-link-per-user.ko.md](0001-one-wallet-link-per-user.ko.md)

Status: not in use since 2026-12-29. Wallet links were taken out of V1 together with user-to-user sends, which are planned again once V1 is done. The text below describes V1 as it was before that.

A user has at most one wallet link per app, and linking a new wallet replaces the old one. This deliberately departs from the common pattern of many wallets with one primary per currency or chain (Stripe external accounts with `default_for_currency`, Farcaster verified addresses with a primary, Dynamic multi-wallet). In V1 a wallet link is used only as the receiver of a send, and a user can pay from any wallet without linking it, so one link gives every send exactly one receiver with no primary-selection rule.

## Consequences

- A send's receiver is fixed when the order is signed. Linking a new wallet afterwards does not change open orders.
- Moving to many wallets plus a primary later means dropping the one-per-user uniqueness and adding a rule for choosing the primary.
