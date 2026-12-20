import { type PluginUpdateState } from './updates';
/** Человеко-читаемая строка состояния: обе версии + причина, без догадок. */
export declare function updateStateLabel(s: PluginUpdateState): string;
export declare class CloudRoutersPanel extends HTMLElement {
    private router;
    /**
     * Разрешённые роутеры панели (атрибут `routers` + мобильный фильтр).
     * `null` — ещё не прочитано: атрибуты выставляются ПОСЛЕ инициализации полей,
     * поэтому читаем их в `connectedCallback` (и перечитываем в
     * `attributeChangedCallback`).
     */
    private allowlist;
    private states;
    private combosByRouter;
    private offProgress;
    private offStatus;
    private visibilityObserver;
    private refreshTimer;
    private root;
    private unsubUpdate?;
    /**
     * Роутеры, для которых установка/переустановка ВЫПОЛНЯЕТСЯ прямо сейчас.
     * Почему нельзя полагаться на backend-статус: во время установки статусы
     * честно сообщают «неполная установка» (node.exe уже есть, tgz ещё качается),
     * и каждые 15 секунд refresh рисовал бы предупреждение о поломке, хотя
     * установка в разгаре.
     */
    private installing;
    /**
     * Последний прогресс установки по роутерам. Хранится в state, потому что
     * periodic render() пересоздаёт DOM, а `onProgress` мутирует DOM императивно —
     * без этого долгие стадии без событий (распаковка, npm, postinstall)
     * «сбрасывали» бы полосу прогресса между событиями. `total < 0` — ошибка.
     */
    private progressByRouter;
    /** Роутер, у которого «Переустановить» ожидает второй клик-подтверждения. */
    private reinstallArm;
    private reinstallArmTimer;
    /** Роутер, для которого открыт inline-выбор версии отката. */
    private rollbackOpen;
    /** Список версий для отката, полученный по клику (не при каждом рендере). */
    private versionsByRouter;
    /** `content_id`, для которого «Вернуть» ожидает второй клик (окно 6 с). */
    private rollbackArm;
    private rollbackArmTimer;
    /**
     * Слушатель postMessage от дашборда шлюза. Дашборд (в iframe или отдельной
     * вкладке) после изменения конфигурации шлёт `{source: 'cloud-routers-gateway',
     * type: 'config-changed'}` родительскому окну; панель перечитывает комбо и
     * рассылает существующее `cloud-routers:combos-changed`, чтобы дропдаун
     * моделей чата обновился без переоткрытия настроек.
     */
    private hostMsgListener;
    constructor();
    /** Атрибут `routers` меняется на живой панели — пересобрать список и перерисовать. */
    static get observedAttributes(): string[];
    /**
     * Смена `routers`: пересобрать список и, если активный роутер из него выпал,
     * переключиться на первый разрешённый. До вставки в документ (парсер выставил
     * атрибут раньше `connectedCallback`) только запоминаем список — рендер и
     * refresh сделает `connectedCallback`.
     */
    attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void;
    /** Перечитать атрибут `routers` (единственное место, где он читается). */
    private syncAllowlist;
    /** Роутеры, которые панель имеет право показывать (вкладки, refresh, combos). */
    private get visibleRouterIds();
    private stateOf;
    private get status();
    private setStatus;
    private setCombos;
    connectedCallback(): void;
    /**
     * Сообщение от дашборда шлюза: перечитать комбо и статус активного роутера
     * и разослать существующее событие combos-changed. Фильтр по `source`
     * обязателен: postMessage получают все слушатели окна, и чужие сообщения
     * (расширения, другие страницы) не должны дёргать перечитывание.
     */
    private onHostMessage;
    disconnectedCallback(): void;
    private observeVisibility;
    private refresh;
    private onProgress;
    /**
     * Восстановить прогресс-бар из сохранённого state (после render()).
     * Императивные DOM-правки имеет право делать ТОЛЬКО этот метод и
     * `applyProgress`: оба синхронизированы с `progressByRouter`, поэтому
     * перерисовка не может потерять текущий ход установки.
     */
    private applyProgress;
    private setBtnBusy;
    private notifyCombosChanged;
    private onInstall;
    /**
     * Ошибка установки/переустановки: тост + лог + строка прогресса превращается
     * в ошибку. Ошибка сохраняется в `progressByRouter`, а не только в DOM:
     * последующие перерисовки (refresh каждые 15с) не должны её терять.
     */
    private reportInstallError;
    private onOpen;
    private onStart;
    private onStop;
    /**
     * Переключатель «Автозапуск при старте».
     *
     * Намерение сохраняется в конфиг плагина и возвращается в статусе — UI не
     * держит второго источника правды. Ошибка записи обязана быть видна: тихий
     * откат чекбокса выглядел бы как «настройка не применилась», и человек
     * считал бы, что шлюз поднимется, хотя конфиг не сохранён.
     */
    private onStartOnLaunchToggle;
    /**
     * Переключатель «Автообновление при старте» (только нативный шлюз).
     *
     * Семантика та же, что у автозапуска: намерение сохраняется в конфиг плагина,
     * состояние читается только из статуса. Ошибка записи обязана быть видна —
     * иначе чекбокс показывал бы намерение, которого нет в конфиге.
     */
    private onAutoUpdateToggle;
    private onSetDir;
    private onCheckUpdate;
    /** Скопировать адрес Web UI: юзер открывает дашборд в обычном браузере, а не
     * только вкладкой приложения. Адрес — из статуса роутера
     * (`RouterStatus.base_url`), доп. источников нет (SSOT). */
    private onCopyUrl;
    private onInstallUpdate;
    /**
     * Снять «armed»-состояние кнопки «Переустановить» (таймер отката).
     * Вызывается при втором клике, смене вкладки и истечении окна подтверждения.
     */
    private disarmReinstallArm;
    /**
     * Кнопка «Переустановить»: остановить сервер, снести установку и данные
     * (настройки дашборда, включая пароль; комбо) и поставить последнюю версию
     * заново. Двойное подтверждение вместо `confirm()`: первый клик поднимает
     * предупреждение с 6-секундным окном, второй клик в этом окне — запуск.
     */
    private onReinstall;
    private disarmRollbackArm;
    /**
     * «Откатить…»: запросить у плагина список версий (архив + комплект).
     *
     * Список запрашивается по клику, а не при каждом рендере: каждая команда
     * проверяет кандидатов запуском `--version`, и 15-секундный refresh не
     * должен плодить процессы. Пустой список — честный тост, а не пустой селект.
     */
    private onRollbackOpen;
    /** Inline-выбор версии для отката (список уже получен кликом). */
    private renderRollbackPanel;
    /**
     * «Вернуть»: подтверждение 6 секунд, затем откат на выбранный `content_id`.
     *
     * Бейдж/кнопка обновления после отката НЕ трогаются (решение владельца):
     * пользователь сам решает, ставить ли предложенную версию снова.
     */
    private onRollbackGo;
    private switchRouter;
    private render;
    private renderUpdateState;
}
