# HonistEngine V1 요구사항

영어 버전: [requirements.md](requirements.md)

HonistEngine은 앱 개발자가 앱 안에서 Base 체인의 USDC로 결제를 받을 수 있게 해 주는 오픈소스 결제 엔진입니다. 유저가 자기 지갑에서 결제하면 돈은 엔진을 거치지 않고 개발자 지갑으로 바로 들어갑니다. 엔진은 체인에서 결제가 실제로 이루어졌는지 확인한 다음 앱 서버에 알려 줍니다. 게임이 검을 팔 때도, 차량 호출 앱이 요금을 받을 때도 엔진을 쓰는 방식은 같습니다. 엔진이 맡는 일은 결제뿐이고, 가격, 유저가 무엇을 갖고 있는지, 앱 자체의 규칙은 앱이 맡습니다.

V1은 Base Sepolia 테스트넷에서 USDC로 동작합니다. 모든 데이터에 어느 체인의 어느 토큰인지를 함께 저장하므로, 나중에 다른 EVM 체인이나 ERC-20 토큰을 추가할 수 있습니다.

## 관련 주체

| 주체 | 역할 |
|---|---|
| 운영자 | 엔진 배포 하나를 운영하고, 그 위에 앱을 등록합니다. |
| 개발자 | 앱의 주인입니다. 앱의 API 키, 웹훅 시크릿, payout 지갑(판매 대금을 받는 지갑)을 가집니다. |
| 앱 서버 | order(주문)를 만들고, 엔진이 보내는 메시지를 받고, 유저가 산 것을 지급합니다. |
| 유저 | 자기 지갑으로 결제합니다. 다른 유저에게 USDC를 보낼 수도 있습니다. |

## 기능 요구사항

### 구매 한 건의 과정

아래 11개 항목이 어떻게 이어지는지 먼저 보여 주는 요약입니다. 괄호 안은 해당 항목 번호입니다.

1. 앱 서버가 엔진에 order를 만들어 달라고 요청합니다. (4)
2. 엔진이 order 조건에 서명해서 결제 페이지 링크와 함께 돌려줍니다. (4)
3. 유저가 결제 페이지에서 자기 지갑으로 결제합니다. (6)
4. 결제 컨트랙트가 order 조건을 검증한 뒤, USDC를 유저 지갑에서 개발자의 payout 지갑으로 바로 옮깁니다. (5)
5. 엔진이 체인을 읽어 결제를 확인합니다. (9)
6. 엔진이 앱 서버에 메시지를 보내고, 앱이 유저가 산 것을 지급합니다. (10)

### 항목

1. **앱.** 운영자가 엔진에 앱을 등록합니다.
   - 등록할 때 앱 이름, payout 지갑, 웹훅 URL을 넣습니다.
   - 개발자가 엔진이 호스팅하는 페이지에서 payout 지갑을 연결하고 그 지갑으로 1회용 메시지에 서명해야 엔진이 그 지갑을 payout 지갑으로 받습니다. 주소를 손으로 입력하지 않습니다.
   - payout 지갑은 운영자만 바꿀 수 있고, 새 지갑도 같은 방식으로 서명해야 합니다. 앱의 API 키로는 바꿀 수 없습니다.
   - 엔진은 앱마다 API 키와 웹훅 시크릿을 발급합니다.
   - 배포 하나가 여러 앱을 맡고, 각 앱은 자기 데이터만 볼 수 있습니다.

2. **구매 금액.** 구매 금액은 앱 서버가 정확한 값으로 정해서 보냅니다.
   - 엔진은 아이템 목록도 가격도 갖고 있지 않습니다. 앱이 각자 관리합니다.
   - 금액은 0보다 크고, 토큰 최소 단위까지 정확합니다. 그렇지 않은 order 요청은 엔진이 거부합니다.
   - 구매 요청은 금액과 함께 토큰을 적어 보냅니다. V1이 토큰 하나만 받는 동안에도 마찬가지입니다. 그래야 금액을 다른 토큰의 소수점 자릿수로 읽는 일이 없습니다.
   - order의 금액은 order가 만들어진 뒤에 바뀌지 않습니다.

3. **허용 토큰.** 엔진은 결제에 쓸 수 있는 토큰 목록을 관리합니다.
   - 토큰은 체인과 컨트랙트 주소로 구분합니다.
   - V1은 Base Sepolia의 USDC만 허용합니다.
   - V1의 USDC 주소는 체인마다 엔진 코드에 고정돼 있습니다. 운영자가 입력하지 않습니다.
   - 엔진은 시작할 때 체인에서 토큰의 소수점 자릿수를 읽고 자기 기록과 다르면 시작을 거부합니다.

4. **Order.** Order는 앱 서버만 만들 수 있습니다.
   - 앱 서버는 API 키와 고유한 요청 ID를 함께 보냅니다. 같은 요청 ID로 다시 요청하면 새 order를 만들지 않고 같은 order를 돌려줍니다. 이미 쓴 요청 ID로 내용이 다른 요청을 보내면 거부합니다.
   - 구매 order 하나에는 유저 ID 하나와 정확한 금액 하나가 들어갑니다.
   - 요청 ID로 앱 자체의 order ID를 써도 됩니다. 엔진은 요청 ID를 order에 저장하고 그 order의 모든 메시지에 담아 돌려보냅니다.
   - 엔진은 서명한 조건을 내보내기 전에 order를 먼저 저장합니다.
   - 엔진의 응답에는 order, 정확한 결제 금액, receiver 주소(돈을 받는 주소), deadline(결제 마감 시각), 결제 페이지 링크, 그리고 이 조건들에 대한 엔진의 서명이 들어갑니다.
   - deadline은 엔진이 처리한 가장 최신 블록의 시간에 order 유효 시간을 더한 값입니다. 서버 시계에 유효 시간을 더한 값이 아닙니다. order 유효 시간은 배포 설정이고 기본값은 15분입니다.
   - 새 order의 토큰이 있는 체인에서 엔진이 저장한 최신 블록이 30초보다 오래됐으면 엔진은 그 order를 503 `chain_reader_behind`로 거부. 최신 블록이 그만큼 오래됐다는 건 엔진이 그 체인을 읽고 있지 않다는 뜻이라 엔진은 그 order의 결제도 볼 수 없음. 앱 서버는 같은 요청 ID로 요청을 다시 보냄.

5. **결제 컨트랙트.** 유저는 작은 컨트랙트를 거쳐 결제합니다.
   - 컨트랙트는 돈을 옮기기 전에 자기가 retire되지 않았는지, 이미 결제된 order가 아닌지, deadline, 금액이 0보다 큰지, 호출한 사람이 receiver가 아닌지, receiver가 컨트랙트 자신이 아닌지, 조건에 대한 엔진의 서명, 엔진의 receiver 확인(6번 항목)을 확인함. [checkout-contract.md](checkout-contract.md)에도 같은 확인 목록이 있음.
   - 금액, receiver 주소, 토큰은 서명된 조건에서 읽으므로 호출하는 사람이 바꿀 수 없습니다.
   - 확인이 끝나면 같은 트랜잭션 안에서 USDC를 유저에게서 개발자에게 바로 옮기고 order ID를 체인에 기록합니다. receiver의 USDC 잔액이 order 금액만큼 정확히 늘지 않았으면 컨트랙트는 결제 전체를 되돌립니다.
   - 컨트랙트는 돈을 보관하지 않음. 관리자 키도 없고 업그레이드 기능도 없음. 유일한 제어 수단은 엔진 서명 키로 켜는 단방향 retire 스위치이고, 켜진 뒤에는 모든 결제가 revert됨. 엔진은 폴링마다, 아직 retire로 표시하지 않았고 safe 블록까지 배포된 각 컨트랙트의 스위치를 그 safe 블록 기준으로 두 노드 제공자에서 읽음. 두 제공자가 모두 스위치가 켜진 것을 보여 주면 엔진이 그 컨트랙트를 retire로 표시하고 운영자에게 알림. 그래서 엔진이 보내지 않은 retire도 알아챔. 엔진은 열린 order를 새 컨트랙트로 옮기지 않음. 새 컨트랙트가 서명 키를 그대로 두고 옛 컨트랙트를 대신하면, 옛 컨트랙트의 order는 옛 컨트랙트의 retire 스위치가 켜지기 전까지 거기서 결제될 수 있음. 서명 키가 바뀌면 엔진은 옛 컨트랙트용 receiver 확인에 서명하지 않으므로, 옛 컨트랙트의 열린 order는 결제되지 않고 deadline이 지나 끝남.
   - 배포마다 자기 컨트랙트를 따로 씁니다.

