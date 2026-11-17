# HonistEngine V1 데이터 모델

영어 버전: [data-model.md](data-model.md)

엔진이 저장하는 데이터와, 그 데이터를 올바르게 지키는 규칙 정리. [requirements.ko.md](requirements.ko.md) 기반. 용어는 [GLOSSARY.md](../GLOSSARY.md)를 따름.

## 엔티티

| 엔티티 | 담는 내용 | 비고 |
|---|---|---|
| 게임 | 이름, payout 지갑, 웹훅 주소, API 키, 웹훅 시크릿 | 다른 모든 행은 정확히 한 게임에 속하고 모든 쿼리는 게임 하나로 범위를 좁힘. |
| 아이템 | 게임 아이템 ID, 이름, 가격, on/off | 가격은 토큰 최소 단위로 저장. |
| 토큰 | 체인, 컨트랙트 주소, 소수점 자릿수 | V1은 Base Sepolia의 USDC 한 줄만. |
| 지갑 연결 | 게임, 플레이어 ID, 지갑 주소, 증명 시각 | 플레이어는 게임마다 최대 하나. 새 지갑을 연결하면 대체. |
| order | 종류(구매 또는 송금), 플레이어 ID, receiver 주소, 토큰, 정확한 금액, deadline, 엔진 서명, 상태, order를 만든 요청 ID | 구매는 아이템과 수량 추가. 송금은 받는 플레이어 ID 추가. |
| order 이력 | order, 이전 상태, 새 상태, 변경을 일으킨 체인 기록, 시각 | 행은 절대 수정하거나 삭제하지 않음. |
| 메시지 | order, 메시지 종류, 이벤트 ID, order 안의 순번, 전달 시도, 전달 여부 | 알리려는 상태 변경과 같은 DB 트랜잭션에서 기록. |
| 결제 기록 | 체인, 블록 번호, 블록 해시, 트랜잭션 ID, 블록 안 위치, 디코딩한 결제 필드, 드롭 여부 | 엔진이 본 기록마다 한 행. 지우지 않음. 블록이 바뀌면 드롭으로 표시. |
| 블록 지문 | 체인, 블록 번호, 블록 해시, 부모 해시 | 마지막 확정 블록부터 최신 블록까지만 보관. 그보다 오래된 행은 삭제. |

## order 상태

order는 항상 waiting(결제 대기), paid(결제 확인), finalized(확정), expired(만료) 네 상태 중 하나. 상태를 바꾸는 건 체인에서 나온 사실뿐이고 deadline은 블록 시간으로 판단.

| 현재 | 다음 | 조건 |
|---|---|---|
| waiting | paid | 엔진이 order의 유효한 결제 기록을 봄. |
| waiting | expired | 최신 블록 시간이 deadline을 지났고 결제가 보이지 않음. |
| paid | waiting | 결제가 담긴 블록이 바뀌었고 deadline이 아직 안 지남. |
| paid | expired | 결제가 담긴 블록이 바뀌었고 deadline이 지남. |
| expired | paid | deadline 전에 이뤄진 결제가 체인에 보임. |
| paid | finalized | 결제가 담긴 블록을 이더리움이 확정. |

finalized가 마지막 상태. "reversed"는 상태가 아니라 메시지이자 이력 한 줄.

## 데이터를 올바르게 지키는 규칙

- **쓰기 경로 하나.** 모든 상태 변경은 함수 하나를 거침. 이 함수가 상태 갱신, 이력 행 추가, 메시지 추가를 한 DB 트랜잭션으로 처리. 그래서 셋이 서로 어긋나지 않고 중간에 프로세스가 죽어도 결제 알림이 사라지지 않음.
- **유효한 행만.** 아이템과 수량이 없는 구매, 받는 플레이어가 없는 송금은 DB가 거부. Rust order 타입도 같은 두 경우로 나뉨.
- **반복 없음.** 게임의 요청 ID 하나로는 order를 최대 하나만 만듦. 결제 기록은 엔진이 몇 번을 보든 블록과 위치당 한 번만 저장.
- **정확한 금액.** 금액은 토큰 최소 단위의 정수로, 최대 78자리. 체인이 저장하는 값과 같음.
- **reorg 복구.** 새 블록의 부모가 저장된 지문과 맞지 않으면, 엔진이 체인이 갈라진 지점까지 거슬러 올라감. 바뀐 블록의 결제 기록을 드롭으로 표시하고 읽기 위치를 갈라진 지점으로 되돌린 뒤 다시 앞으로 읽음.
- **게임 격리.** 모든 행은 자기 게임을 담고, 같은 게임의 행만 가리킬 수 있음. 모든 HTTP 요청에서 DB가 직접 다른 게임의 행을 가림. 여러 게임을 가로질러 일하는 체인 읽기와 메시지 전달만 모든 게임을 봄.

## 결정 사항

