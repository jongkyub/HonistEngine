# HTTP 경로에만 row-level security 적용

영어 버전: [0002-row-level-security-on-http-path-only.md](0002-row-level-security-on-http-path-only.md)

모든 행은 자기 게임을 담고, 행끼리는 composite `(game_id, id)` FK로 참조하며, 모든 repository 호출은 호출한 쪽의 게임을 받습니다. 그 위에 모든 HTTP 트래픽은 강제 row-level security가 걸린 DB role로 실행하고, 게임은 트랜잭션마다 설정합니다. 그래서 요청 처리 코드가 필터를 빠뜨려도 다른 게임의 행이 새지 않습니다. 체인 indexer와 메시지 dispatcher는 row-level security를 우회하는 별도 role을 씁니다. 결제를 order와 맞추는 일과 메시지를 전달하는 일은 모든 게임을 가로질러 일어나기 때문입니다.

## 검토한 선택지

- 앱 쿼리의 게임 범위 지정과 composite FK만 사용: 운영할 것은 적지만, 게임 격리가 모든 쿼리를 정확히 쓰는 데에만 달리게 됩니다.
- 모든 커넥션에 row-level security 적용: 백그라운드 작업이 손대는 행마다 게임을 설정하거나 꾸며내야 합니다.

## 결과

- DB role이 세 개입니다: owner(migration), HTTP role, worker role.
- 공개 페이지(결제 페이지, 지갑 연결 페이지)는 URL에 game id를 넣어서, 이 페이지들도 row-level security 아래에서 실행됩니다.