6. **결제 페이지.** 결제 페이지는 금액, 앱 이름, 예상 네트워크 수수료를 보여 준 뒤 유저 지갑에 결제를 요청합니다. 결제 방식은 아래 순서로 가능한 것을 씁니다.
   1. **batch 트랜잭션.** 토큰 사용 승인(approve)과 결제를 묶어서 원자적으로 실행합니다. 둘 다 되거나 둘 다 안 됩니다. 유저는 지갑에서 한 번만 확인하면 끝납니다. 결제 페이지는 지갑에 어떤 기능이 있는지 묻고(EIP-5792의 `wallet_getCapabilities`), 지갑이 order의 체인에서 원자적 batch를 지원한다고 알려 줄 때만 batch를 씀. 지갑이 지원하지 않는다고 알려 주거나, 10초 안에 응답하지 않거나, 부록에 적은 방식 중 하나로 batch를 거부하면 결제 페이지는 permit을 씀. 유저가 지갑의 원자적 실행 업그레이드를 거절한 경우도 그 방식 중 하나.
   2. **permit.** batch를 지원하지 않는 지갑에서 씁니다. 유저가 permit(이번 결제에만 쓰는 1회용 승인 서명)에 서명하고 트랜잭션 하나로 결제합니다. permit 서명이 유저의 거절이 아닌 다른 이유로 실패하거나, 노드에서 permit 결제를 미리 실행해 봤을 때 실패하면 결제 페이지는 정확한 금액 승인을 씀.
   3. **정확한 금액 승인.** permit이 안 될 때 씀. 결제 금액만큼만 따로 승인한 뒤 결제합니다. 유저가 승인 단계 뒤에 멈추면 그 승인은 그대로 남습니다.

   결제 페이지는 유저가 결제에 쓸 수 있는 지갑을 보여 줌. EIP-6963(브라우저 지갑이 페이지에 자기를 알리는 표준)으로 자기를 알리는 지갑마다 버튼을 하나씩 보여 주고, 그런 지갑이 없으면 `window.ethereum`에 있는 지갑 하나의 버튼을 보여 줌. Base Account 버튼은 항상 보여 줌. Base Account는 Coinbase의 패스키 지갑이고 브라우저에 지갑이 없어도 쓸 수 있음. 브라우저에 지갑이 없으면 결제 페이지는 "No wallet found in this browser. Connect Base Account, or open this page in a wallet app."을 보여 주고, MetaMask, Trust Wallet, Phantom 링크를 하나씩 보여 줌. 각 링크는 그 지갑 앱의 자체 브라우저 안에서 결제 페이지를 열고, 결제 페이지의 origin과 path만 담음. 운영자가 WalletConnect를 켜 둔 동안에는, 결제 페이지는 WalletConnect로 연결하는 휴대폰 지갑 앱 버튼도 보여 줌.

   Base Account는 pinned 파일 하나에서 나옴. 이 파일은 `@base-org/account` 2.6.0 패키지에 든 Base Account 자체 코드. 엔진에는 이 파일이 하나만 있음. 엔진은 파일 바이트의 SHA-256이 엔진이 기대하는 값과 같을 때만 자기 origin에서 결제 페이지와 연결 페이지에 이 파일을 줌. 페이지는 유저가 Base Account 버튼을 누를 때만 이 파일을 받아서 실행함. 그러면 파일이 `https://keys.coinbase.com`에 창을 열고, 유저는 그 창에서 로그인하고 확인함. 결제 페이지는 Base Account도 다른 지갑과 같은 guard 뒤에 두므로, 이 order가 정하지 않은 지갑 요청은 Base Account에 가지 않음. 결제 페이지는 order의 체인을 Base Account의 유일한 체인으로 지정함. 결제 페이지는 파일의 telemetry를 끔. telemetry를 켜 두면 파일이 결제 페이지의 CSP가 거부하는 inline script를 쓰기 때문. 결제 페이지는 order가 결제되면 Base Account 연결을 끊음. 파일을 불러오지 못하면 결제 페이지는 "Base Account could not be loaded."를 보여 주고, 다시 시도 버튼을 누르면 지갑 목록을 다시 보여 줌. pinned 파일을 두는 데는 비용이 있음. 외부 코드가 엔진의 origin에서 실행됨. SHA-256이 그 코드를 고정하므로, 그 코드는 엔진 자체 코드가 바뀔 때만 바뀜.

   결제 페이지는 Base Account로도 다른 지갑과 같은 방식으로 결제함. Base Account가 order의 체인에서 원자적 batch를 지원한다고 알려 주면, 그 답이 부록에 적은 두 형태 중 어느 쪽이든 결제 페이지는 batch로 결제함. 65바이트가 아닌 permit 서명은 permit 결제에 넣을 수 없음. 그런 서명이 오면 Base Account든 다른 지갑이든 결제 페이지는 정확한 금액 승인 뒤 결제로 넘어감.

   WalletConnect는 결제 페이지와 연결 페이지를 유저 휴대폰의 지갑 앱과 이어 줌. WalletConnect의 라이선스가 오픈소스가 아니므로, 엔진 저장소에는 WalletConnect 코드가 한 바이트도 없음. WalletConnect는 기본으로 꺼져 있음. 운영자가 직접 켬: 운영자는 WalletConnect 패키지의 정해진 파일 하나를 받고, WalletConnect의 라이선스를 읽고 동의하고, WalletConnect를 만든 회사인 Reown에서 project ID를 받고, 파일 경로와 project ID를 엔진에 줌([runbook.ko.md](runbook.ko.md), "WalletConnect 켜기"). 엔진은 시작할 때 파일을 한 번 읽고, 파일의 SHA-256이 엔진이 기대하는 값이 아니면 시작을 거부함. 엔진은 그 바이트를 자기 origin에서 결제 페이지와 연결 페이지에 줌. 페이지는 유저가 WalletConnect 버튼을 누를 때만 파일을 받아서 실행함. 이 파일도 Base Account 파일처럼 엔진 origin에서 실행되는 외부 코드이고, SHA-256이 그 코드를 고정함.

   WalletConnect가 꺼져 있으면 두 페이지 모두 WalletConnect 버튼을 보여 주지 않고, 파일 주소는 404로 응답하고, 두 페이지의 CSP는 그대로임. WalletConnect가 켜져 있으면 두 페이지의 CSP는 WalletConnect relay에 접속하는 것과 WalletConnect verify 서버의 frame을 불러오는 것도 허용함. payout 페이지의 CSP는 어느 쪽이든 같음.

   버튼을 누르면 페이지는 휴대폰 지갑이 스캔할 주소를 QR 코드와 링크로 보여 주고, Cancel 버튼도 보여 줌. 페이지는 휴대폰 지갑에 order의 체인 하나와, 페이지가 실제로 보내는 요청만 허락해 달라고 함. 페이지는 요청 세 가지에 휴대폰 지갑이 승인한 세션으로 직접 답함: 계정 요청, 체인 요청, 세션에 있는 체인으로의 전환. 나머지 요청은 order의 체인 하나에 대해서만 휴대폰 지갑으로 보냄. 휴대폰 지갑이 승인하지 않은 요청은 페이지가 거절함. 세션에 order 체인의 계정이 없는 동안에는 페이지가 체인 전환을 뺀 모든 요청을 거절함. 페이지가 거절한 요청은 휴대폰 지갑에 가지 않음. 페이지는 요청마다 세션을 다시 읽으므로, 휴대폰 지갑이 바꾼 내용은 다음 요청부터 반영됨. WalletConnect의 노드나 bundler로 가는 요청은 없음. 결제 페이지는 휴대폰 지갑도 다른 지갑과 같은 guard 뒤에 둠. 파일을 불러오지 못하거나 세션 연결이 실패하면 결제 페이지는 "WalletConnect could not be loaded."를 보여 주고, 다시 시도 버튼을 누르면 지갑 목록을 다시 보여 줌. Cancel을 누르면 지갑 목록을 다시 보여 줌.

   페이지는 WalletConnect의 키와 세션을 페이지 메모리에만 두고, 브라우저 저장소에는 두지 않음. 그래서 세션은 매번 이전 세션 없이 시작하고, 페이지를 닫으면 브라우저에 키가 남지 않음. 결제 페이지는 order가 결제되면 세션을 끝냄. 연결 페이지는 지갑 연결이 끝나면 세션을 끝냄. 두 페이지 모두 휴대폰 지갑이 승인하기 전에 유저가 취소하면 pairing을 끝냄.

   WalletConnect 서버와 휴대폰 지갑이 보는 것:
   - `wss://relay.walletconnect.org`의 relay는 유저의 IP 주소, 페이지의 origin, project ID, 페이지가 이번 페이지 로드용으로 만든 키로 서명한 토큰, 메시지의 topic, 시각, 크기를 봄. 페이지와 휴대폰 지갑이 메시지 내용을 암호화하므로, relay는 order, 계정, 요청을 읽을 수 없음.
   - `https://verify.walletconnect.org`의 verify 서버는 project ID, 페이지의 origin, 세션 연결 요청의 id를 받음. 페이지는 휴대폰 지갑이 어느 origin이 연결을 요청하는지 확인할 수 있도록 이 서버를 숨긴 frame에 불러옴.
   - 페이지는 WalletConnect의 telemetry를 끔. WalletConnect의 노드나 bundler는 부르지 않음.
   - 휴대폰 지갑은 앱 이름, 엔진의 origin, 각 요청을 봄.

   지갑 에러로 결제가 멈추는 자리에서 에러 4100(EIP-1193에서 유저가 권한을 주지 않은 요청을 뜻하는 코드)이 오면, 결제 페이지는 "Your wallet ended the connection. Pick the wallet to pay with again."을 보여 주고, 다시 시도 버튼을 누르면 지갑 목록을 다시 보여 줌. 기능을 묻는 요청이나 permit 서명에서 온 4100도 결제를 멈추므로, 결제 페이지는 4100을 지갑에 그 결제 방식이 없다는 뜻으로 보지 않음. Base Account 파일은 4100으로 답할 때 자기 연결을 끊음. 전송 요청 뒤에 4100이 오면 결제 페이지는 그 자리의 다른 지갑 에러처럼 결제가 이미 보내졌을 수도 있다는 안내를 보여 주고, 다시 시도 버튼을 누르면 지갑 목록을 다시 보여 줌.

   유저가 지갑에서 요청을 거절하면 결제는 거기서 끝나고, 유저가 결제 페이지를 새로고침하기 전까지 결제 페이지는 지갑에 더 이상 아무것도 요청하지 않음.

   V1에서는 가스비를 유저가 냅니다.

   deadline까지 남은 시간이 정해 둔 여유 시간보다 짧아지면, 결제 페이지는 더 이상 결제를 받지 않습니다. 그래야 deadline 직전에 누른 결제가 컨트랙트에서 거부되면서 유저가 가스비만 내는 일이 없습니다. 여유 시간은 배포 설정입니다. 결제 버튼을 누른 뒤 트랜잭션이 블록에 들어가기까지 걸리는 시간을 재기 전까지는 여유 시간이 0이고, 결제 페이지는 deadline까지 결제를 받습니다.

   결제 페이지는 지갑에 결제를 요청하기 전에 엔진에 receiver 확인을 요청함. receiver 확인은 엔진이 이번 결제를 위해 order에 하는 두 번째 서명이고, order의 receiver 주소가 지금도 맞다는 내용을 담음. 구매라면 앱의 payout 지갑, 송금이라면 받는 유저가 연결해 둔 지갑이 기준. 결제 컨트랙트는 receiver 확인이 있는 결제만 받고, 그것도 확인 시각부터 체인 시간(블록에 적힌 시간)으로 120초 안에만 받음(결정 사항 14번). order에 서명한 뒤 receiver 주소가 바뀌었으면 엔진은 receiver 확인에 서명하지 않음. 그러면 결제 페이지는 결제를 거부하고 유저가 앱으로 돌아가 새 order를 받게 함. 기존 order는 deadline에 만료됨. 엔진이 응답하지 않으면 결제 페이지는 receiver를 확인하지 못했다고 알리고 다시 시도 버튼을 보여 줌. 엔진이 응답하지 않았다는 이유로 결제 페이지가 유저에게 새 order를 받으라고 안내하지는 않음.

   엔진의 receiver route가 결제 페이지에 receiver 확인을 줌. 엔진은 DB 읽기 한 번으로 order의 receiver가 지금도 맞는지와, order의 체인에서 엔진이 저장한 최신 블록의 시간을 함께 읽음. receiver가 맞으면 엔진은 그 블록 시간보다 10초 이른 시각으로 receiver 확인에 서명함. 서명 대상은 order가 서명된 결제 컨트랙트. 10초는 결제 페이지의 노드와 지갑의 노드가 엔진이 저장한 최신 블록보다 최대 10초 뒤처져도 되게 하려는 것. 두 노드는 각자 자기 최신 블록에서 결제를 실행해 봄. 결제 컨트랙트는 결제를 실행하는 블록보다 늦은 시각의 receiver 확인을 거부함. receiver가 맞지 않으면 receiver 확인을 주지 않음. order의 결제 컨트랙트가 엔진의 키가 아닌 다른 서명 키로 배포됐으면 route는 409 `signing_key_rotated`로 거부하고, 결제 페이지는 "This checkout no longer takes payments. Go back to the app for a new order."를 다시 시도 버튼 없이 보여 줌. 엔진이 order의 체인 블록을 하나도 저장하지 않았거나 서명 키가 서명을 주지 않으면 route는 거부하고, 결제 페이지는 다시 시도 버튼을 보여 줌. 유저 브라우저가 부르는 route라서 API 키를 받지 않음. route가 receiver 확인을 하나 줄 때마다 엔진의 서명 키가 한 번 서명함.

   결제 페이지는 지갑에 결제를 요청하기 전에, 결제가 실제로 될 수 있는지도 체인에서 읽어 확인합니다. order가 이미 결제되지 않았는지, 컨트랙트가 retire되지 않았는지, 최신 블록 시간이 deadline에서 여유 시간을 뺀 시각보다 이른지, USDC가 pause 상태가 아닌지, Circle이 payer 지갑, receiver 주소, 결제 컨트랙트를 blacklist에 올리지 않았는지, payer 지갑에 금액 이상의 잔액이 있는지를 봄. 결제 페이지는 지갑에 결제 트랜잭션 전송을 요청하기 전에 노드에서 그 트랜잭션을 먼저 실행해 봄. payer 지갑이 order의 receiver이면 결제 페이지는 아무것도 읽지 않고 거부함. 하나라도 걸리면 결제 페이지는 이유를 보여 주고 지갑에 결제를 요청하지 않습니다. 그래야 revert될 게 뻔한 결제에 유저가 가스비를 내지 않습니다. 예외는 실행해 본 permit 결제가 실패한 경우 하나이고, 이때 결제 페이지는 정확한 금액 승인으로 넘어감.

   결제 페이지는 유저가 결제 버튼을 누를 때 이 확인을 하고, 지갑에 트랜잭션이나 batch 전송을 요청하기 직전마다 다시 함. 지갑의 확인 창은 몇 분씩 열려 있을 수 있고 그동안 receiver, order, 체인 상태가 바뀔 수 있기 때문. 확인할 때마다 결제 페이지는 먼저 엔진에 receiver 확인을 요청함. 엔진이 응답하면 결제 페이지는 다음에 보낼 지갑 요청을 만들고, 그 요청이 결제면 방금 받은 receiver 확인을 넣음. 결제 버튼을 누를 때는 다음에 보낼 요청이 없으므로 아무것도 만들지 않음. 그다음 읽기 요청 두 개를 동시에 보냄. 노드에 보내는 읽기 batch 하나, 지갑의 네트워크를 읽는 요청. 각 읽기 요청은 10초가 지나면 끝남. 그때까지 응답이 없는 읽기 요청이 있으면 결제 페이지는 결제를 멈추고 다시 시도 버튼을 보여 줌. 응답 중에서는 체인에 있는 이 order의 결제가 가장 먼저이고, 다음이 노드의 나머지 이유, 그다음이 엔진의 응답, 그다음이 receiver 확인이 얼마나 오래됐는지, 그다음이 결제 버튼을 누를 때만 보는 확인할 시간이 남았는지, 마지막이 지갑의 네트워크. 그래서 확인할 때 노드가 이 order의 결제를 보여 주면, 결제 페이지는 유저를 새 order로 보내지 않음. 새 order로 가면 유저가 두 번 결제할 수 있기 때문. 체인에 이미 이 order의 결제가 있으면 결제 페이지는 그 사실을 알리고 엔진이 그 결제를 확인할 때까지 기다림.

   batch, permit 결제, 정확한 금액 승인 뒤의 결제는 각각 가장 새 receiver 확인을 담음. 가장 새 receiver 확인은 그 요청 바로 전에 한 확인에서 받은 것. 결제 페이지는 더 오래된 receiver 확인을 담은 결제가 지갑에 가지 않게 막음. 확인은 결제 페이지 노드의 최신 블록 시간이 receiver 확인의 시각보다 0초에서 40초 늦을 때만 통과함. 엔진은 자기가 저장한 최신 블록이 30초보다 오래되지 않았을 때만 order를 만들고, receiver 확인의 시각을 그 블록보다 10초 이르게 잡음. 그래서 30에 10을 더해 40. 결제 페이지는 엔진이 방금 만든 order를 결제할 수 있고, 유저에게는 120초 중 나머지 80초 이상이 확인할 시간으로 남음. 0초에서 40초 범위를 벗어나면 엔진의 체인 reader가 뒤처졌거나 결제 페이지의 노드가 엔진보다 뒤처진 것. 이때 결제 페이지는 다시 시도 버튼과 함께 "The receiver of this order could not be confirmed for the chain's current time."을 보여 줌.

   지갑의 결제 요청이 열려 있는 동안 결제 페이지는 유저가 지갑에서 확인할 수 있는 남은 시간을 초 단위로 보여 줌. 안내는 "Confirm the payment in your wallet within N seconds."이고, N은 1초마다 줄어듦. 남은 시간은 두 체인 시간 중 이른 쪽보다 6초 앞에서 끝남. 하나는 receiver 확인의 120초가 끝나는 시각, 다른 하나는 order의 deadline에서 여유 시간을 뺀 시각. 6초는 확인한 결제가 블록에 들어갈 시간. 결제 페이지는 노드가 준 최신 블록 시간에, 그 읽기 뒤로 브라우저 시계가 센 시간을 더해서 체인 시간을 셈. 남은 시간이 없으면 "The time to confirm this payment has run out: a confirmation now fails on chain and costs the network fee. Reject the request in your wallet, then reload this page to pay."를 보여 줌. 결제 페이지는 지갑에 보낸 요청을 되돌릴 수 없음.

   결제 버튼을 누를 때는, 읽기 요청 두 개가 모두 끝난 시점에 확인할 시간이 남아 있지 않으면 결제 페이지는 거기서도 멈춤. 결제 페이지는 확인할 때 노드와 동시에 지갑의 네트워크를 읽으므로, 지갑은 그 요청 하나만 받고 서명이나 전송 요청은 받지 않음. 서명이나 전송을 요청하기 직전마다 결제 페이지는 가장 최근 확인을 기준으로 그 순간의 남은 시간을 다시 셈. 남은 시간이 없으면 거기서 멈추고 지갑에 아무것도 요청하지 않음. 지갑이 늦게 답하면 확인에서 노드를 읽은 뒤에 시간이 다 갈 수 있고, permit 서명은 자기 확인이 따로 없으므로 남은 시간을 결제 버튼을 누를 때의 확인부터 셈. order의 deadline에서 여유 시간을 뺀 시각이 먼저 오면, 결제 페이지는 deadline의 마지막 안내 "The time to pay this order has run out. Go back to the app for a new order."를 다시 시도 버튼 없이 보여 줌. receiver 확인의 120초가 먼저 끝나면 "The receiver of this order could not be confirmed for the chain's current time."을 다시 시도 버튼과 함께 보여 주고, 다시 시도는 새 receiver 확인을 받음. 0초에서 40초 범위 안의 확인이면 receiver 확인이 끝날 때까지 80초 이상 남으므로, 그런 확인에서 시간이 다 되는 경우는 deadline 쪽뿐.

   연결할 때 결제 페이지는 다른 네트워크에 있는 지갑에 order의 체인으로 바꾸라고 요청하고, 확인할 때마다 지갑의 네트워크를 다시 읽음. 네트워크를 바꾸지 않거나 10초 안에 자기 네트워크를 알려 주지 않는 지갑은 거부하고 다시 시도 버튼을 보여 줌. 유저가 지갑에서 네트워크 변경을 거절한 경우는 예외.

   남는 틈은 하나. 지갑의 확인 창이 열려 있는 동안에는 결제 페이지가 아무것도 확인할 수 없음. 그래서 그 사이에 receiver가 바뀐 뒤 유저가 지갑에서 확인을 눌렀고 그 결제가 receiver 확인의 시각부터 체인 시간으로 120초 안에 들어가면, 결제는 옛 receiver로 감. receiver 확인의 시각은 엔진이 receiver를 읽을 때 저장해 둔 최신 블록보다 10초 이르므로, 그런 결제는 그 블록 뒤로 체인 시간 110초 안에 들어감. 그보다 늦은 결제는 체인에서 실패하고, 유저는 그 결제의 네트워크 수수료만 냄.

   지갑이 결제를 보낸 뒤 결제 페이지는 엔진을 2초마다 읽고, 엔진이 결제됐다고 응답할 때만 order를 결제 완료로 표시함. 읽을 때마다 결제 페이지는 실패도 확인함. 결제 트랜잭션이면 노드의 receipt를, batch면 지갑이 알려 주는 batch 상태를 봄.

   지갑은 받은 요청을 보낸 뒤에 그 요청에 에러로 응답할 수도 있음. 그래서 지갑이 전송 요청에 유저의 거절도 아니고 permit으로 넘어가는 batch 거부도 아닌 에러로 응답하면, 결제 페이지는 그 에러를 보여 주고 결제가 이미 보내졌을 수도 있다고 알림. 결제 페이지는 엔진을 2초마다 계속 읽음. 엔진을 읽을 때마다 결제 컨트랙트에서 order의 payer도 읽고, 체인에 결제가 있으면 그 결제를 보여 줌. 다시 시도 버튼도 보여 주는데, 다시 시도는 다음 결제 방식부터 시작함. batch에서 이런 에러가 났으면 permit부터, permit 결제에서 났으면 정확한 금액 승인부터. 마지막 방식인 정확한 금액 승인은 항상 시도함. 새로고침하면 결제 페이지는 첫 번째 방식부터 다시 시작함.

   지갑이 분명하게 거절한 경우만 유저의 거절로 봄. 결제 페이지가 휴대폰 지갑에 결제 전송을 요청한 뒤 세션이 끊기거나 답이 분명하지 않으면, 결제가 이미 보내졌을 수도 있는 에러로 봄. 그래서 결제 페이지는 그때 아무것도 결제되지 않았다거나 유저가 요청을 거절했다고 말하지 않고, 체인을 계속 읽음. Base Account도 마찬가지. 전송 요청이 기다리는 동안 유저가 Base Account 창을 닫으면, 결제가 바로 전에 보내졌을 수도 있으므로 결제 페이지는 그것을 거절로 보지 않음. 결제 페이지는 체인을 계속 읽음.

   이 에러가 난 뒤로는 새로고침하기 전까지, 다른 이유로 결제가 멈출 때마다 결제 페이지는 그 경우의 안내와 다시 시도 버튼을 그대로 보여 주고, 앞서 보낸 결제가 아직 들어올 수 있다는 말을 그 안내 앞에 붙임. 이렇게 멈춰 있는 동안에도 결제 페이지는 엔진을 2초마다 읽고, 엔진을 읽을 때마다 결제 컨트랙트에서 order의 payer도 읽음. 그래서 앞서 보낸 결제가 들어오면 결제 페이지는 체인에 있는 결제나 결제 완료로 넘어가고, 결제한 유저에게 새 order를 받으라는 안내를 남겨 두지 않음.

   결제 페이지는 체인을 읽어서 이 order의 결제가 없다는 것을 확인한 뒤에만 결제된 것이 없다고 알림. 결제나 승인이 체인에서 실패했을 때, 그리고 승인이 60초 안에 체인에 올라오지 않았을 때 이렇게 알림. 그 읽기로 알 수 없으면 결제 페이지는 체인을 읽지 못했다고 알리고 다시 시도 버튼을 보여 줌.

   V1은 결제 페이지의 아래 한계를 받아들임.
   - 결제가 진행 중일 때 새로고침하거나 두 번째 탭을 열면 두 번째 결제가 나갈 수 있음. 컨트랙트가 그 결제를 거부하고, 유저는 그 결제의 네트워크 수수료를 냄. 결제가 보내졌는지 알 수 없는 지갑 에러가 난 뒤, 새로고침하지 않고 다시 시도해도 같은 일이 생길 수 있음.
   - 다시 시도의 지갑 요청이 열려 있는 동안 결제 페이지는 아무것도 읽지 않으므로, 그 사이에 앞서 보낸 결제가 들어오면 그 요청이 끝난 뒤에야 보임.
   - 새로고침하면 결제 페이지는 앞의 요청이 보내졌을 수도 있다는 것을 잊으므로, 새로고침 뒤에 결제가 멈추면 그 말을 하지 않고 그 결제를 계속 읽지도 않음.
   - 결제 페이지는 배포가 정한 노드 하나로 체인을 읽음. 그 노드가 뒤처졌거나 틀리면 컨트랙트가 거부할 결제를 결제 페이지가 진행할 수 있고, 유저는 그 결제의 네트워크 수수료를 냄.
   - 결제 페이지가 보여 주는 수수료는 178,172 gas(가장 비싼 pay 호출 하나의 가스)에 결제 페이지 노드가 주는 gas price를 곱한 값. Base의 L1 data fee는 빠져 있음.
   - 정확한 금액 승인 뒤에 결제가 이어지지 않으면, 그 승인은 order 금액만큼 결제 컨트랙트에 준 allowance로 남음. 컨트랙트는 자기를 호출한 지갑에서만 토큰을 옮기므로, 그 allowance는 유저 자신의 지갑에서 보낸 트랜잭션만 쓸 수 있음.
   - 유저가 확인해야 하는 지갑 요청에는 시간 제한이 없음.
   - 네트워크가 결제 트랜잭션을 드롭하면 결제 페이지는 order가 만료될 때까지 기다림. 새로고침하면 처음부터 다시 시작.
   - 결제 페이지는 interface가 USDC와 같은 토큰으로만 결제함. 확인할 때마다 토큰에서 읽는 함수(`paused()`, `isBlacklisted`, `balanceOf`, `allowance`, `nonces`, `name()`, `version()`, `DOMAIN_SEPARATOR()`) 중 하나라도 없는 토큰이면 모든 확인은 결제 페이지가 체인을 읽지 못했을 때와 똑같이 실패함.
   - 결제 컨트랙트는 receiver 확인의 120초를 체인 시간으로 세므로, Base의 sequencer가 블록을 만들지 않는 동안에는 그 120초가 실제 시계로는 더 길어짐.
   - 시간이 다 된 뒤에 지갑 요청을 확인한 유저는 결제 컨트랙트가 거부하는 결제의 네트워크 수수료를 낼 수 있음.
   - order의 deadline에서 여유 시간을 뺀 시각까지 6초가 안 남았을 때 결제 버튼을 누르면, 결제 페이지는 그래도 지갑에 네트워크를 읽는 요청 하나를 보내지만 서명이나 전송 요청은 보내지 않음.
   - 결제 페이지가 지갑에 원자적 batch를 요청하기 전에 노드는 그 batch를 실행해 보지 않음. 그래서 이 방식에서는 결제 컨트랙트가 batch를 거부하는데 결제 페이지의 읽기에 그 거부가 드러나지 않으면, 유저가 batch의 네트워크 수수료를 냄.
   - 결제 페이지의 order route와 receiver route에는 요청 수 제한도 캐시도 없으므로, receiver route가 주는 receiver 확인 하나마다 엔진의 서명 키가 한 번 서명함.
   - 엔진의 테스트는 Base Account 창을 직접 흉내 내므로, `https://keys.coinbase.com`의 실제 Base Account가 결제 페이지와 연결 페이지에 어떻게 답하는지는 아직 측정 전.
   - 엔진의 테스트는 WalletConnect relay와 휴대폰 지갑을 직접 흉내 내므로, 실제 WalletConnect relay와 실제 휴대폰 지갑이 결제 페이지와 연결 페이지에 어떻게 답하는지는 아직 측정 전.
   - Base Account는 엔진 origin의 브라우저 저장소에 연결을 남김. 연결 페이지는 이 연결을 끊지 않고, 결제 페이지도 order가 결제됐을 때만 끊음.
   - EIP-1193에서 에러 4100은 유저가 권한을 주지 않은 요청이라는 뜻뿐인데도, 어느 지갑에서 오든 결제 페이지는 지갑이 연결을 끊었다고 알리고 지갑 목록을 다시 보여 줌. 기능을 묻는 요청과 permit 서명에서도 그러므로, 거기서 매번 4100으로 답하는 지갑으로는 결제할 수 없음.

