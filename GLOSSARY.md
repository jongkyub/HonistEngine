# HonistEngine

An open-source payment engine that lets developers take in-app payments in USDC on Base. Money moves straight from the user's wallet to its receiver; the engine only signs orders, verifies payments on chain, and tells the app.

Canonical terms are English. The Korean form in parentheses follows `docs/requirements.ko.md`.

## Parties

**Operator** (운영자):
The person who runs one deployment of the engine and registers apps on it.
_Avoid_: admin, host

**Developer** (개발자):
The owner of an app, holding its API key, webhook secret, and payout wallet.
_Avoid_: merchant, seller

**App server** (앱 서버):
The app's backend that creates orders, receives messages, and delivers what the user bought.
_Avoid_: client, backend, game server

**User** (유저):
A person who pays from their own wallet, or receives a send, inside an app. Never the developer or the operator.
_Avoid_: player, customer, buyer

## Apps, users, and tokens

**App** (앱):
One tenant of a deployment, such as a game or a photo app. Wallet links, link pages, orders, order history, and messages each belong to exactly one app. Tokens, checkout contracts, payment records, and block fingerprints belong to no app.
_Avoid_: tenant, game, project

**User id** (유저 ID):
The app's own identifier for a user.
_Avoid_: user_ref, player id

**Token** (토큰):
An accepted ERC-20, identified by its chain and contract address.
_Avoid_: currency, coin

**Payout wallet** (payout 지갑):
The developer's wallet that receives purchase payments.
_Avoid_: 정산 지갑, merchant wallet, treasury

## Orders

**Order** (order):
A signed request for exactly one payment through the checkout contract; either a purchase or a send.
_Avoid_: 주문, invoice, charge, payment intent, transfer intent

**Purchase** (구매):
An order for an exact amount stated by the app server, paid to the payout wallet.
_Avoid_: buy, sale

**Send** (송금):
An order in which one user pays another user's linked wallet.
_Avoid_: transfer, tip, P2P payment

**Receiving user** (받는 유저):
The user whose linked wallet is the receiver of a send.
_Avoid_: recipient, payee

**Receiver** (receiver 주소):
The address an order pays.
_Avoid_: 수령 주소, recipient, destination

**Payer** (payer):
The wallet that paid an order. It is the address that called the checkout contract, and the tokens moved out of it. Anyone holding the signed terms can be the payer, from their own wallet, unless that wallet is the order's receiver.
_Avoid_: sender, from address, buyer wallet

**Deadline** (deadline):
The block time after which an order can no longer be paid.
_Avoid_: 기한, expiry, TTL

**Terms digest** (조건 digest):
The hash of an order's terms that the engine signs and stores on the order. A payment record matches an order only when its terms give the same digest.
_Avoid_: order hash, signature

**Receiver check** (receiver 확인):
The engine's second signature for an order, made just before a payment. It says that the order's receiver was still current at a chain time, the check time, which the engine sets 10 seconds before the newest block it has stored. The checkout contract takes a payment only with a receiver check whose check time lies at most 120 seconds before the payment's block.
_Avoid_: receiver proof, freshness signature

**Order status** (order 상태):
Where an order stands: waiting, unsafe, finalized, or expired. Expired means either that the deadline passed at a safe block with no live payment record carrying the order's terms, or that the order id was used on its checkout contract with other terms. An expired order still turns unsafe when a matching payment record appears.
_Avoid_: state

**Unsafe** (unsafe):
The order status that says the order's matching payment record lies in a block at the `unsafe` level, the newest level a node gives, under the tag `latest`. The name is the OP Stack's term for a block whose data is not posted to Ethereum yet, so a reorg can still drop the payment. It does not mean that anything is wrong with the payment. An order stays unsafe after its payment's block becomes safe, until that block is finalized.
_Avoid_: paid (as a status)

**Request id** (요청 ID):
The app server's unique id for one order-creation request; repeating it yields the same order. It can be the app's own order id, and every message about the order carries it.
_Avoid_: nonce

