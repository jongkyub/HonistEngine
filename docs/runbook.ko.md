# HonistEngine V1 운영자 runbook

영어 버전: [runbook.md](runbook.md)

이 runbook은 먼저 엔진을 돌리는 법(명령, 설정, 엔진이 시작 전에 하는 확인)을 정리. 이어서 USDC가 움직이지 않을 때, 노드 제공자에 문제가 생겼을 때, 서명 키가 샜을 때, 컨트랙트 버그가 나왔을 때, 엔진이 알림을 보낼 때 운영자가 보는 것과 할 일 정리. [requirements.ko.md](requirements.ko.md)와 [data-model.ko.md](data-model.ko.md) 기반. 어느 경우든 엔진은 돈을 옮기지 않음. 엔진이 하는 일은 체인 읽기, 메시지 보류나 발송, 알림뿐.

## 엔진 실행

엔진은 `honist` 프로그램 하나이고, 명령은 다섯 개. 각 명령은 설정을 환경 변수에서 읽고, 로그를 stderr에 JSON 줄로 씀. 이벤트 하나가 한 줄. 알림은 error 레벨 이벤트이고, 그 `alert` 필드가 알림 이름. stdout에 쓰는 명령은 `honist app register`와 `honist app payout-change`뿐.

### 첫 배포

1. 관리자가 DB 서버마다 한 번 엔진의 DB role 세 개를 만듦. `honist_owner`는 DB를 소유하고 migration을 돌림. `honist_http`는 API와 결제 페이지를 처리. `honist_worker`는 체인을 읽고, 메시지를 전달하고, payout 페이지를 처리. 관리자는 이 릴리스의 role 스크립트 `crates/honist-db/roles.sql`을 superuser로, 또는 `CREATEROLE`과 `BYPASSRLS`가 있는 role로 돌림. 예: `psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -f crates/honist-db/roles.sql`. 그다음 `honist_owner`를 owner로 해서 DB를 만들고, 세 role에 각각 비밀번호를 줌.
2. 운영자가 `honist migrate`를 돌려 엔진의 테이블을 만듦.
3. 운영자가 이 엔진 릴리스의 결제 컨트랙트를 서명 키 주소를 signer로 해서 배포하고, `honist contract add`로 그 행을 추가. 서명 키는 이 단계 전에 있어야 함: 아래 "키 파일 만들기" 참고. 배포 트랜잭션은 deployer 계정이 보내고, 수수료는 그 체인의 수수료 토큰(Base Sepolia에서는 ETH)으로 냄. ETH가 충분한 계정이면 어느 계정이든 배포할 수 있고, 서명 키일 필요는 없음. deployer의 키 파일 `deployer.json`은 아래 키 파일과 같은 방법으로 만듦. ETH가 없는 deployer로는 컨트랙트가 생기지 않음: `forge create`가 노드의 에러를 받고 멈추고, 아무것도 배포하지 않음. 운영자는 이 릴리스의 `contracts/` 폴더에서 `forge soldeer install`을 돌린 뒤([contracts/README.md](../contracts/README.md) 참고) 아래 명령을 돌림:

   ```sh
   SIGNER=$(cast wallet address --keystore KEY_FOLDER/signing-key.json)
   forge create src/Checkout.sol:Checkout --rpc-url "$RPC_URL_PRIMARY" --keystore KEY_FOLDER/deployer.json --broadcast --constructor-args "$SIGNER"
   cast receipt --rpc-url "$RPC_URL_PRIMARY" TRANSACTION_HASH blockNumber
   honist contract add --address CONTRACT_ADDRESS --signer "$SIGNER" --deployed-block BLOCK_NUMBER
   ```

   `cast wallet address`는 키 파일의 passphrase를 묻고 서명 주소를 출력. AWS KMS에 있는 서명 키는 변수 `AWS_KMS_KEY_ID`에 키 ID를 넣고 `cast wallet address --aws`로 출력. `forge create`는 deployer 키 파일의 passphrase를 묻고, 배포를 보내고, `Deployed to:` 뒤에 컨트랙트 주소를, `Transaction hash:` 뒤에 트랜잭션을 출력. 배포 블록은 그 트랜잭션이 들어간 블록이고, `cast receipt`가 배포 receipt에서 읽음. `honist contract add`에 이 세 값을 넣음.
4. 운영자가 `honist run`으로 엔진을 시작. 1~3단계가 끝나기 전에는 엔진이 시작을 거부.
5. 앱마다 운영자가 `honist app register`를 돌리고 그 출력을 개발자에게 넘김. 개발자는 `honist run`이 payout 페이지를 처리하는 동안 출력의 `page_address`로 그 페이지를 엶.

나중에 개발자에게 다른 payout 지갑이 필요하면 운영자가 `honist app payout-change`를 돌림.

#### 키 파일 만들기

서명 키 파일과 웹훅 키 파일은 Web3 Secret Storage 파일이고, 각각 passphrase가 따로 있음. Foundry의 `cast`가 새 랜덤 32바이트 키로 파일을 하나씩 만듦:

```sh
cast wallet new KEY_FOLDER signing-key.json
cast wallet new KEY_FOLDER webhook-key.json
```

각 명령은 passphrase를 한 번 묻고, 미리 있어야 하는 폴더 `KEY_FOLDER`에 파일을 쓰고, 키의 주소를 출력. `SIGNING_KEY_FILE`에 첫 파일을, `SIGNING_KEY_PASSPHRASE`에 그 passphrase를 넣음. 두 번째 파일은 `WEBHOOK_KEY_FILE`과 `WEBHOOK_KEY_PASSPHRASE`에 넣음. 엔진은 두 파일과 두 passphrase 없이는 돌지 못하므로 운영자가 모두 보관: 서명 키는 모든 order에 서명하고, 웹훅 키는 모든 앱의 웹훅 시크릿을 엶.

### 명령

| 명령 | 받는 것 | 하는 일 | 출력 | 실패할 때 |
|---|---|---|---|---|
| `honist migrate` | 플래그 없음. 설정 `DATABASE_URL_OWNER`. | `honist_owner`로 연결해서 DB에 아직 없는 migration을 모두 적용. `honist run`이 확인하는 migration 이력을 `honist_worker`가 읽을 수 있게 함. 엔진 코드가 체인마다 정해 둔 토큰 행(Base Sepolia의 USDC)을 씀. 다시 돌려도 이미 있는 것은 바뀌지 않음. | stdout에는 없음. stderr에 "the schema is applied and the token rows are in place" 이벤트. | 마지막 이벤트가 "the migration stopped"이고, 확인 `settings`, `database`, `schema`, `token` 중 하나와 이유가 나옴. 명령은 실패로 종료. |
| `honist contract add --address A --signer S --deployed-block N` | 배포한 결제 컨트랙트의 주소, 서명 주소, 배포된 블록. 플래그 순서는 자유. 설정 `CHAIN_ID`, `RPC_URL_PRIMARY`, `RPC_URL_SECONDARY`, `DATABASE_URL_WORKER`, 서명 키. | 시작 확인 `providers`와 `chain_id`를 함. 그다음 자기 `honist_worker` 연결에서, 행을 읽거나 쓰기 전에 `honist_worker`에 대해 시작 확인 `database`, `database_roles`, `database_isolation`을 하고 `schema`를 확인. 이 릴리스의 결제 컨트랙트 코드가 `CHAIN_ID`의 체인에서 그 주소와 그 서명 주소로 가질 code hash를 계산. 그 컨트랙트의 코드는 바이너리 안에 있으므로 운영자는 hash를 주지 않고, 다른 컨트랙트의 코드는 절대 통과하지 못함. 두 노드 제공자를 통해 컨트랙트의 서명 주소와 code hash를 읽고, 서명 주소가 `--signer`와 다르거나 code hash가 계산한 값과 다르면 아무것도 쓰지 않음. 두 노드 제공자를 통해 최신 블록 번호를 읽고, `--deployed-block`이 둘 중 낮은 쪽보다 크면 아무것도 쓰지 않음(확인 `contract_deployed_block`). 제공자가 답을 주지 않거나, 오류나 명령이 읽을 수 없는 답을 줘도 명령은 쓰기 전에 멈춤. 그다음 컨트랙트 행을 추가하고, 서명 키를 열어 키 주소가 서명 주소인지 확인. [checkout-contract.md](checkout-contract.md)의 확인을 모두 두 노드 제공자를 통해 함. 모두 통과하면 트랜잭션 하나로 그 행을 사용 시작하고, 그 전에 사용 중이던 행을 retire. 명령은 컨트랙트가 `--deployed-block`의 블록에서 배포됐는지는 확인하지 않으므로, 실제보다 낮은 블록도 받음. 아직 블록을 하나도 저장하지 않은 DB에서는 체인 reader가 체인 행들 중 가장 낮은 배포 블록부터 읽기 시작하고, 폴링마다 최대 100블록을 저장. reader가 체인을 따라잡을 때까지 order 생성은 503 `chain_reader_behind`로 응답. safe 블록이 실제 배포 블록을 지나기 전까지는 폴링마다 그 행에 대해 결제 컨트랙트를 읽을 수 없음 알림이 뜸. | stdout에는 없음. stderr에 "the checkout contract row is in use, and the row in use before it is retired" 이벤트. 그 행이 이미 사용 중이면 이벤트는 "the checkout contract row is already in use". | 마지막 이벤트가 "the checkout contract row is not put into use"이고, 실패한 확인과 이유가 나옴. 실패한 확인 전에 명령이 추가한 행은 사용되지 않은 채로 남음. 원인을 고친 뒤 같은 명령을 다시 돌림. 주소가 이미 저장돼 있는데 서명 주소, 배포된 블록, code hash 중 하나라도 다른 행은 명령이 거부. retire된 행은 다시 사용되지 않음. |
| `honist run` | 플래그 없음. 아래 표의 마지막 열에 `run`이 있는 설정 전부. | 아래 시작 확인을 순서대로 함. 그다음 체인 reader, HTTP API, 메시지 전달을 한 프로세스에서 돌림. API, 결제 페이지, payout 페이지를 `LISTEN_ADDRESS`에서 TLS 없는 plain HTTP/1.1로 처리. `SIGTERM`이나 `SIGINT`를 받으면 체인 reader와 메시지 전달을 멈추고 새 연결을 받지 않음. 처리 중인 요청은 최대 20초까지 돌게 두고, 그 뒤에도 남은 요청은 끊고, 성공으로 종료. | stdout에는 없음. stderr에 체인, listen 주소, 시간 설정 세 개, WalletConnect를 켰는지가 담긴 "settings read" 이벤트, 그다음 주소가 담긴 "listening" 이벤트. | 시작 확인이 실패하면 "the engine refuses to start" 이벤트와 확인 이름, 이유로 끝남. 명령은 실패로 종료하고, listener는 열리지 않은 상태. 돌던 엔진은 메시지 전달이 끝나거나 체인 reader의 task가 실패하면 "the engine stops" 이벤트와 이유를 남기고 실패로 멈춤. 에러로 멈춘 체인 reader는 엔진을 멈추지 않음. 아래 reader 알림 참고. |
| `honist app register --name N --webhook-url U [--page-lifetime S]` | 앱 이름, 웹훅 URL(`https://`, 또는 loopback 호스트로 가는 `http://`), payout 페이지가 개발자를 기다리는 시간. 그 시간은 1초부터 86,400초(24시간)까지 정수 초이고, 플래그를 빼면 15분. 설정 `CHAIN_ID`, `DATABASE_URL_WORKER`, `PUBLIC_ORIGIN`, 웹훅 키. | `honist_worker`에 대해 시작 확인 `database`, `database_roles`, `database_isolation`을 하고, `schema`를 확인. 웹훅 키를 열고, 그 키로 모든 앱과, 쓰이지도 만료되지도 않은 `honist app register`의 모든 payout 페이지의 웹훅 시크릿이 열리는지 확인(확인 `webhook_key`). 그다음 앱의 ID, API 키, 웹훅 시크릿을 만들고, 시크릿을 암호화하고, payout 페이지를 저장. 앱 행은 쓰지 않음. 개발자의 지갑이 그 페이지에서 서명할 때 앱이 생기고, 그 지갑이 앱의 payout 지갑이 됨. | stdout 한 줄에 JSON 객체 하나. 필드는 `app_id`, `page_address`, `api_key`, `webhook_secret`. | 마지막 이벤트가 "no payout page was opened"이고, 실패한 확인(`settings`, DB 확인 하나, `schema`, `webhook_key`, `payout_page`)과 이유가 나옴. 명령은 실패로 종료하고 stdout에는 아무것도 출력하지 않음. 페이지를 저장한 뒤 stdout이 답을 받지 않으면 마지막 이벤트는 "the payout page was stored, and its address was lost": 표 아래 참고. |
| `honist app payout-change --app-id A [--page-lifetime S]` | 앱 ID, 그리고 `honist app register`와 같은 페이지 유지 시간. 설정 `DATABASE_URL_WORKER`, `PUBLIC_ORIGIN`. | 같은 DB 확인과 `schema`를 함. 서명한 지갑이 그 앱의 payout 지갑이 되는 페이지를 저장. 같은 트랜잭션에서 그 앱의 이전 payout-change 페이지 중 쓰이지도 만료되지도 않은 페이지를 닫으므로, 가장 최근 페이지의 주소만 동작. 닫힌 페이지는 만료된 페이지와 같은 답을 받음. 한 앱에 명령 두 개를 동시에 돌려도 열린 페이지는 하나만 남음. | stdout 한 줄에 JSON 객체 하나. 필드는 `app_id`, `page_address`. | `honist app register`와 같음. 없는 앱 ID는 확인 `payout_page`로 거부. |

