# TODO / 알려진 제한 사항

`hanwordcraft`의 HWP/HWPX 네이티브 에디터 모드 관련 완료 내역, 남은 성능·기능 과제 및 알려진 제한 사항을 관리하는 문서입니다.

## 렌더링·편집 성능 개선 과제
- [ ] **페이지 내부 부분 영역(dirty region) 증분 렌더링 및 `set_partial` 업로드**: 현재 변경된 페이지는 페이지 단위로 SVG 재생성·전체 래스터화·전체 텍스처 업로드 수행
- [ ] **중간 SVG XML 직렬화·파싱 우회 검토**: 데스크톱 경로에서 내장 폰트 data URI 재직렬화/파싱 제거 또는 `PageLayerTree` 직접 래스터화 검토
- [ ] **입력 중 로컬 에코(Optimistic Overlay) 검토**: 백그라운드 래스터화 완료 전 방금 입력한 글자를 커서 위치에 임시 오버레이로 즉시 표시해 시각적 반영 지연 단축
- [ ] **`rhwp` 로컬 편집 경로(`allow_local`) 검토**: `insert_text_native()`의 전체 재페이지네이션을 줄일 수 있는 빠른 경로 연동 검토

## 기능 확장 과제
- [ ] **고급 편집 UI 확장**: HWP 네이티브 모드에서의 표 행/열 추가·삭제, 그림 삽입, 찾기/바꾸기, 다중 문단 드래그 선택, 우클릭 메뉴 내 표 편집 항목 추가
- [ ] **프로그램 내 about 화면 수정**: 현재 wordcraft 기준으로 되어있는 화면을 수정

## 알려진 제한 사항
- **WASM 미지원 범위**: WebAssembly(`wasm32`) 빌드에는 `rhwp`와 `resvg` 기반 HWP 네이티브 로더/에디터를 포함하지 않습니다 (`not(wasm32)` 조건부 컴파일 격리).

## 완료된 항목
- [x] **HWP/HWPX·PDF 원자적 안전 저장**: `wordcraft_engine::io::write_file`(`safe_save`)을 통해 임시 파일 작성·동기화 후 원자적 교체
- [x] **선택 영역 삭제 오류 전파 및 상태 보존**: 삭제 실패 시 오류를 반환하고 선택 영역/커서 및 `HwpSession` Undo/Redo·dirty·revision 상태를 보존
- [x] **`rhwp_original` 커밋 고정 및 검증**: `rhwp-original.rev`, `scripts/setup-rhwp.ps1`/`sh`, `build.rs` 버전 검증(`HANWORDCRAFT_STRICT_RHWP_REV=1`로 엄격 차단 가능)
- [x] **비동기 백그라운드 래스터화 및 SVG 해시 증분 캐시**: 문서 revision 변경 시 전체 캐시를 비우지 않고 변경된 페이지만 백그라운드 스레드에서 래스터화
- [x] **연속 타이핑 Undo 스냅샷 병합·이벤트 선처리·툴바 속성 캐싱**: 600ms 연속 입력/삭제 병합으로 매 키입력 `Document::clone()` 제거, `handle_canvas_events` 렌더링 선처리 및 인접 페이지 250ms 디바운스, `(revision, cursor)` 기준 툴바 속성 캐싱 적용
- [x] **렌더링 파이프라인 구간별 ms 계측**: `HANWORDCRAFT_HWP_PERF=1`(또는 `debug` 로그 레벨)에서 `rhwp` 편집 / SVG 생성·해시 / `usvg` 파싱 / `resvg` 래스터화 / GPU 업로드 소요 시간 로깅
- [x] **HWP 캔버스 기본 우클릭 컨텍스트 메뉴 및 `edit.cut`·시스템 클립보드 연동**: 실행 취소·다시 실행·잘라내기·복사·붙여넣기·글자 서식·문단 정렬 메뉴 구현 및 `edit.copy`/`edit.cut` 시스템 클립보드 동기화
