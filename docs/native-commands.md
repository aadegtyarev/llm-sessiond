# Native команды и результаты

Payload и результаты команд Pi и Claude: что отправляет клиент и что означает HTTP200. Native tools имеют права child; payload не secret-filtered — [безопасность](safety-and-validation.md).

## Отправка

Подпишитесь на [events](events.md), выполните start. В running без stop отправляйте объект через POST `/sessions/:sessionId/command` или CLI `llm-sessiond client --config FILE command ID < request.json`. Wrapper нет; CLI передаёт **исходную stdin строку**, не пересериализует JSON.

- Pi prompt: `{"type":"prompt","message":"Привет","streamingBehavior":"followUp"}`
- Claude user: `{"type":"user","message":{"role":"user","content":"Привет"},"session_id":"","parent_tool_use_id":null}`

Это формы по source, не реальные результаты. Daemon не подменяет параметры, не применяет allowlist/file/domain guards и не делает readback/proof запросов. `streamingBehavior` выбирает клиент, default не добавляется. [Native ownership](safety-and-validation.md#данные-и-native-владение).

## Результаты

Pi — prompt и question:

```mermaid
sequenceDiagram
    participant C as Клиент
    participant D as Pi adapter
    participant N as Pi
    C->>D: command prompt
    D->>N: JSONL, UUID id
    N-->>D: response
    D-->>C: HTTP200 полный response
    N-->>D: text_delta, tool
    D-->>C: SSE core frames
    N-->>D: question
    D-->>C: SSE core question
    C->>D: reply requestId и method
    D->>N: JSONL reply
    D-->>C: HTTP200 written, rejected или unknown
```

Claude — control_request, one-way record и явный permission answer:

```mermaid
sequenceDiagram
    participant C as Клиент
    participant D as Claude adapter
    participant N as Claude
    C->>D: command control_request
    D->>N: JSONL request_id
    N-->>D: control_response
    D-->>C: HTTP200 control_response
    C->>D: command user
    D->>N: JSONL record
    D-->>C: HTTP200 written
    N-->>D: result
    D-->>C: SSE native-record
    C->>D: command control_response
    D->>N: явный permission answer
    Note over C,N: written и result не упорядочены
```

| Ввод | HTTP200 результат |
| --- | --- |
| Pi command | Весь response: `id/type/command/success`, data/error и любые optional fields; UUID id генерирует adapter |
| Claude control_request | Весь control_response по nested `response.request_id`, включая native error/metadata |
| Claude user/explicit control_response/прочие one-way | Только `{kind:'written'}`: local callback + drain |
| Pi reply | `{kind:'written'/'rejected'/'unknown'}`: локальный исход, не native ACK |

- Pi `success:false` и Claude control error остаются HTTP200/exit0. Written не подтверждает приём, исполнение или завершение Native. Потеря ожидаемого response →409 `harness-unknown`; уже полученный сохраняется.
- Result завершает native turn, не все background tasks; one-way result приходит отдельным SSE native-record, user-result FIFO нет. Pending control не блокирует interrupt/explicit answer.
- Ожидание не запускает deadline, retry/reset/abort/restart. [Wire Pi](contracts/surfaces/pi-text-harness.md), [Claude](contracts/surfaces/claude-code-harness.md#команды-и-результаты).

## Сжатие Pi

POST `/sessions/:sessionId/compact` принимает строго `{}` либо `{"customInstructions":"Сохрани решения и открытые задачи"}`. Это command `type:compact`; extra fields/нестроковые инструкции →400. Response сохраняет summary/firstKeptEntryId/tokensBefore и optional metadata. CLI принимает ноль bytes как `{}`, whitespace-only →exit2. Параллельные Pi RPC коррелируются по id, не FIFO; compact не блокирует abort/UI reply. Busy/queued/handled/refusal решает Pi. Pi 1.5 compact начинает с `await abort()`, не продолжая прерванный run. Claude compact/shortcut →409 `harness-rejected` **без write** или эмуляции summary/readback.

## Ответы на вопросы Pi

POST `/sessions/:sessionId/reply` или CLI `reply` с исходными requestId/method: `{"requestId":"question-id","method":"confirm","confirmed":true}`. Select/input: `value:string`; отмена любого метода: `cancelled:true` вместо ответа. Extra fields запрещены. RequestId — непустая строка, ограниченная только body limit. Неверный ID/method этой сессии →rejected без write. Вопрос зарегистрирован до публикации: можно ответить немедленно, в том числе при starting. Параллельные вопросы не заменяют друг друга. Expiry/options и повторные ответы решает Pi; autoanswer/retry/replay нет. Отсутствие ACK не unknown; физическая loss — unknown.

## Явный ответ Claude

Получив control_request из native-record и явно решив отказать, отправьте command:

```json
{"type":"control_response","response":{"subtype":"success","request_id":"REQUEST_ID_FROM_RECORD","response":{"behavior":"deny","message":"Явный отказ оператора"}}}
```

Сохраните request_id; complex permissions не сводятся к boolean. Autoapprove/deny/bypass нет. Pi-style reply →rejected; startup UI/permission parity не обещана. [Ошибки и body limits](api-reference.md).
