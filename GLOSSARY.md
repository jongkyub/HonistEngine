# HonistEngine

An open-source payment engine that lets game developers sell in-game items for USDC on Base. Money moves straight from the player's wallet to its receiver; the engine only signs orders, verifies payments on chain, and tells the game.

Canonical terms are English. The Korean form in parentheses follows `docs/requirements.ko.md`.

## Parties

**Operator** (운영자):
The person who runs one deployment of the engine and registers games on it.
_Avoid_: admin, host

**Developer** (개발자):
The owner of a game, holding its API key, webhook secret, and payout wallet.
_Avoid_: merchant, seller

**Game server** (게임 서버):
The game's backend that creates orders, receives messages, and grants items.
_Avoid_: client, backend

**Player** (플레이어):
A person who pays from their own wallet.
_Avoid_: user, customer, buyer

## Catalog

**Game** (게임):
One tenant of a deployment; every other record belongs to exactly one game.
_Avoid_: tenant, app, project

**Item** (아이템):
Something a game sells at a fixed price. A bundle is just an item.
_Avoid_: product, SKU

**Game item id** (게임 아이템 ID):
The identifier the game already uses for an item, such as `sword_01`.
_Avoid_: sku

**Player id** (플레이어 ID):
The game's own identifier for a player.
_Avoid_: player_ref, user id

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
An order for one item and a quantity, paid to the payout wallet.
_Avoid_: buy, sale

**Send** (송금):
An order in which one player pays another player's linked wallet.
_Avoid_: transfer, tip, P2P payment

**Receiver** (receiver 주소):
The address an order pays.
_Avoid_: 수령 주소, recipient, destination

**Deadline** (deadline):
The block time after which an order can no longer be paid.
_Avoid_: 기한, expiry, TTL

**Order status** (order 상태):
Where an order stands: waiting, paid, finalized, or expired.
_Avoid_: state

**Request id** (요청 ID):
The game server's unique id for one order-creation request; repeating it yields the same order.
_Avoid_: nonce

**Order history** (order 이력):
The append-only record of every change to an order's status.
_Avoid_: order events, audit log

## Wallets

**Wallet link** (지갑 연결):
A player's proven ownership of one wallet within a game. A player has at most one.
_Avoid_: wallet binding, connected account

**Link challenge** (link challenge):
The one-time text a player signs to create a wallet link.
_Avoid_: message, sign-in message

## Chain

**Checkout contract** (결제 컨트랙트):
The per-deployment contract that checks an order and moves tokens straight from payer to receiver.
_Avoid_: payment contract, escrow

**Checkout page** (결제 페이지):
The engine-hosted page where a player pays an order from their wallet.
_Avoid_: payment page

**Payment record** (결제 기록):
One payment by the checkout contract that the engine saw on chain.
_Avoid_: payment log, transaction, event

**Dropped** (드롭):
Said of a payment record whose block a reorg replaced.
_Avoid_: deleted, reverted

**Block fingerprint** (블록 지문):
A block's number, hash, and parent hash, kept to detect reorgs.
_Avoid_: block header

## Messages

**Message** (메시지):
A signed notification from the engine to a game server about an order: paid, finalized, reversed, or expired.
_Avoid_: webhook event, notification, 발신 메시지

**Event id** (이벤트 ID):
The identifier one message keeps across every delivery attempt.
_Avoid_: message id, delivery id

**Reversed** (reversed):
The message sent when a paid order's payment disappears from the chain before it is finalized. It is never an order status.
_Avoid_: refunded, cancelled
