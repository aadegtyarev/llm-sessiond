# Запустить сессию из checkout

Бинарник `llm-sessiond` из checkout, без установки службы: внешнему клиенту достаточно HTTP/JSON и SSE, импорт Rust-крейтов не нужен. Нормативная граница — [local-daemon-api](contracts/surfaces/local-daemon-api.md), HTTP — [api-reference](api-reference.md).

```mermaid
sequenceDiagram
    participant O as Оператор
    participant C as Клиент
    participant D as Daemon
    participant N as Native CLI
    O->>D: config из stdin
    D-->>O: listening
    C->>D: GET /events
    D-->>C: SSE ready
    C->>D: create и start
    D->>N: spawn и readiness
    N-->>D: observations
    D-->>C: core frames
    C->>D: command
    D->>N: native record
    C->>D: stop и shutdown
    D-->>C: сводка cleanup
```

## Сценарий

```sh
llm-sessiond daemon < /path/to/config.json
llm-sessiond client --config /path/to/config.json events
llm-sessiond client --config /path/to/config.json create demo
llm-sessiond client --config /path/to/config.json start demo
llm-sessiond client --config /path/to/config.json command demo < request.json
llm-sessiond client --config /path/to/config.json stop demo
llm-sessiond client --config /path/to/config.json shutdown
```

PowerShell: `Get-Content -Raw $config | llm-sessiond daemon`; `Get-Content -Raw request.json | llm-sessiond client --config /path/to/config.json command demo`.

- Config: [создайте собственный файл](daemon-config.md#создание-и-ввод) и сохраните напечатанный путь; файл и каталог приватны, Windows требует ACL, token не передавайте через argv/env/URL/log; launch settings задаёт оператор, не HTTP-клиент.
- Listener: передайте JSON и EOF, дождитесь stdout JSON `listening.host/port` — это только bind; нужен доступный выбранный CLI. [Readiness и права child](contracts/surfaces/local-daemon-api.md#конфигурация-и-readiness).
- `events` выполняется в другом терминале и остаётся открытым: дождитесь NDJSON `{"event":"ready","data":{}}`, затем выполняйте create/start в третьем.
- Без selector выбран Pi; для Claude create-строка — `llm-sessiond client --config /path/to/config.json --harness claude-code create demo`. Модуль закрепляется на весь lifecycle.
- Флаги — перед операцией; при config `port:0` добавляйте `--port ACTUAL_PORT` из listening, discovery нет.
- Pi question может прийти до завершения start: следите за events и отвечайте [явным reply](native-commands.md#ответы-на-вопросы-pi) с исходными requestId/method, autoanswer нет.
- `request.json` — один UTF8 JSON object без BOM до EOF по [native справочнику](native-commands.md). Stdout — полный API JSON. [Exit codes](contracts/surfaces/api-cli-client.md#вывод-и-завершение): exit0 — HTTP200, не native success/completion; written — только local write; exit1 — API/transport failure, exit2 — local input error до запроса. [Полная CLI грамматика](contracts/surfaces/api-cli-client.md#вызов), [поля событий](events.md).
- SIGINT/SIGTERM daemon используют тот же cleanup. Читайте сводку shutdown: unknown не all-cleaned, собственный child может остаться жив. После завершения удалите собственный config.

Чего не обещаем — подробно в [безопасности, cleanup и проверенных платформах](safety-and-validation.md), [HTTP ошибках/лимитах](api-reference.md), [SSE overflow](events.md#пределы):

- Listener/list/create не запускают Native CLI; **start запускает доверенный Pi/Claude с его ресурсами и startup hooks, tools работают с правами дочернего процесса, не в sandbox**.
- Разрыв events не останавливает работу, replay нет: проверьте get/list, при необходимости явно stop, без автоматического повтора команд. Чистый SSE EOF — закрытие потока, не completion.
- Stop подтверждает только наблюдённый exit/close своего child либо сохранённый факт выхода; stopped запись не перезапускается, после restart daemon список пуст.
- Display/native payload не secret-filtered.