돌고 있는 엔진은 시작할 때 사용 중이던 결제 컨트랙트 행으로만 order에 서명. 그래서 `honist contract add` 뒤에는 엔진을 다시 시작. 그 전까지 order 생성은 503 `signer_not_for_contract`로 응답.

각 app 명령은 JSON 객체를 한 번만 출력. API 키와 웹훅 시크릿은 그 객체에만 있고 다른 곳에는 없음. DB에는 API 키의 hash와 암호화한 시크릿만 있고, 로그 줄에는 둘 중 어느 것도 나오지 않음. 그래서 stdout은 운영자만 읽을 수 있는 곳에 받아 두고, stderr는 따로 받음. 예: `honist app register --name Shop --webhook-url https://shop.example/hooks > shop.json 2> shop.log`. API 키와 웹훅 시크릿은 그곳에서 꺼내 개발자에게 넘김. 페이지 주소에는 페이지 토큰이 들어 있음. 페이지 주소를 가진 사람은 그 페이지가 쓰이거나 만료될 때까지, 또는 그 앱의 다음 `honist app payout-change`가 그 페이지를 닫을 때까지 앱의 payout 지갑을 정할 수 있음. 그래서 개발자에게만 줌. 페이지를 저장한 뒤 stdout 쓰기가 실패하면, 명령은 확인 `payout_page`와 이벤트 "the payout page was stored, and its address was lost"로 실패. 그러면 페이지 토큰을 가진 사람이 없음. `honist app register`면 이유에 페이지 주소, API 키, 웹훅 시크릿을 잃었다는 것, 페이지는 쓰이지 않은 채로 만료된다는 것, 명령을 다시 돌리라는 것이 나옴. `honist app payout-change`면 이유에 페이지 주소를 잃었다는 것, 그 앱의 이전 payout-change 페이지는 닫혔다는 것, 명령을 다시 돌리라는 것이 나옴. 새 `honist app payout-change`는 잃어버린 페이지도 닫음. 각 app 명령은 무엇이든 저장하기 전에, stdout이 null device면 거절함. 셸이 stdout을 그쪽으로 redirect했든 닫았든(`>&-`) 같음. 닫힌 stdout은 명령이 시작하기 전에 null device가 되므로, 거기에 쓰는 것은 모두 성공하고 객체는 사라짐. 그러면 명령은 확인 `output`과 이벤트 "no payout page was opened"로 실패하고, 이유에 stdout이 null device라는 것과 페이지를 저장하지 않았다는 것이 나옴. 터미널, 파일, pipe는 됨.

`honist`가 받지 않는 명령줄(모르는 명령, 모르거나 빠진 플래그, 형식이 틀린 값)을 주면 명령이 실패로 멈추고, 그때 남기는 이벤트에 이유와 사용법이 나옴. 이유에 나오는 건 플래그 이름이나 인자 위치뿐. 인자 텍스트는 나오지 않음. 인자에는 웹훅 URL의 토큰 같은 시크릿이 들어 있을 수 있기 때문. `--webhook-url=U`처럼 플래그에 `=`로 붙인 값은 `honist`가 거부하고, 이유에 그 플래그와, 값은 다음 인자로 준다는 말이 나옴.

### 설정

각 명령은 자기가 쓰는 설정을 시작할 때 한 번 읽음. 설정되지 않았거나 비어 있는 변수는 없는 것으로 봄. 설정이 없거나 틀리면 명령은 그런 설정 중 첫 번째에서 확인 `settings`로 멈추고, 이유에는 변수 이름만 나오고 값은 나오지 않음. 서명 키나 웹훅 키를 거부할 때는 운영자가 어느 키가 실패했는지 알 수 있도록 이유에 키 파일 경로나 AWS KMS key ID가 나옴: 둘 다 시크릿이 아니고, 어떤 거부에도 키, passphrase, ciphertext는 나오지 않음.

| 변수 | 뜻 | 형식과 범위 | 기본값 | 읽는 명령 |
|---|---|---|---|---|
| `LOG_LEVEL` | 각 명령이 남기는 로그 양. | `error`, `warn`, `info`, `debug`, `trace` 중 하나. | `info` | 모든 명령 |
| `CHAIN_ID` | 엔진이 도는 체인. | 엔진 코드가 토큰을 정해 둔 체인. V1은 84532(Base Sepolia)만 받음. | 필수 | `run`, `contract add`, `app register` |
| `RPC_URL_PRIMARY`, `RPC_URL_SECONDARY` | 엔진이 체인을 읽는 두 노드 제공자. 각 주소에 그 제공자의 API 키가 들어갈 수 있음. | 각각 URL. 둘은 scheme, 호스트, 포트 중 하나 이상이 달라야 함(시작 확인 `providers`). 경로, query, fragment, username만 다른 두 주소는 한 제공자로 봄. 각 제공자는 1,000블록의 로그 요청에 답해야 함(시작 확인 `log_window`). | 필수 | `run`, `contract add` |
| `PAGE_NODE_URL` | 결제 페이지가 체인을 읽는 노드. 이 주소는 모든 방문자의 브라우저로 가므로 키가 들어 있으면 안 됨. | `https://`, 또는 loopback 호스트로 가는 `http://`. 사용자 이름, 비밀번호, query, fragment 없음. 두 노드 제공자 중 어느 쪽 주소와도 같으면 안 되고, 그 노드가 `CHAIN_ID`를 응답해야 함(시작 확인 `page_node`). 그 노드는 `PUBLIC_ORIGIN`에서 오는 cross-origin 요청에도 답해야 함. 결제 페이지는 그 노드에 JSON을 `POST`로 보내므로, 브라우저가 먼저 CORS preflight를 보냄. 노드의 답은 origin `PUBLIC_ORIGIN`과 헤더 `content-type`을 허용해야 함. 시작 확인은 이것을 보지 않음. 노드가 그렇게 답하지 않으면 결제 페이지가 payer에게 "The page could not read the chain."과 "Try again" 버튼을 보여 주고, payer는 결제할 수 없음. | 필수 | `run` |
| `DATABASE_URL_HTTP` | `honist_http`의 DB URL. | `honist_http`로 로그인하는 PostgreSQL 연결 URL. | 필수 | `run` |
| `DATABASE_URL_WORKER` | `honist_worker`의 DB URL. | `honist_worker`로 로그인하는 PostgreSQL 연결 URL. `DATABASE_URL_HTTP`와 같은 DB로 가야 함(시작 확인 `same_database`). 연결마다 자기 DB 세션이 따로 있어야 하므로, 엔진과 DB 사이의 connection pooler가 세션 하나를 여러 연결에 나눠 주면 안 됨. 체인 reader는 자기 세션에서 체인 lock을 쥐고, 쓰기마다 자기 세션이 그 lock을 쥐고 있는지 확인함. | 필수 | `run`, `contract add`, `app register`, `app payout-change` |
| `DATABASE_URL_OWNER` | `honist_owner`의 DB URL. | PostgreSQL 연결 URL. | 필수 | `migrate` |
| `LISTEN_ADDRESS` | `honist run`이 HTTP를 받는 곳. | IP 주소와 포트. 예: `127.0.0.1:8080`. | 필수 | `run` |
| `PUBLIC_ORIGIN` | 브라우저가 엔진의 페이지(결제 페이지와 payout 페이지)에 닿는 scheme, 호스트, 포트. payout 페이지에서 지갑이 서명하는 메시지에 이 값이 들어감. 결제 페이지의 base 주소는 이 origin에 경로 `/checkout`을 붙인 것이고, 따로 정하는 설정은 없음. 결제 페이지의 스크립트가 엔진의 route를 결제 페이지 자신의 origin으로 호출하기 때문. | `https://`, 또는 loopback 호스트로 가는 `http://`. 경로, query, 사용자 이름, 비밀번호, fragment 없음. 예: `https://pay.example.com`. | 필수 | `run`, `app register`, `app payout-change` |
| `ORDER_TTL` | order의 유효 시간. deadline은 저장된 최신 블록의 시간에 이 값을 더한 것. 엔진은 자기가 저장한 최신 블록이 30초가 지나기 전까지 새 order에 서명함. 그래서 `ORDER_TTL`이 30초에 `PAY_CUTOFF_SECONDS`를 더한 값 이하이면 결제할 수 없는 order가 생길 수 있음. | 0보다 큰 정수 초. | 900(15분) | `run` |
| `PAY_CUTOFF_SECONDS` | 결제 페이지가 order의 deadline보다 얼마나 일찍 결제 안내를 멈추는지. | 0을 포함한 정수 초. `ORDER_TTL`보다 짧아야 함. | 0 | `run` |
| `READER_LOCK_ALERT_AFTER` | 체인 reader가 체인 lock을 기다린 지 얼마 뒤에 엔진이 체인 lock 알림을 보내는지, 그리고 그 알림을 얼마마다 다시 보내는지. | 0보다 큰 정수 초. | 60 | `run` |
| `SIGNING_KEY_KMS_KEY_ID`, 또는 `SIGNING_KEY_FILE`과 `SIGNING_KEY_PASSPHRASE`, 또는 `SIGNING_KEY_PLAIN` | 서명 키가 있는 곳: AWS KMS 키, 암호화한 키 파일과 그 passphrase, 또는 평문 private key. | 셋 중 정확히 하나. AWS KMS 키의 key spec은 `ECC_SECG_P256K1`이고, AWS SDK가 기본 소스에서 credentials와 region을 가져옴. 키 파일은 Web3 Secret Storage 파일. 평문 키는 hex private key이고, 테스트 체인 31337(anvil)이나 84532에서만 열림. passphrase는 키 파일과 함께일 때 필수이고, 키 파일 없이 주면 거부. | 필수 | `run`, `contract add` |
| `WEBHOOK_KEY_KMS_KEY_ID`와 `WEBHOOK_KEY_KMS_CIPHERTEXT`, 또는 `WEBHOOK_KEY_FILE`과 `WEBHOOK_KEY_PASSPHRASE`, 또는 `WEBHOOK_KEY_PLAIN` | 앱 웹훅 시크릿을 암호화하는 키가 있는 곳: AWS KMS 키와 그 키가 암호화한 data key, 암호화한 키 파일과 그 passphrase, 또는 평문 키. `honist run`에는 `honist app register`가 시크릿을 암호화할 때 쓴 키가 필요. | 셋 중 정확히 하나. ciphertext는 AWS KMS `GenerateDataKey`가 key spec `AES_256`으로 돌려준 base64 `CiphertextBlob`. KMS key ID와 함께일 때 필수이고, 없이 주면 거부. 키 파일은 키가 32바이트인 Web3 Secret Storage 파일. 평문 키는 hex 64자리(`0x`는 있어도 되고 없어도 됨)이고, 테스트 체인에서만 열림. passphrase는 키 파일과 함께일 때 필수이고, 키 파일 없이 주면 거부. | 필수 | `run`, `app register` |
| `WALLETCONNECT_FILE`, `WALLETCONNECT_PROJECT_ID` | 결제 페이지의 WalletConnect: WalletConnect 파일의 경로와, Reown에서 받은 운영자의 project ID. 둘 다 설정하면 WalletConnect가 켜짐. 둘 다 없으면 꺼짐. | 둘 다 주거나 둘 다 주지 않음. 파일은 `@walletconnect/universal-provider` 2.26.1의 `package/dist/index.umd.js`(시작 확인 `walletconnect`). project ID는 hex 32자리. | 꺼짐 | `run` |

