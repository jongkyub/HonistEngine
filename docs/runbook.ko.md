# HonistEngine V1 운영자 runbook

영어 버전: [runbook.md](runbook.md)

USDC가 움직이지 않을 때, 노드 제공자에 문제가 생겼을 때, 서명 키가 샜을 때, 컨트랙트 버그가 나왔을 때, 엔진이 알림을 보낼 때 운영자가 보는 것과 할 일 정리. [requirements.ko.md](requirements.ko.md)와 [data-model.ko.md](data-model.ko.md) 기반. 어느 경우든 엔진은 돈을 옮기지 않음. 엔진이 하는 일은 체인 읽기, 메시지 보류나 발송, 알림뿐.

## 운영자가 마주치는 상황과 할 일

| 상황 | 운영자가 보는 것 | 운영자가 할 일 |
|---|---|---|
| Circle이 USDC를 pause | 결제 방식과 상관없이 모든 결제가 revert되고, order는 결제 없이 만료. USDC 컨트랙트가 pause 상태라고 응답. | 개발자들에게 알림. pause 중에는 엔진이 할 수 있는 일이 없고 결제 컨트랙트에는 잘못이 없으므로 그대로 둠. Circle이 pause를 풀면 앱이 새 order를 만듦. |
| Circle이 결제 컨트랙트를 blacklist에 올림 | 그 컨트랙트를 거치는 모든 결제가 revert. USDC 컨트랙트가 결제 컨트랙트 주소를 blacklist에 있다고 응답. | 새 결제 컨트랙트를 배포하고 행을 추가. 엔진이 쓰기 전에 그 행을 확인하고, 새 order는 새 컨트랙트로 감. blacklist에 오른 컨트랙트의 열린 order는 deadline에 만료. |
| Circle이 payout 지갑을 blacklist에 올림 | 그 앱의 모든 구매가 revert. 송금은 영향 없음. USDC 컨트랙트가 payout 지갑을 blacklist에 있다고 응답. | 개발자에게 알림. 개발자가 새 payout 지갑을 증명하고 운영자가 바꿈. 그러면 결제 페이지가 옛 지갑으로 가는 열린 구매를 거부하고, 그 order는 만료. |
| Circle이 유저 지갑을 blacklist에 올림 | 그 지갑에서 나가는 결제가 revert. 받는 유저의 연결 지갑이면 그 지갑으로 가는 송금도 revert. | 엔진에서 할 일 없음. payer는 다른 지갑으로 결제하면 됨. 받는 유저는 새 지갑을 연결하고, 결제 페이지가 옛 지갑으로 가는 열린 송금을 거부. |
| 두 노드 제공자의 답이 다르거나 한쪽에 연결이 안 됨 | 알림. `paid`, `finalized`, `expired` 메시지가 보류됨. | 알림이 가리키는 높이의 블록을 두 제공자와 제3의 출처에서 비교. 틀렸거나 죽은 제공자를 배포 설정에서 바꾸고 엔진을 재시작. 그러면 보류된 메시지가 나감. |
| 서명 키가 샜거나 결제 컨트랙트에서 버그가 나옴 | 키 유출: order ID 사용됨 알림, 아는 order ID가 다른 결제 컨트랙트에 나타남 알림, 모르는 order ID 알림, 또는 키 서비스의 감사 로그에 모르는 서명 요청. 버그: 늦은 결제, 중복 결제, 토큰 전송 없음 알림. | 서명 키로 그 컨트랙트의 retire 스위치를 바로 켬. 두 노드 제공자가 모두 safe 블록에서 스위치가 켜진 것을 보여 주면 엔진이 행을 retire로 표시하고, 체인에서 retire됨 알림을 보냄. 키 유출이면 키 서비스에서 새 키를 만듦. 새 키나 수정된 코드로 새 컨트랙트를 배포하고 행을 추가. 스위치가 켜지면 옛 컨트랙트는 모든 결제를 거부하므로, 교체 전에 만든 order는 결제되지 않음. 스위치를 켜지 않았고 새 컨트랙트가 서명 키를 그대로 쓰면, 옛 컨트랙트의 order는 옛 컨트랙트에서 결제될 수 있음. 키가 바뀌면 엔진의 receiver route가 그 order를 409 `signing_key_rotated`로 거부하고, 결제 페이지는 마지막 안내인 "This checkout no longer takes payments. Go back to the app for a new order."를 보여 주며 지갑에 서명이나 전송 요청을 보내지 않음. 그 order는 deadline에 만료됨. deadline은 order를 만든 때부터 최대 `ORDER_TTL`(배포가 따로 정하지 않으면 15분) 뒤. 앱은 새 order를 만듦. 이미 맞춰진 결제는 그대로 인정. |
| 알림: deadline 뒤의 늦은 결제 | waiting이나 expired이던 order가 맞는 결제 때문에 paid로 바뀜. 그 결제의 블록 시간은 deadline을 지났음. 앱은 `paid`를 받음. | 결제는 진짜이므로 앱은 평소대로 지급. 컨트랙트가 거부했어야 하는 결제이므로 컨트랙트 버그 행을 따름. |
| 알림: order ID가 다른 조건으로 쓰임 | 그 order의 결제 컨트랙트에서 safe 블록 안의 결제가 아는 order ID를 다른 조건으로 담고 있음. 앱은 이유가 order ID 사용됨인 `expired`를 받음. | 엔진이 저장한 적 없는 조건에 누군가 서명한 것. 서명 키가 샌 것으로 보고 키 유출 행을 따름. |
| 알림: 아는 order ID가 다른 결제 컨트랙트에 나타남 | 한 결제 컨트랙트의 결제 기록이 다른 컨트랙트로 서명된 order의 ID를 담고 있음. 바뀐 것은 없고 order는 여전히 결제 가능. | 엔진이 저장한 적 없는 조건에 누군가 서명한 것. 서명 키가 샌 것으로 보고 키 유출 행을 따름. |
| 알림: 중복 결제 | paid나 finalized인 order에 두 번째 맞는 결제가 나타남. 앱은 두 결제를 모두 담은 `duplicate_payment`를 받음. | 개발자가 두 결제 중 하나를 직접 환불. 컨트랙트가 order 하나를 두 번 받은 것이므로 컨트랙트 버그 행을 따름. |
| 알림: 모르는 order ID의 결제 | DB에 없는 order ID를 담은 결제 기록. 엔진이 폴링 때마다 다시 맞춰 봄. | DB를 오래된 백업으로 복구했는지 확인. 그랬다면 빠진 order 행을 되살리고, 다음 폴링이 맞춰 줌. 아니라면 엔진이 저장한 적 없는 조건에 누군가 서명한 것이므로 키 유출 행을 따름. |
| 알림: 불가능한 상태 이벤트 | order 상태 grid가 불가로 표시한 체인 사실이 들어옴. 상태는 바뀌지 않았고 이벤트는 order 이력에 있음. | order 이력과 그 결제 기록을 읽고, 그 내용으로 엔진 버그를 보고. |
| 알림: finalized 블록이 바뀜 | finalized된 결제의 블록이 바뀌었거나, finalized 블록 이하에 있는 paid order 결제의 높이에서 두 제공자가 모두 저장된 것과 다른 블록을 돌려주거나, reorg 때 거슬러 올라가다가 finalized 블록 위에서 갈라진 지점을 못 찾음. 엔진이 그 체인 읽기를 멈춤. finalized된 결제의 블록이 바뀐 경우에는 알림에 order와 결제 기록이 나오고, 그 order의 이력에 `illegal` 이벤트가 남음. paid order의 결제인 경우에는 알림에 블록, order, 결제 기록이 나오고, order는 paid로 남음. | 그 높이의 블록을 두 제공자와 제3의 출처에서 비교. 제공자가 틀렸으면 바꾸고 재시작. Base가 실제로 finalized 블록을 바꿨으면 엔진을 멈춘 채로 두고 Base의 공식 공지를 따름. |
| 알림: reader가 멈춤 | 제공자의 최신 블록이 엔진이 저장한 블록보다 100블록 이상 앞서 있는데 폴링이 블록을 하나도 저장하지 못했거나, 두 제공자의 최신 블록이 모두 엔진이 저장한 최신 블록보다 낮음. 그런 폴링마다 알림이 반복됨. `paid`, `finalized`, `expired` 메시지가 보류됨. | 같은 시각에 제공자 알림이나 lock timeout 알림이 있으면 그 알림부터 처리. 없으면 한 제공자가 어떤 블록의 로그 요청에 계속 실패하는 것. 엔진이 저장한 tip 바로 위 블록을 두 제공자와 제3의 출처에서 비교하고, 틀린 제공자를 바꾸고 재시작. 두 제공자의 최신 블록이 모두 엔진이 저장한 블록보다 낮으면 Base 상태 페이지를 확인. 체인이 되돌아간 것이면 새 블록이 처음 나올 때 엔진이 알아서 복구. |
| 알림: 단계가 뒤처짐 | 엔진이 저장한 최신 블록이 두 제공자의 safe 블록 번호 중 낮은 쪽보다 9,000블록(Base 블록으로 30분) 넘게 앞서 있거나, 두 제공자의 finalized 블록 번호 중 낮은 쪽보다 18,000블록(Base 블록으로 60분) 넘게 앞서 있음. 알림에 단계와 두 제공자의 번호가 나오고, 그런 폴링마다 알림이 반복됨. safe 단계면 `expired` 메시지가, finalized 단계면 `finalized` 메시지가 보류됨. | 각 제공자의 safe와 finalized 블록 번호를 제3의 출처와 비교. 번호가 더 오르지 않는 제공자를 배포 설정에서 바꾸고 엔진을 재시작. 그러면 보류된 메시지가 나감. 두 제공자가 같은 번호에서 멈췄으면 Base 상태 페이지를 확인. |
| 알림: safe가 finalized보다 낮음 | 두 제공자의 safe 블록 번호 중 낮은 쪽이 두 제공자의 finalized 블록 번호 중 낮은 쪽보다 낮음. 노드 하나의 safe 블록은 그 노드의 finalized 블록보다 낮을 수 없으므로, 한 제공자가 자기 finalized 블록보다 낮은 safe 블록을 돌려준 것. 알림에 낮은 쪽 번호 두 개가 나오고, 그런 폴링마다 알림이 반복됨. 엔진은 다른 폴링과 똑같이 이어감. | 각 제공자의 safe와 finalized 블록 번호를 읽어 제3의 출처와 비교. safe 블록이 finalized 블록보다 낮은 제공자를 배포 설정에서 바꾸고 엔진을 재시작. |
| 알림: lock timeout | 체인 reader의 쿼리가 다른 DB 세션이 쥔 lock을 1초 기다림. 알림에는 기다린 작업이 나옴: 컨트랙트 행 읽기, 저장된 블록 읽기, 블록 쓰기나 저장된 블록에서 다시 찾은 결제 쓰기, 결제 기록을 order에 반영하는 확인, safe나 finalized 단계의 작업(retire 읽기, 다른 조건으로 쓰인 order ID, 만료, finality, 정리) 중 하나. DB 서버가 deadlock을 풀려고 트랜잭션을 끝낸 경우에도 같은 알림. 그 폴링은 거기서 끝나고 다음 폴링이 다시 시도. | `pg_stat_activity`와 `pg_locks`에서 lock을 쥔 세션을 찾아 끝냄. 보통 schema 변경이거나 열어 둔 채 잊은 수동 트랜잭션. reader는 알아서 이어감. |
| 알림: DB 작업 시간 초과 | 체인 reader의 DB 작업 하나(읽기 한 번 또는 트랜잭션 하나)가 10초 안에 끝나지 않음. 알림에 그 작업이 lock timeout 알림과 같은 이름으로 나옴. reader는 연결을 닫아서 그 체인의 lock을 풀고 멈춤. | DB가 느렸거나 응답하지 않은 이유를 찾음: `pg_stat_activity`의 오래 도는 쿼리, 꽉 찬 디스크, 끊긴 연결. reader가 멈춘 동안 order 상태는 그대로. DB가 응답하면 엔진을 재시작. reader는 마지막으로 저장한 블록부터 이어감. |
| order 생성이 503 `chain_reader_behind`로 응답 | 앱 서버가 한 체인의 새 order 요청에 이 응답을 받음. 엔진이 그 체인에 저장한 최신 블록이 DB 서버 시계로 30초보다 오래됐기 때문. 이미 저장된 order의 조회와, order가 이미 저장된 요청의 재전송은 그 order를 그대로 받음. 열린 order의 결제도 멈춤. 엔진은 receiver 확인의 시각을 저장된 최신 블록보다 10초 이르게 잡으므로, 결제 페이지 노드의 최신 블록이 그 블록보다 30초 넘게 지나면 결제 페이지가 다시 시도 버튼과 함께 멈춤. | 같은 시각에 뜬 체인 reader 알림(reader가 멈춤, DB 작업 시간 초과, 두 노드 제공자의 답이 다름 등)을 찾아 그 알림의 행을 따름. `SELECT clock_timestamp()`로 DB 서버 시계를 실제 시각과 비교. 그 시계가 30초 넘게 앞서 있으면 order 생성이 새 order를 모두 거부. 그 시계가 몇 초 늦으면 reader가 멈춘 뒤에도 order 생성이 그만큼 더 오래 새 order에 서명. 알림이 없고 시계도 맞으면 Base 상태 페이지를 확인. 체인이 30초 넘게 블록을 만들지 않아도 order 생성이 새 order를 거부하기 때문. |
| 알림: 읽을 수 없는 결제 컨트랙트 로그 | 엔진의 결제 컨트랙트가 남긴 로그가 retire 이벤트도 아니고 reader가 저장할 수 있는 결제 이벤트도 아님. 알림에 블록, 로그 index, 컨트랙트, 이유가 나옴. reader는 그 로그의 결제 기록 없이 블록을 저장. | 이 repo의 결제 컨트랙트는 그 두 이벤트만 남김. 결제 컨트랙트 행의 주소와 code hash가 배포한 컨트랙트의 것인지 확인하고, block explorer에서 그 트랜잭션을 확인. 블록 번호와 로그 index를 붙여서 엔진 maintainer에게 알림. |
| 알림: 결제 이벤트에 토큰 전송이 없음 | 결제 컨트랙트의 결제 기록이 있는데 같은 트랜잭션에 맞는 USDC 전송이 없음. order는 paid가 아니고, 그 기록이 남아 있는 동안 deadline 이유로 만료되지도 않음. 앱은 `payment_held`를 받음. | block explorer에서 트랜잭션을 확인. 셋 중 하나: 컨트랙트가 돈을 옮기지 않고 결제를 기록했거나, USDC가 수수료를 떼기 시작했거나, 체인의 트랜잭션에는 전송이 있는데 두 노드 제공자가 모두 그 블록의 답에서 전송을 빠뜨린 것. 세 번째 경우에는 block explorer에 전송이 보임. 어느 경우든 엔진은 결제를 보류한 채로 두므로 할 일은 같음. receiver(구매는 payout 지갑, 송금은 받는 유저의 지갑)에 실제로 들어온 금액을 개발자에게 알려서 개발자가 유저와 직접 정리하게 함. block explorer에 전송이 보이지 않으면 컨트랙트 버그 행을 따름. |
| 알림: 결제 컨트랙트가 체인에서 retire됨 | 두 노드 제공자가 모두 safe 블록에서 결제 컨트랙트의 retire 스위치가 켜진 것을 보여 줬거나, 엔진이 시작할 때 스위치가 켜져 있는 것을 봐서, 엔진이 그 행을 retire로 표시. 사용 중이던 행이면, 새 컨트랙트 행이 사용을 시작할 때까지 엔진은 그 체인의 새 order를 거부. | 운영자가 직접 스위치를 켰다면 새 컨트랙트를 배포하고 행을 추가. 팀에서 아무도 켜지 않았다면 다른 사람이 서명 키를 갖고 있는 것. 키 유출 행을 따름. |
| 알림: 결제 컨트랙트를 읽을 수 없음 | 엔진이 safe 블록에서 결제 컨트랙트의 retire 스위치를 읽었는데 한 제공자의 답이 켜짐도 꺼짐도 아님. 행의 주소에 그 블록 기준으로 코드가 없으면 답이 비어 있음. 알림에 제공자, 컨트랙트 행, 블록, 답이 나오고, 그런 답을 받는 폴링마다 알림이 반복됨. 그 행은 그대로이고, 다른 행은 이어서 처리. 답을 읽을 수 없는 동안 엔진은 그 컨트랙트의 스위치가 켜진 것을 알 수 없음. | 행의 주소와 배포된 블록이 실제로 배포한 컨트랙트의 것인지 확인. 맞으면 그 제공자의 답을 제3의 출처와 비교하고, 답이 틀렸으면 제공자를 바꿈. |
| 알림: payer는 저장돼 있는데 결제 이벤트가 없음 | order의 deadline 시점에 결제 컨트랙트에는 그 order ID의 payer가 있는데 엔진에는 그 결제 기록이 없어서, 엔진이 그 order ID의 컨트랙트 이벤트를 한 번 더 가져옴. 알림에는 두 번째로 가져올 때 결제를 찾아서 저장했는지가 나옴. 결제를 못 찾는 동안 order는 waiting으로 남고, 엔진이 그 order를 확인하는 폴링마다 알림이 반복됨. | 두 번째로 가져올 때 결제를 찾았으면 엔진이 그 결제를 다른 결제와 똑같이 반영함. 못 찾았으면 다른 출처에서 그 order ID를 찾아봄. 거기에 결제 이벤트가 있으면 두 제공자가 모두 빠뜨린 것이므로 제공자를 바꾸고 재시작. 없으면 order ID와 함께 엔진 또는 컨트랙트 버그로 보고. |
| 알림: 저장된 payer를 읽을 수 없음 | 엔진이 safe 블록에서 order 하나의 저장된 payer를 읽었는데 한 제공자의 답이 주소가 아님. 알림에 order, 컨트랙트 행, 블록, 제공자, 답이 나옴. 그 order는 그 폴링에서 만료되지 않고 waiting으로 남으며, 엔진이 이후 폴링에서 다시 읽음. 다른 order는 이어서 처리. | 그 제공자의 답을 제3의 출처와 비교하고, 틀렸으면 제공자를 바꿈. 답이 비어 있으면 order의 결제 컨트랙트 행 주소에 그 블록 기준으로 코드가 없다는 뜻이므로 그 행을 확인. |
| 알림: 웹훅 전달이 계속 실패 | 메시지의 5번째 또는 그 뒤 시도가 실패. 앱 서버가 즉시, 5초 뒤, 5분 뒤, 30분 뒤 시도를 모두 받지 않은 것. 그 메시지가 다시 실패할 때마다 알림이 반복되고, 알림에는 앱, 이벤트 ID, HTTP 상태 또는 에러 종류가 들어감. 엔진은 일정대로 계속 재시도. | 앱 서버가 메시지를 거부하거나 응답하지 않는다고 개발자에게 알림. 메시지는 사라지지 않음. 앱 서버가 다시 받기 시작하면 대기 중인 메시지가 처음 쓴 본문 그대로 나감. |
| 알림: 웹훅 시크릿을 열 수 없음 | 엔진이 앱의 웹훅 시크릿을 복호화하지 못해서 그 시도에서는 아무것도 보내지 않음. 그 시도는 실패로 세고, 메시지는 일정대로 재시도. | 엔진이 웹훅 시크릿을 암호화할 때 쓴 키로 열고 있는지 확인. 그 키는 배포에 설정한 AWS KMS 키 또는 키 파일. 메시지는 저장돼 있고, 시크릿이 열리면 나감. |
| 알림: 전달 중 DB 에러 | 전달 poll이 메시지를 claim하거나 시도 결과를 기록하다가 DB 에러가 남. 알림은 poll당 한 번이고, 다음 poll부터 전달이 이어짐. claim이나 기록이 실패한 메시지는 60초 뒤 다시 보낼 차례가 되므로 앱이 같은 메시지를 두 번 받을 수 있음. | DB 상태를 확인하고, worker role이 DB에 연결되는지 확인. 앱은 이벤트 ID(`webhook-id` 헤더)로 다시 온 메시지를 구분. |

