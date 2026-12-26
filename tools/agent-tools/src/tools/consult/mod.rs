//! Инструмент `consult` — эскалация отчёта рабочего агента к умной модели.
//!
//! Концепция: дешёвый рабочий агент заходит в тупик, пишет отчёт и (с согласия
//! пользователя) вызывает этот инструмент. Тот отправляет отчёт умной модели
//! через локальный OpenAI-совместимый шлюз cloud-routers (gateway,
//! `127.0.0.1:20131`, combo `consult`), печатает её ответ и выходит.
//! Ограничений на число вызовов нет.
//!
//! Поток выполнения (`agent-tools consult --image shot.png report.md`):
//!
//! ```text
//! 1. чтение отчёта (файл / `-` / stdin) и картинок → ошибка: код 2
//! 2. POST /v1/chat/completions (text + image_url data-URL) → ошибка: код 3
//! 3. успех → чистый ответ модели в stdout, код 0
//! ```
//!
//! Правила работы агента с инструментом (обязательны):
//! - до составления отчёта всегда проводить поиск в интернете по задаче — как
//!   её решают профи и какие есть индустриальные стандарты, чтобы в отчёт
//!   попали актуальные данные и было на что опереться (Спец сам решит, брать ли
//!   эти подходы или знает способ лучше);
//! - после получения ответа от Спеца сообщать пользователю в чате простыми
//!   словами, какие корректировки от Спеца были получены.

pub mod cli;
pub mod client;

use std::io::{Cursor, Read};

use base64::Engine as _;
use clap::Parser;

use crate::exit::Exit;

use self::client::{ImageAttachment, RouterConfig};

/// Системный промпт умной модели (ТЗ).
pub const SYSTEM_PROMPT: &str = "Ты — ведущий эксперт-архитектор. Рабочий агент прислал тебе отчет. Проанализируй проблему и дай четкое, исчерпывающее решение или готовый код без лишней воды.";

/// Дефолтный промт-задание к отчёту (21.12.26, требование владельца): всегда
/// отправляется вместе с отчётом — сначала суть простыми словами, затем
/// детальный ТЗ/план для кодера.
pub const DEFAULT_PROMPT: &str = "Проверь этот отчет. Проверь код нашего проекта и план. Делаем архитектурно чисто и по ССОТ. Сначала напиши суть простыми словами своего ТЗ и плана. Затем напиши детальный ТЗ план для кодера.";

/// Предохранитель на размер отчёта (байт). 250k токенов — это единицы мегабайт;
/// ограничение защищает от бесконечного stdin и от файла-ошибки на десятки гигабайт.
pub const MAX_REPORT_BYTES: u64 = 64 * 1024 * 1024;

/// Предохранитель на размер одной картинки (байт): скриншоты обычно сотни КБ.
pub const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Разобрать `argv` и выполнить инструмент. Единая точка входа для
/// [`crate::tools::Tool`] — отсюда возвращается и код процесса.
pub fn run(argv: Vec<String>) -> Exit {
    match cli::ConsultParser::try_parse_from(argv) {
        Ok(parsed) => match parsed.command {
            cli::ConsultSub::Consult(args) => execute(&args),
        },
        Err(err) => {
            // clap сам печатает справку/ошибку в нужный поток (--help → stdout).
            let _ = err.print();
            if err.exit_code() == 0 {
                Exit::Ok
            } else {
                Exit::Input
            }
        }
    }
}

/// Сам инструмент: чтение отчёта и запрос к умной модели.
fn execute(args: &cli::ConsultArgs) -> Exit {
    match args.intent() {
        cli::Intent::Ask { report, images } => {
            let report = match read_report(report.as_deref()) {
                Ok(text) => text,
                Err(err) => {
                    log::error!("consult: отчёт не принят: {}", err);
                    eprintln!("[ОШИБКА ВВОДА] {}", err);
                    return Exit::Input;
                }
            };
            let images = match read_images(&images) {
                Ok(images) => images,
                Err(err) => {
                    log::error!("consult: картинка не принята: {}", err);
                    eprintln!("[ОШИБКА ВВОДА] {}", err);
                    return Exit::Input;
                }
            };
            let config =
                RouterConfig::resolve(args.base_url.as_deref(), args.model.as_deref(), None);
            ask(&config, &report, &images)
        }
    }
}