`honist run`은 TLS를 처리하지 않으므로, `PUBLIC_ORIGIN`이 `https://`면 엔진 앞의 proxy가 TLS를 끝내고 요청을 `LISTEN_ADDRESS`로 넘김.

### 시작 확인

`honist run`은 listener를 열기 전에 아래 확인을 이 순서대로 함. 처음 실패한 확인에서 시작이 멈춤. 그러면 엔진은 "the engine refuses to start"를 `check` 필드의 확인 이름, 이유와 함께 남기고 실패로 종료. listener는 열리지 않은 상태. 어떤 설정으로도 확인을 건너뛸 수 없음. 노드 제공자나 결제 페이지 노드가 2초 안에 응답하지 않거나, 에러나 엔진이 읽을 수 없는 답을 주면 그 확인은 거부. 통과로 치는 일은 없음.

| # | 확인 | 증명하는 것 | 거부될 때 운영자가 할 일 |
|---|---|---|---|
| 1 | `settings` | `honist run`이 읽는 설정이 모두 있고 형식이 맞음. | 이유에 나온 변수를 설정. |
| 2 | `walletconnect` | WalletConnect가 켜져 있을 때만. 엔진이 `WALLETCONNECT_FILE`이 가리키는 파일을 한 번 읽고, 그 파일의 SHA-256이 `@walletconnect/universal-provider` 2.26.1의 `dist/index.umd.js`의 SHA-256과 같음. 엔진은 읽은 바이트를 주고, 파일을 다시 읽지 않음. | 이유가 파일을 읽을 수 없다고 하면 경로나 파일 권한을 고침. 이유에 SHA-256이 나오면 "WalletConnect 켜기"대로 파일을 다시 받음. |
| 3 | `providers` | `RPC_URL_PRIMARY`와 `RPC_URL_SECONDARY`의 scheme, 호스트, 포트 중 하나 이상이 다름. 경로, query, fragment, username이 달라도 다른 제공자가 아니고, 한 제공자를 두 번 읽는 것은 두 제공자가 일치하는 것이 아님. 확인은 호스트를 적힌 그대로 비교하므로, 한 호스트를 두 이름으로 적으면 통과. 이유에는 어느 주소도 나오지 않음. | 서로 다른 두 노드 제공자를 설정. |
| 4 | `chain_id` | 두 노드 제공자가 모두 `CHAIN_ID`를 chain id로 응답. | 이유에 나온 제공자를 고치거나 바꿈. 그 제공자는 응답하지 않았거나 다른 체인에 있음. |
| 5 | `page_node` | `PAGE_NODE_URL`이 어느 노드 제공자 주소와도 다르고, 그 노드가 `CHAIN_ID`를 응답. | 엔진의 체인에 있는, 키가 없는 브라우저용 노드를 설정. |
| 6 | `database` | `DATABASE_URL_HTTP`로, 그다음 `DATABASE_URL_WORKER`로 각각 5초 안에 연결이 열림. 이유에는 role과 실패 종류가 나오고 URL은 나오지 않음. | 이유에 나온 role의 URL, DB 서버, 그 role의 비밀번호를 확인. |
| 7 | `durable_commit` | `honist_http`와 `honist_worker`의 모든 연결이 `synchronous_commit`을 켠 채로 commit해서, 서버가 commit이 끝나기 전에 그 commit을 디스크에 씀. 엔진은 연결을 열 때마다 이 설정을 걸고, 요청이나 단계가 그 연결을 쓰기 전에 연결마다 그 값을 다시 읽음. 시작할 때는 6번이 연 pool마다의 첫 연결이 바로 이 확인을 하고, 그 뒤 연결이 이 확인에 실패해도 시작은 이 확인으로 멈춤. 이유에 role이 나오고 URL은 나오지 않음. 아래 "crash 뒤에도 남는 commit" 참고. | 연결의 startup 설정을 버리는 connection pooler를 빼거나, 이유에 나온 role에 `synchronous_commit`을 다시 거는 설정이나 로그인 코드를 뺌. |
| 8 | `database_roles` | 그 role과, 그 role이 member인 모든 role이 아무것도 만들 수 없음: schema도, 임시 테이블도, 어느 schema 안의 테이블이나 함수도. 그중 어느 role도 `CREATEROLE`, `CREATEDB`, `REPLICATION`이 없음. `honist_http`는 row-level security를 우회하는 어떤 role로도 동작할 수 없음. superuser는 이 확인에서 거부. 엔진은 이 확인과 다음 확인을 `honist_http`에 대해 하고, 그다음 둘 다 `honist_worker`에 대해 함. 이 확인은 테이블 권한은 보지 않음. 테이블 권한은 migration이 grant함. 그래서 관리자가 어떤 role에 테이블 권한을 더 주면 그 role이 바꿀 수 있는 범위가 넓어지고, 엔진은 그걸 알아채지 못함. | 관리자 권한으로 이유에 나온 권한을 뺌. |
| 9 | `database_isolation` | 그 role의 트랜잭션이 READ COMMITTED로 시작. | 관리자 권한으로 role, DB, 서버가 정한 기본 isolation level을 없앰. |
| 10 | `same_database` | `DATABASE_URL_HTTP`와 `DATABASE_URL_WORKER`가 한 서버의 같은 DB로 감. 아래 참고. | 두 URL이 같은 DB를 가리키게 함. |
| 11 | `http_time_outs` | `honist_http`의 모든 연결과, payout 페이지를 처리하는 모든 `honist_worker` 연결이 lock 대기 한도 2초, 쿼리 한도 5초로 돎. 이유에 설정과 role이 나옴. 아래 참고. | startup 설정을 버리는 connection pooler를 뺌. `honist_http`만은 관리자가 대신 두 한도를 role에 설정할 수 있음. |
| 12 | `database_roles` | `DATABASE_URL_HTTP`는 superuser가 아니고 row-level security를 우회하지 않는 `honist_http`로 로그인. `DATABASE_URL_WORKER`는 row-level security를 우회하고 superuser가 아닌 `honist_worker`로 로그인. 8번처럼 이 확인도 테이블 권한은 보지 않음. | URL의 사용자 이름을 고치거나, 관리자 권한으로 role 속성을 고침. |
| 13 | `schema` | DB의 migration 이력이 이 릴리스를 빌드할 때 들어간 migration과 정확히 같고, 각각 끝까지 적용됨. 엔진은 스스로 migration하지 않음. | 이 릴리스의 `honist migrate`를 돌림. |
| 14 | `token` | 그 체인의 토큰 행이 엔진 코드가 정해 둔 행 하나와 정확히 같음. | 행이 없으면 `honist migrate`를 돌림. 이유에 DB가 가진 행이 나옴. |
| 15 | `token_decimals` | 두 노드 제공자가 모두 토큰 컨트랙트에서 읽은 소수점 자릿수가 엔진 코드가 정해 둔 값(USDC는 6)과 같음. | 이유에 나온 제공자의 답을 제3의 출처와 비교하고, 그 제공자를 바꿈. |
| 16 | `checkout_contract` | 그 체인에 확인을 통과한 결제 컨트랙트 행이 있고, 그 행에 저장된 code hash가 이 릴리스의 결제 컨트랙트가 그 행의 체인, 주소, 서명 주소로 가질 hash와 같음. 엔진은 그 행을 다른 데 쓰기 전에, 마지막으로 retire된 행이어도, 이 확인부터 함. | `honist contract add`로 행을 추가. |
| 17 | `contract_retired` | 사용 중인 행이 retire됐는지 두 노드 제공자가 모두 응답하고, 두 답이 같음. 두 제공자가 모두 retire됐다고 답하면 시작은 이어짐: 엔진이 그 행을 retire로 표시하고, 결제 컨트랙트 retire 알림을 보내고, 사용 중인 행 없이 시작. | 두 제공자의 답을 제3의 출처와 비교하고, 틀린 제공자를 바꿈. |
| 18 | `contract_signer` | 컨트랙트의 서명 주소가 행의 서명 주소와 같음. | 그 행은 추가될 때 18~20번 확인을 통과했음. 그래서 거부는 제공자가 틀린 답을 주거나, 이 엔진 릴리스가 그 컨트랙트와 맞지 않는다는 뜻. 이유에 나온 제공자의 답을 제3의 출처와 비교하고, 틀렸으면 그 제공자를 바꿈. 제3의 출처도 같은 답이면 이 릴리스의 결제 컨트랙트를 배포하고 `honist contract add`로 그 행을 추가. |
| 19 | `contract_terms_digest` | 컨트랙트가 고정된 probe order로 계산한 digest가 엔진이 계산한 digest와 같음. | 18번과 같음. |
| 20 | `contract_code_hash` | 컨트랙트 코드의 hash가 이 릴리스의 결제 컨트랙트가 그 행에서 가질 hash와 같음. | 18번과 같음. |
| 21 | `signing_key` | 서명 키가 열리고, 그 주소가 사용 중인 행의 서명 주소(사용 중인 행이 없으면 마지막으로 retire된 행의 서명 주소)와 같음. 평문 키는 테스트 체인에서만 열림. AWS KMS 키는 key spec이 `ECC_SECG_P256K1`이어야 함. | 서명 키 설정이 사용 중인 행의 키를 가리키게 함. |
| 22 | `webhook_key` | 웹훅 키가 열리고 32바이트. 평문 키는 테스트 체인에서만 열림. 그 키로 모든 앱과, 쓰이지도 만료되지도 않은 `honist app register`의 모든 payout 페이지의 웹훅 시크릿이 열림. 시크릿이 열리지 않으면 이유에 그 앱, 또는 그 payout 페이지의 앱이 나옴. 이유에는 키, 시크릿, 페이지 토큰이 나오지 않음. | 웹훅 키 설정을 확인. 이유에 앱이나 payout 페이지가 나오면, 그 앱의 `honist app register`가 쓴 웹훅 키를 설정. |
| 23 | `log_window` | 각 노드 제공자가 자기 최신 블록까지 1,000블록의 로그 요청 하나에 답함. 이유에는 제공자 이름만 나오고 주소는 나오지 않음. 아래 "엔진이 노드 제공자에 요구하는 것" 참고. | 이유에 나온 제공자를 바꾸거나, 로그 요청 하나에 1,000블록을 답하는 요금제로 옮김. |
| 24 | `listen` | 엔진이 `SIGTERM`과 `SIGINT`를 받을 수 있고, 메시지 전달을 준비하고, `LISTEN_ADDRESS`에서 listen할 수 있음. | 그 주소와 포트를 비우거나, 다른 `LISTEN_ADDRESS`를 설정. |

17~20번 확인은 모두 두 노드 제공자를 통해 컨트랙트를 읽고, 엔진은 사용 중인 행이 있을 때만 이 확인을 함. 사용 중이던 행이 retire돼서 사용 중인 행이 없으면, 엔진은 대신 경고를 남기고 시작. 그러면 `honist contract add`가 행을 사용 시작하고 엔진이 다시 시작할 때까지 order 생성은 503 `no_checkout_contract`로 응답.

#### 엔진이 노드 제공자에 요구하는 것

체인 reader는 두 노드 제공자에게 같은 블록을 요청하므로, 두 제공자가 받는 부하는 같음.

