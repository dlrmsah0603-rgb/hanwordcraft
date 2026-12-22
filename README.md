# hanwordcraft

**hanwordcraft**는 순수 Rust 워드프로세서 [WordCraft (`storytold/wordcraft`)](https://github.com/storytold/wordcraft)의 포크로, [rhwp (`edwardkim/rhwp`)](https://github.com/edwardkim/rhwp) 엔진을 통합하여 **듀얼 모드**로 동작합니다.

- **일반 문서**(`.docx`, `.doc`, `.odt`, `.rtf`, `.md` 등): 기존 WordCraft UI 및 엔진 그대로 편집
- **한글 문서**(`.hwp`, `.hwpx`, 데스크톱 GUI): `rhwp::DocumentCore` + 순수 Rust(`resvg`) 네이티브 렌더러 기반의 **HWP 네이티브 에디터 모드**로 자동 전환되어 원본 서식·표 레이아웃을 유지한 채 열기·편집·저장·PDF 내보내기 지원 (필요 시 `Edit in WordCraft` 버튼으로 WordCraft 문서로 변환 편집 가능)

> 업스트림 `storytold/wordcraft`와의 rebase/merge 충돌을 최소화하기 위해, HWP/HWPX 파싱·세션·변환 로직은 별도 크레이트(`crates/hanwordcraft-hwp`)에 격리하고, GUI 에디터는 `crates/ui-egui/src/hwp_editor.rs`에 분리해 기존 WordCraft 크레이트는 최소한의 진입점 훅만 수정했습니다.

---

## 주요 기능

- **WordCraft 기본 기능 전체**: `.docx`, `.odt`, `.rtf`, `.html`, `.md`, `.tex`, `.txt` 열기/저장, `.doc` 열기, PDF/PNG 내보내기, 리본 UI, 스타일·표·변경 내용 추적·CLI·MCP 지원
- **HWP 네이티브 에디터 모드 (`.hwp` / `.hwpx`, 데스크톱 GUI)**:
  - HWP 5.0, HWP 3.0, HWPX(KS X 6101) 자동 감지 및 원본 레이아웃 렌더링 (`rhwp` SVG → `resvg` 순수 Rust 래스터화, `skia-safe` 미사용)
  - 본문·표 셀·글상자 클릭 커서 배치(`hit_test_native`), 드래그 선택, 방향키/Enter/Backspace/Delete/Tab 편집
  - 한글 IME 조합(`Preedit`/`Commit`) 및 OS 후보창 위치 추적(`IMEOutput`)
  - 글자 서식(글꼴 크기 `-/+`, 굵게·기울임·밑줄·취소선), 문단 정렬(왼쪽/가운데/오른쪽/양쪽), 스냅샷 기반 Undo/Redo
  - `.hwp` / `.hwpx` 직접 저장·다른 이름으로 저장, 네이티브 PDF 내보내기, `Ctrl+휠` 확대/축소, `Edit in WordCraft` 전환
- **CLI & 변환 어댑터 (`hanwordcraft-hwp`)**:
  - `wordcraft-cli`를 통한 `.hwp`/`.hwpx` → `.docx`/`.pdf`/텍스트 추출 및 정보 조회
  - 배포용 문서(`ViewText`) 복호화, 비밀번호 보호 문서(GUI 비밀번호 입력창 및 CLI `--password` 연동), Fasoo/SoftCamp DRM 보호 문서 감지
  - 내장 `BinData` 이미지 추출, `SizeCriterion::Absolute`·`crop`·부동(`Float`)·묶음(`Group`) 그림 배치 보정
- **릴리스 바이너리 이름**: Windows 릴리스 실행 파일명 `hanwordcraft.exe`

### TODO / 알려진 제한 사항
- [x] **HWP/HWPX·PDF 원자적 안전 저장**: `wordcraft_engine::io::write_file`(`safe_save`)을 통해 임시 파일 작성·동기화 후 원자적 교체
- [x] **선택 영역 삭제 오류 전파 및 상태 보존**: 삭제 실패 시 오류를 반환하고 선택 영역/커서 및 `HwpSession` Undo/Redo·dirty·revision 상태를 보존
- [x] **`rhwp_original` 커밋 고정 및 검증**: `rhwp-original.rev`, `scripts/setup-rhwp.ps1`/`sh`, `build.rs` 버전 검증(`HANWORDCRAFT_STRICT_RHWP_REV=1`로 엄격 차단 가능)
- [x] **비동기 백그라운드 래스터화 및 SVG 해시 증분 캐시**: 문서 revision 변경 시 전체 캐시를 비우지 않고 변경된 페이지만 백그라운드 스레드에서 래스터화
- [x] **연속 타이핑 Undo 스냅샷 병합·이벤트 선처리·툴바 속성 캐싱**: 600ms 연속 입력/삭제 병합으로 매 키입력 `Document::clone()` 제거, `handle_canvas_events` 렌더링 선처리 및 인접 페이지 250ms 디바운스, `(revision, cursor)` 기준 툴바 속성 캐싱 적용
- [ ] **렌더링 파이프라인 구간별 ms 계측**: `rhwp` 편집 / SVG 생성(내장 폰트 CSS 포함) / `usvg` 파싱 / `resvg` 래스터화 / GPU 업로드 구간 실측으로 병목 우선순위 확정
- [ ] **페이지 내부 부분 영역(dirty region) 증분 렌더링 및 `set_partial` 업로드**: 현재 변경된 페이지는 페이지 단위로 SVG 재생성·전체 래스터화·전체 텍스처 업로드 수행
- [ ] **중간 SVG XML 직렬화·파싱 우회 검토**: 데스크톱 경로에서 내장 폰트 data URI 재직렬화/파싱 제거 또는 `PageLayerTree` 직접 래스터화 검토
- [ ] **입력 중 로컬 에코(Optimistic Overlay) 검토**: 백그라운드 래스터화 완료 전 방금 입력한 글자를 커서 위치에 임시 오버레이로 즉시 표시해 시각적 반영 지연 단축
- [ ] **`rhwp` 로컬 편집 경로(`allow_local`) 검토**: `insert_text_native()`의 전체 재페이지네이션을 줄일 수 있는 빠른 경로 연동 검토
- [ ] **HWP 캔버스 우클릭 컨텍스트 메뉴 구현**: 현재 HWP 네이티브 캔버스에서 우클릭 메뉴(복사·잘라내기·붙여넣기, 글자/문단 모양, 표 편집 등)가 동작하지 않음
- [ ] **고급 편집 UI 확장**: HWP 네이티브 모드에서의 표 행/열 추가·삭제, 그림 삽입, 찾기/바꾸기, 다중 문단 드래그 선택
- **WASM 미지원 범위**: WebAssembly(`wasm32`) 빌드에는 `rhwp`와 `resvg` 기반 HWP 네이티브 로더/에디터를 포함하지 않습니다 (`not(wasm32)` 조건부 컴파일 격리).

---

## 아키텍처

```text
hanwordcraft/
├── crates/
│   ├── hanwordcraft-hwp/   # [L2] rhwp IR → wordcraft-doc 변환 + 네이티브 HwpSession (신규)
│   ├── engine/             # [L4] .hwp/.hwpx 확장자 분기 (not(wasm32) 조건부 의존)
│   ├── ui-egui/            # [L6] hwp_editor.rs (듀얼 모드 HWP 툴바/캔버스) + 최소 진입점 훅
│   └── ...                 # 기존 WordCraft 크레이트
├── apps/
│   ├── wordcraft/          # 데스크톱 GUI 앱 (릴리스 바이너리: hanwordcraft.exe)
│   └── wordcraft-cli/      # CLI 도구 (convert, info, text, inspect, render 등)
└── rhwp_original/          # 원본 rhwp 소스 (무수정, workspace exclude, default-features = false)
```

- `crates/hanwordcraft-hwp`는 `wordcraft-doc`(L1)만 의존하는 L2 크레이트로, `cargo xtask layers` 규칙과 워크스페이스 린트(`unsafe_code = "forbid"`)를 준수합니다.
- `rhwp_original/`은 루트 `Cargo.toml`의 `workspace.exclude`에 등록되어 있으며, `default-features = false`로 연결해 `pdf-import`, `wasm-api`, `native-skia`, 스튜디오/웹/확장/대규모 테스트 빌드를 제외합니다.

---

## 사전 요구사항

- **Rust**: `1.95` 이상 (Edition 2024)
- **Windows**: Visual Studio Build Tools (MSVC `link.exe`)
- **`rhwp_original/`**: `hanwordcraft` 저장소에는 `rhwp_original`의 소스 파일이 포함되어 있지 않으므로(클론 시 빈 폴더), 빌드 전에 아래 방법으로 **직접 클론**해야 합니다.

### `rhwp_original` 고정 커밋 설치 및 검증 (Sparse Checkout 권장)

- **현재 기준 `rhwp` 저장소**: [`dlrmsah0603-rgb/rhwp-for-hanwordcraft`](https://github.com/dlrmsah0603-rgb/rhwp-for-hanwordcraft) (업스트림 `edwardkim/rhwp`)
- **고정 커밋 기준 파일**: [`rhwp-original.rev`](rhwp-original.rev) (`v0.9.3`, `d29161a12171a8dab4982089752b25414fd2bd4f`)

권장 방법은 저장소에 포함된 스크립트로 고정 커밋을 Sparse Checkout하고 검증하는 것입니다:

```powershell
# Windows (PowerShell): 고정 커밋 클론 또는 확인
.\scripts\setup-rhwp.ps1
.\scripts\setup-rhwp.ps1 -Check

# 기존 체크아웃을 고정 커밋으로 전환 (작업 트리가 깨끗할 때만 허용)
.\scripts\setup-rhwp.ps1 -Sync
```

```sh
# macOS / Linux (POSIX sh)
./scripts/setup-rhwp.sh
./scripts/setup-rhwp.sh --check
./scripts/setup-rhwp.sh --sync
```

빌드 시 `crates/hanwordcraft-hwp/build.rs`가 `rhwp_original`의 `HEAD`와 `rhwp-original.rev`의 일치 여부를 검사해 불일치 시 경고를 출력합니다. CI나 릴리스 빌드에서 불일치를 실패로 처리하려면 `HANWORDCRAFT_STRICT_RHWP_REV=1` 환경 변수를 설정하세요.

수동으로 클론해야 할 경우(기본 브랜치 HEAD가 아닌 고정 SHA를 직접 체크아웃):

```powershell
# 1) 빈 rhwp_original 폴더가 이미 있다면 제거
Remove-Item -Recurse -Force rhwp_original -ErrorAction SilentlyContinue

# 2) Sparse + Blobless 클론 (체크아웃 보류)
git clone --filter=blob:none --no-checkout --sparse https://github.com/dlrmsah0603-rgb/rhwp-for-hanwordcraft rhwp_original

# 3) hanwordcraft 빌드·테스트에 필요한 폴더만 Sparse Checkout 설정
git -C rhwp_original sparse-checkout set --cone src crates vendor assets ttfs saved

# 4) rhwp-original.rev에 고정된 정확한 커밋 fetch 및 detached checkout
$rhwpRev = (Get-Content -Raw rhwp-original.rev).Trim()
git -C rhwp_original fetch --depth=1 origin $rhwpRev
git -C rhwp_original checkout --detach $rhwpRev
```

#### 왜 Sparse Checkout을 사용해야 하나요?
- **용량 절감 (약 25 GB → 약 200 MB)**: `rhwp` 저장소에는 `hanwordcraft` 빌드에 필요 없는 대용량 샘플·테스트·바인딩 폴더(`mydocs`, `pdf`, `samples`, `tools`, `tests`, `bindings/Flutter` 등)와 방대한 커밋 히스토리가 포함되어 있어 일반 `git clone`(또는 Sourcetree 기본 클론)으로 받으면 약 25 GB를 차지합니다.
- **업데이트 시에도 유지**: `--sparse` 설정은 `rhwp_original/.git`에 저장되므로, 이후 `git pull`(Sourcetree Pull 포함)로 최신 `rhwp` 변경 사항을 받아도 불필요한 폴더가 다시 복원되지 않고 필요한 6개 폴더(`src`, `crates`, `vendor`, `assets`, `ttfs`, `saved`)만 유지됩니다.

---

## 실행 방법

### 1. GUI 앱 실행

```powershell
# 일반 실행 (File > Open 또는 드래그 앤 드롭으로 .hwp / .hwpx 열기)
cargo run --release -p wordcraft

# 특정 .hwp / .hwpx 파일을 바로 열기
cargo run --release -p wordcraft -- "경로\문서.hwp"
```

*(개발 중 빠른 확인은 `--release` 없이 `cargo run -p wordcraft`로 실행할 수 있습니다.)*

### 2. CLI(`wordcraft-cli`) 실행

```powershell
# 문서 정보(쪽수, 문단수, 단어수 등 JSON) 확인
cargo run -p wordcraft-cli -- info rhwp_original/saved/111exam_social.hwp

# 본문 텍스트 추출
cargo run -p wordcraft-cli -- text rhwp_original/saved/s-hwpx-02.hwpx

# .hwp / .hwpx를 .docx 또는 .pdf로 변환
cargo run -p wordcraft-cli -- convert rhwp_original/saved/111exam_social.hwp out.docx
cargo run -p wordcraft-cli -- convert rhwp_original/saved/111exam_social.hwp out.pdf
```

- 암호화된 문서는 `--password <비밀번호>`, `--password-file <파일>`, 또는 환경 변수 `WORDCRAFT_PASSWORD`로 열 수 있습니다.
- 릴리스 바이너리를 미리 빌드해 두면 `target\release\hanwordcraft.exe`와 `target\release\wordcraft-cli.exe`를 직접 실행할 수 있습니다:
  ```powershell
  cargo build --release -p wordcraft -p wordcraft-cli
  ```

---

## 개발 및 검증 명령어

```powershell
# HWP 어댑터 & 네이티브 세션 테스트 / 린트
cargo test -p hanwordcraft-hwp
cargo clippy --no-deps -p hanwordcraft-hwp --all-targets -- -D warnings

# UI 듀얼 모드 HWP 에디터 / 파일 다이얼로그 / i18n 감사 테스트
cargo test -p wordcraft-ui-egui --lib hwp_editor
cargo test -p wordcraft-ui-egui --lib file_dialogs
cargo test -p wordcraft-ui-egui --lib i18n::audit
cargo clippy --no-deps -p wordcraft-ui-egui --all-targets -- -D warnings -A clippy::nonminimal_bool

# 엔진 확장자 디스패치 테스트
cargo test -p wordcraft-engine --lib hwp_and_hwpx_extensions_dispatch_to_hwp_adapter

# 워크스페이스 레이어 규칙 검사
cargo xtask layers

# 포맷 검사 (수정 크레이트 대상)
cargo fmt --check -p hanwordcraft-hwp -p wordcraft-engine -p wordcraft-ui-egui -p wordcraft-cli -p wordcraft

# wasm32 의존성 그래프에 rhwp 미포함 확인
cargo tree --target wasm32-unknown-unknown -p wordcraft-engine -p hanwordcraft-hwp
```

---

## 한글 폰트 참고 사항

`crates/fonts`는 업스트림 충돌을 피하기 위해 수정하지 않았습니다. HWP 네이티브 에디터 모드는 `resvg`의 시스템 폰트 데이터베이스(Windows 기본 폴백: `Malgun Gothic` / `Batang`)를 사용하며, WordCraft 변환 모드는 HWP의 한글/영문 글꼴 슬롯을 `CharProps.font_ea` / `CharProps.font` 및 `lang_ea = "ko-KR"`로 매핑합니다.

---

## 라이선스 및 출처

- **WordCraft (업스트림)**: [storytold/wordcraft](https://github.com/storytold/wordcraft) — `MIT OR Apache-2.0` ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE))
- **rhwp**: [edwardkim/rhwp](https://github.com/edwardkim/rhwp) — `MIT` (`rhwp_original/LICENSE`)
- **hanwordcraft-hwp 어댑터**: `MIT OR Apache-2.0`
