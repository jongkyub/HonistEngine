# HonistEngine V1 데이터 모델

영어 버전: [data-model.md](data-model.md)

엔진이 저장하는 데이터와, 그 데이터를 올바르게 지키는 규칙 정리. [requirements.ko.md](requirements.ko.md) 기반. 용어는 [GLOSSARY.md](../GLOSSARY.md)를 따름.

## 엔티티

| 엔티티 | 담는 내용 | 비고 |
|---|---|---|
| 앱 | 이름, payout 지갑과 증명 시각, 웹훅 주소, API 키, 웹훅 시크릿 | 지갑 연결, 연결 페이지, order, order 이력, 메시지는 각각 정확히 한 앱에 속하고, 이 행을 다루는 쿼리는 모두 앱 하나로 범위를 좁힘. 토큰, 결제 컨트랙트, 결제 기록, 블록 지문은 어느 앱에도 속하지 않음. 웹훅 시크릿은 암호화해서 저장하고 암호화 키는 DB 밖에 둠. 시크릿이 새면 누구든 그 앱에 가짜 메시지를 보낼 수 있기 때문. |
| 토큰 | 체인, 컨트랙트 주소, 소수점 자릿수 | V1은 Base Sepolia의 USDC 한 줄만. USDC 주소는 체인마다 엔진 코드에 고정돼 있고 운영자가 입력하지 않음. 엔진은 시작할 때 토큰 컨트랙트에서 소수점 자릿수를 읽고, 이 행과 다르면 시작을 거부. |
| 결제 컨트랙트 | 체인, 컨트랙트 주소, 서명 주소, 배포된 블록, 기대하는 코드 해시, 확인을 통과한 시각, retire 여부 | V1은 한 줄만. 키 교체, 컨트랙트 버그 수정, 새 체인 추가 때 행 추가. 새 행은 엔진이 배포된 컨트랙트를 두 노드 제공자를 통해 확인한 뒤에야 사용 시작: retire 스위치가 켜져 있지 않은지, 서명 주소가 엔진의 것인지, 컨트랙트가 probe order와 probe receiver 확인의 digest를 엔진과 똑같이 계산하는지, receiver 확인을 120초 동안 받는지, 체인 위 코드 해시가 기대값과 같은지([checkout-contract.md](checkout-contract.md)). 엔진은 행을 추가할 때 이 확인을 실행. 시작할 때마다 사용 중인 행에 이 확인을 다시 실행하고, retire 스위치가 켜진 경우를 빼고 하나라도 실패하면 시작을 거부. 행이 retire가 되는 경우는 셋: 새 행이 그 자리에서 사용을 시작하거나, 두 노드 제공자가 모두 safe 블록에서 그 컨트랙트의 retire 스위치가 켜진 것을 보여 주거나, 엔진이 시작할 때 스위치가 이미 켜져 있는 것을 봄. 뒤의 두 경우에는 운영자에게도 알리므로, 엔진이 보내지 않은 retire도 알아챔. retire된 컨트랙트로는 새 order를 만들지 않고, 엔진은 그 컨트랙트의 결제를 계속 읽음. |
| 지갑 연결 | 앱, 유저 ID, 지갑 주소, 증명 시각 | 유저는 앱마다 최대 하나. 새 지갑을 연결하면 대체. 바뀔 때마다 앱에 보낼 메시지 추가. |
| 연결 페이지 | 앱, 유저 ID, 만든 시각, 만료 시각, 사용 시각 | 그 유저에게만, 한 번만 유효. 이미 썼거나 만료된 페이지로는 연결 불가. |
| payout 페이지 | 대상 앱, 만료 시각, 사용 시각. 앱 등록이면 새 앱의 이름, 웹훅 주소, API 키, 웹훅 시크릿까지 | 운영자가 앱을 등록하거나 앱의 payout 지갑을 바꿀 때 여는 페이지. 한 번만 유효. 이 페이지에서 서명한 지갑이 그 앱의 payout 지갑이 되고, 등록이면 앱 행은 그때 기록. 이미 썼거나 만료된 페이지로는 아무것도 바뀌지 않음. 페이지 토큰을 확인하기 전에는 어느 앱인지 알 수 없어서 앱 하나로 범위를 좁히는 대상에서 뺌. |
| order | 종류(구매 또는 송금), 유저 ID, receiver 주소, 토큰, 정확한 금액, 초 단위 정수 deadline, 서명 대상 결제 컨트랙트, 조건 digest, 엔진 서명, 상태, order를 만든 요청 ID, order를 만들 때 엔진이 처리해 둔 가장 최신 블록, 이 order를 결제한 결제 기록, payer 사본 | 구매는 금액만 담음. 송금은 받는 유저 ID 추가. deadline은 order를 만들 때 엔진이 처리해 둔 블록의 시간부터 계산. 엔진은 조건에 먼저 서명한 뒤, 그 서명 결과 하나에서 order의 조건, digest, 서명을 꺼내 저장하고, 결제는 조건 digest로 맞춰 봄. 그래서 저장된 조건과 서명된 조건이 어긋날 수 없음. 결제 기록에는 모든 앱의 payer가 들어 있고 HTTP 경로에서는 결제 기록을 읽을 수 없어서 payer를 여기에 복사. |
| order 이력 | order, order 안의 순번, 이벤트 종류, 이전 상태, 새 상태, 변경을 일으킨 결제 기록이나 블록, 시각 | 행은 절대 수정하거나 삭제하지 않음. 상태 변경 말고도 결제 기록의 드롭과 복구, 두 번째 맞는 결제, 보류된 결제, 다른 조건으로 쓰인 order ID, 상태 grid가 불가로 표시한 이벤트를 한 줄씩 기록. |
| 메시지 | order 또는 지갑 연결 변경, 메시지 종류, 이벤트 ID, order 안의 순번, 본문 전체, 전달 시도, 전달 여부 | 알리려는 변경과 같은 DB 트랜잭션에서 기록. 본문은 메시지를 만들 때 고정되므로 재시도마다 같은 본문을 보냄. |
| 결제 기록 | 체인, 기록을 남긴 결제 컨트랙트, 블록 번호, 블록 해시, 트랜잭션 ID, 블록 안 위치, 디코딩한 필드(order ID, payer, receiver 주소, 토큰, 금액, deadline), 그 필드로 계산한 terms digest, 맞는 토큰 전송, 드롭 여부, order에 반영했는지 여부 | 엔진이 본 기록마다 한 행. 지우지 않음. 블록이 바뀌면 드롭으로 표시하고, 그 블록이 체인에 다시 나타나면 표시를 지움. |
| 블록 지문 | 체인, 블록 번호, 블록 해시, parent 해시, 블록 시간 | 마지막 finalized 블록부터 최신 블록까지 보관. 가장 최신 행이 엔진의 읽기 위치. 엔진은 두 노드 제공자의 finalized 블록 번호 중 낮은 쪽보다 아래 행만, 두 제공자가 모두 그 번호에서 저장된 해시를 돌려주는 폴링에서, 낮은 번호 쪽부터 폴링당 최대 100개 삭제. 다음 블록 중 가장 낮은 것과 그 위의 행은 지우지 않음: `unsafe` order가 가리키는 결제 기록의 블록, 아직 반영하지 않았고 order ID가 같은 order가 있는 live 결제 기록의 블록, waiting order를 만들 때 가장 최신이던 블록. order ID가 같은 order가 없는 결제 기록 때문에 남기는 행은 없음. |