- 1,000블록의 로그 요청 하나. checkout 컨트랙트에는 order의 payer가 있는데 엔진에는 그 결제가 없으면, reader가 그 order의 결제 로그를 1,000블록 단위 구간으로 다시 요청. 이런 구간을 거부하는 제공자는 엔진이 그 검색을 해야 하는 날에야 실패하므로, `honist run`이 시작할 때 구간 하나를 요청(확인 `log_window`). 2026-12-17에 `https://sepolia.base.org`는 로그 요청 하나에 최대 200블록까지만 답했으므로, 엔진은 그 제공자로는 시작을 거부.
- 요청 batch. reader는 batch 하나에 최대 100블록을 요청. 제공자는 요청이 두 개 이상인 batch에 답해야 함. reader의 가장 작은 블록 읽기가 저장된 가장 새 블록과 새 블록 하나를 요청하기 때문. 제공자는 너무 큰 batch를 거부하거나, batch의 일부 요청에 에러로 답하거나, 2초 안에 답하지 않을 수 있음. 그러면 reader는 그 종류 읽기의 다음 batch를 반으로 줄이고(새 블록 하나나 요청 하나까지), 거부된 읽기가 멈춘 곳부터 이어감. 읽기 종류마다 batch 크기를 따로 가짐: 블록 읽기, deadline에 따른 expiry, finality, 블록 로그의 recheck. 그래서 한 종류를 계속 실패하는 제공자가 있어도 블록 읽기는 제 속도로 감. 한 종류의 batch가 모두 통과한 폴링 뒤에는 그 종류의 batch를 다시 두 배로 늘림(100까지). 작은 요금제에서는 reader가 느려지고, 거부된 읽기마다 `provider_unreachable` 알림을 냄. 2026-12-17에 Tenderly는 batch 하나에 10블록은 답하고 100블록은 거부했고, thirdweb은 25개를 넘는 batch를, 그중 한 노드는 10개를 넘는 batch를 거부. `https://sepolia.base.org`는 초당 25개 요청에 답했고 batch 안의 요청을 하나씩 셈. `https://base-sepolia-rpc.publicnode.com`은 엔진이 보내는 모든 batch에 답함.
- 초당 요청 수. batch 안의 요청도 하나씩 셈(`https://sepolia.base.org`가 세는 방식). reader가 체인을 따라갈 때는 각 제공자에게 초당 약 9개 요청을 보냄. 멈췄다가 따라잡을 때는 제공자가 답하는 만큼 보냄: 로컬 노드에서 초당 300~1,300개. 한도가 더 낮은 제공자는 나머지를 거부하고, reader는 더 천천히 따라잡음(2026-12-17, 0.2초마다 블록을 만드는 로컬 체인에서 세 번 측정).

#### 두 DB URL이 같은 DB로 가는지 확인

API는 `honist_http`로 order를 저장하고, 체인 reader는 `honist_worker`로 order를 읽음. 두 URL이 서로 다른 DB로 가면 order는 체인 reader가 읽지 않는 곳에 쌓이고, 그 결제는 끝내 맞춰지지 않음. 두 URL은 달라도 같은 DB로 갈 수 있으므로(예: 한 서버의 호스트 이름 두 개), 이 확인은 URL을 비교하지 않음. 대신 worker role 연결이 열어 둔 트랜잭션 안에서 랜덤 키로 lock을 잡음. 그다음 HTTP role 연결은 같은 키의 lock을 잡는 데 실패해야 함. DB 서버는 이런 lock을 DB별로 관리하므로, 다른 DB, DB 복사본, replica로 가는 URL은 이 확인에서 실패. lock은 worker role의 트랜잭션과 함께 끝나므로, connection pooler 뒤에서도 이 확인은 lock을 남기지 않음. 이 확인은 시작할 때 role마다 연결 하나로 한 번만 해 봄. 엔진이 나중에 여는 연결이 같은 DB로 가는지는 증명하지 않으므로, 두 URL은 계속 그 DB를 가리켜야 함. 다른 세션이 그 랜덤 키를 쥐고 있으면 확인은 "another session holds the random key of the check; start again"로 거부. 엔진을 다시 시작.

#### 요청을 처리하는 연결의 시간 한도

API와 결제 페이지로 오는 요청은 모두 `honist_http` 연결에서 쿼리를 돌림. payout 페이지로 오는 요청은 다른 일은 하지 않는 따로 된 pool의 `honist_worker` 연결에서 쿼리를 돌림. 체인 reader와 메시지 전달은 다른 `honist_worker` 연결을 쓰고, 그 연결에는 자기 한도가 있음. 엔진은 요청을 처리하는 연결을 열 때마다 한도 두 개를 걸어 둠: 쿼리 하나는 lock을 최대 2초 기다리고, lock 대기를 포함해 최대 5초 돎. 그런 쿼리가 기다릴 수 있는 엔진 자신의 트랜잭션은 각각 행 몇 개만 바꾸고 바로 commit. 그래서 더 오래 기다린다는 것은 다른 세션이 lock을 쥐고 있다는 뜻(예: 운영자가 열어 둔 트랜잭션, schema 변경). 한도에 걸려 쿼리가 끝나면 요청은 연결을 붙잡지 않고 500 `internal_error`로 실패하고, order 요청이면 order를 저장하지 않음. 앱 서버는 같은 요청 ID로 요청을 다시 보냄. 시작 확인은 `honist_http` 연결 하나에서, 그다음 payout 페이지를 처리하는 연결 하나에서 두 한도를 읽고, 하나라도 적용돼 있지 않으면 거부. 엔진과 DB 사이의 connection pooler가 연결의 startup 설정을 버리면 시작이 거부됨(실제 pooler로 측정하지 않음). `honist_http`면 관리자가 두 한도를 role 자체에 엔진과 똑같이 설정하고 엔진을 다시 시작할 수 있음: `ALTER ROLE honist_http SET lock_timeout = '2s'`, `ALTER ROLE honist_http SET statement_timeout = '5s'`. `honist_worker`에는 설정하지 않음: 그러면 체인 reader와 메시지 전달에도 한도가 걸림. 대신 pooler를 뺌.

#### DB 연결 수

`honist run` 하나는 DB 연결을 최대 65개 엶:

- `honist_http` 연결 32개: API와 결제 페이지용.
- `honist_worker` 연결 16개: 메시지 전달과 시작 확인용.
- 위의 시간 한도를 건 `honist_worker` 연결 16개: payout 페이지용.
- chain reader가 자기 몫으로 잡고 있는 `honist_worker` 연결 1개: 체인 lock을 잡음.

`honist app register`나 `honist migrate` 같은 운영자 명령은 돌아가는 동안 연결을 하나씩 엶. Postgres의 `max_connections`는 돌아가는 엔진마다 65개, 같은 때 도는 운영자 명령, Postgres가 superuser 몫으로 남겨 두는 연결(`superuser_reserved_connections`, 기본 3개)이 들어갈 자리를 남겨야 함. Postgres에 빈 연결이 없으면 연결이 필요한 요청은 실패하고, 명령이나 시작은 DB 확인에서 실패함.

#### crash 뒤에도 남는 commit

엔진은 `honist run`, `honist migrate`, 운영자 명령마다 여는 DB 연결 모두에 `synchronous_commit`을 `on`으로 설정. 그러면 DB 서버는 commit이 끝나기 전에 그 commit을 디스크에 씀. 이 설정은 서버, DB, role이 정한 값보다 우선. 그래서 응답, 명령의 출력, 메시지가 변경을 알릴 때는 그 변경이 이미 디스크에 있고, 서버가 crash해도 남음. 서버는 `fsync`가 켜져 있을 때만 commit을 디스크에 쓰므로 `fsync`는 켜 둠. `fsync`가 꺼져 있으면 서버 crash 때 어떤 commit이든 잃을 수 있음. 예를 들어 페이지가 "Done"이라고 보여 준 새 payout wallet. 연결의 startup 설정을 버리는 connection pooler는 이 설정도 버림. 그래서 엔진은 여는 연결마다 이 설정을 다시 읽고, 다른 값을 읽은 연결은 쓰지 않음. 그러면 명령은, 시작할 때의 `honist run`도, 확인 `durable_commit`으로 멈춤. `honist run`이 서비스하는 동안에는 그런 연결마다 role이 나오는 에러 로그를 남기고, 연결을 기다린 worker는 5초 뒤 실패함: API 요청은 internal error를 받고, 메시지 전달은 DB 에러를 로그로 남기고 다음 폴링에서 다시 하고, chain reader는 멈추고 reader restarted 알림을 냄. 그런 pooler는 엔진과 DB 사이에 두지 않음.

#### API 키 없이 오는 요청

브라우저는 API 키 없이 route 네 개를 부름: 결제 페이지의 order route와 receiver route, 그리고 payout 페이지의 message route와 proof route. 모든 클라이언트를 합쳐 이런 요청은 한 번에 최대 16개만 돎. 엔진은 그다음 요청에 DB를 읽거나 노드 제공자를 부르기 전에 바로 503 `engine_busy`와 header `Retry-After: 1`로 응답. 그래서 이런 요청이 아무리 많이 와도 API 키 route는 `honist_http`의 나머지 연결 16개를 지킴. 페이지와 그 파일은 DB를 읽지 않고 제한도 받지 않음. 결제 페이지와 payout 페이지는 모두 이 응답을 다시 시도할 실패로 보여 주고, 결제됨이나 결제 안 됨으로 보여 주지 않음. 엔진에는 모든 클라이언트의 주소가 proxy 주소로 보이므로 클라이언트 하나만 제한할 수 없음. 클라이언트 주소별 제한은 엔진 앞의 reverse proxy에서 걸어야 함.

payout 페이지는 증명을 최대 10번 받음. 엔진은 체인을 읽기 전에 증명마다 페이지 행에 수를 세고, 증명이 통과하든 실패하든 세며, 10번이 지나면 그 페이지는 만료된 페이지와 같은 답을 줌. 노드 제공자가 답을 주지 않아도 시도 하나를 씀. 제공자가 어떤 호출을 할지는 서명이 정하기 때문. DB 에러 같은 엔진 쪽 장애만 시도를 돌려줌. 페이지를 다 쓴 개발자는 운영자에게 새 payout 페이지를 요청함.

#### 컨트랙트의 retire 스위치 켜기

retire 스위치는 결제 컨트랙트 하나의 모든 결제를, 그 배포에 있는 모든 앱에 대해 멈추고, 다시 끌 수 없음. 이 스위치를 켜는 `honist` 명령은 없음. 서명 키가 컨트랙트의 retire 데이터에 서명하고, 체인의 수수료 토큰이 있는 계정이면 어느 것이든 그 서명을 컨트랙트로 보낼 수 있음. retire 데이터를 `retire.json` 파일에 적음. 두 자리에 컨트랙트 주소를, `chainId`에 체인 id를 넣음.

```json
{
  "types": {
    "EIP712Domain": [
      { "name": "name", "type": "string" },
      { "name": "version", "type": "string" },
      { "name": "chainId", "type": "uint256" },
      { "name": "verifyingContract", "type": "address" }
    ],
    "Retire": [{ "name": "checkout", "type": "address" }]
  },
  "primaryType": "Retire",
  "domain": { "name": "HonistCheckout", "version": "1", "chainId": 84532, "verifyingContract": "CONTRACT_ADDRESS" },
  "message": { "checkout": "CONTRACT_ADDRESS" }
}
```

```sh
SIGNATURE=$(cast wallet sign --keystore KEY_FOLDER/signing-key.json --data --from-file retire.json)
cast send --rpc-url "$RPC_URL_PRIMARY" --keystore KEY_FOLDER/deployer.json CONTRACT_ADDRESS 'retire(bytes)' "$SIGNATURE"
cast call --rpc-url "$RPC_URL_PRIMARY" CONTRACT_ADDRESS 'retired()(bool)'
```

앞의 두 명령은 두 키 파일의 passphrase를 물어봄. 스위치가 켜지면 마지막 명령이 `true`를 출력. 서명 키가 AWS KMS에 있으면 `--keystore KEY_FOLDER/signing-key.json` 자리에 `--aws`를 쓰고, 키 id는 변수 `AWS_KMS_KEY_ID`에 넣음. 이 명령은 로컬 anvil 체인에서 키 파일로 해 봤고, AWS KMS로는 아직 해 보지 않음.

## 운영자가 마주치는 상황과 할 일