| # | 결정 | 선택 | 이유 |
|---|---|---|---|
| 1 | 구매와 송금 | 종류 컬럼이 있는 order 테이블 하나 | 체인 매칭, 이력, 메시지가 한 벌만 있고 DB가 모든 연결을 검사할 수 있음. |
| 2 | 금액 저장 | 최소 단위의 정확한 78자리 숫자 | 체인이 담을 수 있는 금액은 전부 담고 반올림 없음. |
| 3 | order 상태 | waiting, paid, finalized, expired. 체인 사실로만 이동 | 컨트랙트가 받아들인 결제를 엔진이 놓치지 않음. |
| 4 | 영구 기록 | 상태 + 수정 불가 이력, 메시지와 함께 저장 | 빠른 상태 조회, 완전한 감사 기록, 메시지 유실 없음. |
| 5 | 체인 데이터 | 결제 기록 + 최근 블록 지문 | reorg 뒤 사라진 결제와 새로 나타난 결제를 둘 다 잡음. |
| 6 | order ID | 시간순 UUID(버전 7) | 추측할 수 없고 표준이며 인덱스에서 생성 순서 유지. |
| 7 | 게임 격리 | 같은 게임 안에서만 참조, 게임 범위 쿼리, HTTP 경로에 row-level security ([ADR 0002](adr/0002-row-level-security-on-http-path-only.ko.md)) | 요청 처리 코드가 필터를 빠뜨려도 다른 게임 데이터가 새지 않고, 백그라운드 체인 작업은 여전히 모든 게임을 봄. |
| 8 | 지갑 연결 | 게임마다 플레이어당 최대 하나 ([ADR 0001](adr/0001-one-wallet-link-per-player.ko.md)) | 모든 송금의 receiver가 정확히 하나. |

## 부록: 구현 메모 (Claude 참고용)

- 테이블과 타입 이름은 [GLOSSARY.md](../GLOSSARY.md)를 따름.
- Postgres 타입: 금액은 `NUMERIC(78,0)`, sqlx encode/decode를 구현한 newtype으로 `alloy::primitives::U256`에 매핑. 0, `U256::MAX`, `i64::MAX + 1`에서 테스트. ID는 Rust에서 만든 `uuid`(v7, RFC 9562). 생성기의 카운터 사용 여부를 확인하고 실제 랜덤 비트 수 기록. 주소는 `bytea(20)` 또는 검증된 hex, 해시는 `bytea(32)`.
- 게임 격리([ADR 0002](adr/0002-row-level-security-on-http-path-only.ko.md)): 게임 소유 테이블은 모두 `game_id`를 가짐. 부모는 UNIQUE (`game_id`, `id`), 자식은 composite FK로 참조. role 세 개: owner는 migration 실행. `honist_http`는 owner가 아닌 role이고, 테이블에 `FORCE ROW LEVEL SECURITY`와 정책 `game_id = current_setting('app.game_id', true)::uuid`를 걺. 이 값은 트랜잭션마다 `SET LOCAL`로 설정해서 풀링된 커넥션에 남지 않음. `honist_worker`는 indexer와 dispatcher용으로 `BYPASSRLS`. 결제 페이지와 지갑 연결 페이지 URL에 game id를 넣어서 이 페이지들도 `honist_http`로 실행.
- `orders`: `kind` enum + CHECK 제약(`purchase`는 `item_id`, `quantity > 0`, `recipient_player_id IS NULL` 필수, `send`는 반대). UNIQUE (`game_id`, `request_id`), 422 판정용 생성 요청 payload hash, (`game_id`, `player_id`, `created_at`) 인덱스.
- `order_history`: `orders` FK, UPDATE와 DELETE를 거부하는 트리거.
- `messages`: `order_history` 행과 같은 트랜잭션에서 insert. 컬럼은 `event_id`, order별 `sequence`, `attempts`, `next_attempt_at`, `delivered_at` 등. dispatcher는 보낼 차례인 행을 `FOR UPDATE SKIP LOCKED`로 polling.
- `payment_records`: UNIQUE (`chain_id`, `block_hash`, `log_index`), 한 번만 채우는 `dropped_at` 컬럼. 블록마다 `eth_getLogs`를 `blockHash`로 조회(EIP-234)해서 log가 항상 지문을 남긴 그 블록에서 나오게 함.
- `block_fingerprints`: PK (`chain_id`, `number`), `hash`와 `parent_hash` 보유. finalized 번호보다 아래는 정리. 재시작할 때 저장된 tip 해시가 노드의 같은 번호 블록과 일치하는지 확인.
- `wallet_links`: UNIQUE (`game_id`, `player_id`). 다시 연결하면 주소와 `proven_at`을 upsert.
- 체인 위 order ID: `bytes16`, UUID 16바이트 그대로([ADR 0003](adr/0003-bytes16-onchain-order-id.ko.md)). Rust 테스트와 Foundry 테스트가 같은 고정 EIP-712 digest 테스트 벡터를 공유.
- 상태 전이 함수는 순수 함수 `fn(OrderStatus, ChainFact) -> Result<OrderStatus, IllegalTransition>`, 위 전이 표 전체에 대한 테스트.