## order 상태

order는 항상 waiting(결제 대기), unsafe(결제 확인), finalized(확정), expired(만료) 네 상태 중 하나. 상태를 바꾸는 건 체인에서 나온 사실뿐이고 deadline은 블록 시간으로 판단. safe 블록은 블록 내용이 이더리움에 올라간 블록.

`unsafe`는 order에 맞는 결제 기록이 `unsafe` 단계의 블록에 있다는 뜻. `unsafe` 단계는 노드가 RPC 태그 `latest`로 돌려주는 가장 최신 단계. 이름은 OP Stack 용어에서 왔고, 블록 내용이 아직 이더리움에 올라가지 않아 reorg로 결제가 사라질 수 있는 블록을 가리킴. 결제가 잘못됐다는 뜻이 아님. 결제 블록이 safe가 돼도 order 상태는 바뀌지 않고, 블록이 finalized가 될 때까지 `unsafe`로 남음.

이 절 전체에 쓰는 정의 네 가지.

- **live 결제 기록**: 드롭으로 표시되지 않은 결제 기록.
- 결제 기록이 **order의 조건을 담고 있다**는 것은 order가 서명된 결제 컨트랙트에서 나온 기록이고, 기록의 조건 digest가 order에 저장된 조건 digest와 같다는 뜻.
- 결제 기록이 order와 **맞는다**는 것은 order의 조건을 담고 있고, 같은 트랜잭션 안에 토큰 컨트랙트가 남긴 전송 로그가 있어 정확히 order 금액을 payer에서 receiver로 옮긴다는 뜻. 전송 로그 하나는 결제 기록 하나에만 쓰임.
- 아래의 모든 사실은 두 노드 제공자가 똑같이 돌려줬고 엔진이 처리를 끝낸 블록에서 읽음.

| 현재 | 다음 | 조건 | 메시지 |
|---|---|---|---|
| waiting | unsafe | 맞는 결제 기록이 있음. | `unsafe` |
| waiting | expired | 엔진이 처리한 가장 최신 safe 블록의 시간이 deadline을 지났고, order의 조건을 담은 live 결제 기록이 없음. | `expired`, 이유 deadline |
| waiting | expired | safe 블록 안의 live 결제 기록이 이 order의 결제 컨트랙트에서 나왔고 이 order의 ID를 다른 조건으로 담고 있음. 그 컨트랙트가 ID를 결제됨으로 표시했으므로 진짜 결제는 절대 통과할 수 없음. | `expired`, 이유 order ID 사용됨, 운영자 알림 함께 |
| unsafe | waiting | order의 결제 기록이 드롭됐고 맞는 다른 기록이 없음. | `reversed` |
| unsafe | finalized | 결제 기록이 담긴 블록을 이더리움이 finalize했고, 그 블록 해시가 그 높이의 finalized 체인 해시와 같음. | `finalized` |
| expired | unsafe | 맞는 결제 기록이 있음. 블록 시간은 따지지 않음. 블록 시간이 deadline을 지났으면 운영자에게도 알림. | `unsafe` |

맞는 결제 기록의 블록 시간이 order의 deadline을 지났으면 order 상태와 상관없이 운영자에게 알림. 컨트랙트가 거부했어야 하는 결제이기 때문.

드롭된 결제는 항상 먼저 `unsafe`에서 waiting으로 가고 `reversed` 메시지를 보냄. safe 수준의 만료 조건이 이미 성립해 있으면, 엔진이 같은 블록을 처리하는 동안 waiting에서 expired로 이어서 넘어가고, 따로 이력 한 줄과 `expired` 메시지 하나를 남김. 상태 변경 하나에 메시지 하나.

상태는 바꾸지 않지만 기록은 남기는 이벤트도 있음. order가 `unsafe`나 finalized인데 두 번째 맞는 결제 기록이 나타나면, 엔진은 이력 한 줄을 추가하고, 두 결제 기록을 모두 담은 `duplicate_payment` 메시지를 보내고, 운영자에게 알림. 둘 중 하나는 개발자가 직접 환불.

보류된 결제도 같은 방식으로 기록. live 결제 기록이 waiting이나 expired인 order의 조건을 담고 있는데 그 트랜잭션에 맞는 전송이 없으면, 엔진은 이력 한 줄을 추가하고, 그 결제 기록을 담은 `payment_held` 메시지를 보내고, 운영자에게 알림. 컨트랙트는 결제를 알렸지만 토큰이 금액 전부를 옮기지 않은 것이므로 order는 결제된 것이 아님. 그 기록이 live인 동안에는 order가 deadline 이유로 만료되지도 않음. 그래서 이미 움직였을 수 있는 돈에 대해 앱이 유저에게 두 번째 order를 제안하는 일이 없음. 개발자가 트랜잭션과 receiver에 실제로 들어온 금액을 확인하고 유저와 직접 정리.

두 번째 결제와 보류된 결제는 결제 기록 하나당 한 번만 기록. 엔진은 이력 줄을 쓰기 전에 그 order의 이력에서 같은 이벤트와 같은 결제 기록의 줄을 먼저 찾음. 그래서 reorg로 기록이 드롭됐다가 돌아오거나 엔진이 재시작해도 이력 줄, 메시지, 알림이 두 번 생기지 않음.

아는 order ID를 담고 있지만 다른 결제 컨트랙트에서 나온 결제 기록은 운영자에게 알리기만 하고 아무것도 바꾸지 않음. order의 결제 컨트랙트는 그 ID를 결제됨으로 표시하지 않았으므로 order는 여전히 결제 가능.

### order 상태 grid

모든 상태에서 모든 체인 사실이 어떤 결과를 내는지 정리한 표. 각 칸은 새 상태 또는 변화 없음을 먼저 적고, 이어서 `expired` 메시지의 이유, 상태 변경 없이 보내는 메시지, 운영자 알림 여부를 적음. 불가 칸에는 엔진이 그 체인 읽기를 멈추는 경우도 적음. 불가(illegal)로 표시한 조합이 오면 엔진은 그 이벤트를 기록하고 운영자에게 알리고 상태는 그대로 둠.

사실 목록.

- a: 맞는 결제 기록이 나타남.
- b: order의 결제 기록이 드롭됐고 맞는 다른 기록이 없음.
- c: safe 수준에서 deadline이 지났고 order의 조건을 담은 live 기록이 없음.
- d: order의 결제 컨트랙트에서 order ID가 다른 조건으로 쓰였고, 그 기록이 safe 블록에 있음.
- e: 결제가 담긴 블록이 해시 기준으로 finalize됨.
- f: 두 번째 맞는 결제 기록이 나타남.
- g: live 기록이 order의 조건을 담고 있는데 맞는 전송이 없음.

| 상태 | a | b | c | d | e | f | g |
|---|---|---|---|---|---|---|---|
| waiting | unsafe | 불가 | expired, 이유 deadline | expired, 이유 order ID 사용됨, 알림 | 불가 | 불가 | 변화 없음, `payment_held`, 알림 |
| unsafe | 변화 없음 | waiting | 변화 없음 | 변화 없음, 알림 | finalized | 변화 없음, `duplicate_payment`, 알림 | 불가 |
| finalized | 변화 없음 | 불가, 엔진이 그 체인 읽기를 멈춤 | 변화 없음 | 변화 없음, 알림 | 변화 없음 | 변화 없음, `duplicate_payment`, 알림 | 불가 |
| expired | unsafe | 불가 | 변화 없음 | 변화 없음, 알림 | 불가 | 불가 | 변화 없음, `payment_held`, 알림 |

