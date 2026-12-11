# CrabHand

**CrabHand는 터미널과 로컬 브라우저에서 사용하는 에이전트 하네스 [Microsoft Freehand][upstream]를 Rust로
독립 재구현한 프로젝트입니다.** 네이티브 실행 파일은 `crabhand`이며, 모델에 셸 도구와 컨텍스트 관리 권한을
주는 원본의 설계를 따릅니다.

[English](README.md) · **한국어** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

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
