# HTTP 경로에만 row-level security 적용

영어 버전: [0002-row-level-security-on-http-path-only.md](0002-row-level-security-on-http-path-only.md)

앱 소유 행(지갑 연결, 연결 페이지, order, order 이력, 메시지)은 모두 자기 앱을 담고, 앱 소유 행끼리는 composite `(app_id, id)` FK로 참조하며, 모든 repository 호출은 호출한 쪽의 앱을 받습니다. 그 위에 모든 HTTP 트래픽은 강제 row-level security가 걸린 DB role로 실행하고, 앱은 트랜잭션마다 설정합니다. 그래서 요청 처리 코드가 필터를 빠뜨려도 다른 앱의 행이 새지 않습니다. 체인 indexer와 메시지 dispatcher는 row-level security를 우회하는 별도 role을 씁니다. 결제를 order와 맞추는 일과 메시지를 전달하는 일은 모든 앱을 가로질러 일어나기 때문입니다.

토큰, 결제 컨트랙트, 결제 기록, 블록 지문은 어느 앱에도 속하지 않음. HTTP role은 토큰과 결제 컨트랙트를 읽을 수 있음. 결제 페이지가 토큰과 컨트랙트 주소를 알아야 하기 때문. 블록 지문에서는 블록의 체인, 번호, 시간만 읽을 수 있음. order를 만들 때는 저장된 최신 블록의 시간부터 deadline을 세기 때문. 결제 기록은 읽을 수 없음. 결제 기록에는 모든 앱의 payer가 들어 있어서 payer를 order에 복사해 둠.

apps 테이블에도 row-level security가 걸려 있어서, HTTP role은 트랜잭션이 설정한 앱의 행만 봄. 그래서 API key에는 app id가 들어 있음. 엔진은 key에 든 app id로 앱을 먼저 설정하고, 그다음에 key의 hash를 그 앱의 행과 비교. HTTP role은 앱의 webhook secret을 읽을 수 없음.

HTTP role과 worker role은 DB에 아무것도 만들 수 없음. 임시 테이블, 테이블, 함수, 스키마 모두 마찬가지. migration이 임시 테이블을 만들 권한을 모든 role에서 revoke. 함수 실행 권한도 모든 role에서 revoke한 뒤 함수별로 다시 줌. 모든 함수 안의 스키마 검색 순서는 임시 스키마가 맨 뒤에 오게 고정. 그래서 나중에 HTTP role이나 worker role이 같은 이름의 테이블을 만들 권한을 받더라도 DB 확인은 엔진의 테이블을 읽음.

## 검토한 선택지

- 앱 쿼리의 앱 범위 지정과 composite FK만 사용: 운영할 것은 적지만, 앱 격리가 모든 쿼리를 정확히 쓰는 데에만 달리게 됩니다.
- 모든 커넥션에 row-level security 적용: 백그라운드 작업이 손대는 행마다 앱을 설정하거나 꾸며내야 합니다.

## 결과

- DB role이 세 개입니다: owner(migration), HTTP role, worker role.
- 공개 페이지(결제 페이지, 지갑 연결 페이지)는 URL에 app id를 넣어서, 이 페이지들도 row-level security 아래에서 실행됩니다.
- 앱은 payer를 결제 기록이 아니라 order에서 읽습니다.
- API key에 app id가 들어감. HTTP role은 전체 앱에서 key hash로 앱을 찾을 수 없기 때문.
- owner role은 테이블뿐 아니라 DB 자체의 owner. migration이 DB에 속한 권한을 revoke하기 때문.