expired에는 닫는 상태를 두지 않음. 엔진은 어차피 블록마다 모든 결제 컨트랙트의 로그를 읽으므로 expired를 열어 둬도 비용이 없고, deadline 뒤에 온 맞는 결제도 앱에 알려야 하기 때문.

finalized가 마지막 상태. "reversed"는 상태가 아니라 메시지이자 이력 한 줄.

## 데이터를 올바르게 지키는 규칙

- **쓰기 경로 하나.** 모든 상태 변경은 함수 하나를 거침. 이 함수가 상태 갱신, 이력 행 추가, 메시지 추가를 함께 처리해서 셋이 서로 어긋나지 않음. 변경은 order가 아직 예상한 이전 상태일 때만 적용되므로, 두 번째 시도는 아무것도 바꾸지 않고 아무것도 보내지 않음. 보류된 결제나 두 번째 결제처럼 상태를 바꾸지 않는 이벤트는 결제 기록마다 한 번만 기록하고 한 번만 보냄.
- **블록당 트랜잭션 하나.** 블록 지문, 그 블록의 결제 기록, 매칭 결과, 이력 행과 메시지를 포함한 상태 변경, 읽기 위치를 한꺼번에 저장하거나 하나도 저장하지 않음. reorg 복구도 이런 트랜잭션 하나. 그 밖에 폴링 때마다 아직 order에 반영하지 않은 live 결제 기록을 다시 맞춰 봄.
- **체인당 reader 하나.** 체인을 읽는 프로세스는 체인마다 하나만 돌고, DB lock으로 이를 강제. 배포 중에 이전 프로세스와 새 프로세스가 같은 블록을 둘 다 읽을 수 없음.
- **유효한 행만.** 받는 유저가 없는 송금, 받는 유저가 있는 구매, 금액이 0 이하인 order는 DB가 거부. Rust order 타입도 같은 두 경우로 나뉨.
- **잘못된 행은 DB가 직접 거부.** 이 문서의 규칙은 DB의 규칙이기도 해서, 엔진 코드에 버그가 있어도 규칙을 어기는 행은 저장되지 않음. DB가 거부하는 것:
  - 위 표에 없는 방식으로 상태가 바뀌는 order.
  - 결제 기록 없이 `unsafe`나 finalized인 order, 그리고 payer나 조건 digest나 order ID가 order와 다른 기록을 가리키는 order. 조건 digest가 같은 order 둘도 거부하므로 결제 기록 하나는 order 하나에만 맞음.
  - 드롭된 기록을 새로 가리키는 order, 맞는 전송이 없는 기록을 가리키는 order, 그리고 기록이 드롭된 상태에서 finalized가 되는 order.
  - `unsafe` order가 드롭된 기록을 가리키는 채로 끝나는 트랜잭션, 그리고 order가 가리키던 기록이 live인데 그 order를 `unsafe`에서 waiting으로 되돌리는 트랜잭션. 그래서 계속 live인 결제 기록은 order를 한 번만 `unsafe`로 만듦.
  - live 결제 기록이 order의 조건 digest를 담고 있는데 expired가 되는 order. 맞는 전송이 있을 때도, 없을 때(보류된 결제)도 마찬가지.
  - 이력 행이 없는 order 변경, 어떤 변경에도 속하지 않는 이력 행, 필요한 메시지가 없는 이력 행. DB는 트랜잭션이 commit될 때 이를 확인하고, 메시지 타입은 그 이력 행이 요구하는 타입이어야 함.
  - 토큰과 결제 컨트랙트의 체인이 다른 새 order, 사용 중이 아닌 컨트랙트를 쓰는 새 order, receiver가 앱의 현재 payout 지갑(구매)도 아니고 받는 유저의 현재 지갑 연결(송금)도 아닌 새 order. receiver가 결제 컨트랙트나 토큰 컨트랙트인 order도 거부.
  - 저장된 최신 블록을 parent로 삼아 체인을 한 블록 늘리지 않는 블록 지문, 그리고 지문을 지워서 같은 체인의 저장된 블록이 그 지문의 번호 위아래 양쪽에 남는 트랜잭션.
  - 이미 검증됐거나 retire된 상태로 insert되는 결제 컨트랙트 행, 한 번 정해진 뒤 바뀌는 검증 시각이나 retire 시각, 트랜잭션이 commit될 때 한 체인에 사용 중인 컨트랙트가 둘인 경우.
  - 한 번 정해진 뒤 바뀌는 연결 페이지의 사용 시각.
  - HTTP 경로에서: waiting이 아닌 상태로 만드는 order, `wallet_linked`가 아닌 메시지, 그리고 메시지나 결제 기록이나 앱의 webhook secret 읽기.
  - 실행 중인 엔진이 쓰는 두 DB role 모두: 임시 테이블 만들기, 그리고 새 테이블이나 함수나 스키마 만들기. 그래서 확인은 항상 엔진의 테이블을 읽고 그 role이 만든 같은 이름의 테이블은 읽지 않음. 체인을 읽는 role은 새 토큰, 결제 컨트랙트, 결제 기록의 id도 직접 정할 수 없음.
