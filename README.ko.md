# CrabHand

**CrabHand는 터미널과 로컬 브라우저에서 사용하는 에이전트 하네스 [Microsoft Freehand][upstream]를 Rust로
독립 재구현한 프로젝트입니다.** 네이티브 실행 파일은 `crabhand`이며, 모델에 셸 도구와 컨텍스트 관리 권한을
주는 원본의 설계를 따릅니다.

[English](README.md) · **한국어** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

## 성능 개선

세션 ID와 일치하는 후보만 읽고, 요청 기록은 버퍼에 모아 쓰고 한 건씩 검증합니다.
터미널은 긴 초안에서 화면에 보이는 줄만 그리며, 모델을 선택할 때는 목록을 한 번만 읽습니다.

| 로컬 작업 | 개선 전 | 개선 후 | 감소율 |
|---|---:|---:|---:|
| 세션 512개 중 정확한 ID 조회 | 4.925 ms | 0.118 ms | 97.6% |
| 요청 1건(약 1.2 MB) 기록 | 177.118 ms | 3.878 ms | 97.8% |
| 25.5 MB 기록에서 `stats --all` 실행 | 36.272 ms | 27.978 ms | 22.9% |
| 요청 64건 `trace --verify` 검증 시 최대 메모리 | 81.12 MB | 8.06 MB | 90.1% |
| 메시지 2,048개 세션 저장 | 11.016 ms | 11.042 ms | 차이 미미 |

macOS arm64에서 합성 데이터로 측정한 릴리스 빌드의 중앙값입니다. 모델 응답 시간이나 API 비용 절감률은 아닙니다.
[상세 측정 조건과 결과](rust/PORT-RESULTS.ko.md#세션-성능과-입력-보존) · [측정 코드](rust/tests/session.rs)

## 설치 및 실행

Linux 또는 macOS에서 Rust 1.85 이상, C 컴파일러, Bash가 필요합니다.

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

Cargo의 실행 파일 디렉터리(기본값 `$HOME/.cargo/bin`)를 `PATH`에 추가한 뒤, 작업할 프로젝트에서 실행하세요.

```sh
crabhand login
crabhand
crabhand -p '이 프로젝트와 테스트 명령을 요약해 줘'
crabhand web
```

모델이 실행하는 셸 명령에는 현재 사용자의 권한이 적용됩니다. 신뢰할 수 없는 프로젝트는 컨테이너나 VM에서
실행하세요. 모델에 프로젝트 지침을 공유할 디렉터리에서만 `--trust-project`를 사용하세요.

## 기능 및 개발

- [Rust 사용 가이드](rust/README.md)에서 모델 공급자, 터미널 UI, 로컬 웹 화면, MCP·ACP, Git 워크트리,
  파일 스냅샷, 설정 호환성, Docker, 오프라인 테스트를 확인할 수 있습니다.
- Electron 앱을 소스에서 빌드하려면 Node 22.12 이상이 필요합니다. Rust 백엔드를 사용하려면
  [데스크톱 설정](desktop/README.md#use-the-rust-backend)을 참고하세요.
- Python 구현과 테스트는 호환성 검증에 사용합니다. 일부 선택형 공급자는 별도의 Python SDK 어댑터를 사용합니다.
  호환되는 설정과 인증 정보는 공유하고, 세션은 구현별로 저장합니다.

저장소 루트에서 Rust 테스트를 실행합니다.

```sh
cargo test --locked --manifest-path rust/Cargo.toml
```

## 원본 및 라이선스

CrabHand는 [Sesame-Oil](https://github.com/Sesame-Oil)에서 관리합니다. 원본 소스와 벤치마크 결과는
[Microsoft Freehand][upstream]에서, 연구 내용은 [Freehand 논문](https://arxiv.org/abs/2612.02442)에서 확인할 수 있습니다.

CrabHand는 [MIT 라이선스](LICENSE)로 배포합니다. 라이선스 파일에는 원본의
`Copyright (c) Microsoft Corporation.` 고지가 포함되어 있습니다. 포함된 서드파티 코드와 에셋의 고지는
[Third-Party Notices](THIRD_PARTY_NOTICES.md)를 참고하세요.

[upstream]: https://github.com/microsoft/FreeHand
