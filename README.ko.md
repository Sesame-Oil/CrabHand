# CrabHand

**CrabHand는 터미널과 로컬 브라우저에서 사용하는 에이전트 하네스 [Microsoft Freehand][upstream]를 Rust로
독립 재구현한 프로젝트입니다.** 네이티브 실행 파일은 `crabhand`이며, 모델에 셸 도구와 컨텍스트 관리 권한을
주는 원본의 설계를 따릅니다.

[English](README.md) · **한국어** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) ·
[Français](README.fr.md) · [Español](README.es.md)

## Freehand와 비교해 추가된 기능

[Python Freehand 0.1.5][upstream]와 비교해 CrabHand에서는 다음 작업을 할 수 있습니다.

- **Windows 네이티브 실행** — WSL 없이 Rust CLI를 실행할 수 있습니다. 셸 명령에는 Git Bash가 필요하며,
  브라우저의 통합 터미널은 Unix에서만 지원합니다.
- **미완료 응답 재시도** — `crabhand --resume-pending`으로 새 사용자 메시지를 추가하지 않고 중단된 턴을 재시도합니다.
  대화를 다른 공급자로 옮기려면 재개 옵션과 새 연결 정보에 `--switch-connection`을 함께 지정하세요.
  이 경우 기존 대화 내용도 새 공급자에게 전송됩니다.
- **응답 중 다음 모델 예약** — Alt+P 또는 `/model NAME`으로 모델을 고르고 `/effort LEVEL`로 추론 강도를 바꿀 수 있습니다.
  현재 응답은 그대로 마치고 대기 중인 다음 메시지부터 선택한 설정을 적용합니다. 선택기에서 Ctrl+R로 목록을
  새로고침할 수 있습니다. 직접 입력한 모델은 현재 터미널의 해당 연결에서만 기억합니다.
- **Codex 초기화권 자동 사용** — 기본값은 꺼짐입니다. Codex CLI에 로그인한 뒤 `/auto-reset on`을 입력하면
  **초기화권 만료 전 마지막 5분**에 자동 사용합니다. 이와 별도로 셸에서 `crabhand auto-reset watch-once`를 실행하면
  **이번 5시간 한도가 5% 이하로 남았을 때** 한 장만 사용합니다. 감시 명령은 실행 상태로 두세요.
  `/auto-reset status`로 상태를 확인하고 `/auto-reset off`로 동의를 해제합니다.
  [두 조건과 실행 요건](rust/README.md#earned-codex-reset-credits)

기존 Freehand 기능을 터미널과 스크립트에서 쓰기 위한 명령도 추가했습니다.

- **[다음 프롬프트 추천](rust/README.md#next-prompt)** — `/next`로 한 번 추천받거나 `/next on`으로 자동 추천을 켭니다.
  전체 화면에서 Tab 또는 →로 입력창에 가져오거나 Esc로 닫습니다. 제안은 자동 전송되지 않습니다.
  추천 생성에는 별도 모델 비용이 발생할 수 있으며 `/next off`로 자동 추천을 끕니다.
- **세션 복구와 대화 정리** — `crabhand sessions trash`로 휴지통을 확인하고 `crabhand sessions restore ID`로 복구합니다.
  `crabhand context trim --keep-turns 5`는 최근 5개 턴을 남기고 이전 대화는 별도로 보관합니다.
- **파일 복원과 Git 작업** — `crabhand snapshots diff`로 변경을 확인하고 `crabhand snapshots undo --path FILE`로
  파일 하나만 복원합니다. `crabhand worktree new feature/example`로 별도 작업 폴더를 만들 수 있습니다.
- **스크립트 연동** — `crabhand sessions export ID --json`과 `crabhand mcp call --json NAME TOOL`로 JSON을 받습니다.

### 세션과 초안 관리

- 브라우저에서 등록한 프로젝트의 사용자 메시지와 답변을 검색할 수 있습니다. 결과에는 일치한 부분 주변의
  내용이 표시되며 도구 출력은 제외합니다. 프로젝트 신뢰 설정 변경은 자동완성과 스킬 목록에 즉시 반영됩니다.
- 브라우저에서 프로젝트나 세션을 전환할 때 초안 저장·불러오기에 실패하면 기존 초안을 원래 대화에 유지합니다.
  응답 중 이미지를 보내려면 텍스트 전용 추가 지시 대신 **Queue**로 다음 메시지를 예약하세요.
- 터미널에서 다른 세션을 열면 미전송 이미지는 해제됩니다. 새 세션에 보낼 이미지만 다시 첨부하세요.
  전체 화면에서는 이전 대화의 초안 복구·이력 탐색 상태도 초기화합니다.

세부 비교와 남은 차이는 [Rust 이식 결과 보고서](rust/PORT-RESULTS.ko.md)를 참고하세요.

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

**바이너리 설치 (Rust 불필요)**: `crabhand-vX.Y.Z` 릴리스가 공개되면
[GitHub Releases](https://github.com/Sesame-Oil/CrabHand/releases)에서 운영체제에 맞는 압축 파일을 받거나
아래 명령으로 설치할 수 있습니다. 셸 명령 실행에는 Bash가 필요하며, Windows에서는
[Git for Windows](https://gitforwindows.org/)를 설치하세요.

Linux·macOS (x86-64 또는 ARM64):

```sh
curl -fsSL https://raw.githubusercontent.com/Sesame-Oil/CrabHand/main/install-crabhand.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

Windows x64 (PowerShell):

```powershell
irm https://raw.githubusercontent.com/Sesame-Oil/CrabHand/main/install-crabhand.ps1 | iex
$env:Path = "$env:LOCALAPPDATA\Programs\CrabHand;$env:Path"
```

위 명령은 `main`의 [셸](install-crabhand.sh) 또는 [PowerShell](install-crabhand.ps1) 스크립트를 바로 실행합니다.
실행 전에 내용을 확인하세요. 설치 시 압축을 풀기 전에 SHA-256을 검증합니다. 위 `PATH` 변경은 현재 셸에만 적용됩니다.
[설치 경로·버전 지정과 업데이트](rust/README.md#prebuilt-binaries)

**소스 빌드**: 첫 릴리스 전에는 아래 방법을 사용하세요. Linux·macOS에서 Rust 1.85 이상, C 컴파일러와 Bash가 필요합니다.

```sh
git clone https://github.com/Sesame-Oil/CrabHand.git
cd CrabHand
cargo install --locked --path rust
```

소스 빌드 시 Cargo의 실행 파일 디렉터리(기본값 `$HOME/.cargo/bin`)를 `PATH`에 추가하세요.
설치가 끝나면 작업할 프로젝트에서 실행하세요.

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
