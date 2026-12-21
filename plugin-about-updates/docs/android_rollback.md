# Откат версии на Android (APK, системный установщик)

> Статус: реализовано (PRP v2, 21.12.2026). Документ — SSOT механики Android-отката:
> почему versionCode заморожен, откуда берётся история, что происходит при установке
> и какие ограничения нельзя обойти кодом.

## 1. Задача

В разделе «О приложении» кнопка «История / откат» должна работать и на Android:
пользователь выбирает прошлый релиз и ставит его APK поверх текущего, сохраняя данные.

На десктопе это делает NSIS-инсталлер (`/P /UPDATE /R`, см. `rollback_plan.md`).
На Android NSIS не существует: установку ведёт системный `PackageInstaller`, а
приложение лишь передаёт ему APK через `ACTION_VIEW`.

## 2. Почему нельзя просто «поставить APK пониже»

Обычное приложение не может попросить систему о даунгрейде. Это ограничение
платформы, а не наша недоработка (AOSP Android 15):

| Место в AOSP | Что делает |
|---|---|
| `PackageInstallerService.java:754-758` | флаг `INSTALL_ALLOW_DOWNGRADE` добавляется только при `Build.IS_DEBUGGABLE` или `isSystemOrRoot(callingUid)`; иначе **вырезается** |
| `PackageManagerServiceUtils.java:987-1013` | `isDowngradePermitted` = false, если не выставлен `INSTALL_REQUEST_DOWNGRADE` и нет `INSTALL_ALLOW_DOWNGRADE` |
| `PackageManagerServiceUtils.java:1423-1442` | `checkDowngrade` отклоняет установку только при `after.versionCode < before.versionCode` (`INSTALL_FAILED_VERSION_DOWNGRADE = -25`) |
| `PackageInstaller.java:3247-3265` | `setRequestDowngrade` / `setAllowDowngrade` — `@hide @SystemApi`, обычному приложению недоступны |
| `PackageManagerShellCommand.java:3439-3441` | `pm install -d` выставляет `INSTALL_REQUEST_DOWNGRADE` — только shell/root |

Следствие: `ACTION_VIEW` с APK, у которого `versionCode` **меньше** установленного,
система отклонит. Флаги, разрешающие даунгрейд, из обычного приложения недостижимы.

## 3. Решение: заморозка versionCode

`checkDowngrade` разрешает установку при **равном** `versionCode` (сравнивается
только `longVersionCode`; `versionName` не участвует). Значит, если все релизы
Android имеют один и тот же `versionCode`, любая версия ставится поверх любой —
и вверх, и вниз, с сохранением данных и той же подписью.

Поэтому `versionCode` **не выводится из версии**, а задан явно:

```json
// src-tauri/tauri.android.conf.json
{
  "bundle": {
    "android": {
      "versionCode": 26012009
    }
  }
}
```

- `26012009` — это `versionCode` релиза **26.12.9**, первого откат-способного.
- `versionName` по-прежнему равен версии хоста (`tauri.conf.json`), поэтому
  `latest.json` и UI показывают настоящую версию.
- Baseline `26.12.9` объявлен в `plugins.about-updates.android_rollback_min_version`.

### Что это ломает и почему это принято

- **Play Store требует монотонный `versionCode`.** Проект распространяет APK через
  GitHub Releases, не через Play. Если приложение когда-нибудь пойдёт в Play,
  заморозку придётся снять, а откат — перевести на другой механизм (например,
  отдельные «каналы» с разными package id). Это осознанное ограничение, а не баг.
- **Релизы ниже 26.12.9 откатить нельзя.** Их APK собраны с меньшим `versionCode`,
  система их отклонит. Поэтому история на Android фильтруется: `baseline <= v < current`.
  Пересобрать старые теги «с новым versionCode» нельзя воспроизводимо:
  `cross-app-plugins` — внешняя path-зависимость, не привязанная к тегу King Orch.

## 4. Поток отката

```
UI «История / откат»
  → get_release_history            (плагин, Android: baseline <= v < current)
  → install_release(url, version)  (плагин)
      1. fail-closed: baseline <= version < current
      2. скачать APK в cache/apk_update/ (downloader-core)
      3. backup_before_rollback_with_items (app_config.json + sessions)
      4. install_report::begin_android (state=pending, mechanism=androidPackageInstaller)
      5. register_simple_readonly_custom_file(MIME apk, content:// URI)
      6. opener().open_file(uri) → системный установщик (ACTION_VIEW)
  → приложение остаётся жить; UI: «APK передан установщику Android»
  → следующий старт: resolve_pending сверяет target_version с package_info.version
```