## Base Account의 pinned 파일 바꾸기

결제 페이지와 연결 페이지는 엔진 바이너리에 든 pinned 파일 하나로 Base Account를 불러옴. 엔진은 그 파일 바이트의 SHA-256이 엔진 코드에 적힌 값과 같을 때만 파일을 줌. 값이 다르면 엔진은 "the embedded Base Account file is not the pinned one; it is not served" 로그를 남기고, 결제 페이지는 "Base Account could not be loaded."를 보여 줌. `@base-org/account` 패키지의 새 버전으로 바꾸는 순서:

1. npm registry에서 그 버전의 tarball을 받고, tarball이 registry 기록의 `dist.integrity`와 맞는지 확인. tarball 안의 `package/dist/base-account.min.js`를 고치지 않고 패키지 자체의 `LICENSE`와 함께 가져옴.
2. 새 파일의 SHA-256을 엔진 코드의 그 파일용 상수에 씀.
3. 두 페이지 CSP의 style hash 두 개를 다시 확인. 이 hash는 파일이 페이지에 쓰는 style 두 개를 허용함. 브라우저가 창을 막았을 때 보여 주는 dialog의 style과 그 dialog 글꼴의 style. 파일에서 각 hash를 계산하는 방법과, hash가 틀리면 실패하는 테스트는 메모 파일에 있음.
4. pinned 파일 옆의 메모 파일을 고침. 버전, tarball 주소와 SHA-512, 파일 크기와 SHA-256, 라이선스, 파일에 번들된 패키지 각각과 그 버전(같은 tarball의 source map에서 읽음).
5. 바이너리가 파일을 담고 있으므로 엔진을 다시 빌드.

