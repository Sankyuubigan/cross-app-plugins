# scopes/<repo>.toml — решения по репозиторию (schema = 1)

Один файл на проверяемый репозиторий. Общие правила — в `../policy.toml`, здесь только то,
что относится к конкретному проекту. Схема строгая (`deny_unknown_fields`): опечатка в ключе —
ошибка (exit 2), а не молчаливо проигнорированное правило.

## Поля

| Поле | Смысл |
|---|---|
| `project` | имя проекта (обязательно) |
| `related_roots` | другие репозитории для cross-repo: защита pub API, поиск `HIDDEN_*`/`DISABLED_*`, `host_touch_files` |
| `public_api` | `true` для библиотек с неизвестными внешними потребителями: `dead_pub_cluster` понижается с `П` до `К` |
| `dep_ignored` | deps, используемые неявно (build.rs, proc-macro, feature-unification) — аналог `ignored` в cargo-machete |
| `[[keep]]` | стабильные якоря: `path` + ровно один из `symbol`/`contains`, обязательные `reason` и `since` |
| `[[retired]]` | ручной трекинг долга; **никогда** не используется в слепом backtest |

## Жёсткие правила `keep`

- `file:line` запрещён — строка сдвинется при первой правке, якорь протухнет молча.
- `reason` и `since` обязательны: долг нельзя прятать без объяснения и даты.
- Если якорь больше ничего не матчит — это `stale_keep` → `unresolved_targets[]` (warning),
  а рост `keep_count` — регрессия гейта.

Пример:

```toml
schema = 1
project = "plugin-cloud-routers"
related_roots = ["D:/Projects/king_orch_3"]
public_api = true

[[keep]]
path = "src/mobile/mod.rs"
symbol = "gateway_endpoint"
reason = "вызывается хостом: king_orch_3/src-tauri/src/api/chat.rs"
since = "21.12.26"
```