Ключевые инварианты:

1. **Границы проверяются дважды** — при выдаче истории и при установке. Список,
   отрисованный вчера, не должен позволить сегодня поставить APK ниже baseline.
2. **Бэкап обязателен и не глотает ошибки.** Старая версия может не прочитать
   конфиг/сессии новее; при сбое копирования откат прерывается с честной ошибкой.
3. **Отчёт пишется ДО `open_file`.** После передачи APK система может убить процесс;
   записать вердикт «что мы просили поставить» будет уже некому.
4. **Приложение не закрывается.** Установку ведёт система; `app.exit(0)` на Android
   не нужен и вреден (пользователь может отменить установку).
5. **«Установлено» не пишется никогда.** Факт установки приложению не виден —
   только следующий старт знает правду. UI говорит «передан установщику».

## 5. Обновление (не откат)

Тот же `install_apk`, вид `InstallKind::Update`:

- `check_update` → `about_updates_core::check_for_update` (latest.json → GitHub →
  «нет обновлений»), ключ платформы `android-aarch64`;
- `install_update(url, version)` → скачивание APK → отчёт → `open_file`.
- Бэкап при обновлении не делается: данные вперёд совместимы, а лишняя копия
  только занимает место.

## 6. Где что лежит (SSOT)

| Слой | Файл | Ответственность |
|---|---|---|
| Ядро | `core/src/history.rs` | `filter_rollback_candidates`, `fetch_release_history_with_baseline`, APK-предикат |
| Ядро | `core/src/install_report.rs` | `InstallMechanism`, camelCase-контракт, `decide` |
| Ядро | `core/src/rollback.rs` | бэкап (`Err` при сбое), pruning 5 копий |
| Плагин | `src/installer_android.rs` | скачивание, register, open_file, cleanup cache |
| Плагин | `src/commands.rs` | `check_update`, `install_update`, baseline-гейты |
| Плагин | `src/install_report.rs` | мост `AppHandle` → ядро |
| Guest JS | `guest-js/platform.ts` | единственная платформенная развилка |
| Guest JS | `guest-js/update-store.ts` | единственный стейт UI |
| UI | `guest-js/web-components.ts` | `<about-updates-panel>` |
| Хост | `src-tauri/src/lib.rs` | только регистрация плагина (без своего адаптера) |

Хост **не содержит** Android-логики обновлений: `api/updater_android.rs` и
`api/version.rs` удалены. Команды — `plugin:about-updates|check_update`,
`install_update`, `install_release`, `get_release_history`, `get_install_report`,
`get_app_version`, `get_support_url`.

## 7. Гейты сборки (отказ должен стать невозможным)

1. **`tauri.android.conf.json`** задаёт `versionCode` явно.
2. **`scripts/android-build.cjs`** после сборки читает `gen/android/app/tauri.properties`
   и падает, если `versionName != tauri.conf.json version` или
   `versionCode != expectedVersionCode()`.
3. **`rust-build-toolkit/lib/android.cjs::verifyApk`** после подписи проверяет
   `aapt2 dump badging` (versionCode/versionName) и `aapt2 dump permissions`
   (`REQUEST_INSTALL_PACKAGES`). APK с чужим кодом или без разрешения не публикуется.
4. **`test/android-versioncode.test.ts`** фиксирует baseline и формулу.
5. **`test/android-update-flow.test.ts`** фиксирует архитектуру: логика в плагине,
   baseline-гейты, отчёт до установщика, UI не скрывает откат.
6. **`test/about-updates-store.test.ts`** (поведенческий) фиксирует гварды гонок
   update/rollback, снятие `rollbackBusy` на `installer-opened`, видимость ошибки
   отката и повторную загрузку истории после сетевого сбоя.

## 8. Ручной гейт на устройстве (Poco 2312FPCA6G, Android 15 / HyperOS)

Автоматические гейты доказывают сборку и код, но не поведение системы. Перед
релизом (тестовый APK 26.12.10 собран и подписан тем же ключом, versionCode
`26012009`):

1. Установить 26.12.9 (versionCode 26012009).
2. Собрать 26.12.10 (versionCode тот же), установить поверх → данные на месте.
3. «О приложении» → «История / откат» → выбрать 26.12.9 → «Откатить»:
   - системный установщик открылся;
   - подтвердить → версия 26.12.9, данные на месте;
   - `install_report.json`: `state=done`, `mechanism=androidPackageInstaller`.