- **트랜잭션 둘이 동시에 돌아도 확인이 유지됨.** 새 order는 자기 결제 컨트랙트 행, 앱 행, 받는 유저의 지갑 연결 행을 트랜잭션이 끝날 때까지 lock하고, order 변경은 그 order가 가리키는 결제 기록을 lock. 그래서 retire, payout 지갑 변경, 지갑 다시 연결, 그 기록의 드롭은 먼저 commit되어 바뀐 행을 확인이 읽거나, order의 트랜잭션이 끝날 때까지 기다림. 한 체인의 블록 지문은 한 번에 한 트랜잭션만 바꿈.
- **반복 없음.** 앱의 요청 ID 하나로는 order를 최대 하나만 만듦. 결제 기록은 엔진이 몇 번을 보든 블록과 위치당 한 번만 저장.
- **정확한 금액.** 금액은 토큰 최소 단위의 정수. 체인이 저장하는 값과 같음. DB는 0 이하의 금액, 256비트 최댓값보다 큰 금액, 소수점 아래 값이 있는 금액을 거부.
- **reorg 복구.** 새 블록의 parent가 저장된 지문과 맞지 않으면, 엔진이 체인이 갈라진 지점까지 거슬러 올라감. 바뀐 블록의 결제 기록을 드롭으로 표시하고, 읽기 위치를 갈라진 지점으로 되돌리고, 새 tip까지 다시 앞으로 읽음. 그다음에야 영향받은 order마다 상태를 한 번만 결정. 결제가 대체 블록으로 옮겨 가기만 했으면 상태도 바꾸지 않고 메시지도 보내지 않으며, order는 새 기록을 가리킴. 드롭된 기록의 블록이 체인에 다시 나타나면 엔진이 표시를 지움. 드롭과 복구는 각각 order 이력 한 줄.
- **reorg 예외 상황.** 제공자에 아직 없는 블록은 지연으로 봄. 엔진은 그 앞 블록까지만 저장하고 다음 폴링에서 그 블록을 다시 읽음. 두 제공자의 최신 블록이 모두 엔진이 저장한 최신 블록보다 낮으면, 엔진은 두 제공자 중 낮은 쪽 최신 블록의 높이에서 두 제공자의 블록과 자기가 저장한 블록을 비교. 다르면 체인이 reorg된 것이므로 복구. 같으면 두 제공자가 잠깐 뒤처진 것일 수도 있고, 체인이 되돌아간 뒤 아직 새 블록이 없는 것일 수도 있음. 엔진은 이 둘을 구분할 수 없어서 저장한 블록을 그대로 두고 폴링 때마다 운영자에게 알림. 저장한 블록과 다른 블록이 처음 나오면 복구. 거슬러 올라가다가 finalized 블록 위에서 갈라진 지점을 못 찾으면, 엔진은 다시 시작될 때까지 그 체인 읽기를 멈추고 운영자에게 알림. API와 메시지 전달은 이어감.
- **소리 없이 멈추지 않음.** 제공자의 최신 블록이 엔진이 저장한 블록보다 한참 앞서 있는데 폴링이 블록을 하나도 저장하지 못하면 엔진이 운영자에게 알림. 체인 reader의 DB 쿼리가 lock을 너무 오래 기다릴 때도 알림. 따라잡는 중인 reader는 폴링마다 블록을 저장하므로 알리지 않음.
- **제공자 두 곳 일치.** 블록 지문과 그 블록의 결제 기록은 독립된 노드 제공자 두 곳이 같은 블록 번호에 같은 블록 해시와 같은 디코딩 로그를 돌려줄 때만 저장. order 상태는 저장된 블록에서만 바뀜. 두 답이 다르면 아무것도 저장하지 않고 알림.
- **놓치는 컨트랙트 없음.** 블록 헤더에는 `logsBloom`(그 블록에서 로그를 남긴 주소가 전부 들어 있는 필터)이 있음. 이 필터에 그 체인의 결제 컨트랙트 행 주소가 retire 여부와 상관없이 들어 있을 수 있으면, 엔진은 그 체인의 결제 컨트랙트 행과 토큰 행 주소를 전부 담은 요청 하나로 그 블록의 로그를 읽음. 컨트랙트 행은 폴링 때마다 DB에서 읽음. 블록을 저장하는 트랜잭션 안에서도 다시 읽고, 폴링을 시작한 뒤에 컨트랙트 행이나 토큰 행이 추가되거나 바뀌었으면 아무것도 저장하지 않고 폴링을 처음부터 다시 함. 그래서 행보다 오래된 목록으로 읽은 블록은 저장되지 않음. 따로 뽑은 목록이 없으므로, order를 만드는 도중에 retire된 컨트랙트도 계속 읽힘. 같은 요청으로 컨트랙트의 retire 이벤트도 받지만 엔진은 그 이벤트를 건너뜀. 대신 폴링마다, retire로 표시되지 않았고 safe 블록까지 배포된 각 컨트랙트 행의 retire 스위치를 그 safe 블록 기준으로 두 제공자에서 읽음. 두 제공자가 모두 스위치가 켜진 것을 보여 주면 그 행을 retire로 표시하고 운영자에게 알림.
- **만료 전 숨은 결제 없음.** 엔진은 order를 deadline 이유로 expired 처리하기 전에, 그 safe 블록 기준으로 결제 컨트랙트의 paid 기록(order ID마다 저장한 payer)을 두 제공자에서 읽음. payer가 있는데 그 컨트랙트에서 나온 그 order ID의 live 결제 기록이 엔진에 없으면, order를 만료시키지 않고 그 컨트랙트의 이벤트를 다시 가져옴. 가져오는 범위는 order를 만들 때 엔진이 처리해 둔 블록부터. 두 번째로 가져와도 결제 이벤트가 없으면 order는 waiting으로 두고 운영자에게 알림.
- **모르는 order ID.** DB에 없는 order ID를 담은 결제 기록은 매칭하지 않은 채로 두고, 운영자에게 알리고, 폴링 때마다 다시 맞춰 봄. 오래된 백업으로 DB를 복구했을 때 이런 일이 생길 수 있음.
- **옛 receiver로 결제 없음.** 결제 컨트랙트는 receiver 확인(order의 receiver가 지금도 맞다는 엔진의 서명)이 있는 결제만 받음. 엔진은 order에 저장된 receiver가 송금이면 받는 유저의 현재 지갑 연결, 구매면 앱의 현재 payout 지갑과 같을 때만 receiver 확인에 서명함. 엔진은 요청마다 저장된 값을 비교하고 취소 flag는 두지 않음. 결제 컨트랙트는 receiver 확인을 확인 시각부터 체인 시간으로 120초 동안 받음. 확인 시각은 엔진이 receiver를 읽을 때 저장해 둔 최신 블록보다 10초 이름. 그래서 결제가 옛 receiver로 가는 경우는 하나뿐. 엔진이 그 결제에 담긴 receiver 확인에 서명하려고 receiver를 읽은 뒤에 receiver가 바뀌었고 결제가 그 확인의 120초 안에 들어간 경우([requirements.ko.md](requirements.ko.md) 6번 항목).
- **앱 격리.** 앱 소유 행은 모두 자기 앱을 담음. 앱 소유 행은 같은 앱의 행이나 엔진 공용 행만 가리킬 수 있음. 모든 HTTP 요청에서 DB가 직접 다른 앱의 행을 가림. HTTP 경로는 토큰과 결제 컨트랙트를 읽을 수 있음. 블록 지문에서는 블록의 체인, 번호, 시간만 읽고, 이 값은 order를 만들 때 deadline 계산에, 결제 페이지의 receiver route에서 receiver 확인의 시각 계산에 씀. 결제 기록은 절대 읽을 수 없음. 여러 앱에 걸쳐 일하는 체인 읽기와 메시지 전달만 모든 앱을 봄.

## 결정 사항

| # | 결정 | 선택 | 이유 |
|---|---|---|---|
| 1 | 구매와 송금 | 종류 컬럼이 있는 order 테이블 하나 | 체인 매칭, 이력, 메시지가 한 벌만 있고 DB가 모든 연결을 검사할 수 있음. |
| 2 | 금액 저장 | 최소 단위의 정확한 78자리 숫자 | 체인이 담을 수 있는 금액은 전부 담고 반올림 없음. |
| 3 | order 상태 | waiting, unsafe, finalized, expired. 체인 사실로만 이동 | 컨트랙트가 받아들인 결제를 엔진이 놓치지 않음. |
| 4 | 영구 기록 | 상태 + 수정 불가 이력, 메시지와 함께 저장 | 빠른 상태 조회, 완전한 감사 기록, 메시지 유실 없음. |
| 5 | 체인 데이터 | 결제 기록 + 최근 블록 지문 | reorg 뒤 사라진 결제와 새로 나타난 결제를 둘 다 잡음. |
| 6 | order ID | 시간순 UUID(버전 7) | 추측할 수 없고 표준이며 인덱스에서 생성 순서 유지. |
| 7 | 앱 격리 | 같은 앱 안에서만 참조, 앱 범위 쿼리, HTTP 경로에 row-level security ([ADR 0002](adr/0002-row-level-security-on-http-path-only.ko.md)) | 요청 처리 코드가 필터를 빠뜨려도 다른 앱 데이터가 새지 않고, 백그라운드 체인 작업은 여전히 모든 앱을 봄. |
| 8 | 지갑 연결 | 앱마다 유저당 최대 하나 ([ADR 0001](adr/0001-one-wallet-link-per-user.ko.md)) | 모든 송금의 receiver가 정확히 하나. |
| 9 | order의 서명 대상 컨트랙트 | 결제 컨트랙트 테이블, order마다 자기 행 참조, 행에 retire 표시 | 엔진이 블록마다 그 체인의 컨트랙트 행을 전부 읽어서 옛 컨트랙트 결제도 놓치지 않음. 키 교체나 컨트랙트 수정 때 결제를 멈출 필요가 없고, retire된 컨트랙트로는 새 order가 가지 않음. 키 교체 뒤에는 엔진이 옛 컨트랙트용 receiver 확인에 서명하지 않으므로, 옛 컨트랙트의 열린 order는 결제되지 않음. |