| 상황 | 운영자가 보는 것 | 운영자가 할 일 |
|---|---|---|
| Circle이 USDC를 pause | 결제 방식과 상관없이 모든 결제가 revert되고, order는 결제 없이 만료. USDC 컨트랙트가 pause 상태라고 응답. | 개발자들에게 알림. pause 중에는 엔진이 할 수 있는 일이 없고 결제 컨트랙트에는 잘못이 없으므로 그대로 둠. Circle이 pause를 풀면 앱이 새 order를 만듦. |
| Circle이 결제 컨트랙트를 blacklist에 올림 | 그 컨트랙트를 거치는 모든 결제가 revert. USDC 컨트랙트가 결제 컨트랙트 주소를 blacklist에 있다고 응답. | 새 결제 컨트랙트를 배포하고, `honist contract add`로 행을 추가하고, 엔진을 다시 시작. 엔진이 쓰기 전에 그 행을 확인하고, 엔진이 다시 시작한 뒤부터 새 order는 새 컨트랙트로 감. blacklist에 오른 컨트랙트의 열린 order는 deadline에 만료. |
| Circle이 payout 지갑을 blacklist에 올림 | 그 앱의 모든 결제가 revert. USDC 컨트랙트가 payout 지갑을 blacklist에 있다고 응답. | 개발자에게 알림. `honist app payout-change`로 payout 페이지를 열고 그 주소를 개발자에게 줌. 개발자는 그 페이지에서 새 payout 지갑을 증명. 그러면 결제 페이지가 옛 지갑으로 가는 열린 order를 거부하고, 그 order는 만료. |
| 앱의 payout 지갑을 도난당함 | 개발자가 알려 옴. 엔진에는 드러나지 않음. | `honist app payout-change`로 payout 페이지를 열고 그 주소를 개발자에게 줌. 개발자는 그 페이지에서 새 payout 지갑을 증명. 그 전까지 새 order는 계속 옛 지갑으로 만들어짐. 그 뒤로 새 order는 새 지갑으로 만들어지고, 결제 페이지는 옛 지갑으로 가는 열린 order를 거부하며, 그 order는 deadline에 만료. 결제 컨트랙트는 지갑이 바뀐 것을 알 수 없음. 그래서 지갑이 바뀐 뒤 최대 `ORDER_TTL`(배포가 따로 정하지 않으면 15분) 동안은 두 가지 결제가 옛 지갑으로 갈 수 있음. 지갑이 바뀔 때 열려 있었거나 그 뒤 10초 안에 열린 지갑 확인 창에서 유저가 확인한 결제와, 결제 페이지를 거치지 않고 컨트랙트로 바로 보낸 결제. 그 시간도 너무 길면 컨트랙트의 retire 스위치를 켬(위의 "컨트랙트의 retire 스위치 켜기"). 그러면 새 결제 컨트랙트를 배포하고, `honist contract add`로 행을 추가하고, 엔진을 다시 시작할 때까지 그 배포에 있는 모든 앱의 결제가 멈춤. 이미 옛 지갑에 들어간 USDC는 그대로 남음. 엔진은 돈을 보관하지 않기 때문. |
| Circle이 유저 지갑을 blacklist에 올림 | 그 지갑에서 나가는 결제가 revert. | 엔진에서 할 일 없음. payer는 다른 지갑으로 결제하면 됨. |
| 두 노드 제공자의 답이 다르거나 한쪽에 연결이 안 됨 | 알림. `unsafe`, `finalized`, `expired` 메시지가 보류됨. | 알림이 가리키는 높이의 블록을 두 제공자와 제3의 출처에서 비교. 틀렸거나 죽은 제공자를 배포 설정에서 바꾸고 엔진을 재시작. 그러면 보류된 메시지가 나감. |
| 서명 키가 샜거나 결제 컨트랙트에서 버그가 나옴 | 키 유출: order ID 사용됨 알림, 아는 order ID가 다른 결제 컨트랙트에 나타남 알림, 모르는 order ID 알림, 또는 키 서비스의 감사 로그에 모르는 서명 요청. 버그: 늦은 결제, 중복 결제, 토큰 전송 없음 알림. | 서명 키로 그 컨트랙트의 retire 스위치를 바로 켬(위의 "컨트랙트의 retire 스위치 켜기"). 두 노드 제공자가 모두 safe 블록에서 스위치가 켜진 것을 보여 주면 엔진이 행을 retire로 표시하고, 체인에서 retire됨 알림을 보냄. 키 유출이면 키 서비스에서 새 키를 만들고, 서명 키 설정이 그 키를 가리키게 함. 새 키나 수정된 코드로 새 컨트랙트를 배포하고, `honist contract add`로 행을 추가하고, 엔진을 다시 시작. 스위치가 켜지면 옛 컨트랙트는 모든 결제를 거부하므로, 교체 전에 만든 order는 결제되지 않음. 스위치를 켜지 않으면 옛 컨트랙트의 order는 deadline까지 옛 컨트랙트에서 결제될 수 있음. 그 order는 deadline에 만료됨. deadline은 order를 만든 때부터 최대 `ORDER_TTL`(배포가 따로 정하지 않으면 15분) 뒤. 앱은 새 order를 만듦. 이미 맞춰진 결제는 그대로 인정. |
| 알림: deadline 뒤의 늦은 결제 | waiting이나 expired이던 order가 맞는 결제 때문에 `unsafe`로 바뀜. 그 결제의 블록 시간은 deadline을 지났음. 앱은 `unsafe`를 받음. | 결제는 진짜이므로 앱은 평소대로 지급. 컨트랙트가 거부했어야 하는 결제이므로 컨트랙트 버그 행을 따름. |
| 알림: order ID가 다른 조건으로 쓰임 | 그 order의 결제 컨트랙트에서 safe 블록 안의 결제가 아는 order ID를 다른 조건으로 담고 있음. 앱은 이유가 order ID 사용됨인 `expired`를 받음. | 엔진이 저장한 적 없는 조건에 누군가 서명한 것. 서명 키가 샌 것으로 보고 키 유출 행을 따름. |
| 알림: 아는 order ID가 다른 결제 컨트랙트에 나타남 | 한 결제 컨트랙트의 결제 기록이 다른 컨트랙트로 서명된 order의 ID를 담고 있음. 바뀐 것은 없고 order는 여전히 결제 가능. | 엔진이 저장한 적 없는 조건에 누군가 서명한 것. 서명 키가 샌 것으로 보고 키 유출 행을 따름. |
| 알림: 중복 결제 | `unsafe`나 finalized인 order에 두 번째 맞는 결제가 나타남. 앱은 두 결제를 모두 담은 `duplicate_payment`를 받음. | 개발자가 두 결제 중 하나를 직접 환불. 컨트랙트가 order 하나를 두 번 받은 것이므로 컨트랙트 버그 행을 따름. |
| 알림: 모르는 order ID의 결제 | DB에 없는 order ID를 담은 결제 기록. 엔진이 폴링 때마다 다시 맞춰 봄. | DB를 오래된 백업으로 복구했는지 확인. 그랬다면 빠진 order 행을 되살리고, 다음 폴링이 맞춰 줌. 아니라면 엔진이 저장한 적 없는 조건에 누군가 서명한 것이므로 키 유출 행을 따름. |
| 알림: 불가능한 상태 이벤트 | order 상태 grid가 불가로 표시한 체인 사실이 들어옴. 상태는 바뀌지 않았고 이벤트는 order 이력에 있음. | order 이력과 그 결제 기록을 읽고, 그 내용으로 엔진 버그를 보고. |
| 알림: finalized 블록이 바뀜 | finalized된 결제의 블록이 바뀌었거나, finalized 블록 이하에 있는 `unsafe` order 결제의 높이에서 두 제공자가 모두 저장된 것과 다른 블록을 돌려주거나, reorg 때 거슬러 올라가다가 finalized 블록 위에서 갈라진 지점을 못 찾음. 엔진이 그 체인 읽기를 멈추고, 엔진 자체를 다시 시작하기 전까지 체인 reader를 다시 시작하지 않음. API와 메시지 전달은 이어감. 저장된 최신 블록이 30초 지나면 order 생성은 503 `chain_reader_behind`로 응답. finalized된 결제의 블록이 바뀐 경우에는 알림에 order와 결제 기록이 나오고, 그 order의 이력에 `illegal` 이벤트가 남음. `unsafe` order의 결제인 경우에는 알림에 블록, order, 결제 기록이 나오고, order는 `unsafe`로 남음. | 그 높이의 블록을 두 제공자와 제3의 출처에서 비교. 제공자가 틀렸으면 바꾸고 엔진을 다시 시작. Base가 실제로 finalized 블록을 바꿨으면 엔진을 다시 시작하지 않아서 체인 reader가 멈춘 채로 있게 하고, Base의 공식 공지를 따름. |
| 알림: reader가 멈춤 | 제공자의 최신 블록이 엔진이 저장한 블록보다 100블록 이상 앞서 있는데 폴링이 블록을 하나도 저장하지 못했거나, 두 제공자의 최신 블록이 모두 엔진이 저장한 최신 블록보다 낮음. 그런 폴링마다 알림이 반복됨. `unsafe`, `finalized`, `expired` 메시지가 보류됨. | 같은 시각에 제공자 알림이나 lock timeout 알림이 있으면 그 알림부터 처리. 없으면 한 제공자가 어떤 블록의 로그 요청에 계속 실패하는 것. 엔진이 저장한 tip 바로 위 블록을 두 제공자와 제3의 출처에서 비교하고, 틀린 제공자를 바꾸고 재시작. 두 제공자의 최신 블록이 모두 엔진이 저장한 블록보다 낮으면 Base 상태 페이지를 확인. 체인이 되돌아간 것이면 새 블록이 처음 나올 때 엔진이 알아서 복구. |
| 알림: 단계가 뒤처짐 | 엔진이 저장한 최신 블록이 두 제공자의 safe 블록 번호 중 낮은 쪽보다 9,000블록(Base 블록으로 30분) 넘게 앞서 있거나, 두 제공자의 finalized 블록 번호 중 낮은 쪽보다 18,000블록(Base 블록으로 60분) 넘게 앞서 있음. 알림에 단계와 두 제공자의 번호가 나오고, 그런 폴링마다 알림이 반복됨. safe 단계면 `expired` 메시지가, finalized 단계면 `finalized` 메시지가 보류됨. | 각 제공자의 safe와 finalized 블록 번호를 제3의 출처와 비교. 번호가 더 오르지 않는 제공자를 배포 설정에서 바꾸고 엔진을 재시작. 그러면 보류된 메시지가 나감. 두 제공자가 같은 번호에서 멈췄으면 Base 상태 페이지를 확인. |
| 알림: safe가 finalized보다 낮음 | 두 제공자의 safe 블록 번호 중 낮은 쪽이 두 제공자의 finalized 블록 번호 중 낮은 쪽보다 낮음. 노드 하나의 safe 블록은 그 노드의 finalized 블록보다 낮을 수 없으므로, 한 제공자가 자기 finalized 블록보다 낮은 safe 블록을 돌려준 것. 알림에 낮은 쪽 번호 두 개가 나오고, 그런 폴링마다 알림이 반복됨. 엔진은 다른 폴링과 똑같이 이어감. | 각 제공자의 safe와 finalized 블록 번호를 읽어 제3의 출처와 비교. safe 블록이 finalized 블록보다 낮은 제공자를 배포 설정에서 바꾸고 엔진을 재시작. |
| 알림: 제공자가 블록에 null로 응답 | 노드 제공자 하나가 자기 최신 블록(같은 폴링에서 최신 블록으로 준 번호)보다 낮은 블록의 header에 null로 응답. 이런 일이 폴링 10번 연속, 약 10초 이어짐. 알림에 그 제공자가 나옴. 엔진은 이런 구간마다 알림을 한 번 보내고, 그 제공자가 요청받은 header에 모두 응답하는 폴링이 오면 구간이 끝남. 그동안 그런 블록이 필요한 작업은 모두 기다림. reader가 그 높이부터 블록을 저장하지 않아 `unsafe` 메시지가 보류되거나, 만료, finality, 정리를 미뤄 `expired`나 `finalized` 메시지가 보류됨. 엔진이 저장한 최신 블록이 100블록 뒤처질 때까지 다른 알림은 울리지 않음. | 그 제공자의 최신 블록 번호와 블록 응답이 서로 맞지 않는 노드에서 오는 것. 예를 들어 한 load balancer 뒤의 노드 중 하나에 최신 블록이 없는 경우. 그 제공자의 최신 블록과, 그 제공자가 빠뜨린 높이의 블록을 제3의 출처와 비교. 알림이 다시 오면 그 제공자를 배포 설정에서 바꾸고 엔진을 재시작. |
| 알림: lock timeout | 체인 reader의 쿼리가 다른 DB 세션이 쥔 lock을 1초 기다림. 알림에는 기다린 작업이 나옴: 컨트랙트 행 읽기, 저장된 블록 읽기, 블록 쓰기나 저장된 블록에서 다시 찾은 결제 쓰기, 결제 기록을 order에 반영하는 확인, safe나 finalized 단계의 작업(retire 읽기, 다른 조건으로 쓰인 order ID, 만료, finality, 정리) 중 하나. DB 서버가 deadlock을 풀려고 트랜잭션을 끝낸 경우에도 같은 알림. 그 폴링은 거기서 끝나고 다음 폴링이 다시 시도. | `pg_stat_activity`와 `pg_locks`에서 lock을 쥔 세션을 찾아 끝냄. 보통 schema 변경이거나 열어 둔 채 잊은 수동 트랜잭션. reader는 알아서 이어감. |
| 알림: DB 작업 시간 초과 | 체인 reader의 DB 작업 하나(읽기 한 번 또는 트랜잭션 하나)가 10초 안에 끝나지 않음. 알림에 그 작업이 lock timeout 알림과 같은 이름으로 나옴. reader는 연결을 닫아서 그 체인의 lock을 풀고 멈춤. 5초 뒤 엔진이 새 연결로 reader를 다시 시작하고 체인 reader 재시작 알림을 보냄. | DB가 느렸거나 응답하지 않은 이유를 찾음: `pg_stat_activity`의 오래 도는 쿼리, 꽉 찬 디스크, 끊긴 연결. reader가 멈춘 동안 order 상태는 그대로. 엔진은 재시작할 필요 없음. 새 시작이 성공하면 reader는 마지막으로 저장한 블록부터 이어감. reader가 다시 시작할 때마다 이 알림이 다시 오면 DB가 아직 제시간에 응답하지 못하는 것. |
| 알림: 체인 reader 재시작 | 체인 reader가 DB 에러, 끊기거나 닫힌 DB 연결, 시간 안에 끝나지 않은 DB 작업, 체인 lock을 쥐지 않은 DB 세션에서의 쓰기 때문에 멈춤. 또는 노드 제공자가 실패했거나 다른 체인을 응답했거나, DB가 실패했거나, 체인 lock 잡기가 시간 안에 끝나지 않아서 reader가 시작하지 못함. 알림에 그 에러가 나옴. 엔진은 5초 뒤 새 연결로 reader를 다시 시작하고, 그때마다 이 알림을 보냄. API와 메시지 전달은 이어감. reader가 멈춘 동안 `unsafe`, `finalized`, `expired` 메시지가 보류되고, 저장된 최신 블록이 30초 지나면 order 생성은 503 `chain_reader_behind`로 응답. | 알림이 한 번 오고 그다음 시작이 성공하면 할 일 없음. 알림이 반복되면 알림에 나온 에러에 따라 처리. 노드 제공자 에러면 위의 제공자 행을 따름. DB 에러면 DB 서버와 `honist_worker` 연결을 확인. 에러에 세션이 체인 lock을 쥐고 있지 않다고 나오면, `DATABASE_URL_WORKER`가 세션 하나를 여러 연결에 나눠 주는 connection pooler를 거치지 않게 바꿈. reader는 그런 세션에서는 아무것도 쓰지 않고, 마지막으로 저장한 블록부터 이어감. |
| 알림: 체인 lock을 잡을 수 없음 | 다른 DB 세션이 그 체인의 lock을 쥐고 있어서 이 엔진 프로세스는 블록을 읽지 않음. 엔진은 1초마다 lock을 다시 잡아 봄. `READER_LOCK_ALERT_AFTER`가 정한 시간(기본 1분)만큼 기다리면 이 알림을 보내고, 그만큼 더 기다릴 때마다 다시 보냄. 이 프로세스의 API와 메시지 전달은 이어감. 배포 중에는 옛 프로세스가 끝나고 1초 안에 새 프로세스가 lock을 잡음. | 다른 엔진 프로세스(예: 배포가 멈추지 못한 옛 프로세스)가 아직 돌고 있으면 그 프로세스를 멈춤. 다른 엔진 프로세스가 없으면 `pg_locks`와 `pg_stat_activity`로 lock을 쥔 세션을 찾아 끝냄. 그러면 이 프로세스가 1초 안에 lock을 잡음. |
| order 생성이 503 `chain_reader_behind`로 응답 | 앱 서버가 한 체인의 새 order 요청에 이 응답을 받음. 엔진이 그 체인에 저장한 최신 블록이 DB 서버 시계로 30초보다 오래됐기 때문. 이미 저장된 order의 조회와, order가 이미 저장된 요청의 재전송은 그 order를 그대로 받음. | 같은 시각에 뜬 체인 reader 알림(reader가 멈춤, DB 작업 시간 초과, 체인 reader 재시작, 체인 lock을 잡을 수 없음, finalized 블록이 바뀜, 두 노드 제공자의 답이 다름 등)을 찾아 그 알림의 행을 따름. `SELECT clock_timestamp()`로 DB 서버 시계를 실제 시각과 비교. 그 시계가 30초 넘게 앞서 있으면 order 생성이 새 order를 모두 거부. 그 시계가 몇 초 늦으면 reader가 멈춘 뒤에도 order 생성이 그만큼 더 오래 새 order에 서명. 알림이 없고 시계도 맞으면 Base 상태 페이지를 확인. 체인이 30초 넘게 블록을 만들지 않아도 order 생성이 새 order를 거부하기 때문. |
| 알림: 읽을 수 없는 결제 컨트랙트 로그 | 엔진의 결제 컨트랙트가 남긴 로그가 retire 이벤트도 아니고 reader가 저장할 수 있는 결제 이벤트도 아님. 알림에 블록, 로그 index, 컨트랙트, 이유가 나옴. reader는 그 로그의 결제 기록 없이 블록을 저장. | 이 repo의 결제 컨트랙트는 그 두 이벤트만 남김. 결제 컨트랙트 행의 주소와 code hash가 배포한 컨트랙트의 것인지 확인하고, block explorer에서 그 트랜잭션을 확인. 블록 번호와 로그 index를 붙여서 엔진 maintainer에게 알림. |
| 알림: 결제 이벤트에 토큰 전송이 없음 | 결제 컨트랙트의 결제 기록이 있는데 같은 트랜잭션에 맞는 USDC 전송이 없음. order는 결제된 것으로 치지 않고, 그 기록이 남아 있는 동안 deadline 이유로 만료되지도 않음. 앱은 `payment_held`를 받음. | block explorer에서 트랜잭션을 확인. 셋 중 하나: 컨트랙트가 돈을 옮기지 않고 결제를 기록했거나, USDC가 수수료를 떼기 시작했거나, 체인의 트랜잭션에는 전송이 있는데 두 노드 제공자가 모두 그 블록의 답에서 전송을 빠뜨린 것. 세 번째 경우에는 block explorer에 전송이 보임. 어느 경우든 엔진은 결제를 보류한 채로 두므로 할 일은 같음. payout 지갑에 실제로 들어온 금액을 개발자에게 알려서 개발자가 유저와 직접 정리하게 함. block explorer에 전송이 보이지 않으면 컨트랙트 버그 행을 따름. |
| 알림: 결제 컨트랙트가 체인에서 retire됨 | 두 노드 제공자가 모두 safe 블록에서 결제 컨트랙트의 retire 스위치가 켜진 것을 보여 줬거나, 엔진이 시작할 때 스위치가 켜져 있는 것을 봐서, 엔진이 그 행을 retire로 표시. 사용 중이던 행이면, 새 컨트랙트 행이 사용을 시작할 때까지 엔진은 그 체인의 새 order를 거부. | 운영자가 직접 스위치를 켰다면 새 컨트랙트를 배포하고, `honist contract add`로 행을 추가하고, 엔진을 다시 시작. 팀에서 아무도 켜지 않았다면 다른 사람이 서명 키를 갖고 있는 것. 키 유출 행을 따름. |
| 알림: 결제 컨트랙트를 읽을 수 없음 | 엔진이 safe 블록에서 결제 컨트랙트의 retire 스위치를 읽었는데 한 제공자의 답이 켜짐도 꺼짐도 아님. 행의 주소에 그 블록 기준으로 코드가 없으면 답이 비어 있음. 알림에 제공자, 컨트랙트 행, 블록, 답이 나오고, 그런 답을 받는 폴링마다 알림이 반복됨. 그 행은 그대로이고, 다른 행은 이어서 처리. 답을 읽을 수 없는 동안 엔진은 그 컨트랙트의 스위치가 켜진 것을 알 수 없음. | 행의 주소가 실제로 배포한 컨트랙트의 것인지 확인. `honist contract add`는 체인의 최신 블록보다 큰 배포 블록은 거부하지만, 실제 배포 블록보다 낮은 블록은 받음. 그런 블록이면 safe 블록이 실제 배포 블록을 지날 때까지 이 알림이 반복되고, 그 뒤에는 알림이 멈춤. 주소가 맞고 safe 블록이 실제 배포 블록을 지났으면 그 제공자의 답을 제3의 출처와 비교하고, 답이 틀렸으면 제공자를 바꿈. |
| 알림: payer는 저장돼 있는데 결제 이벤트가 없음 | order의 deadline 시점에 결제 컨트랙트에는 그 order ID의 payer가 있는데 엔진에는 그 결제 기록이 없어서, 엔진이 그 order ID의 컨트랙트 이벤트를 한 번 더 가져옴. 알림에는 두 번째로 가져올 때 결제를 찾아서 저장했는지가 나옴. 결제를 못 찾는 동안 order는 waiting으로 남고, 엔진이 그 order를 확인하는 폴링마다 알림이 반복됨. | 두 번째로 가져올 때 결제를 찾았으면 엔진이 그 결제를 다른 결제와 똑같이 반영함. 못 찾았으면 다른 출처에서 그 order ID를 찾아봄. 거기에 결제 이벤트가 있으면 두 제공자가 모두 빠뜨린 것이므로 제공자를 바꾸고 재시작. 없으면 order ID와 함께 엔진 또는 컨트랙트 버그로 보고. |
| 알림: 저장된 payer를 읽을 수 없음 | 엔진이 safe 블록에서 order 하나의 저장된 payer를 읽었는데 한 제공자의 답이 주소가 아님. 알림에 order, 컨트랙트 행, 블록, 제공자, 답이 나옴. 그 order는 그 폴링에서 만료되지 않고 waiting으로 남으며, 엔진이 이후 폴링에서 다시 읽음. 다른 order는 이어서 처리. | 그 제공자의 답을 제3의 출처와 비교하고, 틀렸으면 제공자를 바꿈. 답이 비어 있으면 order의 결제 컨트랙트 행 주소에 그 블록 기준으로 코드가 없다는 뜻이므로 그 행을 확인. |
| 알림: 웹훅 전달이 계속 실패 | 메시지의 5번째 또는 그 뒤 시도가 실패. 앱 서버가 즉시, 5초 뒤, 5분 뒤, 30분 뒤 시도를 모두 받지 않은 것. 그 메시지가 다시 실패할 때마다 알림이 반복되고, 알림에는 앱, 이벤트 ID, HTTP 상태 또는 에러 종류가 들어감. 엔진은 일정대로 계속 재시도. | 앱 서버가 메시지를 거부하거나 응답하지 않는다고 개발자에게 알림. 메시지는 사라지지 않음. 앱 서버가 다시 받기 시작하면 대기 중인 메시지가 처음 쓴 본문 그대로 나감. |
| 알림: 웹훅 시크릿을 열 수 없음 | 엔진이 앱의 웹훅 시크릿을 복호화하지 못해서 그 시도에서는 아무것도 보내지 않음. 그 시도는 실패로 세고, 메시지는 일정대로 재시도. | 엔진이 웹훅 시크릿을 암호화할 때 쓴 키로 열고 있는지 확인. 그 키는 배포에 설정한 AWS KMS 키 또는 키 파일. `honist run`에는 그 앱의 `honist app register`가 쓴 웹훅 키가 필요. 앱이나, 쓰이지도 만료되지도 않은 `honist app register`의 payout 페이지의 시크릿을 못 여는 웹훅 키로는 `honist run`이 시작하지 않고, `honist app register`도 페이지를 저장하지 않음(확인 `webhook_key`). 그래서 이 알림은 엔진이 시작한 뒤 저장된 시크릿을 가리킴. 예를 들어 앱이 하나도 없고 `honist app register`의 다른 payout 페이지가 모두 쓰였거나 만료됐을 때 `honist app register`가 다른 키로 암호화한 payout 페이지에서 생긴 앱. 메시지는 저장돼 있고, 시크릿이 열리면 나감. |
| 알림: 전달 중 DB 에러 | 전달 poll이 메시지를 claim하거나 시도 결과를 기록하다가 DB 에러가 남. 알림은 poll당 한 번이고, 다음 poll부터 전달이 이어짐. claim이나 기록이 실패한 메시지는 60초 뒤 다시 보낼 차례가 되므로 앱이 같은 메시지를 두 번 받을 수 있음. | DB 상태를 확인하고, worker role이 DB에 연결되는지 확인. 앱은 이벤트 ID(`webhook-id` 헤더)로 다시 온 메시지를 구분. |

