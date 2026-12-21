//! Реестр инструментов набора.
//!
//! Каждый инструмент — модуль с собственным CLI и своим состоянием. Чтобы
//! добавить новый (например `review` или `testgen`), достаточно:
//! 1. создать `tools/<name>/` с `cli.rs` и `run(args) -> Exit`;
//! 2. добавить вариант в [`Tool`] и его разбор в [`Tool::from_args`].
//!
//! `main.rs` о содержимом инструментов не знает и меняться не должен.

use crate::exit::Exit;

pub mod anim;
pub mod audit;
pub mod code;
pub mod codemap;
pub mod consult;
pub mod pack;
pub mod tokens;
pub mod ui;
pub mod vision;
pub mod webfetch;
pub mod websearch;

/// Реестр инструментов: единственный список, по которому печатается справка
/// и который обходится при добавлении нового инструмента.
pub const ALL: &[Tool] = &[
    Tool::Consult,
    Tool::Audit,
    Tool::Codemap,
    Tool::Code,
    Tool::Websearch,
    Tool::Anim,
    Tool::Vision,
    Tool::Webfetch,
    Tool::Pack,
    Tool::Tokens,
    Tool::Ui,
];

/// Инструмент набора.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// Эскалация отчёта рабочего агента к умной модели (первый инструмент).
    Consult,
    /// Статический аудит мёртвого кода: отчёт (schema=1) и гейт по baseline.json.
    Audit,
    /// Карта репозитория: AST → лексика → граф → сжатая карта под бюджет.
    Codemap,
    /// Кодо-тулы ядра code-tools: файлы, поиск, shell (SSOT с хост-приложениями).
    Code,
    /// Мульти-движковый поиск в интернете без API-ключей (порт web_search.ts).
    Websearch,
    /// «Сделать анимацию»: kimodo.cpp → гейт хореографии → neuro_soma.
    Anim,
    /// Зрение для агентов без зрения: картинка/видео + промт → VLM (LFM3-VL-2B).
    Vision,
    /// Загрузить URL и отдать тело/текст страницы агенту (HTML → текст по умолчанию).
    Webfetch,
    /// Упаковать выбранные файлы проекта в markdown: отчёт агента + код одним файлом.
    Pack,
    /// Сколько контекста в файле: офлайн-токенизатор Gemma 4 (словарь семейства Gemini).
    Tokens,
    /// Фоновое тестирование GUI без системного ввода (Zero-Hijack): adb/CDP/headless/test-bridge.
    Ui,
}

