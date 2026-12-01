# LLM 쪽과 수집 쪽의 인터페이스

- 상태: **제안(합의 전)**. 이 문서의 내용은 아직 합의된 것이 아니다.
- 관련 이슈: #21. 이 문서는 #21 의 할 일 5개를 다룬다.
- 작성: LLM 담당. 합의 상대: BE 담당(jyx-07).
- 합의가 끝나면 상태를 "합의됨"으로 바꾸고, 바뀐 불변식과 스키마를 `docs/architecture.md` 에 같은 커밋으로 반영한다.

이 문서는 다음 원칙을 전제로 한다.

- 원본 DB 가 진실이고 위키는 파생물이다.
- DB 는 수집기만 쓴다. 위키는 위키 생성기만 쓴다.
- LLM 단계에는 쓰기 도구를 주지 않는다.
- 로그에 메시지 본문을 남기지 않는다. API 키를 코드, 로그, 커밋에 넣지 않는다.

이 문서에서 쓰는 용어는 다음과 같다.

| 용어 | 뜻 |
|---|---|
| 원본 DB | 수집기가 쓰는 SQLite 파일. 기본 경로는 `data/cookie.db` 이다. |
| LLM DB | LLM 쪽이 쓰는 SQLite 파일. 2절의 권장안에서 새로 만든다. |
| 위키 생성기 | 원본 DB 를 읽고 위키 노트를 만들어 commit 하는 프로그램(#23). |
| 질문 서비스 | 위키를 근거로 질문에 답하는 프로그램(4절). |
| 출처 ID | `<source>:<external_id>` 형식의 문자열(6절). |

## 1. 언어와 코드 위치

### 제안

- 언어는 Rust 이다. 이 결정은 이미 내려졌다.
- 코드는 같은 Cargo 워크스페이스에 `crates/llm-*` 크레이트로 둔다. 루트 `Cargo.toml` 의 `members` 에 추가한다.
- 원본 DB 접근은 `common` 크레이트를 재사용한다.

크레이트 구성 초안은 다음과 같다. 이름과 경계는 각 이슈의 구현에서 바뀔 수 있다.

| 크레이트 | 종류 | 역할 |
|---|---|---|
| `crates/llm-core` | library | LLM 호출 trait, 호출 기록, 비용 상한(#27), 출처 ID 파싱. |
| `crates/llm-wiki` | binary | 위키 생성기(#23). 출처 검증(#24)을 commit 전에 호출한다. |
| `crates/llm-ask` | binary | 질문 서비스 `POST /ask`(4절). |

### 이유

- `common::Message` 와 원본 DB 스키마를 그대로 공유한다. 스키마가 바뀌면 컴파일러가 LLM 쪽의 깨진 곳을 알려 준다.
- 빌드, 포맷, 린트, 테스트 명령이 하나다. `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` 가 두 쪽을 함께 검사한다.
- 배포 단위가 같다. 서버에 툴체인 하나만 있으면 된다.
- 별도 저장소로 나누면 스키마 사본이 생긴다. 사본은 원본과 어긋날 수 있다.
- 크레이트를 나누면 수집기 바이너리는 LLM 의존성을 갖지 않는다. 수집기는 LLM 을 호출하지 않는다는 `docs/architecture.md` 의 규칙이 의존성 그래프로 유지된다.

### `common` 에 필요한 변경

LLM 쪽은 `common` 의 다음 두 부분을 그대로 쓸 수 없다. 두 변경 모두 `common` 소유자(BE)의 동의가 필요하다.

1. `Db::open` 은 스키마를 만들고 `MIGRATIONS` 의 `ALTER TABLE` 을 실행한다. 이것은 쓰기이다. LLM 쪽에는 스키마를 건드리지 않는 읽기 전용 열기 함수가 필요하다(2절).
2. `Config::from_lookup` 은 `DISCORD_TOKEN` 이 없으면 실패한다. LLM 프로세스는 Discord 토큰을 받지 않아야 한다(5절). LLM 쪽은 자기 설정 타입을 `llm-core` 에 따로 둔다. `DATABASE_PATH` 키 이름만 공유한다.

### jyx-07 에게 확인할 질문

- Q1-1. LLM 코드를 같은 워크스페이스의 `crates/llm-*` 로 두는 데 동의하는가?
- Q1-2. `common` 에 읽기 전용 열기 함수(예: `Db::open_read_only`)를 추가하는 데 동의하는가? 추가한다면 BE 와 LLM 중 누가 작성하는가?
- Q1-3. LLM 쪽이 `common::Config` 를 쓰지 않고 자기 설정 타입을 두는 데 동의하는가?

## 2. DB 읽기 전용 경계

### LLM 쪽이 읽는 테이블과 열

| 테이블 | 읽는 열 | 쓰는 곳 |
|---|---|---|
| `messages` | `id`, `source`, `external_id`, `channel_id`, `parent_channel_id`, `channel_name`, `author_id`, `author_name`, `ts`, `text`, `url`, `edited_at`, `deleted`, `batch_id`, `processed_at` | 위키 생성기, 출처 검증 |
| `channels` | `source`, `channel_id`, `name`, `status`, `purpose` | 위키 생성기. 채널 이름과 수집 상태 확인 |
| `attachments` | `source`, `attachment_id`, `message_external_id`, `filename`, `content_type`, `text` | 위키 생성기. 마스킹된 텍스트 첨부만 |

LLM 쪽이 읽지 않는 것은 다음과 같다.

- `attachments.local_path` 가 가리키는 이미지 파일. 이미지는 마스킹되지 않는다(`docs/architecture.md` 불변식 8). 따라서 LLM 에 보내지 않는다.
- `channels.allowed_by`, `channels.allowed_at`, `channels.cursor`. 위키 생성에 필요하지 않다.

### 읽기 전용 연결 방법

LLM 쪽은 원본 DB 를 다음과 같이 연다.

- `rusqlite` 의 `OpenFlags::SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI` 로 연다. URI 는 `file:data/cookie.db?mode=ro` 이다.
- 연결 직후 `PRAGMA query_only = ON` 을 실행한다. 이것은 두 번째 방어선이다.
- `busy_timeout` 을 설정한다. 수집기가 쓰는 동안 읽기가 바로 실패하지 않게 한다.
- `immutable=1` 은 쓰지 않는다. 수집기가 계속 쓰는 파일에 쓰면 잘못된 결과를 읽을 수 있다.
- 스키마를 만들지 않고 마이그레이션을 실행하지 않는다. 필요한 열이 없으면 오류로 끝낸다.

현재 수집기는 저널 모드를 설정하지 않는다. 기본 rollback 저널에서는 읽는 동안 수집기의 쓰기가 기다린다. LLM 쪽의 읽기는 짧은 트랜잭션으로 끝낸다. 수집기가 WAL 모드(`PRAGMA journal_mode = WAL`)를 켜면 읽기와 쓰기가 서로 막지 않는다. WAL 에서는 읽기 전용 연결도 `-shm` 파일에 접근해야 한다. 따라서 두 프로세스는 같은 OS 사용자로 실행하는 것을 권장한다.

### LLM 전용 테이블의 위치

LLM 쪽에는 `runs`, `llm_calls`, `todo_candidates` 테이블이 필요하다. 3절의 처리 기록 테이블도 같은 곳에 둔다.

| 선택지 | 설명 | 장점 | 단점 |
|---|---|---|---|
| A. 같은 파일 | `data/cookie.db` 에 LLM 테이블을 추가한다. | 조인이 쉽다. 파일이 하나다. | LLM 쪽에 쓰기 연결이 필요하다. "DB 는 수집기만 쓴다" 원칙을 OS 수준에서 지킬 수 없다. 쓰기 락을 수집기와 나눈다. 스키마 소유자가 섞인다. |
| B. 별도 파일 | `data/llm.db` 를 LLM 쪽이 소유한다. 원본 DB 는 `mode=ro` 로 연다. | 원본 DB 에 대한 쓰기 권한이 코드에 없다. 백업과 삭제를 따로 할 수 있다. 수집기와 락을 나누지 않는다. | 두 파일 사이에 외래 키를 둘 수 없다. |
| C. 별도 파일과 ATTACH | B 와 같다. 다만 LLM 연결에서 `ATTACH DATABASE 'file:data/cookie.db?mode=ro' AS raw` 로 원본 DB 를 붙인다. | B 의 장점에 더해 한 쿼리로 조인할 수 있다. | ATTACH 에 URI 를 켜야 한다. |

**권장안: B 를 기본으로 하고, 조인이 필요한 곳에서 C 의 ATTACH 를 쓴다.**

- LLM DB 의 경로는 환경변수 `LLM_DATABASE_PATH` 로 받는다. 기본값은 `data/llm.db` 이다.
- LLM DB 의 행은 원본 DB 의 행을 출처 ID(`source`, `external_id`)로 참조한다. `messages.id` 는 참조하지 않는다. `messages.id` 는 `AUTOINCREMENT` 가 없어서 행 삭제 후 재사용될 수 있다.
- `docs/architecture.md` 의 Raw DB 는 수집기만 쓴다. LLM DB 는 위키 생성기와 질문 서비스만 쓴다.

### jyx-07 에게 확인할 질문

- Q2-1. 위 표의 읽기 범위에 빠진 열이나 읽으면 안 되는 열이 있는가?
- Q2-2. `channels.status = 'blocked'` 인 채널의 기존 메시지를 위키에 반영해도 되는가? 중단 후에도 메시지는 남는다.
- Q2-3. 수집기에서 WAL 모드를 켤 수 있는가? 켠다면 수집기와 LLM 프로세스를 같은 OS 사용자로 실행할 수 있는가?
- Q2-4. LLM 전용 테이블을 별도 파일 `data/llm.db` 에 두는 권장안에 동의하는가?

## 3. `processed_at` 과 `batch_id` 의 갱신 주체

### 현재 상태

- `messages.processed_at` 은 `INTEGER` 이고 기본값은 NULL 이다.
- 수집기는 이 열을 두 곳에서 NULL 로 되돌린다(`crates/common/src/db.rs`).
  - `upsert_message`: `text` 또는 `edited_at` 이 바뀌면 `processed_at = NULL`.
  - `mark_deleted`: `text = ''`, `deleted = 1`, `processed_at = NULL`.
- 수집기는 이 열을 NULL 이 아닌 값으로 쓰지 않는다. 지금은 아무도 값을 채우지 않는다.
- `mark_deleted` 는 아직 Discord 삭제 이벤트에 연결되지 않았다(`docs/architecture.md` "Not built yet").
- `batch_id` 는 수집기가 INSERT 할 때만 쓴다. 카카오톡 내보내기에서는 업로드 메시지 ID 이다. 다른 메시지에서는 NULL 이다.
- `delete_blocked_channel` 은 행을 물리적으로 지운다. 이때 지워진 행의 흔적은 원본 DB 에 남지 않는다.

### 충돌

원칙 "DB 는 수집기만 쓴다" 와 #23 의 "commit 성공 후 `processed_at` 기록" 은 함께 지킬 수 없다. `processed_at` 을 채우려면 LLM 쪽이 원본 DB 에 써야 한다.

또한 #23 의 방식에는 경쟁 조건이 있다.

1. 위키 생성기가 T1 에 메시지를 읽는다.
2. 수집기가 T2 에 같은 메시지를 수정하고 `processed_at = NULL` 로 둔다.
3. 위키 생성기가 T3 에 commit 하고 `processed_at` 을 채운다.
4. T2 의 수정은 처리되지 않았는데 처리된 것으로 표시된다.

어느 선택지든 "읽은 시점의 버전"과 "처리 기록"을 함께 비교해야 이 문제를 막는다.

### 선택지

| 선택지 | 설명 | 장점 | 단점 |
|---|---|---|---|
| A. 예외 허용 | 위키 생성기에 `messages.processed_at` 만 쓰는 권한을 준다. UPDATE 조건에 읽은 시점의 `edited_at`, `deleted` 를 넣는다. | #23 문구와 일치한다. 스키마 변경이 없다. | 원본 DB 쓰기 연결이 LLM 쪽에 생긴다. 쓰기 범위를 코드 리뷰로만 지킨다. 수집기와 쓰기 락을 나눈다. |
| B. 별도 처리 기록 | LLM DB 에 `processed_messages` 테이블을 둔다. 원본 DB 는 읽기 전용으로 남는다. | 원칙을 그대로 지킨다. 실행(`runs`)과 처리 기록을 함께 남긴다. | "미처리" 판정에 버전 비교가 필요하다. `processed_at` 열이 쓰이지 않는다. |
| C. 수집기 쪽 API | 위키 생성기가 수집기 프로세스에 "처리 완료"를 알린다. 수집기가 `processed_at` 을 쓴다. | 원본 DB 의 쓰기 프로세스가 하나로 남는다. | 수집기(Discord 봇)에 HTTP 나 IPC 를 새로 만들어야 한다. 수집기가 꺼져 있으면 기록을 잃는다. |

**권장안: B.** 처리 기록 테이블 초안은 다음과 같다. 최종 스키마는 #23 에서 정한다.

```sql
-- data/llm.db
CREATE TABLE IF NOT EXISTS processed_messages (
    source       TEXT NOT NULL,     -- 원본 DB messages.source
    external_id  TEXT NOT NULL,     -- 원본 DB messages.external_id
    version      TEXT NOT NULL,     -- 처리한 시점의 버전 키
    run_id       INTEGER NOT NULL,  -- runs.id
    processed_at INTEGER NOT NULL,  -- unix seconds, UTC. wiki commit 성공 후
    PRIMARY KEY (source, external_id)
);
```

권장안의 동작은 다음과 같다.

- 위키 생성기는 메시지를 읽을 때 버전 키를 함께 읽는다.
- 위키 commit 이 성공하면 같은 버전 키로 `processed_messages` 를 쓴다. #23 의 "commit 성공 후 `processed_at` 기록" 은 "commit 성공 후 LLM DB 에 처리 기록"으로 읽는다.
- 미처리 메시지는 처리 기록이 없거나, 기록의 버전 키가 현재 버전 키와 다른 메시지이다. 조인은 ATTACH(2절 선택지 C)로 한다.
- commit 과 처리 기록 사이에 프로세스가 죽으면 다음 실행이 같은 메시지를 다시 처리한다. 위키 생성기는 같은 입력을 다시 처리해도 같은 노트를 만들어야 한다.
- 처리 기록은 있는데 원본 DB 에 행이 없으면 `delete_blocked_channel` 로 지워진 메시지이다. 위키 생성기는 이것을 삭제로 처리하고 노트에서 그 출처를 뺀다.
- 수집기는 지금처럼 `processed_at` 을 NULL 로 되돌려도 된다. 권장안에서 이 동작은 해가 없다. 다만 이 열은 의미를 잃는다.

버전 키의 후보는 다음 두 가지이다.

| 후보 | 값 | 한계 |
|---|---|---|
| V1. 현재 열로 계산 | `edited_at` 과 `deleted` 의 조합 | 수집기 변경이 없다. `edited_at` 이 그대로인데 `text` 만 바뀌면 감지하지 못한다. `upsert_message` 는 이 경우에도 `text` 를 갱신한다. |
| V2. 수집기가 열 추가 | `messages.revision INTEGER NOT NULL DEFAULT 0`. 수집기가 `processed_at = NULL` 로 되돌리는 모든 곳에서 1 증가 | 수집기의 스키마와 `MIGRATIONS` 변경이 필요하다. 모든 변경을 감지한다. |

**권장: V2.** V2 가 합의되기 전에는 V1 로 시작한다.

`batch_id` 에 대한 제안은 다음과 같다.

- `batch_id` 는 수집기만 쓴다. 뜻은 "한 업로드에서 온 행의 묶음"으로 유지한다.
- LLM 쪽은 `batch_id` 를 쓰지 않는다. 대화 단위 묶음과 실행 단위는 LLM DB 의 `runs` 와 #23 의 테이블에 둔다.
- 카카오톡 내보내기의 중복 정리는 위키 생성기가 한다. 이것은 `docs/architecture.md` 와 같다.

### jyx-07 에게 확인할 질문

- Q3-1. 권장안 B(LLM DB 의 처리 기록)에 동의하는가? 동의하면 #23 의 "commit 성공 후 `processed_at` 기록" 문구를 고쳐야 한다. 이슈 수정은 누가 하는가?
- Q3-2. `messages.revision` 열(V2)을 수집기에 추가할 수 있는가? 추가하지 않으면 V1 의 한계를 받아들이는가?
- Q3-3. B 를 택하면 `processed_at` 열을 그대로 둘 것인가, 나중에 쓰지 않는 열로 문서에 표시할 것인가?
- Q3-4. `batch_id` 를 수집기 전용으로 두는 데 동의하는가?
- Q3-5. `delete_blocked_channel` 이 행을 지울 때 LLM 쪽에 따로 알릴 필요가 있는가? 권장안은 알림 없이 처리 기록과 원본 DB 를 비교한다.
- Q3-6. Discord 수정과 삭제 이벤트를 언제 연결할 예정인가? 연결 전에는 위키가 수정과 삭제를 반영하지 못한다.

## 4. 질문 답변 서비스 `POST /ask`

### 제안

- 질문 답변은 별도 바이너리 `llm-ask` 의 HTTP 서비스로 준다.
- 디코 봇 같은 소비자가 이 서비스를 호출한다. 소비자는 LLM API 키를 갖지 않는다.
- 서비스는 위키를 근거로 답한다. 원본 DB 를 근거로 쓸지는 아래 질문 Q4-3 으로 정한다.
- 서비스는 `127.0.0.1` 또는 내부망에만 바인딩한다. 호출자는 `Authorization: Bearer <ASK_SERVICE_TOKEN>` 을 보낸다.
- 서비스는 질문 본문과 답변 본문을 로그에 남기지 않는다. 로그에는 요청 ID, 상태 코드, 토큰 수, 소요 시간만 남긴다.
- 비용 상한과 사용자별 횟수 상한은 #27 의 규칙을 따른다.
- 질문은 대화 방(`channels.purpose = 'talk'`)에서 받는다. 대화 방은 수집하지 않는다.

다른 선택지는 소비자 바이너리 안에서 라이브러리로 호출하는 방식이다. 이 방식은 HTTP 가 필요 없다. 그러나 API 키와 LLM 의존성이 소비자 프로세스에 들어간다. 그래서 권장하지 않는다.

### 요청과 응답 초안

아래는 `.claude/rules/openapi.md` 를 따른 OpenAPI 초안이다. 최종 계약은 질문 서비스 이슈에서 정한다.

```yaml
openapi: 3.1.0
info:
  title: cookie-oven 질문 서비스
  version: 0.1.0
paths:
  /ask:
    post:
      summary: 위키 근거 질문 답변
      description: 위키 노트를 근거로 답합니다. 근거가 없으면 답하지 않습니다.
      security:
        - bearerAuth: []
      requestBody:
        required: true
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/AskRequest'
            example:
              question: 로그인 API 는 누가 맡기로 했나요?
              asker:
                source: discord
                user_id: '123456789012345678'
              channel:
                source: discord
                channel_id: '234567890123456789'
      responses:
        '200':
          description: 답변
          content:
            application/json:
              schema:
                $ref: '#/components/schemas/AskResponse'
              example:
                answer: 로그인 API 담당은 아직 정해지지 않았습니다.
                grounded: true
                citations:
                  - note_path: decisions/login-api.md
                    source_ids:
                      - discord:1234567890
                usage:
                  input_tokens: 1200
                  output_tokens: 150
        '400':
          description: 잘못된 요청
        '401':
          description: 인증 실패
        '429':
          description: 사용자별 호출 상한 초과
        '503':
          description: 일일 예산 소진 또는 LLM 호출 실패
components:
  securitySchemes:
    bearerAuth:
      type: http
      scheme: bearer
  schemas:
    Party:
      type: object
      required: [source, user_id]
      properties:
        source:
          type: string
          example: discord
        user_id:
          type: string
    Channel:
      type: object
      required: [source, channel_id]
      properties:
        source:
          type: string
        channel_id:
          type: string
    AskRequest:
      type: object
      required: [question, asker, channel]
      properties:
        question:
          type: string
          minLength: 1
          maxLength: 2000
        asker:
          $ref: '#/components/schemas/Party'
        channel:
          $ref: '#/components/schemas/Channel'
    Citation:
      type: object
      required: [note_path, source_ids]
      properties:
        note_path:
          type: string
          description: 위키 저장소 루트 기준 경로입니다.
        source_ids:
          type: array
          items:
            type: string
            pattern: '^[a-z]+:.+$'
    AskResponse:
      type: object
      required: [answer, grounded, citations]
      properties:
        answer:
          type: string
        grounded:
          type: boolean
          description: 근거 노트를 찾았으면 true 입니다.
        citations:
          type: array
          items:
            $ref: '#/components/schemas/Citation'
        usage:
          type: object
          properties:
            input_tokens:
              type: integer
            output_tokens:
              type: integer
```

### jyx-07 에게 확인할 질문

- Q4-1. 질문 답변을 HTTP 서비스로 주는 데 동의하는가? 호출자는 어느 프로세스인가? 도비 봇인가, 기존 수집 봇인가?
- Q4-2. 질문 서비스를 수집기와 같은 서버에서 실행해도 되는가? 포트와 바인딩 주소의 제약이 있는가?
- Q4-3. 답변 근거를 위키로만 제한하는가, 원본 DB 도 읽게 하는가? 위키만 쓰면 "소비자는 위키만 읽는다"와 일치한다.
- Q4-4. 대화 방(`purpose = 'talk'`)을 등록하는 기능은 누가 언제 만드는가? 지금은 아무것도 `'talk'` 채널을 만들지 않는다.
- Q4-5. `asker.user_id` 를 사용자별 호출 상한(#27)의 키로 써도 되는가?

## 5. API 키 보관 위치

### 제안

- LLM API 키는 서버의 환경변수로만 준다. 파일, 코드, 로그, 커밋에 넣지 않는다.
- `.env.example` 에는 키 이름만 적고 값은 비워 둔다. 개발자는 자기 `.env` 에 값을 넣는다. `.env` 는 커밋하지 않는다.
- 각 프로세스는 자기에게 필요한 키만 받는다. 수집기는 LLM 키를 받지 않는다. LLM 프로세스는 `DISCORD_TOKEN` 을 받지 않는다.
- LLM 설정 타입의 `Debug` 는 키를 `***` 로 출력한다. 설정 오류는 키 이름만 담는다. `common::Config` 와 같은 규칙이다.
- 테스트는 실제 키를 쓰지 않는다. LLM 호출은 trait 로 추상화하고 테스트에서는 가짜 구현을 쓴다.

`.env.example` 에 추가할 이름 초안은 다음과 같다. 이 문서는 `.env.example` 을 바꾸지 않는다. 합의 후 구현 이슈에서 바꾼다.

```dotenv
# LLM provider API key (required for llm-wiki and llm-ask; never commit a value)
LLM_API_KEY=
# LLM SQLite path (optional, default: data/llm.db)
LLM_DATABASE_PATH=data/llm.db
# Bearer token that callers of POST /ask send (required for llm-ask)
ASK_SERVICE_TOKEN=
```

### jyx-07 에게 확인할 질문

- Q5-1. 서버의 환경변수는 어디서 관리하는가? systemd 단위 파일, 컨테이너 설정, 다른 비밀 저장소 중 무엇인가?
- Q5-2. 수집기와 LLM 프로세스의 환경을 분리할 수 있는가?
- Q5-3. 위 키 이름에 이의가 있는가?

## 6. 출처 ID 공유 계약

이 계약은 LLM 쪽 워커들 사이에서 이미 정했다. 수집 쪽이 지켜야 할 조건도 함께 적는다.

- 위키 노트의 출처 ID 형식은 `<source>:<external_id>` 이다. 예: `discord:1234567890`.
- 이 값은 `messages` 테이블의 `UNIQUE(source, external_id)` 와 일치한다.
- frontmatter 의 `source` 필드는 이 ID 의 YAML 리스트이다.
- ID 는 첫 번째 `:` 에서 나눈다. `external_id` 에는 `:` 가 들어갈 수 있다. 예: 카카오톡 행 `kakao:<upload message id>:<n>`.
- 출처 검증기(#24)는 모든 출처 ID 가 원본 DB 에 있는지 확인한다.

수집 쪽에 요청하는 조건은 다음과 같다.

- `source` 값에는 `:` 를 넣지 않는다. 현재 값은 `discord`, `kakao` 이다.
- 한 번 저장한 행의 `source` 와 `external_id` 는 바꾸지 않는다.
- 새 수집기(노션, GitHub)를 추가할 때 `source` 값과 `external_id` 형식을 이 문서에 적는다.

### jyx-07 에게 확인할 질문

- Q6-1. 위 조건에 동의하는가?
- Q6-2. 노션과 GitHub 수집기의 `source` 값과 `external_id` 형식은 무엇으로 할 예정인가?

## `docs/architecture.md` 와의 관계

이 문서를 쓰면서 다음을 확인했다.

- 모순은 없다. "수집기는 LLM 을 호출하지 않는다", "소비자는 위키만 읽는다", "카카오톡 중복 정리는 위키 생성기가 한다"는 이 문서와 같다.
- `docs/architecture.md` 는 "`processed_at = NULL` 은 하류가 다시 처리해야 한다는 뜻"이라고 적는다. 권장안 B 가 합의되면 이 문장의 하류 판정 방법이 바뀐다. 합의 후 `docs/architecture.md` 를 함께 고친다.
- `Db::open` 이 스키마를 쓰는 점은 `docs/architecture.md` 의 Storage 절에 적혀 있다. 읽기 전용 열기 함수가 생기면 그 절과 API 표를 고친다.

## 열린 질문 목록

| 번호 | 질문 |
|---|---|
| Q1-1 | LLM 코드를 같은 워크스페이스의 `crates/llm-*` 로 두는가 |
| Q1-2 | `common` 에 읽기 전용 열기 함수를 추가하는가, 누가 작성하는가 |
| Q1-3 | LLM 쪽이 자기 설정 타입을 두는가 |
| Q2-1 | 읽기 범위에 빠진 열이나 금지할 열이 있는가 |
| Q2-2 | 중단된 채널의 기존 메시지를 위키에 반영하는가 |
| Q2-3 | 수집기에서 WAL 모드를 켜는가, 같은 OS 사용자로 실행하는가 |
| Q2-4 | LLM 전용 테이블을 `data/llm.db` 에 두는가 |
| Q3-1 | 처리 기록을 LLM DB 에 두는가, #23 문구는 누가 고치는가 |
| Q3-2 | `messages.revision` 열을 추가하는가 |
| Q3-3 | `processed_at` 열을 어떻게 다루는가 |
| Q3-4 | `batch_id` 를 수집기 전용으로 두는가 |
| Q3-5 | 채널 삭제를 LLM 쪽에 알릴 필요가 있는가 |
| Q3-6 | Discord 수정과 삭제 이벤트를 언제 연결하는가 |
| Q4-1 | 질문 답변을 HTTP 서비스로 주는가, 호출자는 누구인가 |
| Q4-2 | 질문 서비스의 실행 위치와 바인딩 제약 |
| Q4-3 | 답변 근거를 위키로만 제한하는가 |
| Q4-4 | 대화 방 등록 기능은 누가 언제 만드는가 |
| Q4-5 | `asker.user_id` 를 호출 상한의 키로 쓰는가 |
| Q5-1 | 서버 환경변수를 어디서 관리하는가 |
| Q5-2 | 수집기와 LLM 프로세스의 환경을 분리하는가 |
| Q5-3 | 제안한 키 이름에 이의가 있는가 |
| Q6-1 | 출처 ID 계약의 수집 쪽 조건에 동의하는가 |
| Q6-2 | 노션과 GitHub 수집기의 `source` 와 `external_id` 형식 |