**Order history** (order 이력):
The append-only record of every change to an order's status, and of events that change no status, such as a dropped payment record or a second payment.
_Avoid_: order events, audit log

## Wallets

**Wallet link** (지갑 연결):
A user's proven ownership of one wallet within an app. A user has at most one.
_Avoid_: wallet binding, connected account

**Link page** (연결 페이지):
The engine-hosted page where a user signs a link challenge. It works for one app and one user id, works once, and expires, 15 minutes after it is issued by default.
_Avoid_: link URL, connect page

**Link challenge** (link challenge):
The one-time text a user signs to create a wallet link.
_Avoid_: message, sign-in message

**Base Account** (Base Account):
Coinbase's passkey wallet, which a user confirms in its own window at `https://keys.coinbase.com`. The checkout page and the link page offer it next to the wallets in the browser, and load its pinned file only when the user picks it.
_Avoid_: Base Pay, passkey wallet

**Pinned file** (pinned 파일):
The one copy of Base Account's code (`@base-org/account` 2.6.0) that the engine holds and serves from its own origin, only when the file's bytes have the SHA-256 that the engine's code names.
_Avoid_: vendored script, CDN script, SDK bundle

## Chain

**Checkout contract** (결제 컨트랙트):
The per-deployment contract that checks an order and moves tokens straight from payer to receiver.
_Avoid_: payment contract, escrow

**Retired** (retire):
Said of a checkout contract that gets no new orders. The engine keeps reading its payments. The contract's retire switch, a one-way switch flipped with the signing key, makes every later payment on it revert. The engine reads the switch at a safe block on every poll, and marks the contract retired and alerts the operator when both node providers show it flipped. A contract also becomes retired when a new contract goes into use in its place, or when the engine finds the switch already flipped at start. The operator flips it at once for a bug or a leaked key, and for a planned key rotation only after the contract's last deadline is finalized.
_Avoid_: paused, deprecated, disabled

**Signing key** (서명 키):
The engine's key that signs order terms and receiver checks, and can flip a checkout contract's retire switch. It lives in a cloud key service by default, with an encrypted key file as the fallback.
_Avoid_: private key, admin key, owner key

**Node provider** (노드 제공자):
A service that answers the engine's reads of the chain. The engine uses two independent providers and acts only when they return the same block contents.
_Avoid_: RPC, node, endpoint

**Checkout page** (결제 페이지):
The engine-hosted page where a user pays an order from their wallet.
_Avoid_: payment page

**Payment record** (결제 기록):
One payment by the checkout contract that the engine saw on chain.
_Avoid_: payment log, transaction, event

**Live payment record** (live 결제 기록):
A payment record that is not marked dropped.
_Avoid_: active record, valid payment

**Matching payment record** (맞는 결제 기록):
A payment record that turns an order unsafe. It comes from the checkout contract the order was signed for, its terms digest equals the order's stored terms digest, and the same transaction moves exactly the order's amount of the token from the payer to the receiver. Each token transfer counts for one payment record only.
_Avoid_: valid payment, confirmed payment

**Dropped** (드롭):
Said of a payment record whose block a reorg replaced. The engine clears the mark if that block comes back to the chain.
_Avoid_: deleted, reverted

**Block fingerprint** (블록 지문):
A block's number, hash, and parent hash, kept to detect reorgs.
_Avoid_: block header

## Messages

**Message** (메시지):
A signed notification from the engine to an app server. The six order messages are `unsafe`, `finalized`, `reversed`, `expired`, `duplicate_payment`, and `payment_held`. The one wallet message is `wallet_linked`.
_Avoid_: webhook event, notification, 발신 메시지

**Event id** (이벤트 ID):
The identifier one message keeps across every delivery attempt.
_Avoid_: message id, delivery id

**Reversed** (reversed):
The message sent when an unsafe order's payment record is dropped before it is finalized and no other payment record matches. The order goes back to waiting. It is never an order status.
_Avoid_: refunded, cancelled