/// Запрос к умной модели (без ограничений на число вызовов).
fn ask(config: &RouterConfig, report: &str, images: &[ImageAttachment]) -> Exit {
    log::info!(
        "consult: модель {}, шлюз {}, картинок {}",
        config.model,
        config.chat_url(),
        images.len()
    );

    let user_message = format!("{DEFAULT_PROMPT}

{report}");
    let answer = match client::ask(config, SYSTEM_PROMPT, &user_message, images) {
        Ok(answer) => answer,
        Err(err) => {
            log::error!("consult: запрос к эксперту не удался: {}", err);
            eprintln!("[ОШИБКА СЕТИ/API] {}", err);
            return Exit::Network;
        }
    };

    println!("[ОТВЕТ ЭКСПЕРТА]");
    println!();
    println!("{}", answer);
    Exit::Ok
}

/// Ошибка чтения отчёта — всегда ввод (exit 2).
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("файл отчёта не найден: {0}")]
    MissingFile(String),
    #[error("не удалось прочитать {what}: {reason}")]
    Read { what: String, reason: String },
    #[error("отчёт ({what}) не является текстом UTF-8")]
    NotUtf8 { what: String },
    #[error("отчёт пуст ({what}) — нечего отправлять эксперту")]
    Empty { what: String },
    #[error("отчёт ({what}) больше {max} байт ({size} байт) — уменьшите его")]
    TooLarge { what: String, max: u64, size: u64 },
}

/// Прочитать отчёт: из файла, из `-` или из stdin. Пустой отчёт — ошибка ввода.
fn read_report(source: Option<&str>) -> Result<String, ReportError> {
    let report = match source.map(str::trim).filter(|s| !s.is_empty()) {
        None => read_stdin()?,
        Some("-") => read_stdin()?,
        Some(path) => read_file(path)?,
    };

    if report.trim().is_empty() {
        return Err(ReportError::Empty {
            what: source.unwrap_or("<stdin>").to_string(),
        });
    }
    Ok(report.trim().to_string())
}

fn read_file(path: &str) -> Result<String, ReportError> {
    let display = path.to_string();
    let metadata = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ReportError::MissingFile(display.clone()),
        _ => ReportError::Read {
            what: display.clone(),
            reason: e.to_string(),
        },
    })?;

    if metadata.is_dir() {
        return Err(ReportError::Read {
            what: display,
            reason: "это каталог, а не файл".to_string(),
        });
    }
    if metadata.len() > MAX_REPORT_BYTES {
        return Err(ReportError::TooLarge {
            what: display,
            max: MAX_REPORT_BYTES,
            size: metadata.len(),
        });
    }

    // Размер известен заранее — выделяем буфер целиком, без роста с перевыделением.
    let mut text = String::with_capacity(metadata.len() as usize);
    let read = std::fs::File::open(path).and_then(|mut file| file.read_to_string(&mut text));
    read.map_err(|e| ReportError::Read {
        what: display,
        reason: e.to_string(),
    })?;
    Ok(text)
}

fn read_stdin() -> Result<String, ReportError> {
    let what = "<stdin>";
    // take(MAX+1): лишний байт отличает «ровно лимит» от «больше лимита» и не
    // даёт втянуть в память бесконечный поток.
    let mut buffer = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_REPORT_BYTES + 1)
        .read_to_end(&mut buffer)
        .map_err(|e| ReportError::Read {
            what: what.to_string(),
            reason: e.to_string(),
        })?;

    if buffer.len() as u64 > MAX_REPORT_BYTES {
        return Err(ReportError::TooLarge {
            what: what.to_string(),
            max: MAX_REPORT_BYTES,
            size: buffer.len() as u64,
        });
    }
    String::from_utf8(buffer).map_err(|_| ReportError::NotUtf8 {
        what: what.to_string(),
    })
}

/// Ошибка чтения/валидации картинки — всегда ввод (exit 2).
#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("файл картинки не найден: {0}")]
    MissingFile(String),
    #[error("не удалось прочитать картинку {path}: {reason}")]
    Read { path: String, reason: String },
    #[error("картинка ({path}) больше {max} байт ({size} байт) — уменьшите её")]
    TooLarge { path: String, max: u64, size: u64 },
    #[error("файл {path} не является поддерживаемой картинкой: {reason}")]
    NotImage { path: String, reason: String },
    #[error("не удалось подготовить картинку {path}: {reason}")]
    Encode { path: String, reason: String },
}

fn read_images(paths: &[String]) -> Result<Vec<ImageAttachment>, ImageError> {
    paths.iter().map(|path| read_image(path)).collect()
}