7. **지갑 연결.** 유저는 앱마다 지갑 하나를 자기 유저 ID에 연결할 수 있습니다.
   - 앱 서버가 엔진에 연결 페이지를 요청하고, 유저가 그 페이지를 엽니다.
   - 연결 페이지는 앱 하나와 유저 ID 하나에만 쓸 수 있고, 한 번만 쓸 수 있으며, 시간이 지나면 만료됩니다. 유효 시간은 배포 설정이고 기본값은 15분입니다. 정할 수 있는 범위는 1초부터 24시간까지.
   - 유저는 그 페이지에서 1회용 link challenge에 서명해서 그 지갑이 자기 것임을 증명합니다. 스마트 컨트랙트 지갑도 됩니다.
   - 연결 페이지는 결제 페이지와 같은 코드로 같은 지갑, 즉 브라우저에 있는 지갑 각각, Base Account, 그리고 운영자가 WalletConnect를 켜 둔 동안에는 WalletConnect로 연결하는 휴대폰 지갑을 보여 줌. 지갑 앱 링크는 보여 주지 않음. 브라우저에 지갑이 없으면 연결 페이지는 "No wallet answers in this browser. Connect Base Account, or open the link the app gave you in a browser with your wallet."을 보여 줌. 연결 페이지는 엔진이 서명을 검증하는 체인을 Base Account의 유일한 체인으로 지정함. 연결 페이지는 지갑을 찾거나 Base Account 파일을 불러오기 전에 자기 주소에서 1회용 토큰을 뺌. Base Account 파일이 페이지의 주소 전체를 Base Account 창으로 보내기 때문. 브라우저는 각 페이지가 불러온 주소의 기록도 남기고, 페이지의 코드는 그 기록을 읽을 수 있음. 그래서 연결 페이지는 토큰을 탭의 session storage에 넣고, 토큰을 뺀 같은 주소로 자기를 다시 불러옴. 새 페이지는 토큰을 메모리로 가져오고 session storage에서 지움. 그래서 실행 중인 페이지의 기록에는 토큰이 없음.
   - 휴대폰 지갑이 WalletConnect로 연결되면 연결 페이지는 그 지갑의 주소 전체를 보여 주고, 사용자의 지갑이 맞는지 물음. 페이지는 사용자가 "Yes, this is my wallet"을 누른 뒤에만 엔진에 메시지를 요청하고, 보여 준 그 주소로 서명하고 post함. "No, not mine"을 누르면 연결을 끊고, 엔진에는 아무것도 보내지 않고, 사용자가 다시 시도할 수 있게 둠. 시간 제한도, 휴대폰의 응답도 그 클릭을 대신하지 않음. 이 질문을 두는 이유: QR 코드를 본 누구든, 예를 들어 공유 화면으로 본 사람이 먼저 연결을 승인할 수 있음. 질문이 없으면 그 사람의 지갑이 연결되고, 그 뒤 사용자에게 오는 모든 송금이 그 사람에게 감.
   - 새 지갑을 연결하면 기존 지갑을 대체합니다.
   - 지갑 연결이 바뀔 때마다 엔진은 앱 서버에 `wallet_linked` 메시지를 보냅니다. 메시지에는 이전 주소와 새 주소가 들어 있습니다.

