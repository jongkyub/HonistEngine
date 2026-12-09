# Row-level security on the HTTP path only

Korean version: [0002-row-level-security-on-http-path-only.ko.md](0002-row-level-security-on-http-path-only.ko.md)

Every app-owned row (wallet links, link pages, orders, order history, and messages) carries its app, app-owned rows reference each other through composite `(app_id, id)` foreign keys, and every repository call takes the caller's app. On top of that, all HTTP traffic uses a database role under forced row-level security, with the app set per transaction, so a missing filter in a request handler cannot leak another app's rows. The chain indexer and the message dispatcher use a separate role that bypasses row-level security, because matching payments to orders and delivering messages work across all apps.

Tokens, checkout contracts, payment records, and block fingerprints belong to no app. The HTTP role may read tokens and checkout contracts, because the checkout page needs the token and the contract address. It may not read payment records or block fingerprints. Payment records hold every app's payers, which is why the payer is copied onto the order.

## Considered Options

- Application scoping and composite foreign keys only: less to operate, but app isolation would rest entirely on every query being written correctly.
- Row-level security for every connection: background work would have to set or fake an app per row it touches.

## Consequences

- Three database roles: the owner (migrations), the HTTP role, and the worker role.
- Public pages (checkout, wallet linking) carry the app id in their URL so they also run under row-level security.
- An app reads its payer from the order, never from the payment records.
