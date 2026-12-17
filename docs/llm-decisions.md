# LLM 한도 관리 결정 기록

이 문서는 `llm-client`와 `llm-budget`의 설계 결정과 이유를 적는다. 코드만 보고는 이유를 알 수 없는 결정만 적는다. 관련 이슈: #97, #44.

## 2026-12-17 (#97)

### 전송 오류 이름을 종류별로 나눈다

- 결정: `LlmError::Transport`의 `kind()`는 `transport_connect`, `transport_timeout`, `transport_body`, `transport_request`, `transport_other` 중 하나를 돌려준다.
- 이유: `llm_calls.error_kind`에서 연결 실패와 타임아웃을 구분해야 원인을 알 수 있다.
- 제약: 이름에 URL, 헤더, 본문 텍스트를 넣지 않는다.

### 한도 소진은 기록 저장과 무관하게 같은 프로세스에서 막는다

- 결정: `BudgetedClient`는 `QuotaExhausted`를 받으면 결과 기록을 쓰기 전에 그날 번호를 메모리에 둔다. 호출 전 검사는 그 날짜와 같으면 막는다.
- 이유: 기록 쓰기가 계속 실패하면 DB의 `insufficient_quota` 행이 없다. 그러면 다음 호출이 막히지 않는다.
- 한계: 메모리 값은 프로세스마다 따로 있다. 다른 프로세스는 DB 행으로만 막힌다. README에도 적었다.
- 날짜 규칙: 저장하는 날짜는 기존 값과 새 값 중 큰 값만 쓴다(단조 증가). 이유: 더 이른 날짜의 늦은 `QuotaExhausted` 응답이 이미 설정된 차단을 풀면 안 되기 때문이다. 재현 테스트 `quota_block_day_is_not_moved_back_by_a_late_earlier_day_reply`로 확인했다.

### 잔액 헤더는 응답 도착 시각 순서로 고른다

- 결정: 응답이 도착하면 `Clock::now_millis()`로 시각(ms)을 잡아 `llm_calls.responded_at`에 저장한다. 잔액 헤더는 `responded_at`이 가장 큰 행을 고르고, 같으면 `finished_seq`가 큰 행을 고른다. 헤더 뒤의 사용량 계산도 같은 순서를 쓴다.
- 이유: 결과 기록 쓰기가 늦어지면 `finished_seq`는 실제 응답 순서와 다를 수 있다. 그러면 오래된 높은 잔액이 최신으로 뽑혀 잔액이 실제보다 높게 계산된다. 재현 테스트 `delayed_result_write_does_not_make_an_older_response_the_latest`로 확인했다.
- 대안 (채택하지 않음): 응답 도착 때 DB 순번을 따로 쓰는 방법. 쓰기가 한 번 더 생기고 그 쓰기도 실패할 수 있어서 채택하지 않았다.
- 기존 DB: `responded_at`은 NULL로 추가된다. NULL 행은 0으로 보고 `finished_seq` 순서로만 정렬된다. 새 행은 항상 기존 행보다 뒤에 있다고 본다.
- 제약: `Clock::now_millis()`의 기본 구현은 `now_unix() * 1000`이다. 초 단위 테스트 시계에서는 같은 초의 응답이 `finished_seq`로 정렬된다.