8. **유저 간 송금.** 앱 서버는 "유저 A가 유저 B에게 USDC를 보낸다"는 요청을 할 수 있습니다.
   - 송금도 구매와 같은 컨트랙트를 거칩니다. receiver 주소는 유저 B가 연결해 둔 지갑입니다.
   - 송금 결제 페이지는 유저가 결제하기 전에 receiver 주소를 보여 줍니다.
   - 유저 B가 연결한 지갑이 없으면 요청을 거부합니다.
   - receiver 주소는 order에 서명할 때 정해짐. 나중에 유저 B가 새 지갑을 연결해도 바뀌지 않음. 그때는 엔진이 그 order의 receiver 확인에 서명하지 않으므로 결제 페이지가 결제를 거부함. 결제 컨트랙트도 그 결제를 거부함. 예외는 변경 전에 엔진이 receiver를 읽고 준 receiver 확인을 담고 그 확인의 120초 안에 들어간 결제(6번 항목).
   - order를 만드는 사이에 유저 B가 다른 지갑을 연결하면 엔진은 order를 저장하지 않고 503 `wallet_link_changed`로 응답. 앱 서버는 같은 요청 ID로 요청을 다시 보냄.
   - 자기 자신에게는 송금할 수 없습니다.
   - 유저끼리 물건과 USDC를 맞바꾸는 거래는 V1 범위 밖입니다.

9. **결제 확인.** 엔진은 서로 독립된 노드 제공자 두 곳에서 체인을 읽고 컨트랙트가 남긴 기록을 order와 맞춰 봅니다.
   - 결제 기록은 order와 맞을 때만 그 order의 결제로 인정합니다. order가 서명된 결제 컨트랙트에서 나온 기록이어야 하고, order의 서명된 조건을 담고 있어야 하고, 같은 트랜잭션이 정확히 order 금액만큼의 토큰을 payer에서 receiver로 옮겨야 합니다. 조건은 맞는데 그 토큰 전송이 없으면, 엔진은 운영자에게 알리고 앱에 `payment_held` 메시지를 보냅니다. 이 order는 paid가 아니고, 그 결제 기록이 남아 있는 동안에는 deadline 이유로 만료되지도 않습니다. 그래서 이미 움직였을 수 있는 돈에 대해 유저가 다시 결제하라는 안내를 받는 일이 없습니다. order의 결제 컨트랙트에서 나온 결제 기록이 order ID는 같은데 조건이 다르면 그 order를 끝냅니다(10번 항목).
   - 맞는 결제의 블록 시간이 deadline을 지났어도 결제로 인정하고, 엔진은 운영자에게 알립니다. 컨트랙트가 거부했어야 하는 결제이기 때문입니다.
   - 엔진은 이미 본 블록도 다시 확인합니다. 노드가 틀린 답이나 뒤처진 답을 주더라도 그것 때문에 결제가 확인된 것으로 처리되면 안 되기 때문입니다.
   - 엔진은 order를 만료 처리하기 전에, 만료를 판단한 safe 블록 기준으로 컨트랙트에 저장된 그 order ID의 paid 기록을 두 제공자에서 읽습니다. payer가 있는데 그 컨트랙트에서 나온 그 order ID의 live 결제 기록이 엔진에 없으면, order를 만료시키지 않고 그 컨트랙트의 이벤트를 다시 가져옵니다. 두 번째로 가져와도 결제 이벤트가 없으면 order는 waiting으로 두고 운영자에게 알립니다. 그래서 결제를 빠뜨리고 답한 제공자 때문에 order가 만료되는 일이 없습니다. 한 제공자가 어떤 order의 paid 기록을 돌려주지 못하거나 엔진이 읽을 수 없는 형태로 돌려주면, 엔진은 그 order를 그 폴링에서 만료시키지 않고 이후 폴링에서 다시 읽으며, 다른 order는 이어서 처리.
   - 엔진은 두 제공자의 답이 같으면 그 블록을 바로 저장. 저장한 블록의 헤더로 보면 결제 컨트랙트의 결제가 있을 수 있는데 두 제공자가 돌려준 그 블록의 이벤트에 결제가 없으면, 엔진은 그런 블록을 최근 것부터 100개까지 기억하고 1초, 3초, 10초 뒤에 두 제공자에게 그 블록의 이벤트를 다시 요청. 그때 두 제공자가 모두 보여 주는 결제는 다른 결제와 똑같이 저장하고 반영. 기억한 블록은 메모리에만 있어서 재시작하면 사라지고, 그런 결제는 만료 전 paid 기록 확인에서 찾음.
   - 엔진은 두 제공자가 같은 블록 내용을 보여 줄 때만 `paid`, `finalized`, `expired`를 보냅니다. 두 답이 다르거나 한쪽에 연결이 안 되는 동안에는 메시지를 보류하고 운영자에게 알립니다.

10. **앱에 보내는 메시지.** 엔진은 order 상태가 바뀔 때마다, 이미 결제된 order에 두 번째 결제가 보일 때, 결제가 보류될 때, 그리고 지갑 연결이 바뀔 때마다(7번 항목) 앱 서버에 메시지를 보냅니다.

    order 메시지는 여섯 종류이고, 지갑 메시지 `wallet_linked`가 하나 더 있습니다(7번 항목).

    | 메시지 | 언제 보내는가 | 권장 사항 |
    |---|---|---|
    | `paid` | 맞는 결제가 Base 블록에 들어갔을 때. 결제 후 몇 초 안에 옴. | 일반 구매는 이때 order의 유저에게 지급. 메시지의 payer 주소를 기준으로 지급하면 안 됨. 서명된 조건을 가진 사람은 누구나 그 order를 결제할 수 있기 때문 |
    | `finalized` | 결제가 담긴 블록을 이더리움이 finalize했을 때(더 이상 뒤집히지 않는 상태). 우리 Base Sepolia 측정에서는 결제 후 약 21분. | 비싼 구매는 이때, 앱의 API 키로 API에서 order를 조회해 확인한 뒤 지급 |
    | `reversed` | `paid`인 order의 결제가 finalize되기 전에 reorg로 사라졌고, order에 맞는 다른 결제가 없을 때. order는 waiting으로 돌아감. | |
    | `expired` | 이유 둘 중 하나와 함께 보냄. deadline: order의 조건을 담은 live 결제 없이 deadline이 지났고, deadline을 지난 블록이 safe(블록 내용이 이더리움에 올라간 상태)가 됐을 때. 시간은 블록 시간 기준. Base Sepolia 측정 1회에서는 deadline 뒤 약 40초. order ID 사용됨: order의 결제 컨트랙트에서 safe 블록 안의 결제가 이 order의 ID를 다른 조건으로 담고 있어서, 그 컨트랙트가 진짜 결제를 거부하게 됐을 때. 운영자에게도 알림. | 유저에게 새 order는 이 메시지를 받은 뒤에만 제안 |
    | `duplicate_payment` | 이미 결제된 order의 두 번째 결제가 체인에 보였을 때. 메시지에 두 결제가 모두 들어 있음. | 두 결제 중 하나를 직접 환불 |
    | `payment_held` | 결제 컨트랙트는 이 order의 결제를 알렸는데, 토큰이 정확한 금액을 payer에서 receiver로 옮기지 않았을 때. 이 order는 paid가 아니고, 그 결제가 남아 있는 동안에는 deadline 이유로 만료되지도 않음. 운영자에게도 알림. | 지급하지 말고, 유저에게 새 order도 제안하지 말 것. 트랜잭션과 receiver에 실제로 들어온 금액을 확인한 뒤 유저와 직접 정리 |

    순서가 뒤집힐 수 있습니다.
    - `expired`나 `reversed`가 간 뒤에도, 맞는 결제가 체인에 보이면 `paid`가 다시 갈 수 있습니다. 예를 들어 결제가 들어 있던 블록이 reorg(체인이 최근 블록을 다른 블록으로 바꾸는 일)로 사라지고 새 블록들에도 그 결제가 없어서 `reversed`가 갔는데, 같은 결제가 deadline 전의 다음 블록에 들어가서 `paid`가 다시 가는 경우입니다.

    전달 규칙은 이렇습니다.
    - 모든 메시지는 앱의 웹훅 시크릿으로 서명하고 고유한 이벤트 ID를 붙입니다.
    - 모든 order 메시지에는 그 order의 요청 ID가 들어 있어서, 앱은 자기 기록과 바로 맞춰 볼 수 있습니다.
    - 메시지 본문은 메시지를 만들 때 고정되므로, 재시도할 때마다 같은 본문을 보냅니다.
    - 엔진은 앱 서버가 받았다고 응답할 때까지 메시지를 다시 보냅니다. 처음 약 3일은 백오프 일정을 따르고, 그 뒤로는 하루에 한 번씩 보냅니다. 그래서 같은 메시지가 두 번 이상 도착할 수 있습니다.
    - 이벤트 ID는 같은 메시지가 여러 번 전달된 것만 걸러 냅니다. 앱은 이미 처리한 이벤트 ID의 메시지를 무시합니다.
    - 메시지는 순서가 바뀌어 도착할 수 있습니다. order 메시지마다 order의 상태와 order별 순번이 들어 있습니다. 앱은 order마다, 지금까지 받은 메시지 중 순번이 가장 큰 메시지의 상태를 저장합니다.
    - 앱은 order마다 지급했는지를 기록합니다. 저장된 상태가 paid나 finalized이고 아직 지급하지 않았으면 한 번 지급합니다. 같은 order에 나중에 `paid`나 `finalized`가 와도 더 지급하지 않습니다.
    - 그 order에서 순번이 가장 큰 메시지가 `reversed`이면, 앱은 구매를 회수할지 정합니다. 회수하면 그 order를 지급하지 않은 것으로 표시하고, 그러면 나중에 오는 `paid`에 다시 지급합니다.
    - 웹훅 시크릿이 새면 누구든 메시지를 위조할 수 있습니다. 비싼 구매를 지급하기 전에 앱은 자기 API 키로 API에서 order를 조회해 상태를 확인합니다.
    - `wallet_linked` 메시지에는 유저 ID, 이전 주소, 새 주소, 새 지갑을 증명한 시각이 들어 있습니다. 앱은 시각이 가장 늦은 메시지를 따르면 됩니다.
    - `paid`와 `finalized` 메시지에는 결제한 지갑 주소가 들어 있습니다. 결제 페이지 링크를 가진 사람은 누구나 결제할 수 있으므로, 누가 냈는지가 중요한 앱은 이 주소를 직접 비교합니다.

11. **이력.** 엔진은 체인에서 본 모든 결제와 모든 order 변경을 기록으로 남깁니다.
    - 이 기록은 append-only입니다. 추가만 하고 수정하거나 지우지 않으며, 영구히 보관합니다.
    - 앱은 order 하나를 조회하거나 유저별 order 목록을 볼 수 있습니다.

## 비기능 요구사항

- **Non-custodial.** 엔진은 유저의 돈도, 개발자의 돈도, 누구의 지갑 키도 보관하지 않습니다. 그래도 엔진이 가진 비밀 중에 돈에 영향을 줄 수 있는 것이 두 가지 있습니다. 서명 키와 앱마다 있는 웹훅 시크릿입니다. 웹훅 시크릿이 새면 누구든 그 앱에 가짜 메시지를 보낼 수 있고, 앱은 일어나지 않은 결제에 지급할 수 있습니다. 웹훅 시크릿은 암호화해서 저장하고, 암호화 키는 DB 밖에 둡니다.
- **서명 키 보관.** 서명 키는 기본적으로 클라우드 키 서비스 안에 있고 엔진 서버로 나오지 않습니다. 엔진은 order마다 digest를 서비스에 보내고 서명을 돌려받습니다. 클라우드 계정이 없는 운영자는 엔진이 시작할 때 푸는 암호화된 키 파일을 쓸 수 있습니다. 엔진은 테스트 체인, 곧 로컬 anvil 체인과 Base Sepolia에서만 평문 키를 받습니다. 이 범위를 넓히는 설정은 없습니다.
- **중복 효과 없음.** 같은 요청이나 메시지가 여러 번 들어와도 효과는 한 번만 생깁니다. 다시 보낸 order 요청은 같은 order를 돌려줍니다. 컨트랙트는 order마다 결제를 한 번만 받습니다. 엔진 프로세스 두 개가 같은 상태 변경을 시도해도 변경은 한 번만 적용됩니다. 다시 보낸 메시지는 이벤트 ID가 같습니다.
- **제공자 장애.** 노드 제공자 한 곳이 틀린 답을 줘도 엔진은 잘못된 메시지를 보내지 않습니다. `paid`, `finalized`, `expired`는 모두 두 제공자가 일치해야 나가기 때문입니다. 한 곳에 연결이 안 되면 그 메시지들은 연결이 돌아오거나 운영자가 제공자를 바꿀 때까지 멈춥니다.
- **체인 장애.** reorg로 결제가 사라지면 `reversed` 메시지를 보냅니다. 체인이 멈췄다가 다시 돌아도 늦은 결제는 생기지 않습니다. 컨트랙트가 deadline이 지난 결제를 거부하기 때문입니다.
- **감사 가능성.** 모든 상태 변경을 기록하고, 기록은 절대 수정하지 않습니다.
- **앱 격리.** 각 앱은 자기 데이터만 봅니다. 모든 HTTP 요청에서 엔진의 쿼리뿐 아니라 DB가 직접 이를 강제합니다.
- **확장성.** 체인과 토큰을 모든 곳에 명시하므로, 체인이나 토큰을 추가하는 일은 설정 변경과 컨트랙트 배포로 끝납니다.
- **분리.** 체인을 읽는 코드와 컨트랙트 코드는 앱별 로직에 의존하지 않습니다.
- **테스트.** 컨트랙트는 Foundry로 테스트하고 fuzz 테스트를 포함합니다. 통합 테스트는 reorg를 일부러 일으킬 수 있는 로컬 체인에서 돌립니다. 한 앱이 다른 앱의 데이터를 절대 읽을 수 없다는 것을 증명하는 테스트도 둡니다. 엔진이 호스팅하는 페이지의 스크립트 테스트도 포함.
- **운영자 runbook.** [runbook.ko.md](runbook.ko.md)에 운영자가 엔진을 돌리는 법(명령, 설정, 엔진이 시작 전에 하는 확인)이 있음. USDC가 pause되거나, Circle이 주소를 blacklist에 올리거나, 두 노드 제공자의 답이 다르거나, 서명 키가 새거나, 엔진이 알림을 보낼 때 운영자가 보는 것과 할 일도 그 문서에 있음.

