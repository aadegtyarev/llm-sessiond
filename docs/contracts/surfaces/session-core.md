# Ядро сессий

`SessionCore` управляет локальными сессиями через `HarnessPort`: хранит записи только в памяти и не знает native протокола. Историей, настройками и выполнением владеет Native CLI; HTTP/SSE даёт [daemon](local-daemon-api.md), свои процессы и каналы — [Pi](pi-text-harness.md) и [Claude](claude-code-harness.md). Полные определения [событий](../../events.md), [native семантики](../../native-commands.md), [безопасности и проверок](../../safety-and-validation.md) — обязательные части контракта.

## Операции и состояния

```mermaid
stateDiagram-v2
    [*] --> created: create
    created --> starting: start
    starting --> running: confirmed start
    starting --> failed: rejected start
    starting --> unknown: unknown start
    created --> stopped: local stop
    starting --> stopped: confirmed stop
    running --> stopped: confirmed stop
    failed --> stopped: confirmed cleanup
    unknown --> stopped: confirmed cleanup
    starting --> unknown: unknown stop
    running --> unknown: unknown stop
    failed --> unknown: unknown cleanup
    unknown --> unknown: unknown cleanup
```

| Операция | Допустимые состояния | Результат |
| --- | --- | --- |
| create | нет записи | created; повтор → `duplicate-session`; неизвестный модуль → `harness-rejected` без записи, события или эффекта |
| start | created | running; rejected → failed + `harness-rejected`; unknown → unknown + `harness-unknown` |
| command | running без stop | полный record либо local written; потерянный ответ → `harness-unknown`, неподдерживаемый compact → `harness-rejected` |
| reply | starting, running без stop | written / rejected / unknown; отсутствующий port.reply → rejected, исключение → unknown без приватной причины |
| stop | created, starting, running, failed, unknown | stopped; unknown или исключение → unknown + `harness-unknown`; rejected → `harness-rejected`, в том числе для stopped |
| get, list | любая запись | `{sessionId,status}`; явный selector добавляет `harness`, включая default |
| shutdown | до closed | сводка одного обхода |

- `SessionCore::with_port(port)` сохраняет вывод типа ответа Pi; create допускается без selector. `SessionCore::with_registry(registry)` принимает HarnessRegistry; [create_harness_registry](../../../crates/llm-sessiond-core/src/harness_registry.rs) получает opaque IDs/default от доверенной composition. Port закрепляется **до публикации create** для всех операций; изменения map влияют только на будущие create. Command: параметры неизменны, native ошибка остаётся ответом. `NativeResponse` описывает Pi, не общий envelope. Команды конкурентны, сессии независимы; собственных очереди, input/run coordinator, idle admission или used IDs нет. Stop не abort RPC.
- Get/list — не history/run/liveness. Изменение list не меняет карту; команды и ответы клонируются в собственные значения, не разделяемые с источником. Reply: written означает callback+drain, не ACK. После stop/смены поколения поздний результат становится unknown; ошибки admission отдельны.

`CoreError.code`; private причины не раскрываются. [Сигнатуры](../../../crates/llm-sessiond-core/src/core.rs), [типы](../../../crates/llm-sessiond-core/src/types.rs):

| code | Ситуация |
| --- | --- |
| `closed` | admission закрыт shutdown |
| `duplicate-session` | повторный create |
| `session-not-found` | операция над несуществующей записью |
| `invalid-state` | операция не в своём состоянии |
| `harness-rejected` | отказ harness: неизвестный модуль, rejected start/stop, неподдерживаемый compact |
| `harness-unknown` | потерянный ответ, unknown start/stop, исключение port |

## Остановка и завершение работы

- Stop для created локален, без порта; для stopped отклоняется, restart запрещён. Failed/unknown очищаются через исходный port. Пока stop выполняется, конкурентный cleanup даёт unknown без второго port.stop.
- Confirmed возвращает SessionView stopped. Unknown или исключение дают unknown и `harness-unknown`. Rejected даёт `harness-rejected`; запрет снимается только без прежней неопределённости. Поздний start не оживляет stopped/unknown. После rejected stop без прежней неопределённости результат start применим. После завершённого unknown новый явный stop или первый shutdown достигает harness. Rejected новой попытки сохраняет прежнюю неопределённость и запрет команд. Автоматических retry/replay/fallback нет.
- Shutdown синхронно закрывает create/start/command/reply/stop/get/list/subscribe (`closed`). Начатые операции могут закончиться; полученный ответ сохраняется, потерянный не выдумывается. Единственный обход пропускает только stopped. Сводка содержит IDs **этого обхода**: `stoppedSessionIds` для confirmed, `uncertainSessionIds` для unknown, `failedSessionIds` для rejected. Это не история или завершение модели/всех конкурентных операций.
- Повторный shutdown возвращает тот же Pending и результат, не новый cleanup. После closed публичный stop недоступен. [Подтверждение выхода и пределы очистки](../../safety-and-validation.md#остановка) обязательны. [Реализация гонок](../../../crates/llm-sessiond-core/src/harness_session.rs).

## События и ограничения

Subscribe не даёт replay. Источник задаёт callback start, не native file identity. Поля, gates, snapshots, получатели, FIFO и изоляция подписчиков полностью определены в [правилах доставки](../../events.md#маршрут-и-доставка). Представления не раскрывают private records/config/stderr. Payload не фильтруется от секретов; Core не логирует prompts. [Нецели и пределы проверки](../../safety-and-validation.md) обязательны; универсального контроллера нет. Процесс изменений: [development](../development.md), [метаконтракт](../meta-contract.md).