이 순서에 나오는 이름은 [requirements.ko.md](requirements.ko.md) 부록의 결제 페이지 route 항목에 있음.

## 부록: 구현 메모 (Claude 참고용)

- USDC pause와 blacklist, 2026-12-09 KST(2026-12-08 17:31 UTC) Base Sepolia에서 확인. USDC `0x036CbD53842c5426634e7929541eC2318f3dCF7e`, `https://sepolia.base.org`로 읽기 전용 `eth_call`, `latest` 블록 기준(시작 시 69146236):
  - `paused()`(`0x5c975abb`)는 `false`. `pauser()`와 `blacklister()`는 설정된 주소(`0xab7d…4798`, `0xc8fb…34b1`)를 돌려줌.
  - `isBlacklisted(address)`(`0xfe575a87`)는 zero address에 `false`, USDC proxy 자기 주소에 `true`.
  - 금액 0으로, blacklist 주소에서 나가는 `transfer`, 그 주소로 가는 `transfer`, 그 주소가 spender인 `transferFrom`(결제에서 결제 컨트랙트 자리)은 모두 `Blacklistable: account is blacklisted`로 revert. blacklist에 없는 두 주소 사이의 같은 호출은 `true`.
  - blacklist에 없는 caller의 `approve(blacklisted, 5)`는 `true`. blacklist에 오른 spender에게 한 승인은 성공하지만 절대 쓸 수 없음.
  - 모르는 selector는 revert하므로, 값이 돌아오면 그 함수가 있다는 뜻.