## WalletConnect 켜기

WalletConnect를 쓰면 유저가 휴대폰의 지갑 앱을 결제 페이지에 연결할 수 있음. WalletConnect의 라이선스가 오픈소스가 아니므로, 엔진 저장소에는 WalletConnect 코드가 한 바이트도 없음. 그래서 운영자가 WalletConnect 파일과 project ID를 직접 받음. WalletConnect 서버와 휴대폰 지갑이 보는 것은 [requirements.ko.md](requirements.ko.md)의 6번 항목에 있음.

1. npm registry에서 패키지의 tarball을 받고, registry의 `dist.integrity`와 맞는지 확인:
   ```
   curl -fsSLO https://registry.npmjs.org/@walletconnect/universal-provider/-/universal-provider-2.26.1.tgz
   echo "sha512-$(openssl dgst -sha512 -binary universal-provider-2.26.1.tgz | base64 | tr -d '\n')"
   ```
   두 번째 명령은 `sha512-vw1si8rCGkmNb+kJXpAIMPTf06Hdv4J4UgwuFzfaaRKXz89tvutWPQBxpbqXhAzsPBTL0HrHZS2RAnvU7T6U3A==`를 출력해야 함.
2. 파일과 라이선스를 풀고, 파일의 SHA-256을 확인:
   ```
   tar xzf universal-provider-2.26.1.tgz package/dist/index.umd.js package/LICENSE.md
   shasum -a 256 package/dist/index.umd.js
   ```
   두 번째 명령은 `d9bd07b591a00652e40f2d4008fe96fb6ec3728457464d42087b0cead4456a84  package/dist/index.umd.js`를 출력해야 함. 파일은 468,545바이트. 엔진은 다른 파일은 모두 거부함.
