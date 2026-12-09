# Row-level security on the HTTP path only

Korean version: [0002-row-level-security-on-http-path-only.ko.md](0002-row-level-security-on-http-path-only.ko.md)

Every app-owned row (wallet links, link pages, orders, order history, and messages) carries its app, app-owned rows reference each other through composite `(app_id, id)` foreign keys, and every repository call takes the caller's app. On top of that, all HTTP traffic uses a database role under forced row-level security, with the app set per transaction, so a missing filter in a request handler cannot leak another app's rows. The chain indexer and the message dispatcher use a separate role that bypasses row-level security, because matching payments to orders and delivering messages work across all apps.

Tokens, checkout contracts, payment records, and block fingerprints belong to no app. The HTTP role may read tokens and checkout contracts, because the checkout page needs the token and the contract address. Of the block fingerprints it may read only each block's chain, number, and time, because order creation counts the deadline from the time of the newest stored block. It may not read payment records. Payment records hold every app's payers, which is why the payer is copied onto the order.

The apps table is under row-level security too, so the HTTP role sees only the row of the app that the transaction set. An API key therefore carries its app id: the engine sets the app from the key, and only then compares the key's hash with that app's row. The HTTP role cannot read an app's webhook secret.

Neither the HTTP role nor the worker role can create anything in the database: no temporary table, no table, no function, and no schema. The migration revokes the right to create temporary tables from every role. It also revokes the right to execute its functions from every role and grants it back function by function. Inside every function it fixes the schema search order with the temporary schema last, so a database check reads the engine's own table even if one of those roles is later given the right to create a table of the same name.

## Considered Options

- Application scoping and composite foreign keys only: less to operate, but app isolation would rest entirely on every query being written correctly.
- Row-level security for every connection: background work would have to set or fake an app per row it touches.

## Consequences

- Three database roles: the owner (migrations), the HTTP role, and the worker role.
- Public pages (checkout, wallet linking) carry the app id in their URL so they also run under row-level security.
- An app reads its payer from the order, never from the payment records.
- An API key carries its app id, because the HTTP role cannot find an app by key hash across apps.
- The owner role owns the database itself and not only its tables, because the migration revokes a right that belongs to the database.