- Circle 문서: `circlefin/stablecoin-evm`의 `doc/tokendesign.md`(https://github.com/circlefin/stablecoin-evm/blob/master/doc/tokendesign.md), "Blacklisting"과 "Pausing" 절, 2026-12-09 읽음. blacklist에 오른 주소는 토큰을 전송할 수 없음. FiatToken v2.2부터는 `approve`, `increaseAllowance`, `decreaseAllowance`, `permit`은 여전히 호출 가능. 컨트랙트가 pause되면 모든 전송, mint, burn, minter 추가가 막힘. blacklist 변경, role 변경, 업그레이드는 계속 동작. 같은 repo 소스에서 `whenNotPaused`는 `Pausable: paused`로 revert하고 `transfer`, `transferFrom`, `approve`, `permit`에 걸려 있으며, `transferFrom`은 `msg.sender`, `from`, `to`에 `notBlacklisted`를 확인.
- 체인에서 확인하지 못한 것: pause 상태의 revert(USDC가 pause 상태가 아니라서 볼 수 없었음). Base Sepolia proxy 뒤의 FiatToken 버전은 읽지 않았고, `approve` 결과로 v2.2 이상이라고 추정.
- 각 행 뒤의 이름: 제공자 endpoint `RPC_URL_PRIMARY`, `RPC_URL_SECONDARY`. 컨트랙트 행은 `checkout_contracts`(`verified_at`, `retired_at`). 키 서비스 감사 로그는 AWS KMS의 경우 AWS CloudTrail.
