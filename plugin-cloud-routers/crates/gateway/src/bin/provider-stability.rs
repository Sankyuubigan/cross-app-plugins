//! `provider-stability` — консольный замер стабильности одной модели.
//!
//! Тонкая обёртка над [`cloud_routers_gateway::provider_stability`]: разбор
//! аргументов и печать отчёта. Вся логика серии (та же, что у кнопки
//! «Стабильность» в дашборде) живёт в lib — двух копий классификации нет.
//!
//! Запуск:
//! ```text
//! provider-stability --provider foglare --model deepseek-v4.1-flash
//! provider-stability --provider google --model models/gemini-3.5-flash-lite --relay-slot vercel
//! ```
//!
//! Секреты не печатаются: в заголовке только id/имя ключа либо id OAuth-сессии,
//! ответы апстрима очищаются от точного значения секрета.
//!
//! Документация — `plugin-cloud-routers/docs/provider-stability.md`.

use std::path::PathBuf;

use cloud_routers_gateway::app::AppState;
use cloud_routers_gateway::provider_stability::{
    run_series, StabilityAttempt, StabilityParams, StabilityReport,
};

struct Args {
    data_dir: PathBuf,
    provider: String,
    model: String,
    params: StabilityParams,
    relay_slot: Option<String>,
}

fn usage() -> &'static str {
    "provider-stability — серия одинаковых запросов к одной модели провайдера.\n\n\
     ИСПОЛЬЗОВАНИЕ:\n\
     \x20   provider-stability --provider <id> --model <id> [опции]\n\n\
     ОПЦИИ:\n\
     \x20   --data-dir <каталог>   Каталог gateway.json (по умолчанию %APPDATA%\\gateway)\n\
     \x20   --provider <id>        id провайдера из конфига (обязательно)\n\
     \x20   --model <id>           id модели у апстрима (обязательно)\n\
     \x20   --requests <n>         Сколько запросов подряд (по умолчанию 8)\n\
     \x20   --pause-ms <n>         Пауза между запросами, мс (по умолчанию 1000)\n\
     \x20   --timeout-secs <n>     Таймаут одной попытки, с (по умолчанию 60)\n\
     \x20   --max-tokens <n>       max_tokens в запросе (по умолчанию 8)\n\
     \x20   --budget-secs <n>      Потолок всей серии, с (по умолчанию 120)\n\
     \x20   --relay-slot <id>      Слот релея только на время замера: id слота или «direct»\n\
     \x20   --help                 Показать эту справку\n\n\
     Секреты ключей не печатаются: только id/имя ключа.\n\
     Код возврата: 0 — все попытки успешны, 1 — были отказы, 2 — ошибка конфигурации.\n"
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(|p| PathBuf::from(p).join("gateway"))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_num<T: std::str::FromStr>(flag: &str, raw: &str) -> Result<T, String> {
    raw.parse::<T>()
        .map_err(|_| format!("{flag}: «{raw}» не число"))
}

/// Разбор аргументов. `None` — показана справка, работа не нужна.
fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args {
        data_dir: default_data_dir(),
        provider: String::new(),
        model: String::new(),
        params: StabilityParams::default(),
        relay_slot: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| -> Result<String, String> {
            it.next()
                .ok_or_else(|| format!("{flag} требует значения"))
        };
        match arg.as_str() {
            "--data-dir" => args.data_dir = PathBuf::from(value("--data-dir")?),
            "--provider" => args.provider = value("--provider")?,
            "--model" => args.model = value("--model")?,
            "--requests" => args.params.requests = parse_num("--requests", &value("--requests")?)?,
            "--pause-ms" => {
                args.params.pause_ms = parse_num::<u64>("--pause-ms", &value("--pause-ms")?)?;
            }
            "--timeout-secs" => {
                args.params.timeout_secs =
                    parse_num::<u64>("--timeout-secs", &value("--timeout-secs")?)?;
            }
            "--max-tokens" => {
                args.params.max_tokens =
                    parse_num::<u32>("--max-tokens", &value("--max-tokens")?)?;
            }
            "--budget-secs" => {
                args.params.total_budget_secs = Some(parse_num::<u64>(
                    "--budget-secs",
                    &value("--budget-secs")?,
                )?);
            }
            "--relay-slot" => args.relay_slot = Some(value("--relay-slot")?),
            "--help" | "-h" => {
                print!("{}", usage());
                return Ok(None);
            }
            other => return Err(format!("неизвестный аргумент «{other}» (см. --help)")),
        }
    }
    if args.provider.trim().is_empty() {
        return Err("--provider обязателен".to_string());
    }
    if args.model.trim().is_empty() {
        return Err("--model обязателен".to_string());
    }
    args.params.validate()?;
    Ok(Some(args))
}

