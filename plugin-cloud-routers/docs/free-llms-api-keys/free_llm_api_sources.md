# Бесплатные LLM API и раздачи: источники и мониторинг

> **ЧТО ЭТОТ ФАЙЛ.** Где искать новые бесплатные LLM API, следить за раздачами ZCode
> и ловить временные окна: трекеры акций, Telegram, Reddit, GitHub-репозитории (Tier 1–3)
> и чёрный список фейков.
>
> **СВЯЗАННЫЕ ФАЙЛЫ:**
> - Актуальный ТОП-рейтинг бесплатных вариантов и правила: `free_llm_coding_ranking.md`
> - Полные досье провайдеров, Чёрный список и категории C/D: `free_llm_api_providers.md`
> - Платные API-подписки (крипта / без привязки карт): `paid_api_coding_subscriptions.md`

**Последнее обновление: 2026-12-21.** Добавлены `freellmapi.link` (ежедневный трекер 194+ free API),
`freellmapihub.com`, `IdoY12/awesome-free-ai-apis`, `free-llm.com/changelog` (`FREE-TIER-CHANGELOG.md`),
`freellm.net`, `geekicool.com`, трекеры платных подписок (`coding-plan.org`, `jia.je/kb`).
Метрика живости GitHub-репо — **ТОЛЬКО `pushed_at`** (не `updated_at`).

## ⚠️ ГЛАВНАЯ ЛОВУШКА АГРЕГАТОРОВ

Даже свежие списки постоянно врут по 4 параметрам:
1. **Ложное «Credit Card: No»:** в списках висели Cerebras, AMD Token Lab (блок РФ+VPN), CheapLLM (просит карту на триал).
2. **Ложная пригодность для кодинга:** агрегаторы хвалят `Runcrate` (вечный `529` / сняты `:free`), `Intern InkStone` (~5 req/д), `Dahl` (100M разово + лаги Gonka), `LLMTR` (модель не отвечает), `Zro` (1–2M/д), `OVHcloud` (2 RPM / ключи без карты отклонены), `Gonka` (лаги + 3M разово), `Coarena` (2 мин), `SandBase` (перегрузка / ошибки на новых акках), `Inpherio`/`Kado`/`AnyAPI`/`LiteRouter`/`MegaNova`/`Regolo`/`Malibu`/`Inferway`/`Vaaya`/`Architect` (50 RPD–2M/день).
3. **Задержки смерти и фейки:** `100milionseek` и `aethercomputee.com` отваливаются/сломаны раньше, чем их вычистят из списков; `GrexLabs` рекламирует несуществующие/невышедшие модели (`deepseek-r2:free`, `kimi-k4:free`).
4. **Платное мошенничество в поиске:** **`openlimits.app`** обещает Opus/GPT-6/GLM 5.3 за крипту, а реально подсовывает MiniMax-M3.

**Правило:** агрегатор = только наводка. Реальные квоты, карту, `+7` и стабильность проверять живым тестом.

---

## 1. МОНИТОРИНГ ЖИВЫХ РАЗДАЧ И НОВЫХ API (первый эшелон!)

### Трекеры свежих бесплатных API и временных раздач (проверены 05–07.12.2026)
- **`https://github.com/nejib1/Free-LLM/blob/main/FREE-TIER-CHANGELOG.md`** (и веб `https://free-llm.com/changelog` + RSS) — ⭐ **лучший ежедневный лог** «кто стал бесплатным / кто закрыл free-тир» (88 провайдеров, 466 моделей, именно отсюда пойманы `LLMTR`, закрытие `ArliAI Free` и чистка Cloudflare).
- **`https://freellm.net`** (зеркало `open-free-llm-api`) — 298–516 моделей, `STATUS.md` и ежедневная проверка.
- **`https://aipromonow.com`** — ⭐ лучший трекер **временных акций и квот** (RSS + голосование *Still works / Expired now*).
- **`https://freellmapi.link`** — ежедневный трекер 194+ free/trial API с журналом изменений по датам (пойман возврат `Inferaft`, `Openference`, `NaraRouter` и `OrcaRouter`).
- **`https://freellmapihub.com`** — датасет бесплатных API без карты с перепроверкой точных лимитов.
- **`https://freeaiapi.org`** — новости временных API-ивентов и каталоги провайдеров.
- **`https://geekicool.com`** (раздел AI/Модели) и **`https://github.com/jiuyuan233/wool-gathering`** — китайские ленты свежих раздач и триалов без привязки карт.
- **`https://coding-plan.org`** и **`https://jia.je/kb/en/software/coding_plan`** — мониторинг цен и лимитов **платных** Coding Plan подписок (для `paid_api_coding_subscriptions.md`).

### Telegram и комьюнити
- **`https://t.me/AIUngated` (AI Ungated)** — живой русскоязычный Telegram-канал с тестами бесплатных LLM API и реальных лимитов.
- **Reddit:** `r/ZaiGLM`, `r/opencodeCLI`, `r/LocalLLaMA`.

---

## 2. GITHUB-РЕПОЗИТОРИИ: Tier 1 (эталон)

- **`https://github.com/mnfst/awesome-free-llm-apis`**
  ⭐ ~12 000+ | живые пуши в декабре 2026 | CC0.
  Структурированный **`data.json`** (`raw.githubusercontent.com/mnfst/awesome-free-llm-apis/main/data.json`) и ссылки на первоисточники.
- **`https://github.com/open-free-llm-api/awesome-freellm-apis`**
  ⭐ ~6 500 | авто-синк с `freellm.net` в декабре 2026 (свежий пуш 05–07.12). **НЕ путать** с фейк-клоном `freellms/*`.
- **`https://github.com/nejib1/Free-LLM`**
  ⭐ ~1 255 | ежедневное обновление `FREE-TIER-CHANGELOG.md` в декабре 2026.

## 3. Tier 2 и Tier 3 (вторичные — сверять `pushed_at`)

- `https://github.com/mvalentsev/awesome-free-ai-coding` — 117 предложений и 146 моделей, перепроверка пробами 2 раза в неделю (уклон в кодинг-агенты).
- `https://github.com/IdoY12/awesome-free-ai-apis` — свежий каталог с ежедневной сверкой data-policy и условий free-тира.
- `https://github.com/amardeeplakshkar/awesome-free-llm-apis` — обновлён 30.11.2026 (но исторически искажает RPD Groq/OpenRouter — цифры перепроверять).
- `https://github.com/guihuashaoxiang/FreeLLM-API-KeyHub`, `abbosaliboev/free-ai-bible`, `CYBIRD-D/FREE-LLM-API-Provider`, `pacocartones/free-llm-api-hub` — вторичные.
- Tier 3: `nherx/free-llm-api-resources`, `ma-pony/awesome-free-llm-api` — полумёртвые.
- Дискавери: `https://github.com/topics/free-llm-api` (`topic:free-llm-api`, `sort:updated`).

## 4. ЧЁРНЫЙ СПИСОК ИСТОЧНИКОВ — НЕ ИСПОЛЬЗОВАТЬ

- `cheahjs/free-llm-api-resources` — удалён (HTTP 404).
- **`freellms/*`** (`freellms/free-llm-api-keys`, `freellms/awesome-freellm-apis`) — SEO-спам и фейковый клон настоящей `open-free-llm-api/awesome-freellm-apis`.
- `bradAGI/awesome-free-inference` — мёртв.
- `github.com/topics/free-ai-api` (404) и `free-ai-apis` (пусто).
- `0xzr/freellmpool` и `Terafitzsing/freepik-ai-lab` — не каталоги API.