4. Повторить откат и **отменить** установку → приложение живо, UI не завис
   (`rollbackBusy=false`), на следующем старте отчёт `failed` с честным detail.
5. Негативные проверки:
   - релиз ниже baseline отсутствует в списке;
   - прямой `install_release` с версией ниже baseline → ошибка, установщик не открыт;
   - прямой `install_release` с текущей версией → ошибка «откат только на версию ниже».

## 9. Известные ограничения

- Откат ниже 26.12.9 невозможен (см. §3).
- **Откат на сам baseline 26.12.9 не оставит вердикта в логе.** Вердикт пишет
  версия, которая стартует после установки, — то есть 26.12.9, а в ней ещё нет
  этого кода. Новый `install_report.json` (camelCase) она не разберёт и честно
  залогирует «отчёт не разобран, игнорируем». Для откатов 26.12.11 → 26.12.10
  и новее вердикт пишется нормально: целевая версия уже умеет читать отчёт.
- Play Store несовместим с замороженным versionCode.
- Прогресс скачивания APK не показывается в процентах: `downloader-core` вызывается
  без колбэка, а установку ведёт система. UI честно показывает стадию, не проценты.
- `REQUEST_INSTALL_PACKAGES` — патчится `scripts/stage-android-assets.cjs`
  (манифест `gen/**` в .gitignore), патч идемпотентен.
- Подпись APK проверяет ОС при установке; собственная проверка подписи в ветке
  отката не выполняется (как и на десктопе — источник GitHub Releases).
- **Автоматической переустановки после удаления приложения нет:** бэкап
  `rollback_backup/` лежит во внутреннем `data_dir` и удаляется вместе с
  приложением. Восстановление — вручную (скопировать `app_config.json` и
  `sessions/` обратно после установки).
- **Смена ключа подписи = потеря данных.** Android не даст поставить APK с другим
  ключом поверх существующего; единственный путь — удаление приложения (и его
  данных). Поэтому ключ подписи не меняется никогда (см. §10).

## 10. Подключение нового Android-приложения (чеклист)

Плагин кроссплатформенный: Android-логика уже внутри, хосту остаётся конфиг.

1. **Зависимости.** В `src-tauri/Cargo.toml` — `plugin-about-updates` в общих
   зависимостях (не desktop-only) и `tauri-plugin-android-fs` с
   `features = ["custom_file_provider"]` под `cfg(target_os = "android")`.
2. **Регистрация.** `plugin_about_updates::init()` — на всех платформах;
   `tauri_plugin_android_fs::init()` — под `cfg(mobile)`. Свой Android-адаптер
   обновлений в хосте не писать (§0.7): команды плагина
   `plugin:about-updates|check_update` / `install_update` / `install_release`.
3. **ACL.** `"about-updates:default"` в capability, действующей на Android
   (не в файле с `"platforms": ["windows"]`).
4. **Манифест.** `android.permission.REQUEST_INSTALL_PACKAGES` — патч
   `scripts/stage-android-assets.cjs` (идемпотентный), т.к. `gen/**` в .gitignore.
5. **Заморозка versionCode — с ПЕРВОГО релиза.** В `tauri.android.conf.json`:
   ```json
   { "bundle": { "android": { "versionCode": 1 } },
     "plugins": { "about-updates": { "android_rollback_min_version": "<первый релиз>" } } }
   ```
   `versionCode` больше не меняется никогда; `versionName` идёт из
   `tauri.conf.json`. Если первым релизом заморозить не удалось — откат
   доступен только на релизы не ниже baseline.
6. **Бэкап.** `plugins.about-updates.backup_items` — список файлов/папок
   `data_dir` для копирования перед откатом (дефолт `app_config.json`,
   `sessions`). Ошибка копирования отменяет откат.
7. **Гейты сборки.** `rust-build-toolkit/lib/android.cjs` (`verifyApk`: aapt2
   versionCode/versionName/REQUEST_INSTALL_PACKAGES) и проектный
   `scripts/android-build.cjs` (`verifyTauriProperties`) обязательны: без них
   APK с чужим кодом или без разрешения уйдёт в релиз.
8. **Ключ подписи.** Отдельный release-keystore заводится сразу и хранится
   вечно (бэкап вне машины). В King Orch используется существующий
   `debug.keystore` — **не менять** (бэкап обязателен): смена ключа ломает
   установку поверх и стирает данные пользователей. Android Developer
   Verification (расширение 2027) потребует подтверждения владения ключом —
   потеря ключа означает потерю возможности обновлять приложение.

