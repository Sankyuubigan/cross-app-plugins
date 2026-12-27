//! Ошибки ядра анимаций.

use thiserror::Error;

/// Все отказы `anim-engine-core`.
#[derive(Debug, Error)]
pub enum AnimError {
    /// Не удалось собрать/прочитать конфиг (нет `kimodo_dir`, битый JSON и т.п.).
    #[error("конфиг: {0}")]
    Config(String),
    /// Невалидные входные данные (имя клипа, параметры генерации).
    #[error("ошибка ввода: {0}")]
    Validation(String),
    /// Движок не готов: нет exe/DLL/весов или папка вывода недоступна.
    #[error("движок не готов: {0}")]
    Preflight(String),
    /// Файловая операция.
    #[error("файловая операция: {0}")]
    Io(String),
    /// Ошибка запуска/жизненного цикла процесса движка.
    #[error("процесс движка: {0}")]
    Process(String),
    /// Операция отменена пользователем (Ctrl+C).
    #[error("операция отменена")]
    Cancelled,
}

impl From<std::io::Error> for AnimError {
    fn from(e: std::io::Error) -> Self {
        AnimError::Io(e.to_string())
    }
}