#[tokio::main]
async fn main() {
    let code = match run().await {
        Ok(all_ok) => {
            if all_ok {
                0
            } else {
                1
            }
        }
        Err(err) => {
            eprintln!("Ошибка: {err}");
            2
        }
    };
    std::process::exit(code);
}

async fn run() -> Result<bool, String> {
    let Some(args) = parse_args()? else {
        return Ok(true);
    };
    let state = AppState::new(&args.data_dir)?;
    let report = run_series(
        &state,
        &args.provider,
        &args.model,
        &args.params,
        args.relay_slot.as_deref(),
    )
    .await?;
    print_report(&report);
    Ok(report.ok_count == report.total)
}

fn print_report(report: &StabilityReport) {
    println!("Провайдер: {} ({})", report.provider, report.protocol);
    println!("Модель:    {}", report.model);
    println!(
        "Ключ:      {} (секрет не печатается)",
        report.key_label
    );
    println!("Маршрут:   {}", report.route);
    println!(
        "Серия:     {} запросов, пауза {} мс, таймаут {} с, max_tokens {}",
        report.requests, report.pause_ms, report.timeout_secs, report.max_tokens
    );
    println!();

    for a in &report.attempts {
        println!(
            "{:>3}  {:>7.1}с  {:<4} {:<32} {:>7} мс  {}",
            a.index,
            a.at_ms as f64 / 1000.0,
            a.status.map(|s| s.to_string()).unwrap_or_else(|| "—".into()),
            a.code
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| "—".into()),
            a.latency_ms,
            attempt_verdict(a)
        );
        if let Some(detail) = &a.detail {
            println!("       ↳ {detail}");
        }
    }

    println!();
    println!("── Сводка ──────────────────────────────────────────────");
    println!(
        "Успешно: {}/{} ({:.0}%)",
        report.ok_count, report.total, report.success_pct
    );
    if report.errors.is_empty() {
        println!("Ошибок нет.");
    } else {
        println!();
        println!("Ошибки по видам:");
        for error in &report.errors {
            println!(
                "  {:<34} ×{:<3} {}",
                error.signature, error.count, error.advice
            );
        }
        println!();
        println!("Ретрай-анализ (после отказа был следующий запрос):");
        for error in &report.errors {
            if error.failures_with_next == 0 {
                println!(
                    "  {:<34} отказов {}, следующей попытки не было — данных мало",
                    error.signature, error.count
                );
                continue;
            }
            let verdict = if error.cured_by_next == error.failures_with_next {
                "✅ лечится повтором"
            } else if error.cured_by_next > 0 {
                "⚠ лечится частично"
            } else {
                "✗ повтором не лечится"
            };
            println!(
                "  {:<34} отказов с продолжением {}, следующий успешен {}/{}  {}",
                error.signature,
                error.failures_with_next,
                error.cured_by_next,
                error.failures_with_next,
                verdict
            );
        }
        if let Some(estimate) = &report.estimate {
            println!();
            println!(
                "Оценка (если отказы независимы): одна попытка ≈ {:.0}%, после 1 повтора ≈ {:.0}%, после 2 ≈ {:.0}%",
                estimate.one_pct, estimate.after_one_pct, estimate.after_two_pct
            );
        }
    }
    println!();
    println!("Вывод: {}", report.verdict);
    println!(
        "Длительность серии: {:.1} с{}",
        report.duration_ms as f64 / 1000.0,
        if report.truncated {
            " (обрезана бюджетом)"
        } else {
            ""
        }
    );
}

fn attempt_verdict(a: &StabilityAttempt) -> &'static str {
    if a.ok {
        return "ok";
    }
    match a.kind.as_str() {
        "empty" => "пусто",
        "transport" => "сеть",
        "timeout" => "таймаут",
        _ => "ошибка",
    }
}