## 부록: 구현 메모 (Claude 참고용)

- 테이블과 타입 이름은 [GLOSSARY.md](../GLOSSARY.md)를 따름.
- Postgres 타입: 금액은 일반 `numeric`으로 만든 domain `token_amount`이고 `CHECK (scale(VALUE) = 0)`과 `CHECK (VALUE > 0 AND VALUE <= 115792089237316195423570985008687907853269984665640564039457584007913129639935)`(256비트 최댓값 2^256 - 1)가 걸려 있음. `NUMERIC(78,0)`은 쓰지 않음. 이 타입은 CHECK가 값을 보기도 전에 1.5를 2로 반올림하기 때문. 금액은 sqlx encode/decode를 구현한 newtype으로 `alloy::primitives::U256`에 매핑. 0과 2^256은 거부되고, 1, `i64::MAX + 1`, `U256::MAX`는 그대로 오가는지 테스트. ID는 Rust에서 만든 `uuid`(v7, RFC 9562). 생성기의 카운터 사용 여부를 확인하고 실제 랜덤 비트 수 기록. 주소는 domain `evm_address`(20바이트)와 `nonzero_address`, 해시는 domain `bytes32`. 결제 기록의 주소 필드는 `evm_address`로 둠. 컨트랙트가 zero address를 emit할 수 있기 때문. deadline과 블록 시간은 `numeric`으로 만든 domain `uint64`(0부터 2^64 - 1), unix 초 단위이고 `bigint`나 `timestamptz`는 쓰지 않음. `bigint`는 2^63 - 1보다 큰 `uint64`를 담지 못하는데 컨트랙트는 그런 값을 emit할 수 있음.
- 앱 격리([ADR 0002](adr/0002-row-level-security-on-http-path-only.ko.md)): 앱 소유 테이블에는 모두 `app_id` 컬럼이 있음. parent 테이블은 UNIQUE (`app_id`, `id`), child 테이블은 composite FK로 참조. role 세 개: owner는 migration 실행. `honist_http`는 owner가 아닌 role이고, 테이블에 `FORCE ROW LEVEL SECURITY`와 정책 `app_id = current_setting('app.app_id', true)::uuid`를 걺. 이 값은 트랜잭션마다 `SET LOCAL`로 설정해서 풀링된 커넥션에 남지 않음. `honist_worker`는 indexer와 dispatcher용으로 `BYPASSRLS`. 결제 페이지와 지갑 연결 페이지 URL에 app id를 넣어서 이 페이지들도 `honist_http`로 실행. 엔진 공용 테이블 중 `honist_http`에는 `tokens`와 `checkout_contracts`의 SELECT, `block_fingerprints`의 `chain_id`, `number`, `block_time` 컬럼 SELECT를 주고, `payment_records`에는 권한을 주지 않음. `apps`에도 row-level security가 걸려 있고 정책은 `id` 기준. `honist_http`는 webhook secret 컬럼 둘을 뺀 나머지만 읽음. 그래서 API key에 app id가 들어 있고, key를 조회할 때는 행을 읽기 전에 앱을 먼저 설정. 두 run-time role은 DB의 `TEMPORARY`와 `CREATE`, 스키마의 `CREATE`, sequence나 설정 파라미터 권한이 없고, migration이 DB의 `TEMPORARY`를 `PUBLIC`에서 revoke. migration은 모든 함수의 `EXECUTE`도 `PUBLIC`에서 revoke. 그런 다음 `order_message_kind`는 insert 때 generated 컬럼을 계산하는 `honist_worker`에 주고, `SECURITY DEFINER` 함수 둘 `checkout_contract_for_new_order`와 `payout_wallet_for_new_order`는 `honist_http`에 줌. 모든 함수는 `search_path`를 `pg_temp`가 맨 뒤에 오게 고정: `pg_catalog, public, pg_temp`, 그 두 함수는 `pg_catalog, pg_temp`. `honist_worker`는 `tokens`, `checkout_contracts`, `payment_records`에 `id`를 뺀 컬럼 목록으로만 insert하므로 DB가 이 role의 `OVERRIDING SYSTEM VALUE`를 거부. role별 권한은 `crates/honist-db/migrations/0001_schema.sql` 끝에 있음. 테스트 `schema::each_role_holds_exactly_the_listed_privileges`, `schema::a_run_time_role_holds_no_privilege_beyond_its_tables_and_functions`, `schema::every_function_pins_its_search_path_with_pg_temp_last`가 이를 확인.
- `apps`: `webhook_secret`은 AES-256-GCM 암호문과 random 96-bit nonce로 저장. 암호화할 때 앱 ID의 16 bytes를 associated data로 넣으므로, 한 앱의 저장된 시크릿은 다른 앱 ID로는 열리지 않음. 키는 DB 밖에 둠. 기본은 envelope encryption에 쓰는 AWS KMS 키, 아니면 서명 키 fallback처럼 엔진이 시작할 때 푸는 키 파일. 시크릿은 dispatcher만, 메시지에 서명하기 직전에 복호화.
- `tokens`: 엔진 공용. 체인별 USDC 주소는 엔진 코드의 상수(체인 ID 84532: `0x036CbD53842c5426634e7929541eC2318f3dCF7e`)이고, 행은 운영자 입력이 아니라 이 상수로 기록. 시작할 때 두 제공자를 통해 토큰의 `decimals()`를 호출하고, 두 결과가 모두 `tokens.decimals`(USDC는 6)와 같지 않으면 시작 거부.
- `orders`: `kind` enum + CHECK 제약(`purchase`는 `receiving_user_id IS NULL`, `send`는 NOT NULL, 둘 다 위의 금액 범위). `deadline`은 `uint64`. `created_block`은 `bigint`, order를 만들 때 그 체인에서 가장 높은 저장된 블록 지문 번호. deadline은 그 블록의 timestamp + `ORDER_TTL`이고, `paidBy` 재조회도 그 블록부터 시작. `terms_digest`는 `bytea(32)`, signer가 서명한 EIP-712 digest. signer는 열린 트랜잭션이 없는 상태에서 서명하고, 그 뒤 insert가 그 서명 결과 하나에서 조건, digest, 서명을 꺼내 저장. `payment_record_id`는 `payment_records`로 가는 nullable FK, 매칭 때 채우고 결제가 대체 블록으로 옮겨 가기만 했을 때는 새 기록으로 바꿈. `payer`는 nullable `bytea(20)`, 그 기록에서 복사. 이력과 메시지용 `sequence` 카운터. UNIQUE (`app_id`, `request_id`), UNIQUE (`terms_digest`)(`orders_one_per_terms_digest`), 422 판정용 생성 요청 payload hash, (`app_id`, `user_id`, `created_at`) 인덱스. order 행은 서명이 엔진 밖으로 나가기 전에 commit. insert는 `synchronous_commit`을 `on`으로 둔 트랜잭션에서 `ON CONFLICT (app_id, request_id) DO NOTHING`으로 실행하고, 응답은 저장된 행을 다시 읽어서 만듦. 그래서 요청 ID가 같은 두 요청은 같은 order 하나를 받음. insert 확인은 `SECURITY DEFINER` 함수 둘을 거쳐 결제 컨트랙트 행과 앱 행을 `FOR SHARE`로 lock. `honist_http`에는 그 두 테이블의 UPDATE 권한이 없기 때문. 지갑 연결 행은 직접 `FOR SHARE`로 lock.
- 매칭: 로그의 주소가 order의 `checkout_contracts.address`와 같고, 디코딩한 이벤트 필드로 그 컨트랙트의 domain 아래에서 다시 계산한 EIP-712 digest가 `orders.terms_digest`와 같으면 order의 조건을 담은 기록. 여기에 더해 그 블록의 로그 중 같은 트랜잭션 안에 order의 토큰 주소가 남긴 `Transfer(from = payer, to = receiver, value = amount)` 로그가 있고, 그 로그의 log index가 `OrderPaid` 로그보다 크고, 같은 트랜잭션의 다른 `OrderPaid` 로그가 그 로그를 이미 쓰지 않았으면 맞는 기록. 블록의 로그 요청에 토큰 주소도 들어 있어서 `Transfer` 로그는 블록과 함께 오고, 엔진은 receipt 요청을 따로 보내지 않음. order의 컨트랙트에서 나온 로그인데 아는 order ID에 digest가 다르면 사실 d. 조건은 담고 있는데 그런 전송 로그가 없으면 사실 g. 다른 결제 컨트랙트에서 나온 로그가 아는 order ID를 담고 있으면 알림만 하고 아무것도 바꾸지 않음. 두 제공자의 receipt가 다르면 제공자 불일치로 처리.
- 상태 변경: `UPDATE orders SET status = $new, sequence = sequence + 1 ... WHERE id = $id AND status = $old`, 바뀐 행이 정확히 하나여야 함. 0행이면 다른 시도가 이미 적용한 것이고, 함수는 이력도 메시지도 쓰지 않음. DB도 같은 단계를 확인(`orders_status_step`, `orders_sequence_step`). commit 때는 그 sequence의 이력 행(`orders_update_has_history`)과 그 행이 요구하는 메시지(`order_history_has_message`)가 있어야 함. 이력 행은 insert될 때 order의 현재 sequence와 상태를 담아야 하므로, 트랜잭션 안의 쓰기 순서는 order update, 이력 행 insert, 메시지 insert. order update는 그 order가 가리키는 기록을 `FOR SHARE`로 읽고, 그 기록의 `order_id`가 order의 id와 같아야 함(`orders_record_names_order`). live 기록이 order의 `terms_digest`를 담고 있는 동안에는 waiting에서 expired로 가는 변경을 거부(`orders_expired_no_live_record`). commit 때, waiting으로 돌아간 order가 가리키던 기록은 드롭된 상태여야 함(`orders_reversed_record_dropped`). 그래서 reorg 복구는 order를 되돌리기 전이든 후든 기록을 드롭으로 표시할 수 있음.
- `order_history`: `orders` FK, `sequence`, `event` enum(`status_change`, `record_dropped`, `record_restored`, `duplicate_payment`, `payment_held`, `order_id_used`, `illegal`), nullable `payment_record_id`, UNIQUE (`order_id`, `sequence`), generated 컬럼 `message_kind`(그 행이 요구하는 메시지, 없으면 null. 메시지의 FK가 이 컬럼을 가리킴), UPDATE, DELETE, TRUNCATE를 거부하는 트리거.
- `messages`: 알리려는 `order_history` 행과 같은 트랜잭션에서 insert하고, 그 행의 `sequence`를 그대로 씀. 컬럼은 `kind`(`unsafe`, `finalized`, `reversed`, `expired`, `duplicate_payment`, `payment_held`, `wallet_linked`), `event_id`, `sequence`, insert 때 한 번 쓰고 재시도마다 그대로 보내는 `body` `text`, `attempts`, `next_attempt_at`, `delivered_at` 등. UNIQUE (`order_id`, `sequence`). dispatcher는 보낼 차례인 행을 `FOR UPDATE SKIP LOCKED`로 claim하고, partial index `messages_due_idx`로 읽음. 이 index는 `delivered_at`이 null인 행의 `next_attempt_at`만 담음. claim은 `attempts`를 1 올리고 `next_attempt_at`을 DB 시계 기준 60초 뒤로 옮김. 60초는 시도 한 번의 시간 제한인 15초의 4배. dispatcher가 행을 claim한 뒤 죽으면 그 행은 60초 lease가 끝날 때 다시 보낼 차례가 됨.
- `payment_records`: 엔진 공용. UNIQUE (`chain_id`, `block_hash`, `log_index`). 컬럼은 `checkout_contract_id` FK, `block_number`, `tx_hash`, 디코딩한 `OrderPaid` 필드(`bytes16`에서 바꾼 `uuid` `order_id`, `payer`, `receiver`, `token`, `amount`, `deadline`), `terms_digest`(그 필드들의 EIP-712 digest. 필드를 emit한 컨트랙트의 domain으로 계산. order가 기록을 가리키는 FK는 기록의 id, payer, terms digest를 함께 가리킴), `transfer_log_index`(같은 트랜잭션의 맞는 토큰 `Transfer` 로그, 못 찾으면 null, 있으면 `log_index`보다 큼), `dropped_at`(nullable, 지울 수 있음), `applied_at`(엔진이 그 기록을 처리하기 전까지 null. 처리는 order와 맞춘 것, 또는 보류된 결제, 두 번째 결제, order ID 사용됨, 다른 컨트랙트에 나타난 아는 ID 중 하나로 기록한 것). reorg가 `dropped_at`을 채움. 같은 블록 해시가 canonical 체인에 다시 보이면 null로 되돌림. 바뀔 때마다 그 기록이 맞았던 order에 `order_history` 한 줄 추가. 폴링 때마다 `applied_at IS NULL`인 live 행을 다시 맞춰 보고, 행마다 한 번만 알림. 기록은 한 번만 처리하므로 `payment_held`와 `duplicate_payment`도 기록마다 한 번만 나감. 블록의 로그는 `eth_getLogs`를 `blockHash`로 조회(EIP-234)해서, 로그가 항상 지문을 남긴 그 블록에서 나오게 함. reader는 블록의 `logsBloom`에 그 체인의 `checkout_contracts` 행 주소가 들어 있을 수 있을 때만 이 요청을 보내고, `address`에는 그 체인의 `checkout_contracts` 행과 `tokens` 행을 전부 넣음. 그래서 토큰의 `Transfer` 로그가 블록과 함께 오고, 두 제공자의 답이 이 로그까지 같아야 함. topic 필터는 없음. 다른 블록 해시나 번호를 가리키는 로그, `removed` 표시가 된 로그, 요청에 없는 주소에서 나온 로그가 오면 그 폴링에서 그 제공자는 실패로 처리. 제공자가 이 요청에 에러를 돌려주면 그 블록이 아직 그 제공자에 없는 것으로 봄. 만료 확인은 `terms_digest` 인덱스를 씀. REPEATABLE READ나 SERIALIZABLE 트랜잭션이 `dropped_at`을 채우면 DB가 거부(`payment_records_drop_read_committed`). 드롭은 그 기록을 가리키는 order update의 row lock을 기다리는데, snapshot 하나를 계속 쓰는 트랜잭션은 기다린 뒤에도 그 update가 commit한 `unsafe` order를 보지 못하기 때문.
- `block_fingerprints`: PK (`chain_id`, `number`). `hash`, `parent_hash`, `block_time`(블록 timestamp, `uint64`) 컬럼이 있음. 새 행은 저장된 tip 번호 + 1이고 tip의 해시가 parent여야 하므로, reorg 때는 바뀐 행을 tip부터 아래로 지운 뒤에 insert. commit 때, 지운 행의 번호가 다시 저장되지 않았다면 같은 체인의 저장된 행이 그 번호 위아래 양쪽에 있으면 안 됨(`block_fingerprints_no_gap`). 그래서 reorg는 tip 쪽 행을 지우고, 정리는 낮은 번호 쪽 행을 지움. insert 확인과 delete 확인은 체인을 읽기 전에 각각 `pg_advisory_xact_lock(hashtext('block_fingerprints'), hashint8(chain_id))`를 잡고, REPEATABLE READ나 SERIALIZABLE 트랜잭션이면 거부(`block_fingerprints_read_committed`). key 두 개짜리 이 lock은 `chain_id`를 key 하나로 잡는 reader의 lock과 겹치지 않음. 두 제공자가 같은 해시와 같은 `eth_getLogs` 결과를 돌려준 뒤에만 기록. 체인별 가장 높은 행이 읽기 위치. 블록당 트랜잭션 하나에서 지문 insert, 결제 기록 upsert, 매칭과 상태 변경 적용. 만료 판단은 `min(safe 태그 번호, 저장된 가장 높은 번호)` 블록을 읽고, 그 블록의 저장된 해시가 두 제공자의 같은 번호 블록 해시와 같아야 함. finality 확인: 결제 기록의 블록 번호가 `finalized` 태그 이하가 되면, 두 제공자가 그 번호에 돌려주는 해시가 기록의 `block_hash`와 같아야 함. 정리는 두 제공자의 `finalized` 번호 중 낮은 쪽보다 아래 행만, 두 제공자가 모두 그 번호에서 저장된 해시를 돌려주는 폴링에서, 낮은 번호 쪽부터 폴링당 최대 `MAX_PRUNED_PER_POLL`(100)개 지움. 다음 중 가장 낮은 블록과 그 위의 행은 지우지 않음: `unsafe` order가 가리키는 기록의 블록, `applied_at`이 null이고 order ID가 같은 order가 있는 live 기록의 블록, waiting order의 `created_block`(그 order의 두 번째 가져오기가 시작하는 곳). order ID가 같은 order가 없는 기록 때문에 남기는 행은 없음. 그 기록이 자기 블록 번호와 해시를 갖고 있기 때문. 한 제공자가 아직 돌려주지 못하는 블록이 있으면 그 폴링은 그 블록 앞까지만 읽음. 제공자 head가 저장된 tip보다 낮으면 reader는 낮은 쪽 head 높이에서 두 제공자의 블록을 저장된 해시와 비교. 해시가 다르면 복구를 시작. 같으면 아무것도 바꾸지 않고, 두 head가 모두 tip보다 낮으면 `reader_stalled` 알림. 복구는 트랜잭션 하나에서 갈라진 지점 위의 저장된 행을 지우고 새 체인의 행을 최대 `MAX_BLOCKS_PER_POLL`(100)개 저장하며, 나머지는 이후 폴링이 저장. 행을 하나도 저장하지 못한 폴링에서, 아직 저장하지 않은 첫 블록보다 두 제공자 중 앞선 쪽의 head가 100블록 이상 앞서 있어도 `reader_stalled` 알림. 제공자 호출은 모두 `PROVIDER_CALL_TIMEOUT`(2초) 안에 끝나야 하고, 넘기면 그 폴링에서 그 제공자는 연결이 안 되는 것으로 처리. 거슬러 올라가다가 맞는 parent를 못 찾은 채 finalized 번호에 닿으면 그 체인의 reader를 멈추고 알림. 재시작할 때 저장된 tip 해시가 두 제공자의 같은 번호 블록과 일치하는지 확인. 제공자 endpoint는 배포 설정 `RPC_URL_PRIMARY`, `RPC_URL_SECONDARY`이고, 둘이 같으면 엔진이 시작을 거부.
- 체인당 reader 하나: indexer는 `chain_id`를 key로 `pg_try_advisory_lock`을 전용 커넥션에서 잡고, 살아 있는 동안 계속 쥠. 블록당 트랜잭션은 모두 그 커넥션에서 돌리므로 커넥션이 끊기면 트랜잭션도 끝남. lock을 못 잡은 프로세스는 그 체인을 읽지 않음. `honist run`은 1초마다 다시 시도하고, lock 없이 `READER_LOCK_ALERT_AFTER`(기본 60초)가 지날 때마다 `reader_lock_unavailable`을 보냄. 그 커넥션의 `lock_timeout`은 1초. 쿼리가 다른 세션의 lock을 그만큼 기다리면 그 폴링은 `lock_timeout` 알림을 보내고 끝남. 다음 폴링이 다시 시도.
- `checkout_contracts`: 엔진 공용, `app_id` 없음. 컬럼은 `chain_id`, `address` `bytea(20)`, `signer` `bytea(20)`, `deployed_block`, `code_hash` `bytea(32)`(runtime 코드의 기대 `keccak256`), `verified_at`(확인 통과 전까지 null), `retired_at`(retire 전까지 null). UNIQUE (`chain_id`, `address`), 그리고 `verified_at IS NOT NULL AND retired_at IS NULL` 조건의 `chain_id` exclusion constraint를 commit 때 확인해서 체인마다 사용 중인 컨트랙트는 최대 하나. `honist contract add`는 두 제공자를 통해 `SIGNER()`를 `--signer`와, `keccak256(eth_getCode(address))`를 직접 계산한 기대 코드 해시와 비교하고, 하나라도 다르면 행을 insert하지 않음. 운영자는 해시를 주지 않음. 새 행을 `verified_at` null로 insert한 뒤, 두 제공자를 통해 [checkout-contract.md](checkout-contract.md)(부록)의 컨트랙트 행 확인을 돌림: `retired()`가 false, `SIGNER()`, `hashOrderTerms(probe)`, `RECEIVER_CHECK_LIFETIME()`, `hashReceiverCheck(probe)`, 코드 해시. 통과하면 한 트랜잭션에서 새 행의 `verified_at`과 옛 행의 `retired_at`을 채움. 시작할 때는 먼저 저장된 `code_hash`가 엔진이 그 행에 대해 계산한 hash와 다른 행을 거부하므로, 코드가 어때야 하는지를 저장된 값이 정하지 않음. 그다음 사용 중인 행에 그 확인을 다시 실행하고, 하나라도 실패하면 시작을 거부. 시작할 때 그 행의 `retired()`가 true이면 엔진은 멈추지 않음. `retired_at`을 채우고 알린 뒤, 그 체인에 사용 중인 행이 없는 상태로 시작. 그래서 새 행이 확인을 통과하고 엔진이 다시 시작할 때까지 order 생성은 거부. indexer의 로그 요청에는 topic 필터가 없어서 `OrderPaid` 로그와 함께 같은 행의 `Retired` 로그도 오지만, reader는 `Retired` 로그를 건너뜀. reader는 폴링마다 `retired_at`이 null이고 `deployed_block`이 만료 판단 블록 이하인 행마다 `retired()`를 그 블록의 해시 기준(EIP-1898)으로 두 제공자에서 호출. 둘 다 `true`이면 reader가 별도 트랜잭션 하나에서 `retired_at`을 채우고 `checkout_contract_retired_on_chain` 알림. 답이 서로 다르면 `providers_disagree` 알림을 내고 행은 그대로. `bool` 하나의 ABI 인코딩과 정확히 같지 않은 답(그 블록 기준으로 코드가 없는 주소의 빈 답 등)이 오면 reader는 `checkout_contract_unreadable` 알림을 내고, 그 행은 그대로 두고 다른 행은 이어서 처리. 그래서 `retired_at`을 쓰는 곳은 셋: 컨트랙트 교체, reader의 `retired()` 읽기, 시작할 때의 확인. `orders.checkout_contract_id`는 NOT NULL FK, 서명할 때 채움. order 생성은 토큰 체인의 사용 중인 행을 쓰고, 없으면 거부. runtime 코드 안에 immutable 값(signer, OpenZeppelin EIP712가 캐시하는 chain id, 컨트랙트 주소, domain separator, name과 version의 해시, 짧은 name과 version)이 들어 있으므로, 엔진은 이 릴리스의 컴파일된 코드에 이 배포의 값을 채워 넣어 기대 해시를 만듦(`honist-checkout`의 `CheckoutDeployment::expected_code_hash`, `contracts/src/Checkout.runtime.json`에서). 바이너리 테스트가 서명자 둘에 대해 그 해시를 `contracts/script/expected-codehash.sh`의 값, anvil의 `keccak256(eth_getCode)`와 비교.
- `wallet_links`: UNIQUE (`app_id`, `user_id`). 다시 연결하면 주소와 `proven_at`을 upsert하고, 같은 트랜잭션에서 `wallet_linked` 메시지를 insert. `wallet_linked` 행에는 order가 없으므로 `messages.order_id`는 nullable. 엔진은 송금 order의 트랜잭션을 열기 전에 서명함. insert 때 DB 확인(`orders_current_receiver`)이 연결 행을 다시 읽고, 그 주소가 엔진이 서명한 receiver와 다르면 order를 저장하지 않고 API가 `wallet_link_changed`로 응답.
- `link_pages`: `app_id`, `user_id`, 페이지 토큰의 hash, `created_at`, `expires_at`, `used_at`, `proof_attempts`. `created_at`은 DB 시계를 초 단위로 자른 값이고, 지갑이 서명하는 메시지에 `created_at`과 `expires_at`이 들어감. 페이지를 쓸 때 `UPDATE ... SET used_at = now() WHERE used_at IS NULL AND expires_at > now()`를 실행하고 바뀐 행이 정확히 하나인지 확인. `wallet_links` upsert와 같은 트랜잭션. CHECK (`expires_at > used_at`)가 만료 시각과 같거나 그보다 늦은 사용 시각을 거부. `proof_attempts`는 0부터 세는 페이지의 증명 수. 증명마다 먼저 따로 된 트랜잭션에서 `UPDATE ... SET proof_attempts = proof_attempts + 1 WHERE used_at IS NULL AND expires_at > now() AND proof_attempts < 10`을 실행하고, 체인을 읽기 전에 commit. 이 update는 행을 잠그고 기다린 뒤에 수를 다시 확인하므로, 같은 순간의 증명 두 개가 마지막 시도를 둘 다 가져가는 일은 없음. 수가 10인 페이지는 만료된 페이지와 같은 답을 받음. 증명의 마지막 트랜잭션에서 엔진 쪽 장애가 나면 엔진이 `proof_attempts - 1`로 시도를 돌려줌.
- `payout_pages`: primary key `token_hash`(페이지 토큰의 SHA-256. 토큰은 한 번만 보여 주고 저장하지 않음), FK 없는 `app_id`(등록이면 증명 전까지 앱 행이 없음), `created_at`, `expires_at`, `used_at`, `proof_attempts`, 그리고 새 앱의 `name`, `webhook_url`, `api_key_hash`, `webhook_secret`, `webhook_secret_nonce`. 등록은 새 앱의 다섯 컬럼을 모두 채우고 payout 지갑 변경은 모두 null(`payout_pages_registration_whole`). `used_at`은 한 번만(`payout_pages_used_once`), `expires_at` 전에만(`payout_pages_used_before_expiry`) 기록. 증명은 `UPDATE ... SET used_at = now() WHERE used_at IS NULL AND expires_at > now()`를 실행하고 바뀐 행이 정확히 하나인지 확인한 뒤, 같은 트랜잭션에서 앱 행을 insert하거나 `apps.payout_wallet`과 `payout_wallet_proven_at`을 update. payout 지갑 변경도 `used_at`을 기록: 자기 페이지를 insert하는 트랜잭션에서 `pg_advisory_xact_lock(hashtext('payout_pages'), hashtext(app_id))`를 잡고 `UPDATE ... SET used_at = now() WHERE app_id = $1 AND name IS NULL AND used_at IS NULL AND expires_at > now()`를 실행. 그래서 그 앱의 가장 최근 change 페이지만 동작하고, 닫힌 페이지는 만료된 페이지와 같은 답을 받음. `proof_attempts`는 `link_pages`와 같은 방식으로 증명 수를 세고, 한도도 10으로 같음. 이 테이블 권한은 `honist_worker`에만 있고, 그 컬럼 중 update할 수 있는 건 `used_at`과 `proof_attempts`뿐. 페이지 유효 시간은 초 단위로 1초부터 24시간까지.
- 체인 위 order ID: `bytes16`, UUID 16바이트 그대로([ADR 0003](adr/0003-bytes16-onchain-order-id.ko.md)). Rust 테스트와 Foundry 테스트가 같은 고정 EIP-712 digest 테스트 벡터를 공유.
- 상태 전이 함수는 순수 함수 `fn(OrderStatus, ChainFact) -> Result<Outcome, IllegalTransition>`. `ChainFact`는 grid의 사실 a부터 g까지 일곱 가지. `Outcome`은 새 상태, 변화 없음, 또는 알림이나 `duplicate_payment` 메시지나 `payment_held` 메시지가 붙은 변화 없음. 위 grid의 모든 칸을 테스트.
