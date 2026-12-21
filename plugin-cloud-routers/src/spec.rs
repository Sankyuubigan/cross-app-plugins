//! Дескриптор роутера: единственный источник правды.
//!
//! В плагине остался **один** роутер — наш нативный шлюз Gateway
//! (`cloud-routers-gateway`). Node-роутер 9Router выпилен 21.12.2026 (решение
//! владельца: единственный роутер — наш гейтвей).
//!
//! Таблица [`ROUTERS`] сохранена как SSOT: id роутера — ключ конфига, IPC и
//! префикса модели (`gateway:`), поэтому добавление второго роутера снова
//! начнётся с одной строки здесь, а не с правок в семи `match`.

use serde::{Deserialize, Serialize};

/// Полное описание одного роутера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouterSpec {
    /// Идентификатор для IPC, конфига и префикса модели (`gateway:`).
    pub id: &'static str,
    /// Подпись в UI.
    pub label: &'static str,
    /// Имя папки установки и каталога данных.
    pub dir_name: &'static str,
    /// Порт HTTP-шлюза по умолчанию.
    pub default_port: u16,
    /// Имя исполняемого файла шлюза (без `.exe`).
    pub exe_file: &'static str,
}

/// Таблица всех роутеров. Единственный источник правды.
pub const ROUTERS: &[RouterSpec] = &[RouterSpec {
    id: "gateway",
    label: "Gateway",
    dir_name: "gateway",
    default_port: 20131,
    exe_file: "cloud-routers-gateway",
}];

/// Идентификатор роутера. Значение соответствует [`RouterSpec::id`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RouterId {
    /// Наш собственный шлюз (`cloud-routers-gateway`).
    Gateway,
}

impl RouterId {
    /// Все роутеры. Порядок совпадает с [`ROUTERS`].
    pub const ALL: &'static [RouterId] = &[RouterId::Gateway];

    /// Дескриптор роутера.
    pub fn spec(self) -> &'static RouterSpec {
        &ROUTERS[self.index()]
    }

    /// Индекс в [`ROUTERS`] — он же индекс мьютекса установки.
    ///
    /// Инвариант «`index() < ROUTERS.len()`» держится конструктивно: значение
    /// берётся из таблицы, а не вычисляется. Тест
    /// `router_table_is_consistent` фиксирует соответствие `ALL` и `ROUTERS`,
    /// поэтому новый вариант без строки в таблице не соберётся.
    pub fn index(self) -> usize {
        match self {
            RouterId::Gateway => 0,
        }
    }

    pub fn as_str(self) -> &'static str {
        self.spec().id
    }

    pub fn label(self) -> &'static str {
        self.spec().label
    }

    pub fn default_port(self) -> u16 {
        self.spec().default_port
    }

    pub fn dir_name(self) -> &'static str {
        self.spec().dir_name
    }

    /// Имя исполняемого файла шлюза (без `.exe`).
    pub fn exe_file(self) -> &'static str {
        self.spec().exe_file
    }

    /// Разобрать модель хоста вида `"gateway:my-combo"` в роутер и имя комбо.
    ///
    /// Единственный разбор префиксов в проекте. Раньше он был продублирован в
    /// двух местах хоста (`api/chat.rs` и `orchestrator/mod.rs`) цепочками
    /// `starts_with`, и добавление роутера означало править оба — с риском
    /// разъехаться (один узнаёт роутер, другой — нет).
    ///
    /// Выпиленные роутеры (`9router:`, `extremerouter:`, `omniroute:`) больше
    /// не распознаются: хост обязан ответить честной ошибкой и сбросить
    /// сохранённый выбор такой модели.
    pub fn from_model_path(model_path: &str) -> Option<(RouterId, &str)> {
        let (id, rest) = model_path.split_once(':')?;
        let router: RouterId = id.parse().ok()?;
        Some((router, rest))
    }

    /// Префикс модели роутера (`"gateway:"`). Роутеры без префикса не бывают:
    /// локальные gguf-модели отличаются отсутствием двоеточия.
    pub fn model_prefix(self) -> String {
        format!("{}:", self.as_str())
    }
}