3. `package/LICENSE.md`를 읽고 배포에 대해 동의함. 패키지의 라이선스는 "SEE LICENSE IN LICENSE.md"이고, 그 파일은 Reown, Inc.의 WalletConnect Community License Agreement. 오픈소스 라이선스가 아님. 월간 활성 유저 500명이나 월간 원격 처리 호출 2,500,000건을 넘으면 유료 상업 라이선스를 요구함.
4. Reown의 대시보드인 Reown Cloud(`https://cloud.reown.com`)에서 프로젝트를 만들고, 그 project ID(hex 32자)를 복사. Reown의 무료 플랜은 월 500명의 유저까지 다룸. 이 한도는 Reown이 정하고, Reown이 바꿀 수 있음. 결제 페이지가 project ID를 WalletConnect relay로 보내므로, project ID는 비밀이 아님.
5. 파일을 엔진 저장소 밖, 엔진을 돌리는 사용자가 읽을 수 있는 곳에 둠. `WALLETCONNECT_FILE`에 파일 경로를, `WALLETCONNECT_PROJECT_ID`에 project ID를 설정. 둘 다 설정하거나 둘 다 설정하지 않음.
6. 엔진을 다시 시작. `honist run`은 시작할 때 파일을 한 번 읽으므로, 파일이나 두 설정 중 하나를 바꾸면 다음 시작부터 적용됨. 그러면 "settings read" 이벤트에 `walletconnect`가 true로 나옴.

`honist run`은 아래 경우에 시작을 거부함:

| 경우 | 확인 | 이유 |
|---|---|---|
| 두 설정 중 하나만 설정됨. | `settings` | "set both WALLETCONNECT_FILE and WALLETCONNECT_PROJECT_ID, or neither" |
| project ID가 hex 32자리가 아님. | `settings` | "setting WALLETCONNECT_PROJECT_ID is not 32 hex digits" |
| 파일을 읽을 수 없음. | `walletconnect` | "the file WALLETCONNECT_FILE names cannot be read: "와 에러 종류. 예: "entity not found", "permission denied" |
| 파일의 SHA-256이 다름. | `walletconnect` | "the file WALLETCONNECT_FILE names is not dist/index.umd.js of @walletconnect/universal-provider 2.26.1: its SHA-256 is not d9bd07b591a00652e40f2d4008fe96fb6ec3728457464d42087b0cead4456a84" |

WalletConnect가 켜져 있으면 결제 페이지와 그 파일들의 CSP는 `connect-src`에 `wss://relay.walletconnect.org`를 더하고, `frame-src https://verify.walletconnect.org`를 더함. payout 페이지의 CSP는 그대로.

WalletConnect를 끄려면 두 설정을 모두 지우고 엔진을 다시 시작. 그러면 페이지는 WalletConnect 버튼을 보여 주지 않고, 파일 주소 `files/vendor/walletconnect.js`는 404로 응답하고, 페이지의 CSP는 WalletConnect 전과 같음.

## Base Account의 pinned 파일 바꾸기

결제 페이지는 엔진 바이너리에 든 pinned 파일 하나로 Base Account를 불러옴. 엔진은 그 파일 바이트의 SHA-256이 엔진 코드에 적힌 값과 같을 때만 파일을 줌. 값이 다르면 엔진은 "the embedded Base Account file is not the pinned one; it is not served" 로그를 남기고, 결제 페이지는 "Base Account could not be loaded."를 보여 줌. `@base-org/account` 패키지의 새 버전으로 바꾸는 순서:

