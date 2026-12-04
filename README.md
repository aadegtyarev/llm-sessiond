# Локальные сессии Pi и Claude Code

llm-sessiond позволяет внешнему клиенту создавать локальные сессии, передавать native команды и получать события через HTTP/JSON и SSE. В checkout есть командный клиент; импорт Rust-крейтов внешнему потребителю не нужен.

## Кто чем управляет

```mermaid
flowchart LR
    C["HTTP-клиент / CLI"]
    subgraph D["Внутри daemon"]
        H["HTTP/SSE<br/>127.0.0.1"]
        S["SessionCore<br/>записи в памяти"]
        A["Pi / Claude adapter<br/>свой child и канал"]
        H <-->|"операции / события"| S
        S <-->|"закреплённый HarnessPort"| A
    end
    N["Native CLI<br/>history, очередь, model/tools/permissions/settings"]
    C <-->|"HTTP + bearer / JSON + SSE"| H
    A <-->|"RPC / stream-json"| N
```

Daemon владеет локальным lifecycle и собственными child-процессами. Выполнение и native данные принадлежат выбранному CLI; wrapper не становится вторым run/history controller. [Контракт Core](docs/contracts/surfaces/session-core.md), адаптеры [Pi](docs/contracts/surfaces/pi-text-harness.md) и [Claude](docs/contracts/surfaces/claude-code-harness.md).

## Подготовка и проверки

Нужны Docker (rootless или нет) и Rust **1.100** — версия закреплена в `rust-toolchain.toml`. Cargo на хосте не нужен: проверки и тесты идут в контейнере `rust:1.100-bookworm`.

```sh
./check.sh
```

`./check.sh` выполняет `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` и `cargo test --workspace`. Отдельный запуск — `./dev.sh <cargo args>`. FakePort/fake children не запускают Native CLI или модели. [Проверенные платформы и пределы этих проверок](docs/safety-and-validation.md#проверки).

## Минимальный сценарий

Безопасный первый запуск использует **FakePort**, а не Pi/Claude. Он проверяет локальный путь response → stop → shutdown, не завершение модели:

```sh
./dev.sh test -p llm-sessiond-core --test core_command
```

Тест — [core_command](crates/llm-sessiond-core/tests/core_command.rs): Core с FakePort, без Native CLI и моделей.

## Перейти к Native сессии

Следуйте [руководству запуска](docs/local-daemon-api.md): приватный config → listener → SSE ready → create/start. Default — Pi; Claude выбирается явно. Нужны доверенный установленный Native CLI и его собственные ресурсы/доступ к provider. Listener/list/create не спавнят child; **start запускает Native с startup hooks и tools с правами child, не в sandbox**.

Bearer обязателен даже на loopback/SSE. Token не передают через argv/env/URL/log; Windows требует приватный ACL. Display и полные native payload не фильтруются от секретов. Локальные записи не переживают restart; written/response не доказывают run completion, unknown cleanup не означает all-cleaned. Полные ограничения — в [безопасности и валидации](docs/safety-and-validation.md).

Для конкретного вопроса: [config](docs/daemon-config.md), [HTTP запросы и ошибки](docs/api-reference.md), [CLI грамматика/exit/EOF](docs/contracts/surfaces/api-cli-client.md), [события](docs/events.md), [native payload и результаты](docs/native-commands.md). [Нормативная граница API](docs/contracts/surfaces/local-daemon-api.md) включает эти справочники.

Перед изменениями прочитайте [обязательный контракт разработки](docs/contracts/development.md) и согласованный feature-контракт. Процесс согласования, review и завершения задаёт [метаконтракт](docs/contracts/meta-contract.md). Merge не означает deployment.