## V1 범위 밖

- 유저 간 마켓플레이스, 거래, 경매.
- 자체 인앱 코인, 자체 체인, MEV 보호, ZK 증명.
- 랜덤 루트와 확률 시스템.
- Custodial 잔액과 지갑(엔진이 유저 돈을 대신 맡아 두는 방식).
- 인벤토리(유저가 무엇을 갖고 있는지 적은 기록).
- 아이템 목록, 가격, 장바구니. 앱이 각자 관리하고, 엔진에는 구매마다 금액 하나만 보냅니다.
- 구독과 예약 결제. 모든 결제는 유저가 자기 지갑에서 직접 확인해야 합니다.
- 유저 대신 가스비를 내 주는 기능. V1 다음의 첫 번째 업그레이드로 계획하고 있습니다. 운영자가 가스비를 먼저 내고, 유저는 그 가스비보다 훨씬 큰 USDC 수수료를 운영자에게 추가로 냅니다.
- 공개 가입, 과금, 플랫폼 수수료.
- 환불. 엔진이 돈을 보관하지 않기 때문입니다.
- 컨트랙트를 거치지 않고 개발자 지갑으로 바로 보낸 결제.
- 서버가 아예 없는 앱.

## 결정 사항

| # | 결정할 것 | 선택 | 이유 |
|---|---|---|---|
| 1 | "유저끼리 USDC를 주고받는다"의 의미 | 엔진이 돕는 지갑 간 직접 송금 | 구매 흐름을 그대로 다시 쓸 수 있고, 엔진이 돈을 보관하지 않습니다. |
| 2 | 결제를 order에 연결하는 방법 | order ID를 기록하는 작은 결제 컨트랙트 | 체인 위에서 결제와 order가 정확히 맞고, non-custodial을 유지합니다. |
| 3 | 유저가 토큰 사용을 승인하는 방식과 가스비 부담 | 원자적으로 도는 batch 트랜잭션, 안 되면 permit, 그것도 안 되면 정확한 금액 승인. 가스비는 유저가 냅니다. | 클릭 수가 가장 적습니다. batch와 permit은 결제가 되면 남는 승인이 없습니다. 다른 사람이 그 order를 먼저 결제하면 이미 제출된 permit 때문에 order 금액만큼의 승인이 남고, 이 승인은 유저 자기 지갑이 보낸 트랜잭션만 쓸 수 있습니다. 정확한 금액 승인은 유저가 승인 단계 뒤에 멈추면 order 금액만큼의 승인이 남습니다. |
| 4 | 결제가 끝났다고 보는 시점 | `paid`, `finalized`, `reversed`, `expired` 메시지 | 일반 구매는 몇 초 안에 지급할 수 있고, 비싼 구매는 더 강한 보장을 기다릴 수 있습니다. |
| 5 | order를 만드는 주체 | 앱 서버만 | 비밀을 지킬 수 있는 것은 서버뿐이고, 앱 규칙은 앱이 계속 쥡니다. |
| 6 | 금액이 틀린 결제, 늦은 결제, 중복 결제 | 엔진이 서명한 order를 보고 컨트랙트가 거부 | 거부된 결제는 돈이 아예 움직이지 않으므로 보통은 환불할 일이 없습니다. 컨트랙트 버그로 두 번째 결제나 금액이 모자란 결제가 통과하면, 엔진이 그 사실을 알리고 개발자가 직접 환불합니다. |
| 7 | 엔진을 운영하는 주체 | 여러 앱을 맡을 수 있게 만들되, 각자 self-hosting | 데이터 모델을 처음부터 제대로 잡고, 공개 서비스 운영은 나중으로 미룹니다. |
| 8 | 구매에 담기는 것 | 정확한 금액, 유저 ID, 요청 ID로 보내는 앱 자체의 ID. 엔진에는 아이템 목록이 없음 | 가격과 상품 목록은 앱의 몫이고, 엔진은 결제만 맡습니다. |
| 9 | 유저당 지갑 수 | 앱마다 연결 지갑 하나. 다시 연결하면 대체 ([ADR 0001](adr/0001-one-wallet-link-per-user.ko.md)) | 모든 송금의 receiver가 정확히 하나로 정해집니다. |
| 10 | 메시지 순서 | 보장하지 않음. 메시지마다 order 상태와 순번을 담음 | Stripe, Standard Webhooks와 같은 방식이고, 실패 중인 메시지가 뒤 메시지를 막지 않습니다. |
| 11 | 엔진이 `expired`를 보내는 시점 | deadline을 지난 블록이 safe(블록 내용이 이더리움에 올라간 상태)가 된 뒤 | 앱이 유저에게 다시 사라고 한 뒤에 최신 블록 reorg로 deadline 안의 결제가 되살아나는 일을 막습니다. |
| 12 | 엔진이 payout 지갑을 믿는 방법 | 그 지갑이 1회용 메시지에 서명. 변경은 운영자만 가능 | 오타나 유출된 API 키 때문에 구매 대금이 개발자가 갖고 있지 않은 주소로 가는 일을 막습니다. |
| 13 | 지갑 연결 페이지를 쓸 수 있는 범위 | 앱 하나, 유저 ID 하나, 한 번, 기본 15분. 연결이 바뀔 때마다 앱에 메시지를 보내고, 송금 결제 페이지에 receiver 주소를 표시 | 유출된 페이지 주소는 몇 분 안에 못 쓰게 되고, 잘못된 연결이 모른 채로 남지 않습니다. |
| 14 | receiver 지갑이 바뀐 열린 order | 결제 컨트랙트는 receiver 확인(order의 receiver가 지금도 맞다는 엔진의 서명)이 있는 결제만 받고, 그 확인은 확인 시각부터 체인 시간으로 120초 동안만 받음. 결제 페이지는 결제 버튼을 누를 때와 지갑에 전송을 요청하기 직전마다 엔진에 새 receiver 확인을 요청함. 엔진은 더 이상 맞지 않는 receiver에는 서명하지 않음. | 엔진이 order에 서명한 뒤에도 receiver는 바뀔 수 있음. 앱이 payout 지갑을 바꾸거나 유저가 다른 지갑을 연결하는 경우. 옛 지갑을 도난당해서 바꾸기도 함. 서명된 조건은 deadline까지 옛 지갑을 그대로 담고 있음. 예를 들어 유저 B가 지갑을 도난당해서 체인 시간 12:03:00에 새 지갑을 연결함. 유저 A의 결제 페이지는 12:02:50에 지갑에 요청하기 바로 전에 유저 B에게 가는 송금의 receiver 확인을 받았음. 그때 엔진이 저장한 최신 블록의 시간이 12:02:49였으므로 확인 시각은 12:02:39. 12:04:33에 결제 페이지는 유저 A에게 확인할 시간이 끝났다고 알림. 그래도 유저 A가 확인해서 결제가 12:05:00에 들어가면 결제 컨트랙트가 거부하고, 유저 A는 네트워크 수수료만 냄. 12:04:39까지 들어간 결제는 그래도 도난당한 지갑으로 감. 12:03:00 뒤의 확인에서는 엔진이 receiver 확인에 서명하지 않고, 결제 페이지는 유저 A를 앱으로 돌려보냄. 결제마다 엔진의 새 서명이 필요하므로, 엔진이 응답하지 못하는 동안에는 결제가 시작되지 않음(6번 항목). |
| 15 | 엔진이 믿는 노드 제공자 수 | 독립된 제공자 두 곳. `paid`, `finalized`, `expired`는 둘이 일치해야 발송 | 결제를 숨기거나 꾸며내는 제공자 한 곳 때문에 유저나 개발자가 돈을 잃는 일이 없습니다. 정상 제공자 사이의 측정된 지연은 중앙값 0입니다. |
| 16 | 서명 키를 두는 곳 | 기본은 클라우드 키 서비스, fallback은 암호화된 키 파일. 평문 키는 테스트 체인에서만 허용 | 키가 엔진 서버에 없으므로 서버가 뚫려도 키를 복사해 갈 수 없습니다. |
| 17 | 문서와 API에서 tenant와 그 안의 사람을 부르는 이름 | 앱, 앱 서버, 유저, 유저 ID | 엔진은 인앱 결제를 받는 모든 앱을 위한 것이고, 게임은 앱의 한 종류입니다. |
| 18 | 유저가 휴대폰 지갑 앱으로 결제하는 방법 | WalletConnect, 기본은 꺼짐. 운영자가 WalletConnect 패키지의 정해진 파일 하나를 받고, WalletConnect의 라이선스에 동의하고, project ID를 받아서, 둘을 엔진에 줌. 엔진은 시작할 때 파일의 SHA-256을 확인하고 자기 origin에서 그 파일을 줌. | WalletConnect의 라이선스가 오픈소스가 아니므로 엔진 저장소에 WalletConnect 코드를 담을 수 없음. 배포를 운영하는 운영자가 WalletConnect의 약관과 Reown의 한도를 받아들임. SHA-256 덕분에 엔진 origin의 외부 코드는 엔진 자체 코드가 바뀔 때만 바뀜. 결제 요청 뒤에 세션이 끊기거나 답이 분명하지 않아도 거절로 보지 않으므로, 결제했을 수도 있는 유저를 새 order로 보내는 일이 없음. |

## 부록: 구현 메모 (Claude 참고용)

