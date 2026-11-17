# 플레이어당 지갑 연결 하나

영어 버전: [0001-one-wallet-link-per-player.md](0001-one-wallet-link-per-player.md)

플레이어는 게임마다 지갑 연결을 최대 하나만 가지며, 새 지갑을 연결하면 기존 지갑을 대체합니다. 이는 통화나 체인마다 지갑 여러 개와 primary 하나를 두는 흔한 방식(Stripe external account의 `default_for_currency`, Farcaster verified address의 primary, Dynamic multi-wallet)에서 의도적으로 벗어난 것입니다. V1에서 지갑 연결은 송금의 receiver 주소로만 쓰이고, 결제하는 쪽은 연결하지 않은 지갑으로도 결제할 수 있습니다. 그래서 연결을 하나로 두면 primary를 고르는 규칙 없이도 모든 송금의 receiver 주소가 정확히 하나로 정해집니다.

## 결과

- 송금의 receiver 주소는 order에 서명할 때 정해집니다. 그 뒤에 새 지갑을 연결해도 이미 열린 order는 바뀌지 않습니다.
- 나중에 지갑 여러 개 + primary 방식으로 바꾸려면, 플레이어당 하나라는 유일성 제약을 없애고 primary를 고르는 규칙을 추가해야 합니다.
