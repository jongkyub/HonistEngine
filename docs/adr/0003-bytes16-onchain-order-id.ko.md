# 체인 위 order ID는 bytes16

영어 버전: [0003-bytes16-onchain-order-id.md](0003-bytes16-onchain-order-id.md)

결제 컨트랙트와 서명된 order는 order ID를 `bytes32`가 아니라 UUIDv7의 원본 16바이트인 `bytes16`으로 담습니다. UUID는 정확히 16바이트이므로 Rust 코드와 Solidity 코드가 padding 방향을 두고 어긋날 일이 없습니다. Coinbase Commerce onchain payment protocol도 `TransferIntent.id`에 같은 타입을 씁니다. 컨트랙트는 바꿀 수 없으므로, 이 결정을 바꾸려면 새로 배포해야 합니다.