- 서명 order: order ID(`bytes16`, UUID 원본 바이트, [ADR 0003](adr/0003-bytes16-onchain-order-id.ko.md) 참고), 토큰, 금액(최소 단위, USDC는 소수점 6자리), receiver 주소, deadline에 대한 EIP-712 타입 데이터. 체인 ID와 컨트랙트 주소는 표준 EIP-712 domain(`name`, `version`, `chainId`, `verifyingContract`)에 들어감. 구매와 송금에 같은 구조체 사용. 선례는 Coinbase Commerce onchain payment protocol. 운영자가 transfer intent마다 서명하고 `Transfers.sol`이 검증.
- deadline: 엔진이 처리한 가장 최신 블록(그 체인에서 가장 높은 저장된 블록 지문)의 `timestamp` + `ORDER_TTL`(기본 15분), unix 초 정수로 저장. 서버 시계는 쓰지 않음. 컨트랙트는 `block.timestamp <= deadline`이면 허용. 엔진은 두 제공자의 `safe` 태그 번호 중 낮은 쪽 이하에서 처리한 가장 최신 블록의 시간이 `> deadline`이고, order의 조건을 담은 live 결제 기록이 없고, 저장된 payer 확인까지 통과할 때 deadline 이유로 order를 만료 처리. 저장된 payer 확인은 그 블록에서 두 제공자로 `eth_call`한 `paidBy(orderId)`가 zero address이거나, 그 컨트랙트에서 나온 그 order ID의 live 결제 기록을 엔진이 이미 갖고 있으면 통과. order마다 답을 따로 봄. 한 제공자가 어떤 order의 `paidBy` 호출에 실패했거나 주소 하나의 ABI 인코딩과 정확히 같지 않은 바이트로 답하면, 엔진은 `provider_unreachable`이나 `stored_payer_unreadable` 알림을 내고 그 order를 그 폴링에서 만료시키지 않으며 이후 폴링에서 다시 읽음. 그동안 다른 due order는 이어서 처리. 두 제공자의 payer가 서로 다르면 `providers_disagree` 알림을 내고 order는 만료되지 않음. 두 제공자가 0이 아닌 같은 payer를 돌려주는데 엔진에 그런 기록이 없으면, order를 만료시키지 않고 order를 만든 블록부터 시간이 deadline 안인 마지막 저장된 블록까지 그 컨트랙트의 `OrderPaid` 로그를 다시 가져옴. 이 두 번째 가져오기는 `REFETCH_WINDOW_BLOCKS`(1,000블록) 단위 구간으로 요청하고, 폴링 한 번에 최대 `MAX_REFETCH_ORDERS_PER_POLL`(20)개 order, `MAX_REFETCH_WINDOWS_PER_POLL`(100)개 구간까지. 폴링의 첫 order는 항상 넣으므로, 범위 하나만으로 그보다 많은 구간이 필요한 order는 그 order만 한 폴링에서 가져옴. 다음 폴링은 두 번째 가져오기가 빼놓은 첫 order부터 이어감. 찾은 블록은 두 제공자가 같은 블록들을 찾았고 그 블록의 저장된 해시가 찾은 해시와 같을 때만 쓰고, 무엇이든 저장하기 전에 그 블록의 로그를 해시 기준으로 두 제공자에서 다시 읽음. 다시 가져와도 없으면 order는 waiting으로 두고 운영자에게 알림. `stored_payer_without_payment_event` 알림에는 두 번째 가져오기가 결제를 찾아 저장했는지가 나오고, 결제를 못 찾는 동안 확인이 도는 폴링마다 알림이 반복됨. deadline이 지났고 order ID가 다른 조건으로도 쓰인 order는 `deadline`과 `order_id_used` 중 어느 이유로든 만료될 수 있음. 엔진은 그 order ID가 다른 조건으로 쓰인 결제 기록을 처리하는 폴링에서 `order_id_used_with_other_terms` 알림을 냄.
- 결제 마감 여유: `PAY_CUTOFF_SECONDS`, deadline까지 남은 시간이 이 값보다 짧아지면 결제 페이지가 더 이상 결제를 받지 않음. 클릭부터 블록까지 걸리는 시간을 재기 전까지 기본값은 0. 그때까지 결제 페이지는 deadline까지 결제를 받음. 결제 페이지의 order route(`GET /v1/checkout/{app_id}/{order_id}`)가 이 값을 `pay_cutoff_seconds`로 보내고, 확인할 때마다 `latest` 블록 시간에 이 값을 더한 시각이 deadline 이상이면 거부.
- order 생성: 요청 ID는 IETF `Idempotency-Key` header(draft-ietf-httpapi-idempotency-key-header)로 받음. 없으면 400, 다른 payload로 재사용하면 422. 첫 요청이 아직 처리 중일 때 같은 ID로 온 두 번째 요청은 첫 요청이 order를 저장할 때까지 기다렸다가 그 order를 받음. 그래서 409 응답은 없음. 재시도는 저장된 order의 지금 상태를 받음. 결제 뒤에는 `status`와 `payer`가 첫 응답과 다르고, id, 조건, 서명은 같음. 엔진은 body를 읽기 전에 API key를 확인하고 읽은 뒤에 한 번 더 확인하며, 16 KiB를 넘는 body는 413으로 거부. 구매 요청에는 `user_id`, `token`(`chain_id`와 컨트랙트 `address`), `amount`가 들어가고, `amount`는 0보다 큰 최소 단위 정수 문자열. 송금 요청도 같은 방식으로 토큰을 적음. 허용 목록에 없는 토큰과 0인 금액은 거부. 그 체인에 사용 중인 결제 컨트랙트가 없을 때, 엔진이 그 체인의 블록을 아직 하나도 저장하지 못했을 때, 엔진이 저장한 그 체인의 최신 블록이 DB 시계로 30초보다 오래됐을 때(`chain_reader_behind`), signer가 서명을 주지 않을 때, order에 서명하는 동안 앱의 payout wallet이 바뀌었을 때는 503으로 응답하고, 앱은 요청을 다시 보냄. 엔진은 그 블록이 얼마나 오래됐는지 두 번 확인함. 한 번은 order 조건을 읽는 트랜잭션에서 signer를 부르기 전, 또 한 번은 insert 트랜잭션에서 order 행을 insert하고 lock 대기까지 끝낸 뒤. 두 번째 확인에서 블록이 30초보다 오래됐으면 엔진이 그 행을 rollback. order가 이미 저장된 요청을 다시 보내면 블록이 얼마나 오래됐든 그 order를 받음. 블록 시간이 DB 시계보다 앞서 있으면 0초 지난 것으로 봄. 체인이 30초 넘게 블록을 만들지 않으면 그때부터 엔진이 그 체인의 다음 블록을 저장할 때까지 새 order를 받지 않음. 거부가 시작되기 전에 서명한 order는 엔진이 체인을 읽지 않게 된 뒤 잠깐만 결제될 수 있음. receiver route는 receiver 확인의 시각을 저장된 최신 블록보다 `RECEIVER_CHECK_BACKDATE`(10초) 이르게 잡음. 그래서 노드의 `latest` 블록이 그 블록보다 30초 넘게 지나면(확인이 40초 넘게 오래됨) 결제 페이지가 다시 시도 버튼과 함께 멈추고, 그 블록보다 110초 넘게 지난 결제(확인이 120초 넘게 오래됨)는 결제 컨트랙트가 거부함. 서명을 담은 응답을 보내기 전에 order 행을 commit. 이 트랜잭션은 `synchronous_commit`을 `on`으로 두므로, DB나 role의 기본값과 상관없이 commit이 디스크에 먼저 기록됨.
- API 키: prefix(`hk_`)가 붙은 고엔트로피 토큰, 한 번만 보여 줌. DB에는 SHA-256 hash만 저장.
- 컨트랙트: `pay`는 `msg.sender`에게서만 돈을 가져옴. 결제된 order mapping 유지. 서명자 주소는 immutable이라 키 교체는 재배포. permit 경로는 permit front-running을 견뎌야 함(`permit` 시도 후 allowance 확인). 임의의 owner에게서 절대 가져오지 않음. 전체 interface와 거부 순서는 [checkout-contract.md](checkout-contract.md) 참고.
- 서명 키: 엔진은 signer interface 하나로 서명하고 구현은 둘. 기본값은 AWS KMS, key spec `ECC_SECG_P256K1`, 알고리즘 `ECDSA_SHA_256`, `alloy-signer-aws` 사용. fallback은 Web3 Secret Storage keystore 파일, `alloy-signer-local`의 `keystore` feature 사용, passphrase는 환경에서 받음. `crates/honist-keys`는 결제 컨트랙트 deployment 하나를 받아 키를 열고, 그 deployment용 order signer만 돌려줌. 키 자체를 돌려주는 함수는 없음. raw private key는 그 deployment의 chain ID가 31337(anvil)이나 84532(Base Sepolia)일 때만 허용. 이 목록은 `crates/honist-keys`의 상수이고 넓히는 설정 없음. 키의 주소가 deployment의 signer와 다르면 거부. key spec이 `ECC_SECG_P256K1`이 아닌 KMS 키는 열 때 거부. KMS 호출 한 번은 retry를 포함해 `KMS_CALL_TIMEOUT`(5초) 안에 끝남. passphrase와 raw key는 secret을 출력하지 않는 타입에 보관하고, 에러 메시지는 키 파일에서 읽은 내용을 담지 않음. 파일이 잘렸거나 바뀌었거나 키 파일이 아니면 엔진 시작 때 에러로 끝남. 엔진은 파일에 적힌 cost 값 그대로 key derivation을 돌리고 파일 전체를 메모리로 읽으므로, 키 파일은 운영자만 쓰기 권한이 있는 일반 파일이어야 함. AWS 가격(2026-12-09 확인): 키 하나당 월 $1, 서명 요청 10,000건당 $0.15, 비대칭 키는 free tier 없음. ECC 공용 quota는 리전당 초당 1,000건. order 생성마다 추가되는 왕복 시간은 아직 측정 전.
- 결제 페이지: EIP-5792 `wallet_getCapabilities`, `wallet_sendCalls`(버전 `2.0.0`)에 `atomicRequired: true`를 넣어 정확한 금액의 `approve`와 `pay`를 배치. `wallet_getCapabilities`가 `atomic` capability를 두 형태 중 하나로 알려 줄 때만 이 경로를 씀. 답에서 보는 자리는 order의 chain ID 아래이고, 그 체인의 `atomic`이 답에 없으면 `0x0`(모든 체인) 아래. 두 형태는 EIP-5792의 `status`가 정확히 `supported`나 `ready`인 것과, `status` 문자열 없이 Base Account의 `supported: true`인 것. `status`가 다른 문자열이면 `supported`가 무엇이든 batch를 쓰지 않음. 체인 자신의 `atomic` 항목이 두 형태 어느 쪽도 아니면 `0x0`이 그 자리를 대신하지 않음. 그 답이 다른 값이거나, 4001도 4100도 아닌 에러이거나, `ANSWER_TIME_LIMIT_MILLISECONDS` 안에 오지 않으면, 그리고 `wallet_sendCalls`가 5700(지원하지 않는 capability), 5710(지원하지 않는 chain ID), 5740(batch가 너무 큼), 5750(유저가 지갑의 원자적 실행 업그레이드를 거절), 5760(atomicity not supported), -32602(invalid params), 4200(지원하지 않는 method), -32601(method not found)로 실패하면 EIP-2612 permit + `payWithPermit`으로 넘어감. permit 경로는 토큰의 `name()`과 `version()`으로 만든 EIP-712 domain이 토큰의 `DOMAIN_SEPARATOR()`와 같을 때만 씀. 마지막 수단은 정확한 금액 `approve` 후 `pay`. 이 domain 확인이 실패했을 때, `eth_signTypedData_v4`가 4001도 4100도 아닌 에러를 냈을 때, 답이 65바이트 서명이 아닐 때, `payWithPermit`의 `eth_call`이 revert됐을 때 씀. payer의 allowance가 이미 금액 이상이면 `approve`는 건너뜀. `wallet_getCallsStatus`를 뺀 모든 지갑 요청에서 4001 에러가 나면 결제가 끝남. `wallet_getCapabilities`나 `eth_signTypedData_v4`에서 온 4100도 그 시도를 끝냄. `eth_sendTransaction`에서 지갑이 낸 다른 에러와 위 목록에 없는 `wallet_sendCalls` 에러는 보냈을 수도 있는 것으로 보고, 다시 시도는 다음 경로부터 시작(batch 뒤에는 permit, `payWithPermit` 뒤에는 approve). approve 경로는 항상 시도. Base Pay는 직접 쓰지 않음. `pay()`가 금액과 받는 주소만 받기 때문. 확인(`spendCheck`): 결제 버튼을 누를 때와 `wallet_sendCalls`나 `eth_sendTransaction` 직전마다, 페이지는 먼저 receiver route를 부르고(`receiverAnswer`, 부르기 전에 갖고 있던 receiver 확인을 지움), 그 응답의 receiver 확인으로 요청을 만든 뒤에야 페이지의 노드로 가는 JSON-RPC batch 하나와 지갑으로 가는 `eth_chainId`를 동시에 보냄. `checkedWallet`은 `wallet_sendCalls`, `pay`, `payWithPermit` 요청이 가장 최근 receiver route 응답의 receiver 확인을 담았을 때만 그 요청을 통과시킴. 노드 batch 순서: 컨트랙트의 `paidBy(orderId)`, USDC `paused()`, payer·receiver·결제 컨트랙트의 `isBlacklisted`, 컨트랙트의 `retired()`, payer의 `balanceOf`, `latest` 기준 `eth_getBlockByNumber`, payer가 결제 컨트랙트에 준 `allowance`, `nonces(payer)`, 토큰의 `name()`, `version()`, `DOMAIN_SEPARATOR()`. `pay`나 `payWithPermit` 트랜잭션 전에는 그 트랜잭션을 payer 주소에서 `eth_call`로 실행하는 호출도 batch에 들어가고, 그 호출의 revert(에러 코드 3)는 batch를 실패시키지 않음. 이유 순서: payer가 receiver(읽기 없음), 노드 응답 없음, `paidBy` 설정됨, retire됨, 위의 마감 여유, pause, payer·receiver·컨트랙트 blacklist, 잔액이 금액보다 적음, 결제의 `eth_call` revert(`ReceiverCheckOutsideWindow`면 `receiver_check_window`, 다른 revert면 `payment_reverts`), 엔진 응답 없음(`engine_unreachable`), `signing_key_rotated`, receiver 바뀜(`receiver_changed`), 노드의 `latest` 블록 시간에서 `checkedAt`을 뺀 값이 0부터 `RECEIVER_CHECK_MAX_AGE_SECONDS`(40초) 밖(`receiver_check_window`), 결제 버튼을 누를 때만, 두 읽기가 다 끝난 시점에 확인할 시간이 남지 않음(`now()` 시점의 `timeUp`, `secondsLeft`가 0): `confirmEnd`가 deadline에서 결제 마감 여유를 뺀 값이면 `deadline`, 아니면 `receiver_check_window`. 40초 범위 안의 확인이면 `confirmEnd`가 최신 블록보다 80초 이상 뒤라서 `receiver_check_window` 쪽에는 닿지 않음. 그다음 `eth_chainId` 에러나 응답 없음, 다른 체인. `deadline`, `signing_key_rotated`, `receiver_changed`에는 다시 시도 버튼이 없고, `receiver_check_window`와 `engine_unreachable`에는 있음. `wallet_sendCalls`, `eth_signTypedData_v4`, `eth_sendTransaction`(`SIGNS_OR_SENDS`) 직전마다 `payOrder`의 `ask`가 가장 최근 확인의 window에 대해 `now()` 시점의 `timeUp`을 읽고, 남은 시간이 없으면 `timeUp`이 준 이유로 `Stopped`를 던지고 지갑에 아무것도 요청하지 않음. 확인까지 남은 시간: 결제 컨트랙트를 부르는 요청(batch, `payWithPermit`, `pay`)이 열려 있는 동안 페이지는 `COUNTDOWN_MILLISECONDS`(1초)마다 `timeLeftText(secondsLeft(window, clocks()))`를 보여 줌. `confirmEnd`는 `checkedAt` + `RECEIVER_CHECK_LIFETIME_SECONDS`(120)와, deadline에서 결제 마감 여유를 뺀 값 중 낮은 쪽. `secondsLeft`는 지금 체인 시간부터 `confirmEnd`보다 `CONFIRM_MARGIN_SECONDS`(6) 앞까지의 정수 초이고 0 밑으로 내려가지 않음. 지금 체인 시간은 노드의 `latest` 블록 시간에, 그 읽기 뒤로 `performance.now()`와 `Date.now()`가 센 시간 중 큰 쪽을 더한 값. 0이면 `TIME_UP_TEXT`. 수수료: `FEE_GAS_UNITS` 178,172 gas([checkout-contract.md](checkout-contract.md) 부록의 170,278 + 7,894)에 노드의 `eth_gasPrice`를 곱해서 ETH로 보여 주고, L1 data fee는 넣지 않음. 연결할 때 `eth_chainId`가 다른 체인이면 `wallet_switchEthereumChain`을 보냄. `approve` 뒤에는 allowance가 금액 이상이 되거나, receipt가 실패로 나오거나, `APPROVAL_WAIT_MILLISECONDS`(60초)가 지날 때까지 `APPROVAL_POLL_MILLISECONDS`(1초)마다 그 receipt와 allowance를 읽음. 결제를 보낸 뒤에는 `ENGINE_POLL_MILLISECONDS`(2초)마다 order route를 읽고 `paid`나 `finalized`일 때만 결제 완료로 표시. 읽을 때마다 결제 트랜잭션이면 노드에 그 결제의 `eth_getTransactionReceipt`를, batch면 지갑에 `wallet_getCallsStatus`를 보내고, 상태 400 이상은 실패. 실패한 batch는 상태의 `receipts`(배열이나 receipt 객체 하나)에서 가장 새 블록을 실패한 receipt의 블록으로 씀. 보냈을 수도 있는 요청 뒤에는 대신 `paidBy(orderId)`를 읽음. 그 뒤로 새로고침하기 전까지는 다른 이유로 멈출 때마다 그 경우의 안내 앞에 `MESSAGES.sent_earlier`("The payment sent earlier may still arrive, and the page keeps checking for it.")를 붙이고, 그 경우의 다시 시도는 그대로 두고, 같은 방식으로 order route와 `paidBy(orderId)`를 읽어서, 그 결제가 들어오면 체인에 결제가 있다는 안내나 결제 완료로 넘어감. 다시 시도는 이 읽기를 끝내므로 다시 시도의 지갑 요청이 열려 있는 동안에는 아무것도 읽지 않고, 새로고침하면 보냈을 수도 있는 요청을 잊음. 결제된 것이 없다는 안내 전에는 `eth_blockNumber`와 `paidBy(orderId)`를 batch 하나로 읽고, 그 블록 번호가 실패한 receipt의 블록 이상일 때만 그 읽기를 믿음. 제한 시간: 엔진이나 노드에 보내는 요청마다 본문까지 `ANSWER_TIME_LIMIT_MILLISECONDS`(10초). 유저가 확인하지 않는 지갑 요청(`eth_chainId`, `wallet_getCapabilities`, `wallet_getCallsStatus`)도 같음. 지갑(`wallets.mjs`, 연결 페이지도 불러옴): `discoverWallets`는 `eip6963:requestProvider`를 보내고, `info.uuid`가 문자열이고 `provider.request`가 함수인 `eip6963:announceProvider`를 `info.uuid`별로 모음. 알린 지갑이 없으면 `window.ethereum`을 "Browser wallet"이라는 이름으로 씀. `showWallets`는 지갑마다 `Connect {name}`, 그다음 `Connect Base Account`, 엔진이 페이지의 `data-walletconnect`에 project ID를 써 둔 동안에는(`projectIdOf`) 그다음 `Connect WalletConnect`를 보여 주고, 목록이 비었을 때만 `WALLET_APP_LINKS`(`walletAppLinks`)의 항목마다 `Open in {name}` 링크를 보여 줌. 링크는 `location.origin`과 `location.pathname`만으로 만듦: MetaMask `https://link.metamask.io/dapp/{host}{path}`, Trust Wallet `https://link.trustwallet.com/open_url?coin_id=60&url={URL 인코딩한 origin과 path}`(60은 SLIP-44의 Ethereum coin type), Phantom `https://phantom.com/ul/browse/{URL 인코딩한 origin과 path}?ref={URL 인코딩한 origin}`. Base Account(`baseAccount`): 클릭할 때 `wallets.mjs` 옆의 `vendor/base-account.min.js`를 `import()`로 불러옴. CSP의 trusted types 규칙이 script 요소의 `src`를 거부하기 때문. 그다음 `window.createBaseAccountSDK({ appName, appChainIds: [chainId], preference: { telemetry: false } }).getProvider()`. provider는 페이지 로드마다 하나이고, 불러오기에 실패하면 다음 클릭이 파일을 다시 불러옴. `connectBaseAccount`는 order의 앱 이름과 chain ID를 넘기고 provider를 다른 지갑처럼 `checkedWallet`을 거쳐 연결함. 불러오기에 실패하면 `showWallets`를 다시 시도로 하는 `base_account_unavailable`을 보여 줌. `show`는 `paid`와 `finalized`에서 `endBaseAccount`를 부르고, `endBaseAccount`는 클릭으로 만든 provider를 기다렸다가 그 provider의 `disconnect()`를 부름. `refusalOf`는 어느 지갑에서 온 에러 4100(`UNAUTHORIZED`)이든 `showWallets`를 다시 시도로 하는 `disconnected`로 바꾸고, `maybeSent`는 전송 요청에서 온 4100에도 자기 안내를 그대로 쓰되 다시 시도를 `showWallets`로 둠.
- 결제 페이지 route: API 키 없음. order route와 receiver route는 각각 자기 주소에 적힌 앱의 트랜잭션 안에서 row-level security가 걸린 채로 실행. `GET /v1/checkout/{app_id}/{order_id}`는 order ID, 서명된 조건 다섯 개, 서명, 결제 컨트랙트, chain ID, 토큰 decimals, 앱 이름, 종류, 상태, `pay_cutoff_seconds`, 페이지의 노드를 응답하고, 유저 ID는 담지 않음. `GET /v1/checkout/{app_id}/{order_id}/receiver`는 statement 하나로 `orders.receiver`가 앱의 `payout_wallet`(구매)이나 받는 유저의 `wallet_links.address`(송금)와 같은지, 서명된 조건 다섯 개, 토큰 체인의 최신 `block_fingerprints.block_time`, order 자신의 `checkout_contracts` 행(chain ID, 주소, signer)을 읽고, signer를 부르기 전에 그 트랜잭션을 끝냄. 그 행에 엔진의 키와 다른 signer가 적혀 있으면(`OrderSigner::for_deployment`) route는 receiver와 상관없이 409 `signing_key_rotated`로 응답하고 아무것도 서명하지 않음. receiver가 맞지 않으면 `{"receiver_current": false}`. receiver가 맞는데 저장된 블록이 없으면 503 `no_block`. 그 밖에는 엔진이 그 블록 시간에서 `RECEIVER_CHECK_BACKDATE`(10초)를 뺀 값을 `checkedAt`으로 삼아, 저장된 order ID와 receiver에 대한 `ReceiverCheck`에 order 자신의 컨트랙트용으로 서명하고 `{"receiver_current": true, "receiver_check": {"checked_at": "<decimal digits>", "signature": "0x<65 bytes>"}}`로 응답. signer가 서명을 주지 않으면 503 `signer_failed`. route는 order의 상태, deadline, 블록이 얼마나 오래됐는지를 보지 않고, 응답은 어디에도 저장하지 않음. 두 route 모두 요청 수 제한도 캐시도 없으므로, route가 주는 receiver 확인 하나마다 서명이 하나 들고, 키가 키 서비스에 있으면 키 서비스 호출도 하나 듦. 체인 시간 120초는 Base 블록으로 약 600개. order route와 receiver route는 앱에 없는 order에 404 `order_not_found`로 응답하고, 둘 다 `Cache-Control: no-store`를 보냄. 페이지는 `{base}/{app_id}/{order_id}`, 파일 12개(WalletConnect가 켜져 있으면 13개)는 `{base}/files/{name}`에서 제공. `{base}`는 결제 페이지 base 주소의 path이고, `{name}`에는 폴더가 들어갈 수 있음. 8개는 결제 페이지 자기 파일이고, 나머지는 연결 페이지와 같이 씀(`shared_file`): `wallets.mjs`, pinned 파일 `vendor/base-account.min.js`, `walletconnect.mjs`, `qr.mjs`, 그리고 WalletConnect가 켜져 있을 때만 운영자의 파일 `vendor/walletconnect.js`(WalletConnect가 꺼져 있으면 404). pinned 파일은 `@base-org/account` 2.6.0의 `package/dist/base-account.min.js`를 그대로 둔 것이고, 823,297바이트, SHA-256 `efca68f8f99e74fbef4fd54e700e67bdb8564480da804c21608e672cb70754ea`(`BASE_ACCOUNT_SHA256`). 바이너리에는 하나만 들어 있고, 엔진은 `pinned_file`이 바이트의 SHA-256을 그 값으로 확인할 때만 이 파일을 줌. 이 확인은 그 파일에 대한 첫 요청 때 한 번 돎. 바이트가 다르면 두 페이지 모두 404를 받고, 엔진은 "the embedded Base Account file is not the pinned one; it is not served" 로그를 남김. 페이지와 파일에는 `Cache-Control: no-store`, `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' 'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; font-src data:; img-src data:; connect-src 'self' {node origin}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types 'none'`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`가 붙음. 연결 페이지와 그 파일에도 같은 header가 붙고, CSP는 `connect-src 'self'`만 다름: `default-src 'none'; script-src 'self'; style-src 'self' 'sha256-AnYKu8C/vACW5JPyxc9C9CqxUGObSSym1Rr2+XWG2FY=' 'sha256-V5jbPU7pNQazG6hMJKOsXb9rC5Tj0GlLGy1+yKHBeUk='; font-src data:; img-src data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types 'none'`(`page_policy`). WalletConnect가 켜져 있으면 `page_policy`는 두 페이지와 그 파일에 같은 CSP를 주되, `connect-src` 끝에 ` wss://relay.walletconnect.org`(`WALLETCONNECT_RELAY`)를, `connect-src` 바로 뒤에 ` frame-src https://verify.walletconnect.org;`(`WALLETCONNECT_VERIFY`)를 더함. payout 페이지의 CSP에는 WalletConnect가 들어가지 않음. 두 style hash(`BASE_ACCOUNT_STYLES`)는 pinned 파일이 페이지에 쓰는 style 두 개, 즉 브라우저가 창을 막았을 때 보여 주는 dialog와 그 dialog 글꼴의 style을 허용함. `font-src data:`와 `img-src data:`는 `data:` 주소인 그 dialog의 글꼴과 이미지를 허용함. 두 페이지 모두 `Cross-Origin-Opener-Policy`를 보내지 않음. Base Account 창은 `window.opener`로 페이지에 닿는데, `same-origin` opener policy를 쓰면 `window.opener`가 사라지기 때문. 페이지의 노드는 `https://` 주소이거나 loopback 호스트로 가는 `http://` 주소이고, 주소에 사용자 이름, 비밀번호, fragment가 없음.
- WalletConnect: 설정 두 개, `WALLETCONNECT_FILE`과 `WALLETCONNECT_PROJECT_ID`, 둘 다 주거나 둘 다 주지 않음(`settings::walletconnect`, `SettingError::BothOrNeither`). project ID는 hex 32자리(`ProjectId`)이고, WalletConnect를 보여 주는 모든 페이지가 relay로 보내므로 비밀이 아님. `honist run`은 시작 확인 `providers` 전에 파일을 한 번 읽고(`checks::walletconnect_file`, 확인 `walletconnect`), 그 SHA-256이 `WALLETCONNECT_SHA256`(`d9bd07b591a00652e40f2d4008fe96fb6ec3728457464d42087b0cead4456a84`, `pinned_walletconnect_file`)일 때만 그 파일을 씀. 파일은 `@walletconnect/universal-provider` 2.26.1의 `package/dist/index.umd.js`, 468,545바이트이고, `https://registry.npmjs.org/@walletconnect/universal-provider/-/universal-provider-2.26.1.tgz`에서 받으며, 그 tarball의 SHA-512는 registry의 `dist.integrity`와 같음. 그 `package.json`은 라이선스를 "SEE LICENSE IN LICENSE.md"라고 적고, 그 파일은 Reown, Inc.의 WalletConnect Community License Agreement. 그 3절은 월간 활성 유저 500명이나 월간 원격 처리 호출 2,500,000건을 넘으면 유료 상업 라이선스를 요구하고, Reown은 그 한도를 바꿀 수 있음. 엔진은 project ID를 각 페이지의 `data-walletconnect`에 쓰고(`with_project_id`, WalletConnect가 꺼져 있으면 빈 문자열), `"settings read"`는 `walletconnect`를 true나 false로 남김. 두 페이지가 쓰는 `walletconnect.mjs`: 버튼을 누르면 `vendor/walletconnect.js`를 `import()`하고, 전역 `@walletconnect/universal-provider`의 `UniversalProvider.init`을 `projectId`, `metadata`(앱 이름을 `name`과 `description`으로, `location.origin`을 `url`로, 아이콘 없음), `telemetryEnabled: false`, 그리고 파일의 IndexedDB 대신 메모리의 `Map`인 `storage`(`memoryStorage`)로 부름. provider는 페이지 로드당 하나이고, 불러오기에 실패하면 다음 클릭에서 파일을 다시 불러올 수 있음. `connectWalletConnect`는 먼저 `endWalletConnect`를 부르고, 그다음 체인 `eip155:{chainId}` 하나, 페이지의 `methods`, 이벤트 없음으로 된 `optionalNamespaces.eip155`로 `connect`를 부름. 결제 페이지는 `CHECKOUT_METHODS`(`wallet_switchEthereumChain`, `wallet_getCapabilities`, `wallet_sendCalls`, `wallet_getCallsStatus`, `eth_signTypedData_v4`, `eth_sendTransaction`)를, 연결 페이지는 `LINK_METHODS`(`personal_sign`)를 요청함. `display_uri`가 `wc:` 주소를 주고, `qr.mjs`가 그것을 QR 코드로 그림. 취소하면 `cancelled`가 resolve되어 `Cancelled`를 던지고 `cleanupPendingPairings({ deletePairings: true })`를 부름. `sessionProvider`는 `eth_requestAccounts`에는 세션의 그 체인 계정으로, `eth_chainId`에는 hex로, 세션에 있는 체인으로 가는 `wallet_switchEthereumChain`에는 null로 답함. `methods`에 있고 지갑이 승인한 다른 메서드는 파일의 sign client(세션 topic으로 `client.request`)로 보내고, 그 밖의 메서드는 4200으로 거부함. 그래서 `rpc.walletconnect.org`나 bundler로 가는 요청은 없음. 지갑의 코드 5000(WalletConnect의 `USER_REJECTED`)은 사용자가 휴대폰에서 확인하는 요청(`CONFIRMED_ON_THE_PHONE`: `wallet_switchEthereumChain`, `wallet_sendCalls`, `eth_signTypedData_v4`, `eth_sendTransaction`, `personal_sign`)에서만 4001이 됨. `wallet_getCapabilities` 같은 다른 요청에서는 4001이나 5000이 5000으로 돌아옴. `sessionProvider`는 요청마다 `chainId`를 order의 체인으로 정해 보냄. 세션에 그 체인의 계정이 없는 동안에는 `wallet_switchEthereumChain`을 뺀 요청을 4901(`CHAIN_DISCONNECTED`)로 거절함. 그래서 `wallet_getCapabilities`를 거절하는 휴대폰은 batch를 지원하지 않는 지갑의 경로로 감. `session_delete`, `session_expire`, `endWalletConnect`가 세션을 끝내고, 그 뒤에는 기다리던 요청과 이후 모든 요청이 4100을 받음. `endWalletConnect`는 provider의 `disconnect()`를 부르고 저장소를 비움. `main.mjs`의 `show`는 `paid`와 `finalized`에서 `endBaseAccount`와 함께 이것을 부름. `main.mjs`의 `connectPhoneWallet`은 세션의 provider를 다른 지갑처럼 `checkedWallet`으로 연결하고, `Cancelled`를 뺀 모든 에러에는 `showWallets`를 다시 시도로 해서 `walletconnect_unavailable`("WalletConnect could not be loaded.")을 보여 주고, `Cancelled`에는 지갑 목록을 다시 보여 줌. 전송 요청에서 온 4100은 거절이 아님: `afterSend`가 그것을 `MaybeSent`로 만들고, `maybeSent`는 `showWallets`를 다시 시도로 해서 계속 지켜봄. Base Account 파일은 창이 닫히면 기다리던 모든 요청에 코드 4001과 메시지 "Request rejected"로 답하고, `wallets.mjs`의 `windowClosedIsNoRejection`은 `wallet_sendCalls`나 `eth_sendTransaction`에서 온 그 답을 코드 없는 에러로 바꾸며, `afterSend`는 그것도 `MaybeSent`로 만듦. 테스트 relay의 기록을 보면, 페이지는 `wss://relay.walletconnect.org/`를 query `auth`(페이지가 이번 페이지 로드용으로 만든 `did:key`가 EdDSA로 서명한 JWT, audience는 `wss://relay.walletconnect.org`, 유효 기간 하루), `projectId`, `ua`(`wc-2/js-2.26.1/`, 운영체제와 브라우저와 그 버전, 그리고 `browser:`와 페이지의 호스트와 포트), `useOnCloseEvent`로, 브라우저의 `Origin` header와 함께 엶. 파일은 `https://verify.walletconnect.org/v3/attestation?projectId=…&origin=…&id=…`를 숨긴 iframe에 불러옴. `telemetryEnabled: false`이면 `pulse.walletconnect.org`로는 아무것도 보내지 않음.
- 지갑 연결: 1회용 nonce를 쓰는 EIP-4361(Sign-In with Ethereum)을 엔진이 호스팅하는 페이지에서 진행. SIWE `domain`이 서명을 요청하는 origin과 같아야 하기 때문. EOA, EIP-1271, ERC-6492(Coinbase Smart Wallet 같은 아직 배포 안 된 스마트 지갑)를 모두 검증. alloy에 ERC-6492 helper가 없으면 deployless UniversalSigValidator를 `eth_call`로 호출. 연결 페이지 토큰은 1회용이고 (`app_id`, `user_id`) 하나에 묶임. 유효 시간은 `LINK_PAGE_TTL`, 기본 15분으로 `ORDER_TTL` 기본값과 같음. 연결 페이지(`GET /v1/link-page`)는 `/v1/link-page/files/`에서 `link.mjs`와 `link.css`를 불러오고, 결제 페이지와 같이 쓰는 파일 두 개 `wallets.mjs`와 `vendor/base-account.min.js`도 불러옴. 엔진은 자기 결제 컨트랙트 deployment의 chain ID를 페이지의 `data-chain-id`에 써 넣고, `link.mjs`는 그 체인 하나와 앱 이름 "Link your wallet"으로 Base Account SDK를 만듦. `link.mjs`는 `discoverWallets`와 어떤 `baseAccount`나 `connectWalletConnect` 호출보다 먼저 주소에서 토큰을 뺌. fragment가 있으면 토큰을 `sessionStorage`의 `honist-link-page-token`에 쓰고, path와 query만으로 `location.replace`를 부름. fragment가 없는 새 문서는 그 항목을 메모리로 읽고 지우므로, 실행 중인 문서의 `PerformanceNavigationTiming` 항목에는 토큰이 없음. `sessionStorage`가 예외를 던지는 곳에서는 `link.mjs`가 fragment의 토큰을 그대로 쓰고 대신 path와 query만으로 `history.replaceState`를 부르는데, 그 문서의 navigation timing 항목에는 토큰이 든 주소가 남아 있으므로, 토큰이 쓰이거나 만료될 때까지 페이지의 외부 코드가 그것을 읽을 수 있음. `link.mjs`는 `endBaseAccount`를 부르지 않음. 지갑 앱 링크도 보여 주지 않고, provider를 `checkedWallet` 뒤에 두지도 않음. proof route가 연결된 주소로 답하면 `endWalletConnect`를 부름. `phoneWallet`은 세션의 provider를 감쌈: 그 `eth_requestAccounts`는 세션의 첫 계정을 받아 `ownerConfirms`로 `#pairing`에 보여 주고, `OWNER_YES`를 누른 뒤에만 그 계정 하나로 답함. `OWNER_NO`를 누르면 `endWalletConnect`를 돌리고 `NOT_MINE_TEXT`를 던지고, `link`는 그것을 "Not done: " 뒤에 보여 준 다음 지갑을 다시 보여 줌.
- payout 지갑: 앱을 등록할 때와 payout 지갑을 바꿀 때마다 지갑 연결과 같은 흐름(EIP-4361, 1회용 nonce, 엔진이 호스팅하는 페이지, EOA·EIP-1271·ERC-6492 검증)을 payout 지갑에 적용. 앱 API 키로 인증하는 endpoint는 payout 지갑을 쓰지 못함. payout 페이지는 운영자가 열고, 유효 시간은 1초부터 24시간까지. payout 페이지의 두 route는 API 키를 받지 않고, body는 서명할 1회용 메시지를 받는 요청에서 1 KiB, 증명에서 64 KiB까지만 읽음.
- 페이지 스크립트: `just check-pages`가 연결 페이지와 payout 페이지 스크립트의 테스트를 Node.js 내장 test runner(`node --test`)로 실행. `just check`에 포함되므로 전체 check에는 Node.js가 필요. 쓰고 있는 버전은 20.
- 결제 페이지 테스트: `just check-checkout-page`가 결제 페이지 스크립트의 테스트를 `node --test`로 실행. `just check`에 포함. 결제 페이지의 브라우저 테스트는 API 테스트와 함께 돌고 `chrome-headless-shell` 실행 파일이 필요. 브라우저 테스트는 Playwright 캐시에 있는 가장 새 것을 쓰거나 `HONIST_TEST_CHROME`에 지정한 경로의 파일을 씀.
- Finality: OP Stack 안전 단계 기준. `paid`는 `latest`(unsafe head). `finalized`는 `finalized` 태그(L1 finality) 기준이고, 기록의 블록 해시가 두 제공자가 그 높이에 돌려주는 해시와 같을 때만. `expired`는 `safe` 태그 기준(배치 데이터가 L1에 올라간 상태). `safe`와 `finalized`는 각각 두 제공자의 번호 중 낮은 쪽을 씀. 엔진은 safe 단계의 일(두 만료 이유와 `retired()` 읽기)을, 그 일을 하는 블록에서 두 제공자가 모두 저장된 해시를 돌려주는 폴링에서만 함. 저장된 가장 높은 블록이 낮은 쪽 `safe` 번호보다 `MAX_SAFE_LAG_BLOCKS`(9,000블록, Base 블록으로 30분) 넘게 앞서거나 낮은 쪽 `finalized` 번호보다 `MAX_FINALIZED_LAG_BLOCKS`(18,000블록, 60분) 넘게 앞서면 `level_behind` 알림, 낮은 쪽 `safe` 번호가 낮은 쪽 `finalized` 번호보다 낮으면 `safe_below_finalized` 알림. Base Sepolia 측정값: 블록은 0.2초마다 하나(2026-11-26, 그리고 2026-12-03 450블록), `safe`는 `latest`보다 38초 뒤(2026-11-26 측정 1회), `finalized`는 `latest`보다 약 21분 뒤(2026-11-26 측정 2회). Base는 Denim 업그레이드 뒤로 초당 완전한 블록 5개를 만들고(Base Sepolia 2026-10-21, Base Mainnet 2026-11-05), `block.timestamp`는 여전히 초 단위 정수(https://docs.base.org/upgrades/denim/overview, https://docs.base.org/upgrades/denim/200ms-blocks, 2026-12-13 확인). `safe`와 `finalized` 지연을 하루 종일 재는 측정은 아직 남아 있음. 이렇게 하면 앱이 만료 메시지를 받은 뒤에 unsafe 블록 reorg로 deadline 안의 결제가 되살아나는 일이 없음. 관측한 이벤트마다 블록 해시를 저장하고 폴링 때마다 재검증. 로드밸런싱된 RPC 제공자끼리 답이 다를 수 있기 때문. 제공자 두 곳: 엔진은 블록마다 지문과 `OrderPaid` 로그를 양쪽에서 받아 해시와 디코딩한 로그를 비교. 양쪽이 같을 때만 본 블록으로 인정. 2026-12-03 Base Sepolia 450블록 측정: 공개 Coinbase, PublicNode, Tenderly endpoint는 새 블록을 중앙값 0 ms, 최대 0.5초 차이로 보여 줬고, dRPC는 중앙값 1.3초, 최대 10.5초 뒤처졌으며 요청 95건 중 25건 실패. 두 번째 제공자는 가격보다 안정성으로 고를 것.
- 로그 다시 읽기: reader는 두 제공자의 답이 같으면 그 블록을 바로 저장. 저장한 블록의 `logsBloom`에 `checkout_contracts` 행 주소와 `OrderPaid` topic이 있을 수 있는데 두 제공자의 로그 답에 행의 `OrderPaid` 로그가 없으면, 그 블록을 메모리 목록에 넣음. 목록은 최대 `MAX_RECHECKED_BLOCKS`(100, Base가 10초에 만드는 블록 50개의 두 배)개이고, 꽉 차면 가장 오래된 블록을 잊음. `LOG_RECHECK_DELAYS`(첫 답부터 1초, 3초, 10초)의 각 시간이 지나면 reader가 두 제공자에게 그 블록의 로그를 해시 기준으로 다시 요청. 두 제공자가 같은 로그를 돌려주고 그 안에 행의 `OrderPaid` 로그가 있으면, reader가 별도 트랜잭션 하나에서 그 블록의 빠진 결제 기록을 저장하고 반영. 그 번호에 다른 해시가 저장됐거나 저장된 해시가 없는 블록은 잊음. 재시작하면 목록이 비고, 그런 결제는 deadline 때의 저장된 payer 확인이 찾음.
- 웹훅: Standard Webhooks spec. 헤더는 `webhook-id`(이벤트 ID), `webhook-timestamp`, `webhook-signature: v1,<base64>`, HMAC-SHA256 대상은 `{id}.{timestamp}.{body}`. 시크릿은 `whsec_` + 24~64 random bytes, [data-model.ko.md](data-model.ko.md) 방식대로 암호화해서 저장. 2xx만 수신 성공, timeout 15초. redirect는 따라가지 않고 실패로 처리, 응답 본문은 읽지 않음, 전달 client는 환경의 proxy 설정을 쓰지 않음. dispatcher 하나가 동시에 하는 시도는 최대 64개, 앱 하나당 최대 8개라서, 응답 없이 멈춘 앱 서버 하나는 64개 중 8개까지만 차지. 즉시, 그 뒤 5s, 5m, 30m, 2h, 5h, 10h, 14h, 20h, 24h 후 재시도, 이후 jitter를 섞어 24시간마다, 포기하지 않음. 본문은 메시지 행을 쓸 때 한 번 만들어 그 행에 저장하므로 재시도마다 같은 본문. order payload는 order의 요청 ID, `status`, order별 `sequence`를 담은 order snapshot. `paid`와 `finalized`에는 payer 주소 추가. `expired`에는 `reason`(`deadline` 또는 `order_id_used`) 추가. `duplicate_payment`에는 두 결제 기록의 트랜잭션 ID와 payer 추가. `payment_held`에는 그 결제 기록의 트랜잭션 ID와 payer 추가. `wallet_linked` payload는 유저 ID, 이전 주소(첫 연결이면 null), 새 주소, `proven_at`.
- 용어: [GLOSSARY.md](../GLOSSARY.md) 참고. "유저 ID"("user_ref" 금지).