impl Tool {
    /// Имя инструмента в CLI.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Consult => "consult",
            Tool::Audit => "audit",
            Tool::Codemap => "codemap",
            Tool::Code => "code",
            Tool::Websearch => "websearch",
            Tool::Anim => "anim",
            Tool::Vision => "vision",
            Tool::Webfetch => "webfetch",
            Tool::Pack => "pack",
            Tool::Tokens => "tokens",
            Tool::Ui => "ui",
        }
    }

    /// Короткое описание для `--help`.
    pub fn about(self) -> &'static str {
        match self {
            Tool::Consult => {
                "Отправить отчёт рабочего агента умной модели (эскалация) с жёстким лимитом вызовов"
            }
            Tool::Audit => {
                "Статический аудит мёртвого кода: отчёт (schema=1) и гейт по baseline.json"
            }
            Tool::Codemap => {
                "Построить карту репозитория: AST, граф, ранжирование символов, карта под бюджет токенов"
            }
            Tool::Code => {
                "Файловые/поисковые/shell тула ядра code-tools (read_file, grep, bash, ...) — CLI и MCP"
            }
            Tool::Websearch => {
                "Поиск в интернете по 17 движкам без API-ключей (порт web_search.ts)"
            }
            Tool::Anim => {
                "«Сделать анимацию» одной командой: kimodo.cpp → гейт хореографии → neuro_soma"
            }
            Tool::Vision => {
                "Зрение для агентов без зрения: картинка/видео + промт → ответ VLM (LFM3-VL-2B)"
            }
            Tool::Webfetch => {
                "Загрузить URL: тело или текст страницы (HTML → текст), с лимитом вывода"
            }
            Tool::Pack => {
                "Упаковать выбранные файлы проекта в markdown: отчёт + код одним файлом (SSOT)"
            }
            Tool::Tokens => {
                "Сколько токенов в файле/паке: офлайн-токенизатор Gemma 4 (262k, словарь Gemini)"
            }
            Tool::Ui => {
                "Фоновое GUI-тестирование без системного ввода: android (ADB), tauri (CDP), gpui (test-bridge), godot (headless)"
            }
        }
    }

    /// Разобрать имя инструмента из аргументов командной строки.
    ///
    /// Пустая строка — не «инструмент по умолчанию», а ошибка ввода: вызов без
    /// подкоманды должен показывать справку, а не молча делать что-то одно.
    pub fn from_args(args: &[String]) -> Option<Self> {
        match args.first().map(String::as_str) {
            Some("consult") => Some(Tool::Consult),
            Some("audit") => Some(Tool::Audit),
            Some("codemap") => Some(Tool::Codemap),
            Some("code") => Some(Tool::Code),
            Some("websearch") => Some(Tool::Websearch),
            Some("anim") => Some(Tool::Anim),
            Some("vision") => Some(Tool::Vision),
            Some("webfetch") => Some(Tool::Webfetch),
            Some("pack") => Some(Tool::Pack),
            Some("tokens") => Some(Tool::Tokens),
            Some("ui") => Some(Tool::Ui),
            _ => None,
        }
    }

    /// Выполнить инструмент. Все инструменты возвращают [`Exit`] — тот же
    /// контракт, что у процесса.
    pub fn run(self, args: Vec<String>) -> Exit {
        match self {
            Tool::Consult => consult::run(args),
            Tool::Audit => audit::run(args),
            Tool::Codemap => codemap::run(args),
            Tool::Code => code::run(args),
            Tool::Websearch => websearch::run(args),
            Tool::Anim => anim::run(args),
            Tool::Vision => vision::run(args),
            Tool::Webfetch => webfetch::run(args),
            Tool::Pack => pack::run(args),
            Tool::Tokens => tokens::run(args),
            Tool::Ui => ui::run(args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn registry_parses_known_tool() {
        assert_eq!(Tool::from_args(&args(&["consult"])), Some(Tool::Consult));
        assert_eq!(Tool::from_args(&args(&["audit"])), Some(Tool::Audit));
        assert_eq!(Tool::from_args(&args(&["codemap"])), Some(Tool::Codemap));
        assert_eq!(Tool::from_args(&args(&["code"])), Some(Tool::Code));
        assert_eq!(
            Tool::from_args(&args(&["websearch"])),
            Some(Tool::Websearch)
        );
        assert_eq!(Tool::from_args(&args(&["vision"])), Some(Tool::Vision));
        assert_eq!(Tool::from_args(&args(&["pack"])), Some(Tool::Pack));
        assert_eq!(Tool::from_args(&args(&["tokens"])), Some(Tool::Tokens));
        assert_eq!(Tool::from_args(&args(&["ui"])), Some(Tool::Ui));
    }

    #[test]
    fn registry_rejects_empty_and_unknown() {
        assert_eq!(Tool::from_args(&args(&[])), None);
        assert_eq!(Tool::from_args(&args(&["consolt"])), None);
        assert_eq!(Tool::from_args(&args(&["--help"])), None);
    }

    #[test]
    fn tool_names_are_unique_and_documented() {
        assert_eq!(Tool::Consult.name(), "consult");
        assert!(!Tool::Consult.about().is_empty());
        assert_eq!(Tool::Audit.name(), "audit");
        assert!(!Tool::Audit.about().is_empty());
        assert_eq!(Tool::Codemap.name(), "codemap");
        assert!(!Tool::Codemap.about().is_empty());
        assert_eq!(Tool::Code.name(), "code");
        assert!(!Tool::Code.about().is_empty());
        assert_eq!(Tool::Websearch.name(), "websearch");
        assert!(!Tool::Websearch.about().is_empty());
        assert_eq!(Tool::Vision.name(), "vision");
        assert!(!Tool::Vision.about().is_empty());
        assert_eq!(Tool::Webfetch.name(), "webfetch");
        assert!(!Tool::Webfetch.about().is_empty());
        assert_eq!(Tool::Pack.name(), "pack");
        assert!(!Tool::Pack.about().is_empty());
        assert_eq!(Tool::Tokens.name(), "tokens");
        assert!(!Tool::Tokens.about().is_empty());
        assert_eq!(Tool::Ui.name(), "ui");
        assert!(!Tool::Ui.about().is_empty());
    }

    #[test]
    fn registry_lists_every_tool() {
        assert_eq!(
            ALL,
            &[
                Tool::Consult,
                Tool::Audit,
                Tool::Codemap,
                Tool::Code,
                Tool::Websearch,
                Tool::Anim,
                Tool::Vision,
                Tool::Webfetch,
                Tool::Pack,
                Tool::Tokens,
                Tool::Ui
            ],
            "новый инструмент обязан попасть в ALL"
        );
    }
}