impl std::fmt::Display for RouterId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RouterId {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Разбор идёт по таблице, а не `match`: новый роутер появляется в
        // [`ROUTERS`] и сразу начинает работать, без правок здесь.
        ROUTERS
            .iter()
            .find(|spec| spec.id == s)
            .and_then(|spec| {
                RouterId::ALL
                    .iter()
                    .copied()
                    .find(|r| r.spec().id == spec.id)
            })
            .ok_or_else(|| format!("Неизвестный роутер: {}", s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Инварианты таблицы роутеров.
    ///
    /// Этот тест закрывает класс ошибок, который раньше проявлялся как
    /// паника в рантайме (индекс мьютекса установки выходил за границы).
    #[test]
    fn router_table_is_consistent() {
        assert_eq!(
            ROUTERS.len(),
            RouterId::ALL.len(),
            "таблица и перечисление вариантов разошлись"
        );
        let mut ids: Vec<&str> = Vec::new();
        let mut dirs: Vec<&str> = Vec::new();
        let mut ports: Vec<u16> = Vec::new();
        for (i, router) in RouterId::ALL.iter().enumerate() {
            assert_eq!(
                router.index(),
                i,
                "index() обязан совпадать с позицией в ALL"
            );
            let spec = router.spec();
            assert_eq!(
                spec, &ROUTERS[i],
                "spec() обязан смотреть в ту же строку таблицы"
            );
            assert!(!spec.id.is_empty(), "пустой id роутера");
            assert!(!spec.label.is_empty(), "у «{}» пустая подпись", spec.id);
            assert!(spec.default_port > 0, "у «{}» нулевой порт", spec.id);
            assert!(!ids.contains(&spec.id), "дубликат id: {}", spec.id);
            assert!(
                !dirs.contains(&spec.dir_name),
                "дубликат папки: {}",
                spec.dir_name
            );
            assert!(
                !ports.contains(&spec.default_port),
                "дубликат порта: {}",
                spec.default_port
            );
            ids.push(spec.id);
            dirs.push(spec.dir_name);
            ports.push(spec.default_port);
        }
    }

    #[test]
    fn gateway_is_the_only_router() {
        // 9Router выпилен 21.12.2026: в плагине остался единственный роутер.
        assert_eq!(RouterId::ALL, &[RouterId::Gateway]);
        assert_eq!(ROUTERS.len(), 1);
    }

    #[test]
    fn gateway_has_its_exe_file() {
        assert_eq!(RouterId::Gateway.exe_file(), "cloud-routers-gateway");
    }

    #[test]
    fn gateway_port_does_not_collide_with_legacy_routers() {
        // Шлюз обязан занять свободный порт. 20128 принадлежал 9Router,
        // 20129/20130 — ExtremeRouter/OmniRoute (выпилены): переиспользовать
        // их под новые роутеры можно, но осознанно.
        assert_eq!(RouterId::Gateway.default_port(), 20131);
    }

    #[test]
    fn from_str_roundtrips_for_every_router() {
        for router in RouterId::ALL {
            assert_eq!(
                router.as_str().parse::<RouterId>().expect("roundtrip"),
                *router
            );
            assert_eq!(router.to_string(), router.as_str());
        }
    }

    #[test]
    fn from_str_rejects_unknown_id() {
        assert!("нет-такого".parse::<RouterId>().is_err());
        assert!("".parse::<RouterId>().is_err());
    }

    #[test]
    fn from_model_path_splits_router_and_combo() {
        for router in RouterId::ALL {
            let path = format!("{}:my-combo", router.as_str());
            let (r, combo) = RouterId::from_model_path(&path).expect("resolve");
            assert_eq!(r, *router);
            assert_eq!(combo, "my-combo");
        }
    }

    #[test]
    fn from_model_path_keeps_colons_inside_combo_name() {
        // Имена моделей у провайдеров содержат двоеточия (`qwen:qwen3-…`),
        // поэтому режем по ПЕРВОМУ, а не по последнему.
        let (r, combo) = RouterId::from_model_path("gateway:qwen:qwen3-32b").expect("resolve");
        assert_eq!(r, RouterId::Gateway);
        assert_eq!(combo, "qwen:qwen3-32b");
    }

    #[test]
    fn from_model_path_rejects_local_model_paths() {
        // Локальный путь к gguf не должен приниматься за облачную модель.
        assert!(RouterId::from_model_path(r"D:\models\qwen3.gguf").is_none());
        assert!(RouterId::from_model_path("qwen3.gguf").is_none());
        assert!(RouterId::from_model_path("неизвестный:combo").is_none());
        // Выпиленные роутеры: префикс больше не узнаётся — хост обязан
        // отреагировать честной ошибкой, а не фоллбэком.
        assert!(RouterId::from_model_path("9router:combo").is_none());
        assert!(RouterId::from_model_path("extremerouter:combo").is_none());
        assert!(RouterId::from_model_path("omniroute:combo").is_none());
        // Без двоеточия — это не облачная модель.
        assert!(RouterId::from_model_path("9router").is_none());
    }

    #[test]
    fn model_prefix_roundtrips_through_from_model_path() {
        for router in RouterId::ALL {
            let path = format!("{}combo-1", router.model_prefix());
            let (r, combo) = RouterId::from_model_path(&path).expect("resolve");
            assert_eq!(r, *router);
            assert_eq!(combo, "combo-1");
        }
    }
}