1. npm registry에서 그 버전의 tarball을 받고, tarball이 registry 기록의 `dist.integrity`와 맞는지 확인. tarball 안의 `package/dist/base-account.min.js`를 고치지 않고 패키지 자체의 `LICENSE`와 함께 가져옴.
2. 새 파일의 SHA-256을 엔진 코드의 그 파일용 상수에 씀.
3. 결제 페이지 CSP의 style hash 두 개를 다시 확인. 이 hash는 파일이 페이지에 쓰는 style 두 개를 허용함. 브라우저가 창을 막았을 때 보여 주는 dialog의 style과 그 dialog 글꼴의 style. 파일에서 각 hash를 계산하는 방법과, hash가 틀리면 실패하는 테스트는 메모 파일에 있음.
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
- 바이너리가 더한 행의 알림 이름: `reader_restarted`(체인 reader 재시작), `reader_lock_unavailable`(체인 lock을 잡을 수 없음), 그리고 `honist run`이 시작할 때 사용 중인 행을 retire하면서 보내는 `checkout_contract_retired`. 이 알림과 체인 reader의 `checkout_contract_retired_on_chain`은 둘 다 "결제 컨트랙트가 체인에서 retire됨" 행. 체인 reader의 `provider_null_headers`(필드 `chain`, `provider`, `polls`)는 `POLL_INTERVAL`(1초) 간격의 폴링 `NULL_HEADER_ALERT_POLLS`(10)번 연속 뒤에 옴.
- 사용법: `honist run | honist migrate | honist contract add --address A --signer S --deployed-block N | honist app register --name N --webhook-url U [--page-lifetime S] | honist app payout-change --app-id A [--page-lifetime S]`. 각 플래그는 다음 인자를 값으로 받고 순서는 자유이며, 같은 플래그를 두 번 주면 마지막 값이 남음. `--deployed-block`은 `i64::MAX` 이하, `--app-id`는 UUID. `honist contract add`는 기대 code hash를 `CheckoutDeployment::expected_code_hash`(`honist-checkout`)에서 받음. 이 함수는 바이너리에 들어 있는 `contracts/src/Checkout.runtime.json`의 코드에 배포의 immutable 값을 써 넣음. 그 hash를 insert 전에 `checks::code_on_chain`으로, 그리고 `checks::contract_on_chain`에서 비교. `honist contract add`는 `--deployed-block`이 두 제공자의 `eth_blockNumber` 답 중 낮은 쪽보다 크면 `contract_deployed_block`으로 거부(`checks::deployed_block_on_chain`, `checks::code_on_chain` 다음이고 insert 전). 저장된 tip이 없으면 체인 reader는 `Contracts::lowest_deployed_block`부터 읽기 시작하고 폴링마다 최대 `MAX_BLOCKS_PER_POLL`(100)블록을 읽으며, `deployed_block`이 쓸 수 있는 safe 블록 이하인 행에 대해서만 `retired()`를 읽음(`Contracts::rows_asked_at`). `start_payout_change`는 트랜잭션 하나에서 `pg_advisory_xact_lock(hashtext('payout_pages'), hashtext(app_id))`를 잡고, 그 앱의 change 페이지(`name IS NULL`) 중 쓰이지도 만료되지도 않은 페이지에 `used_at = now()`를 넣은 뒤, 자기 페이지를 insert. 종료 상태는 `ExitCode::SUCCESS`(0) 또는 `ExitCode::FAILURE`(1). 바이너리가 받지 않는 명령줄은 `reason`, `usage`와 함께 "the command line is not one honist takes"를 남김. `reason`은 `app`이나 `contract`의 `UsageError`, "unknown command", "an argument is not UTF-8 text" 중 하나이고, 인자 텍스트는 들어가지 않음. `std::env::args`는 UTF-8이 아닌 인자에서 panic하며 그 인자를 출력하므로, `main`은 `std::env::args_os`를 읽음. `UsageError::Joined`는 `--flag=value`의 플래그를 담고(`joined_flag`), `UsageError::Unknown`은 명령 이름 뒤 인자의 위치를 담음.
- 디스크에 남는 commit: `checks::connect`는 `honist run`, `honist migrate`, 운영자 명령의 pool을 모두 열고, URL이 정한 옵션 뒤에 startup 옵션 `synchronous_commit=on`(`DURABLE_COMMIT`)을 붙임. startup 옵션은 `ALTER SYSTEM`, `ALTER DATABASE`, `ALTER ROLE` 설정보다 우선. order 생성(`store::insert_order`)도 `SET LOCAL synchronous_commit = on`을 실행.
- 로그: stderr에 `tracing-subscriber` JSON layer 하나. 이벤트 자신의 필드는 `fields` 아래: `message`, 알림이면 `alert`, 거부면 `check`와 `reason`. `alloy_transport_http`와 `hyper_util`은 `LOG_LEVEL`과 상관없이 최대 `info`까지만 남김. 그 debug와 trace 이벤트에 요청 URL이 들어가고, 그 URL에 제공자의 API 키가 들어 있기 때문. `sqlx_postgres::options`는 아무것도 남기지 않음(`log::DATABASE_URL_TARGET`). sqlx의 URL 파싱은 모르는 파라미터마다 이름과 값을 warn으로 남기고, `.pgpass` 읽기는 파일의 한 줄을 warn으로 남기기 때문. "settings read"에는 `chain`, `listen`, `order_ttl_seconds`, `pay_cutoff_seconds`, `reader_lock_alert_after_seconds`, 그리고 true나 false인 `walletconnect`가 들어감.
- role 스크립트: `crates/honist-db/roles.sql`이 `honist_owner LOGIN`, `honist_http LOGIN`, `honist_worker LOGIN BYPASSRLS`를 만들고, 다시 돌려도 바뀌는 것 없음. 그다음 `CREATE DATABASE honist OWNER honist_owner`와 role마다 `ALTER ROLE ... PASSWORD '...'`. `honist migrate`는 `honist_db::migrate`(sqlx, 아직 적용 안 된 migration 전부), `GRANT SELECT ON _sqlx_migrations TO honist_worker`, `KNOWN_TOKENS`의 항목마다 `INSERT INTO tokens (chain_id, address, decimals) ... ON CONFLICT (chain_id, address) DO NOTHING`(체인 84532, `0x036CbD53842c5426634e7929541eC2318f3dCF7e`, 6)을 돌림.
- app 명령: JSON 객체의 키는 알파벳 순서(`api_key`, `app_id`, `page_address`, `webhook_secret`). `page_address`는 `{PUBLIC_ORIGIN}/v1/payout-page#{페이지 토큰}`. `--page-lifetime`은 `MIN_PAGE_LIFETIME`(1초)부터 `MAX_PAGE_LIFETIME`(86,400초)까지, 기본값 `DEFAULT_PAGE_LIFETIME`(900초). 각 명령은 `checks::command_worker`로 `honist_worker` 연결 하나짜리 pool을 열고, 이 함수는 `database_role`, `WorkerPool::new`, 그다음 `schema`를 돌림. `honist app register`는 그다음 웹훅 키를 열고 `start_registration` 전에 `checks::webhook_secrets`를 부름. `honist contract add`는 `checks::providers` 뒤, 첫 쿼리 전에 `checks::command_worker`를 부름. stdout이 출력할 객체를 받지 않으면(`app::print`) 명령은 `Failed::Unprinted`로 실패하고, 확인 `payout_page`와 이유 `REGISTER_UNPRINTED`나 `PAYOUT_CHANGE_UNPRINTED`를 담아 "the payout page was stored, and its address was lost"를 로그로 남김. 각 app 명령은 먼저 `app::output_kept`를 부름. 이 함수는 stdout의 `fstat`에서 나온 파일 종류와 `rdev`를 `/dev/null`(`NULL_DEVICE`)의 것과 비교하고, 둘 다 같으면 `Check::Output`과 `REGISTER_TO_NULL`이나 `PAYOUT_CHANGE_TO_NULL`로 거절함. `fstat`가 실패한 stdout은 이 확인을 통과함.
- 설정: `DEFAULT_ORDER_TTL` 900초, `DEFAULT_PAY_CUTOFF` 0, `DEFAULT_READER_LOCK_ALERT_AFTER` 60초, `DEFAULT_LOG_LEVEL` `info`. 결제 페이지의 base 주소는 `{PUBLIC_ORIGIN}` + `CHECKOUT_PAGE_PATH`(`/checkout`)이므로, order의 `checkout_url`은 `{PUBLIC_ORIGIN}/checkout/{app_id}/{order_id}`. `PAGE_NODE_URL`의 scheme, 호스트, 포트, 끝의 `/`를 뺀 경로, query가 `RPC_URL_PRIMARY`나 `RPC_URL_SECONDARY`와 같으면 `page_node`가 노드 제공자 주소로 보고 거부(`checks::same_address`). 평문 키는 chain id 31337과 84532에서만 열림(`honist_keys::TEST_CHAINS`).
- 시작 확인: 이름은 `Check::as_str`, 순서는 `run::start`. `walletconnect`는 `checks::walletconnect_file`이고, `settings` 바로 뒤, `providers` 전에, WalletConnect 설정 두 개가 모두 있을 때만 돎. DB 연결은 각각 최대 `DATABASE_CONNECT_TIMEOUT`(5초), 제공자나 결제 페이지 노드 읽기는 각각 최대 `PROVIDER_CALL_TIMEOUT`(2초) 기다리고, 읽기는 `latest` 블록 기준. `database_roles`는 `pg_has_role(current_user, oid, 'MEMBER')`가 가리키는 role마다 `pg_roles`를 읽고, DB에 대한 `CREATE`나 `TEMPORARY`, 어느 schema에 대한 `CREATE`, `rolcreaterole`, `rolcreatedb`, `rolreplication`, 그리고 `honist_http`면 `rolbypassrls`를 거부. 12번 확인은 `HttpPool::new`와 `WorkerPool::new`(`rolname`, `rolsuper`, `rolbypassrls`). `database_isolation`은 `current_setting('default_transaction_isolation')`을 읽고 `read committed`만 받음. `same_database`: 랜덤 `i64` 키로 `pg_try_advisory_xact_lock($1)`을 먼저 `honist_worker` 트랜잭션에서, 그다음 `honist_http` 트랜잭션에서 부르고, 뒤쪽은 false여야 함. `http_time_outs`: `with_http_time_outs`가 `lock_timeout` `HTTP_LOCK_TIMEOUT`(2000 ms)과 `statement_timeout` `HTTP_STATEMENT_TIMEOUT`(5000 ms)을 URL이 정한 startup option 뒤에 붙이고, 확인은 HTTP pool과 payout 페이지의 worker pool에서 둘 다 `SELECT setting FROM pg_settings WHERE name = $1 AND unit = 'ms'`로 읽음(`checks::http_time_outs`). `durable_commit`은 `checks::connect`가 여는 pool마다 `after_connect` hook에서, 새 연결마다 `current_setting('synchronous_commit')`을 읽음(`checks::durable_commit`): `honist run`의 HTTP pool, worker pool, payout 페이지의 worker pool, `honist migrate`의 owner pool, 운영자 명령마다의 worker pool. 다른 값을 읽은 연결은 닫히고, 그 이유는 그 연결 pool의 note(`NotDurableNote`)에 들어감. 다시 읽는 statement가 실패한 연결도 닫히고, 그 DB 에러를 error 로그로 남기고, `on`을 읽은 연결처럼 note를 지움. sqlx는 pool의 `acquire_timeout`까지 새 연결을 시도. 명령마다 자기 pool의 note를 `PoolNotes`에 둠. 명령이 멈출 때 `PoolNotes::explain`은 note에 이유가 있는 pool이 있으면 `durable_commit`과 그 이유를 적고, 없으면 거부의 원래 확인과 이유를 그대로 둠. `Refusal::log`는 받은 거부를 그대로 로그에 남김. `checkout_contract`는 `checks::stored_code_hash`로 끝남. 이 함수는 행의 `code_hash`를 `CheckoutDeployment::expected_code_hash`와 비교하고, 계산한 그 hash를 `checks::contract_on_chain`에 넘김. `schema`는 `_sqlx_migrations`(`version`, `checksum`, `success`)를 `MIGRATOR`의 up migration과 비교. 컨트랙트 확인은 `checks::contract_on_chain`([checkout-contract.md](checkout-contract.md), 부록 "Contract row check"). `providers`는 `Endpoints::new`와 `wallet_proof::Providers::new`를 만듦. 둘 다 두 URL의 `(url.scheme(), url.host(), url.port_or_known_default())`를 비교하고, 같으면 `SameOrigin`으로 거부. `SameOrigin`의 텍스트에는 주소가 없음. `url::Origin`은 쓰지 않음. special scheme이 아닌 URL은 opaque origin이 되어 어떤 origin과도 같지 않기 때문. `webhook_key`는 마지막에 `checks::webhook_secrets`를 부름. 이 함수는 `apps`와, `webhook_secret`이 null이 아니고 `used_at`이 null이고 `expires_at > now()`인 `payout_pages` 행을 읽어서 각각 `open_webhook_secret`을 부름.
- `honist run`: `HTTP_POOL_SIZE` 32, `WORKER_POOL_SIZE` 16 연결, 그리고 payout 페이지용으로 HTTP 한도가 걸린 `honist_worker` 연결 `PAGE_WORKER_POOL_SIZE` 16개(`ApiState::worker`). `MAX_PUBLIC_REQUESTS`(16, `honist_api::public`)는 `HTTP_POOL_SIZE`보다 작고, 상수 assertion이 이를 확인. 한도를 넘은 route는 `Refusal::PublicRoutesBusy`를 받음. 증명 시도: `MAX_PROOF_ATTEMPTS`(10), 컬럼 `proof_attempts`, `payout_page`의 `count_attempt`, `give_back_attempt`. 체인 reader는 worker pool에서 연결 하나를 떼어 내 자기 것으로 씀. 요청 head마다 `HEAD_READ_TIMEOUT` 5초, body마다 head가 끝난 때부터 `BODY_READ_TIMEOUT` 10초. `SHUTDOWN_GRACE` 20초. `Dispatcher::run`이 끝나거나 reader의 task가 panic 등으로 실패하면 프로세스가 실패로 종료.
- reader 멈춤(`run::after_reader_stop`): `ReaderError::FinalizedBlockReplaced`, `FinalizedPaymentReplaced`, `PaymentBlockReplaced`는 reader를 멈춘 채로 둠. `DatabaseStepTimedOut`, `Closed`, `LockNotHeld`, `Database`는 `READER_RESTART_PAUSE`(5초) 뒤 `reader_restarted`와 함께 다시 시작하고, `AlreadyRunning`을 뺀 모든 `StartError`(`ChainIdTooLarge`, `WrongChain`, `Provider`, `DatabaseStepTimedOut`, `Database`)도 같음. `AlreadyRunning`은 `LOCK_RETRY_INTERVAL`(1초)마다 다시 시도. lock은 reader 연결의 `pg_try_advisory_lock(chain_id)`. `pg_locks`에서는 `locktype = 'advisory'`, `objid`가 chain id, `objsubid`가 1. reader의 쓰기는 모두 `store::begin_write`의 트랜잭션에서 돌고, 그 첫 쿼리는 `pg_locks`에 그 lock이 `pg_backend_pid()`에게 granted로 나오지 않으면 SQLSTATE `RL001`(`READER_LOCK_NOT_HELD`)을 내는 `DO` 블록. `ChainReader::step`이 그 에러를 `ReaderError::LockNotHeld`로 바꿈. 저장된 최신 블록이 DB 시계로 `MAX_NEWEST_BLOCK_AGE`(30초)보다 오래되면 order 생성을 거부. 시작 뒤에 사용 시작한 행이 있으면 order 생성은 503 `signer_not_for_contract`(`Refusal::SignerNotForContract`), 사용 중인 행이 없으면 503 `no_checkout_contract`로 응답.
- batch: `ChainReader`의 `Batches`(`crates/honist-chain/src/reader.rs`)는 단계마다 `Batch`를 하나씩 가지고, 각각 `MAX_BLOCKS_PER_POLL`(100)에서 시작: `blocks`는 `advance`와 `recover`의 블록과 `split_point`의 높이, `expiry`는 expiry 단계의 `paid_by`와 그 두 번째 가져오기의 `order_paid_blocks`와 `logs_of`, `finality`는 finality 단계의 `hashes`, `recheck`는 recheck의 `logs_of`. `ChainReader::batched`는 이런 읽기를 그 단계의 `Batch`로 실행. `both`가 실패했거나 그 뒤 `Provider::take_refused`가 true인 읽기는 그 단계의 `Batch`에 `Batch::failed`를 불러 크기를 바로 반으로 줄임(최소 1). `Batches::end_poll`은 한 단계의 읽기가 모두 통과한 폴링 끝에 그 단계의 크기를 두 배로 늘림(최대 100). `advance`는 저장된 tip을 다시 읽고 그 뒤 새 블록을 `blocks` batch만큼 읽음. 합쳐서 최대 `MAX_BLOCKS_PER_POLL`블록이라, batch가 1이면 header 두 개를 읽음. expiry와 finality 단계의 order 수는 `MAX_ORDERS_PER_STEP`과 그 단계의 batch 중 낮은 쪽인 `order_limit`로 제한하고, 각 단계의 꽉 찬 읽기 판단도 그 값과 비교. `takes`는 두 번째 가져오기의 구간 수를 `MAX_REFETCH_WINDOWS_PER_POLL`과 `expiry` batch 중 낮은 쪽으로 제한. `Rechecks::due`는 최대 `recheck` batch만큼 블록을 꺼내고 나머지는 다음에 다시 꺼냄. walk-back은 `Walked`(저장된 tip과 바뀐 것으로 확인한 가장 낮은 높이)를 남기고, 다음 폴링에서 그 높이를 다시 읽으며 거기서 이어감. `log_window`는 `chain::Provider::log_window`(`Read::LogWindow`)를 쓰는 `checks::log_window`이고, `webhook_key` 바로 다음에 실행.
