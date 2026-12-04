# Порт на Rust

**Статус:** согласовано; реализация и приёмка не выполнены.

## Цель и наблюдаемое поведение

Один статичный бинарник `llm-sessiond` без Node и рантайм-зависимостей. Для потребителя он неотличим от v0.3.1: те же маршруты, статусы, коды ошибок, лимиты, схема конфига, SSE-фреймы, машина состояний и семантика очистки, те же флаги запуска Native CLI, те же stdout и exit-коды CLI.

- `llm-sessiond daemon` — config JSON из stdin до EOF; печатает `{"listening":{host,port}}`, на SIGINT/SIGTERM — `{"shutdown":{…}}`.
- `llm-sessiond client --config FILE [--port PORT] [--harness ID] OPERATION [SESSION_ID]` — грамматика, stdout и exit 0/1/2 без изменений.

## Интерфейсы и ограничения

- Workspace по общепринятой практике: `crates/` и `adapters/`, имя папки = имя крейта, префикс проекта как в aish. `crates/llm-sessiond-core`, `crates/llm-sessiond-api`, `adapters/llm-sessiond-pi`, `adapters/llm-sessiond-claude-code`, `crates/llm-sessiond-daemon`, `crates/llm-sessiond-client`, `crates/llm-sessiond` (бинарник, composition root; точка входа `src/main.rs`), `crates/llm-sessiond-test-support` (`publish = false`: общие фикстуры, фейки-бинарники и запускающие их process-level тесты — `CARGO_BIN_EXE_*` виден только внутри крейта с бинарником). In-process тесты — в `tests/` своего крейта. ID харнессов в API (`pi`, `claude-code`) не меняются.
- Зависимости (решение оператора 2026-12-04: общепринятая практика вместо самописного): `tokio` (рантайм `current_thread` — один поток событий, как в Node), `hyper` + `hyper-util` (HTTP/1.1 сервер), `http-body-util`, `bytes`, `tokio-stream`, `async-trait`, `serde` (derive), `serde_json`, `uuid` (v4 — id команд, как `crypto.randomUUID` в TS); `libc` (SIGTERM своему child, `cfg(unix)`; на Windows `Child::kill()`). Без axum/tower и TLS.
- Rust 1.100, edition 2024, `rust-toolchain.toml`. Локальный цикл — docker, `dev.sh`/`check.sh` как в aish.
- Windows: код компилируется (`cargo check --workspace --all-targets` в CI); тесты, smoke и сертификация — не в этой фиче.
- Допустимые отличия: порядок ключей и форматирование чисел JSON в ответах (семантически равные значения); форма bare 400/408 от HTTP-парсера; числа вне диапазона f64 (например, `1e400`) и JSON глубже 128 уровней вложенности отклоняются `serde_json`, тогда как `JSON.parse` в TS их принимает; циклическое значение команды непредставимо в `serde_json::Value`, поэтому ветка `harness-rejected` при кодировании недостижима.
- Отличия HTTP-стека, не влияющие на обещания API: фрагмент `#` в request target не отклоняется (`http::Uri` удаляет фрагмент при разборе, клиенты по RFC 9110 его не отправляют); на превышение лимита заголовков hyper отвечает bare 431 вместо bare 400; истечение headers timeout закрывает соединение без ответа; headers timeout (10 с) и дедлайн тела (15 с) считаются раздельно, поэтому медленный клиент может занять до ~25 с вместо 15 с; каждый ответ несёт `Connection: close` (keep-alive не используется); ответ на запрос с недополученным телом может задерживаться до 5 с — тело дренируется перед ответом, чтобы не сбросить соединение; дубликаты одинакового `Content-Length` hyper схлопывает в один заголовок (TS отвечает 413), различающиеся отклоняет на парсере; запрос с `Transfer-Encoding` и `Content-Length` hyper читает как chunked, удаляя `Content-Length` (Node отклоняет такой запрос на парсере).

## Сценарии

Существенные и крайние случаи переноса:

- start/stop/shutdown: stop во время start, повторный stop, shutdown при unknown, поздний start после stop.
- Потеря канала child (EOF, битый UTF8/JSON, exit) при pending command; полученный response сохраняется.
- HTTP: body > 65536, headers > 8192, query/fragment/percent-encoded path, Origin, content-type, повторный Authorization, таймауты 15s/10s.
- SSE: 32 streams, 256 frames, 1 MiB на stream; overflow закрывает stream; медленный клиент не блокирует Core.
- CLI: exit2 до HTTP на неверном вводе; redirect → exit1 без пересылки bearer; обрыв потока.

## Нецели

Direct-LLM адаптер; любое изменение поведения/API; release-пайплайн бинарников (musl, deb, apt); реальные вызовы модели; тесты и smoke на Windows; новые возможности и рефакторинг сверх перевода.

## Поверхности

Нормативное содержание не меняется: [ядро](../surfaces/session-core.md), [Pi](../surfaces/pi-text-harness.md), [Claude](../surfaces/claude-code-harness.md), [daemon API](../surfaces/local-daemon-api.md), [CLI клиент](../surfaces/api-cli-client.md) и их справочники. Обновляются только формулировки, привязанные к Node/TS: запуск, проверки, ссылки на исходники.

## Приёмка и валидация

1. `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` — зелёные локально в docker и в CI на Linux.
2. Сценарное соответствие: каждый TS-тест-сценарий v0.3.1 покрыт Rust-тестом; карта соответствия и счётчики (baseline: 569 тестов, 4 внешних smoke) — в PR; отклонения перечислены с причиной.
3. Дифференциальный гейт: TS smoke v0.3.1 (`api-external-smoke`, `api-cli-smoke`, `module-external-smoke`, `translator-session-smoke`) проходят против Rust-бинарника; изменены только точки запуска daemon/client.
4. Readiness-проба на реальных Pi 1.7.0 и Claude Code 2.1.335: listener → SSE ready → create → start → `get_state` → stop → shutdown, без вызовов модели, без оставшихся child.
5. Footprint замерен и указан: размер бинарника, RSS простоя, время до `listening`.
6. `cargo check --workspace --all-targets` зелёный на `windows-latest`.
7. Независимый ревью другой моделью в свежем контексте и приёмка parent по фактическому diff и прогону; фокус ревью — гонки start/stop/shutdown и лимиты HTTP/SSE.

## Активация

Ветка `feat/rust-port`, PR в `main`. Merge — после приёмки, зелёного CI и явного «go» оператора. PR #13 закрывается как superseded при merge. Тег и бинарники — отдельной фичей; здесь не публикуется ничего, кроме merge.
