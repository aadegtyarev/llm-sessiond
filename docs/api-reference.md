# HTTP API: запросы и ошибки

Справочник HTTP-слоя: конвейер запроса, десять маршрутов, коды ошибок и пределы. [Запуск](local-daemon-api.md), [нормативная граница](contracts/surfaces/local-daemon-api.md).

```mermaid
flowchart TD
    R["Запрос"] --> A{"Bearer"}
    A -->|"401 auth"| F["Отказ"]
    A --> C1{"closed"}
    C1 -->|"503 closed"| F
    C1 --> T{"target и method"}
    T -->|"400 transport, 405 method"| F
    T --> B{"body"}
    B -->|"400, 413, 415"| F
    B --> C2{"closed"}
    C2 -->|"503 closed"| F
    C2 --> H["route или /events"]
    H --> J["HTTP200 JSON"]
    H --> S["SSE frames"]
```

## Транспорт

- Адрес: `http://127.0.0.1:PORT`. Каждый запрос, включая SSE, требует ровно один `Authorization: Bearer <token>`: loopback не заменяет auth. [Хранение token](daemon-config.md#создание-и-ввод).
- POST требует JSON object и `Content-Type: application/json`, допустим `charset=utf-8`; пустая операция требует `{}`. GET — без body/transfer-encoding.
- Query, percent-encoded paths и Origin отклоняются; CORS нет. Фрагмент `#` в request target не отклоняется: hyper удаляет фрагмент при разборе URI, а клиенты по RFC 9110 его не отправляют. Чтение списка с фиксированным портом: `llm-sessiond client --config /path/to/config.json list`.

## Маршруты

Успех — HTTP200, JSON результат без envelope; `/events` возвращает SSE.

| Метод и путь | Body → результат |
| --- | --- |
| POST `/sessions` | `{sessionId,harness?}` → created SessionView |
| GET `/sessions` | → SessionView[] |
| GET `/sessions/:sessionId` | → SessionView |
| POST `/sessions/:sessionId/start` | `{}` → SessionView; запускает Native CLI |
| POST `/sessions/:sessionId/command` | Native object с непустым string `type` → полный record или local written |
| POST `/sessions/:sessionId/compact` | `{}` / `{customInstructions:string}` → native compact response |
| POST `/sessions/:sessionId/reply` | QuestionReply → `{kind:written/rejected/unknown}` |
| POST `/sessions/:sessionId/stop` | `{}` → SessionView |
| POST `/shutdown` | `{}` → `{stoppedSessionIds,uncertainSessionIds,failedSessionIds}` |
| GET `/events` | → [ready/core frames](events.md) |

[Native payload, QuestionReply и результаты](native-commands.md). Command — только running без stop; Pi reply — также starting. Start имеет native startup/hook effects; bind/create не спавнят child. Shutdown закрывает admission, после cleanup — streams/listener; [unknown не all-cleaned](safety-and-validation.md#остановка).

## Сессии

ID: 1–128 ASCII `A-Z a-z 0-9 . _ -`, кроме ровно `.`/`..`; case-sensitive, допустимы `.leading`, `CON`, `--port`. `SessionView` — `{sessionId,status}`; только явный selector добавляет `harness`, включая `pi`. Get/list — локальные записи, не history/run status/idle process-liveness. Create запрещает extra fields; `harness` — непустая строка. Неверная форма →400; неизвестный модуль →409 `harness-rejected` без записи/события/spawn. Модуль закреплён на весь lifecycle. [Состояния/cleanup](contracts/surfaces/session-core.md).

## Ошибки

Форма: `{"error":{"code":"…"}}`, без private exception.

| HTTP | Code |
| --- | --- |
| 400 | `transport`, `json`, `schema` |
| 401 | `auth`; также `WWW-Authenticate: Bearer` |
| 404 / 405 | `route` / `method` |
| 409 | `closed`, `duplicate-session`, `session-not-found`, `invalid-state`, `harness-rejected`, `harness-unknown` |
| 413 / 415 | `body-too-large` / `content-type` |
| 503 | `closed`, `stream-limit` |
| 500 | `internal` |

Pi `success:false`/Claude control error — полный HTTP200 response. Reply unknown/rejected — HTTP200, не доказательство доставки. Written не native acceptance.

## Пределы

| Предел | Значение |
| --- | --- |
| Body | ≤65536 bytes |
| Headers | ≤8192 |
| Request timeout | 15s |
| Headers timeout | 10s |

Таймауты не native response deadline. Malformed/oversize body отклоняется до Core ([transport](../crates/llm-sessiond-daemon/src/server.rs), [schema](../crates/llm-sessiond-api/src/schema.rs)). HTTP parser может закрыть канал или вернуть bare400/408 без JSON; transport failure не доказывает отсутствие command effect. Не повторяйте автоматически. [SSE limits](events.md#пределы).
