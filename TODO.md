# TODO / 알려진 제한 사항

`hanwordcraft`의 HWP/HWPX 네이티브 에디터 모드 관련 완료 내역, 남은 성능·기능 과제 및 알려진 제한 사항을 관리하는 문서입니다.

## 렌더링·편집 성능 개선 과제
- [ ] **입력 중 로컬 에코(Optimistic Overlay) 보류(현재 불필요)**: `native-skia` + `patch_culling` + `set_partial` 적용 후 전 벤치마크 시나리오가 **0.19~11.20ms**(60fps 1프레임 이내)로 단축되어 생략

## 기능 확장 과제
- [ ] **고급 편집 UI 확장**: HWP 네이티브 모드에서의 표 행/열 추가·삭제, 그림 삽입, 찾기/바꾸기, 다중 문단 드래그 선택, 우클릭 메뉴 내 표 편집 항목 추가
- [ ] **프로그램 내 about 화면 수정**: 현재 wordcraft 기준으로 되어있는 화면을 수정

## 알려진 제한 사항
- **WASM 미지원 범위**: WebAssembly(`wasm32`) 빌드에는 `rhwp`, `skia-safe`, `resvg` 기반 HWP 네이티브 로더/에디터를 포함하지 않습니다 (`not(wasm32)` 조건부 컴파일 격리).
- **`rhwp_original` 커스텀 패치 및 `prettyplease` 고정**: `hanwordcraft`가 사용하는 `rhwp_original`에는 데스크톱 SVG 고속 경로·수직 dirty-band 컬링·`SkiaLayerRenderer` `patch_culling` 및 `render_patch_pixels` 공개 변경이 포함되어 있으며, `bindgen 0.73.2`의 `syn` 충돌 회피를 위해 `Cargo.lock`에 `prettyplease 0.2.37`이 고정되어 있습니다.

## 완료된 항목
- [x] **페이지 내부 부분 영역(dirty region) 증분 렌더링 및 `set_partial` 업로드**: `pending_dirty_bands` 합집합 누적, `force_full_page_rev` 폴백 가드, `TextureHandle::set_partial` 부분 업로드 적용 (`HwpSkiaRasterizer::render_band_timed` 연동)
- [x] **중간 SVG XML 직렬화·파싱 우회 (`rhwp` `native-skia` 직접 래스터화)**: `PageLayerTree` → `SkiaLayerRenderer` 직접 래스터화 및 스레드 로컬 워커 캐시 유지, `render_patch_pixels` `patch_culling`(빈 `ClipRect` 조기 종료·`Leaf` 4-HashMap 할당 전 클립 컬링) 추가 (`desktop` SVG 경로는 내장 폰트 base64 생략·`fontdb` 1회 등록·수직 컬링으로 유지)
- [x] **`rhwp` 로컬 편집 경로(`replace_body_text_local_native`) 및 표 셀 지연 페이지네이션 연동**: 본문 짧은 삽입/삭제 `replace_body_text_local_native`, 표 셀 `insert/delete_text_in_cell_native_deferred_pagination`, `cellFlowChanged`·300ms 정지·커서 이동·저장/PDF/Undo/Redo/서식 변경 배리어 flush, `last_known_cursor_rect` 캐싱 적용
- [x] **HWP 편집·렌더링 성능 실측 (`--release`, `HANWORDCRAFT_HWP_PERF=1`, `hwp_perf_benchmark_suite`)**: `blank2010` 6.26→0.19ms (1x) / 6.94→0.25ms (2x), `pr360-edward` 36.87→0.89ms / 56.25→1.27ms, `s-hwpx-02` 224.66→2.86ms / 186.20→3.12ms, `111exam_social` 본문 844.21→10.32ms / 906.60→10.69ms, `111exam_social` 표 셀 845.76→11.20ms / 963.88→11.12ms (15~86.7× 단축)
- [x] **HWP/HWPX·PDF 원자적 안전 저장**: `wordcraft_engine::io::write_file`(`safe_save`)을 통해 임시 파일 작성·동기화 후 원자적 교체
- [x] **선택 영역 삭제 오류 전파 및 상태 보존**: 삭제 실패 시 오류를 반환하고 선택 영역/커서 및 `HwpSession` Undo/Redo·dirty·revision 상태를 보존
- [x] **`rhwp_original` 커밋 고정 및 검증**: `rhwp-original.rev`, `scripts/setup-rhwp.ps1`/`sh`, `build.rs` 버전 검증(`HANWORDCRAFT_STRICT_RHWP_REV=1`로 엄격 차단 가능)
- [x] **비동기 백그라운드 래스터화 및 증분 캐시**: 문서 revision 변경 시 전체 캐시를 비우지 않고 변경된 페이지만 백그라운드 스레드에서 래스터화
- [x] **연속 타이핑 Undo 스냅샷 병합·이벤트 선처리·툴바 속성 캐싱**: 600ms 연속 입력/삭제 병합으로 매 키입력 `Document::clone()` 제거, `handle_canvas_events` 렌더링 선처리 및 인접 페이지 250ms 디바운스, `(revision, cursor)` 기준 툴바 속성 캐싱 적용
- [x] **렌더링 파이프라인 구간별 ms 계측**: `HANWORDCRAFT_HWP_PERF=1`(또는 `debug` 로그 레벨)에서 `rhwp` 편집 / 트리·SVG 생성 / `usvg`·`resvg`·`skia` 래스터화 / GPU 업로드 소요 시간 로깅
- [x] **HWP 캔버스 기본 우클릭 컨텍스트 메뉴 및 `edit.cut`·시스템 클립보드 연동**: 실행 취소·다시 실행·잘라내기·복사·붙여넣기·글자 서식·문단 정렬 메뉴 구현 및 `edit.copy`/`edit.cut` 시스템 클립보드 동기화