fn read_image(path: &str) -> Result<ImageAttachment, ImageError> {
    let display = path.to_string();
    let metadata = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => ImageError::MissingFile(display.clone()),
        _ => ImageError::Read {
            path: display.clone(),
            reason: e.to_string(),
        },
    })?;
    if metadata.is_dir() {
        return Err(ImageError::Read {
            path: display,
            reason: "это каталог, а не файл".to_string(),
        });
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge {
            path: display,
            max: MAX_IMAGE_BYTES,
            size: metadata.len(),
        });
    }

    let bytes = std::fs::read(path).map_err(|e| ImageError::Read {
        path: display.clone(),
        reason: e.to_string(),
    })?;
    let format = image::guess_format(&bytes).map_err(|e| ImageError::NotImage {
        path: display.clone(),
        reason: e.to_string(),
    })?;
    let decoded = image::load_from_memory_with_format(&bytes, format).map_err(|e| {
        ImageError::NotImage {
            path: display.clone(),
            reason: e.to_string(),
        }
    })?;

    // PNG/JPEG/WebP/GIF понимает большинство провайдеров — передаём байты как есть;
    // остальные форматы (BMP/TGA/...) кодируем в PNG, чтобы не зависеть от API.
    let (mime, payload) = match format {
        image::ImageFormat::Png => ("image/png".to_string(), bytes),
        image::ImageFormat::Jpeg => ("image/jpeg".to_string(), bytes),
        image::ImageFormat::WebP => ("image/webp".to_string(), bytes),
        image::ImageFormat::Gif => ("image/gif".to_string(), bytes),
        _ => {
            let mut png = Vec::new();
            decoded
                .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
                .map_err(|e| ImageError::Encode {
                    path: display,
                    reason: e.to_string(),
                })?;
            ("image/png".to_string(), png)
        }
    };
    let data_base64 = base64::engine::general_purpose::STANDARD.encode(&payload);
    Ok(ImageAttachment {
        path: path.to_string(),
        mime,
        data_base64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_limit_fits_large_prompts() {
        // 250k токенов — единицы мегабайт; предохранитель обязан быть заметно выше.
        const _: () = assert!(MAX_REPORT_BYTES > 8 * 1024 * 1024);
    }

    #[test]
    fn system_prompt_is_the_specified_one() {
        assert!(SYSTEM_PROMPT.starts_with("Ты — ведущий эксперт-архитектор."));
        assert!(SYSTEM_PROMPT.contains("без лишней воды"));
    }

    #[test]
    fn default_prompt_is_the_owners_standing_query() {
        assert!(DEFAULT_PROMPT.contains("Проверь этот отчет"));
        assert!(DEFAULT_PROMPT.contains("суть простыми словами"));
        assert!(DEFAULT_PROMPT.contains("детальный ТЗ план для кодера"));
    }

    #[test]
    fn missing_file_is_an_input_error() {
        let err = read_report(Some("definitely-missing-report.md")).expect_err("файла нет");
        assert!(matches!(err, ReportError::MissingFile(_)));
    }

    #[test]
    fn directory_is_not_a_report() {
        let dir = std::env::temp_dir();
        let err = read_report(Some(&dir.display().to_string())).expect_err("каталог — не отчёт");
        assert!(matches!(err, ReportError::Read { .. }));
    }

    #[test]
    fn read_file_roundtrip() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "agent_tools_report_{}_{nanos}.md",
            std::process::id()
        ));
        std::fs::write(&path, "  отчёт агента  ").expect("записать временный отчёт");

        let text = read_report(Some(&path.display().to_string())).expect("прочитать отчёт");

        assert_eq!(text, "отчёт агента", "крайние пробелы срезаются");
        let _ = std::fs::remove_file(&path);
    }

    fn temp_path(suffix: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "agent_tools_{}_{nanos}.{suffix}",
            std::process::id()
        ))
    }

    fn tiny_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("PNG в памяти");
        bytes
    }

    #[test]
    fn missing_image_is_an_input_error() {
        let err = read_images(&["definitely-missing-shot.png".to_string()])
            .expect_err("картинки нет");
        assert!(matches!(err, ImageError::MissingFile(_)));
    }

    #[test]
    fn text_file_is_not_an_image() {
        let path = temp_path("png");
        std::fs::write(&path, b"not an image").expect("записать temp-файл");
        let err = read_image(&path.display().to_string()).expect_err("не картинка");
        assert!(matches!(err, ImageError::NotImage { .. }));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn png_becomes_base64_data_url() {
        let path = temp_path("png");
        let png = tiny_png();
        std::fs::write(&path, &png).expect("записать PNG");

        let image = read_image(&path.display().to_string()).expect("прочитать PNG");

        assert_eq!(image.mime, "image/png");
        assert_eq!(image.path, path.display().to_string());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&image.data_base64)
            .expect("base64 декодируется");
        assert_eq!(decoded, png, "PNG передаётся без перекодирования");
        assert!(image.data_url().starts_with("data:image/png;base64,"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_images_keeps_order() {
        let first = temp_path("first.png");
        let second = temp_path("second.png");
        std::fs::write(&first, tiny_png()).expect("записать 1");
        std::fs::write(&second, tiny_png()).expect("записать 2");
        let images = read_images(&[
            first.display().to_string(),
            second.display().to_string(),
        ])
        .expect("две картинки");
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].path, first.display().to_string());
        assert_eq!(images[1].path, second.display().to_string());
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::remove_file(&second);
    }
}
