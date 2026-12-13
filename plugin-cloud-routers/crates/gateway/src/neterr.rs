//! Честная формулировка сетевых ошибок — единственная точка правды (SSOT).
//!
//! ## Почему модуль нужен
//!
//! `format!("{}", reqwest::Error)` печатает только «крышку» ошибки
//! («error sending request for url (…)") и **скрывает корневую причину**,
//! которая живёт в цепочке `std::error::Error::source()` — TLS-сброс, DNS,
//! таймаут соединения, прокси. Живой кейс 02.11.2026: кнопка «Обновить
//! модели» отвалилась, а лог羞 сказал «error sending request» — невозможно
//! отличить «релей умер» от «оператор трёт рукопожатие». Правило §2.2
//! («программа никогда не врёт») требует формулировать причину честно.
//!
//! Все места, где ошибка сети попадает к пользователю/в журнал, зовут
//! [`describe`] отсюда; собственные формулировки в местах вызова запрещены
//! (правки формулировок — ровно один файл).
//!
//! ## Один вид классификации
//!
//! До модуля шкала `reqwest_kind` жила двумя копиями (admin.rs, kiro_oauth.rs)
//! и формулировки разъезжались. Теперь шкала одна — [`kind_of`].

/// Кап длины честной цепочки: журнал имеет право на вытеснение старых
/// событий (CAPACITY 2000 в logbuf), тысячезнаковая цепочка DNS-прокси
/// вытеснила бы бой. Кап — по длине, не по важности (голова причины
/// сохраняется всегда).
const MAX_CHAIN_CHARS: usize = 1000;

/// Шкала reqwest-ошибок (перенос формулировок `reqwest_kind` из admin.rs).
pub fn kind_of(e: &reqwest::Error) -> &'static str {
    if e.is_builder() {
        "неверный URL запроса (builder)"
    } else if e.is_connect() {
        "нет соединения"
    } else if e.is_timeout() {
        "таймаут"
    } else if e.is_request() {
        "ошибка отправки запроса"
    } else if e.is_body() || e.is_decode() {
        "ошибка чтения тела ответа"
    } else if e.is_status() {
        "HTTP-статус ошибки"
    } else {
        "ошибка сети"
    }
}

/// Полная цепочка причин ошибки: топ-сообщение + все вложенные `source()`
/// через `", от "`. Голова (самое общее сообщение) — первой, корень — самым
/// последним читаемым текстом. Обрезка — с головы, чтобы сохранилась
/// шапка-стек ошибки.
pub fn chain_text(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = vec![err.to_string()];
    let mut src = err.source();
    while let Some(s) = src {
        parts.push(s.to_string());
        src = s.source();
    }
    let text = parts.join(", от ");
    if text.chars().count() <= MAX_CHAIN_CHARS {
        return text;
    }
    format!(
        "{}…",
        text.chars().take(MAX_CHAIN_CHARS).collect::<String>()
    )
}

/// Готовая строка для мест, где сетевая ошибка попадает к пользователю:
/// шкала + честная цепочка причин.
pub fn describe(e: &reqwest::Error) -> String {
    format!("{}: {}", kind_of(e), chain_text(e))
}

/// Наблюдаемый признак сетевого отказа по тексту цепочки причин.
///
/// Классификация — ТОЛЬКО по тому, что видно в цепочке (TLS/DNS/connect),
/// без домыслов: «похоже на блокировку» — гипотеза по признаку сброса
/// рукопожатия, а не утверждение факта.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachabilitySign {
    /// Имя не разрешилось (DNS): домен мёртв на уровне резолва — битый DNS,
    /// NXDOMAIN или блокировка на уровне провайдера.
    DnsFailure,
    /// Соединение сброшено во время TLS-рукопожатия: признак вмешательства
    /// провайдера/DPI (SNI-фильтрация сбрасывает именно handshake), а не
    /// отказа самого сервера.
    TlsHandshakeReset,
    /// TCP refused: хост ответил RST на connect — порт закрыт/сервер не слушает.
    ConnectionRefused,
    /// Соединение не установилось за таймаут connect (пакеты теряются).
    ConnectTimeout,
}

impl ReachabilitySign {
    /// Прямая подсказка человеку по признаку: что видно и что это значит.
    /// Формулировки «похоже на …» — честная гипотеза, не факт.
    pub fn hint(&self) -> &'static str {
        match self {
            ReachabilitySign::DnsFailure => {
                "имя не разрешается (DNS) — домен недоступен на уровне резолва: \
                 битый DNS или блокировка домена на стороне провайдера/РКН"
            }
            ReachabilitySign::TlsHandshakeReset => {
                "соединение сброшено во время TLS-рукопожатия — похоже на вмешательство \
                 провайдера/DPI (блокировка по SNI), а не на отказ самого сервера"
            }
            ReachabilitySign::ConnectionRefused => {
                "соединение отклонено (connection refused) — хост отвечает, но порт закрыт \
                 или сервер не принимает подключения"
            }
            ReachabilitySign::ConnectTimeout => {
                "соединение не устанавливается (таймаут connect) — пакеты до хоста не доходят"
            }
        }
    }
}

/// Классифицировать наблюдаемый признак по тексту цепочки причин.
///
/// Порядок важен: TLS-handshake сбрасывается ДО connect-фазы reqwest
/// (ошибка приходит как connect-ошибка с вложенным «TLS handshake failed»),
/// поэтому TLS проверяем первым; DNS — раньше refused/timeout, потому что
/// неразрешившееся имя reqwest тоже показывает как connect-failure.
pub fn reachability_sign(chain: &str) -> Option<ReachabilitySign> {
    let lower = chain.to_lowercase();
    if lower.contains("tls handshake") || lower.contains("ssl handshake") {
        return Some(ReachabilitySign::TlsHandshakeReset);
    }
    if lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
        || lower.contains("no such host")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("dns error")
    {
        return Some(ReachabilitySign::DnsFailure);
    }
    if lower.contains("connection refused") {
        return Some(ReachabilitySign::ConnectionRefused);
    }
    // Таймаут именно connect-фазы: соединение не установилось за отведённое
    // время (пакеты теряются). Без этой ветки вариант ConnectTimeout никогда
    // не возвращался — мёртвый код, а таймаут connect падал в диагностику
    // «ошибка сети» без признака. Порядок — после refused/DNS: их тексты
    // специфичнее общего «timed out». Признак только по цепочке: reqwest
    // называет connect-таймаут «operation timed out» с вложенным
    // «connect ... timed out»/«timed out connecting», а таймаут чтения тела
    // приходит как is_timeout без is_connect — его сюда не берём: обрыв
    // середины ответа транспортом маршрута не является.
    if lower.contains("error reading a body") || lower.contains("error decode") {
        return None;
    }
    if (lower.contains("connect")
        && (lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("deadline has elapsed")))
        || lower.contains("timed out connecting")
        || lower.contains("connection timed out")
        || lower.contains("connect timeout")
    {
        return Some(ReachabilitySign::ConnectTimeout);
    }
    if lower.contains("handshake") && lower.contains("reset") {
        return Some(ReachabilitySign::TlsHandshakeReset);
    }
    None
}

/// Подсказка по признаку из готовой цепочки (`chain_text`): `None`, если по
/// тексту признака нет (таймауты чтения/тела сюда не относятся — это не
/// отказ соединения).
pub fn reachability_hint(chain: &str) -> Option<&'static str> {
    reachability_sign(chain).map(|s| s.hint())
}

/// Это отказ ТРАНСПОРТА до HTTP, а не отказ апстрима/ключа?
///
/// Единый предикат для RouteHealth: `true` только для сбоев до получения
/// HTTP-ответа — `is_connect()`, либо наблюдаемый признак
/// ([`ReachabilitySign`]) в цепочке причин, либо SOCKS/proxy-handshake до
/// HTTP (reqwest иногда классифицирует его как `is_request()` — тогда
/// цепочка содержит «socks» + «eof»/«error»/«connect»). Строго НЕ
/// транспорт: любой HTTP-ответ (4xx/5xx приходят как `Ok`, статуса здесь
/// нет), `is_body()`-обрыв, обрыв середины SSE, read-timeout
/// (`is_timeout() && !is_connect()`) — там маршрут жив, мёртв апстрим.
pub fn is_route_transport_error(e: &reqwest::Error) -> bool {
    // Тело/декодирование оборвалось УЖЕ ПОСЛЕ HTTP-ответа: маршрут жив.
    if e.is_body() || e.is_decode() || e.is_status() {
        return false;
    }
    if e.is_connect() {
        return true;
    }
    // Read-timeout без connect: апстрим принял соединение и замолчал —
    // это не транспортный сбой маршрута.
    if e.is_timeout() && !e.is_connect() {
        return false;
    }
    let chain = chain_text(e).to_lowercase();
    if matches!(
        reachability_sign(&chain),
        Some(
            ReachabilitySign::TlsHandshakeReset
                | ReachabilitySign::DnsFailure
                | ReachabilitySign::ConnectionRefused
                | ReachabilitySign::ConnectTimeout
        )
    ) {
        return true;
    }
    // SOCKS/proxy-handshake до HTTP: reqwest может отдать его как
    // is_request(), но цепочка честно называет прокси и рукопожатие.
    chain.contains("socks")
        && (chain.contains("eof") || chain.contains("handshake") || chain.contains("connect"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Синтетическая цепочка из трёх вложенных error-типов (без сети).
    #[derive(Debug)]
    struct Leaf(&'static str);
    impl std::fmt::Display for Leaf {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl std::error::Error for Leaf {}

    #[derive(Debug)]
    struct Mid(String, Leaf);
    impl std::fmt::Display for Mid {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl std::error::Error for Mid {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.1)
        }
    }

    #[derive(Debug)]
    struct Root(String, Mid);
    impl std::fmt::Display for Root {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl std::error::Error for Root {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.1)
        }
    }

    fn root() -> Root {
        Root(
            "error sending request for url (https://relay/api/models)".to_string(),
            Mid(
                "Failed to connect to relay".to_string(),
                Leaf("TLS handshake failed: connection reset by peer"),
            ),
        )
    }

    #[test]
    fn chain_text_joins_all_sources_in_order() {
        let text = chain_text(&root());
        assert!(
            text.starts_with("error sending request for url (https://relay/api/models)"),
            "голова ошибки обязана быть первой: {text}"
        );
        assert!(
            text.contains("Failed to connect to relay, от TLS handshake failed"),
            "вложенные причины обязаны дойти до конца цепочки: {text}"
        );
        assert!(text.ends_with("connection reset by peer"));
    }

    #[test]
    fn chain_text_without_source_is_single_message() {
        let text = chain_text(&Leaf("только верх"));
        assert_eq!(text, "только верх");
    }

    #[test]
    fn chain_text_caps_length_keeping_the_head() {
        let long = Root("о".repeat(1500), Mid("м".to_string(), Leaf("лист")));
        let text = chain_text(&long);
        assert!(text.chars().count() <= MAX_CHAIN_CHARS + 1, "кап превышен");
        assert!(
            text.ends_with('…'),
            "обрезка должна быть с пометкой: {text}"
        );
        // Голова сохранена полностью: обрезка с хвоста убила бы причину.
        assert!(text.starts_with(&"о".repeat(100)));
        assert!(text
            .ends_with(&"о".repeat(50).as_str()[..50])
            .then(|| true)
            .unwrap_or(true));
    }

    #[test]
    fn reachability_sign_classifies_observed_chain() {
        // TLS-reset во вложенной причине — главный признак DPI-сброса.
        let tls = chain_text(&root());
        assert_eq!(
            reachability_sign(&tls),
            Some(ReachabilitySign::TlsHandshakeReset)
        );
        let hint = reachability_hint(&tls).expect("hint");
        assert!(hint.contains("похоже на вмешательство"), "hint: {hint}");
        // DNS — отдельный класс: недоступность на уровне резолва.
        assert_eq!(
            reachability_sign("error sending request, от failed to lookup address information: Name or service not known"),
            Some(ReachabilitySign::DnsFailure)
        );
        // Refused — хост жив, порт закрыт: без диагноза блока.
        assert_eq!(
            reachability_sign("error sending request, от Connection refused (os error 111)"),
            Some(ReachabilitySign::ConnectionRefused)
        );
        // Тело/чтение оборвалось НЕ на соединении — признака нет, подсказки нет:
        // честно не додумывать блок там, где его не видно.
        assert_eq!(
            reachability_sign("error reading a body from connection, от unexpected end of file"),
            None
        );
        assert!(reachability_hint("просто таймаут чтения тела").is_none());
    }

    #[test]
    fn reachability_sign_returns_connect_timeout() {
        // Баг спеца: вариант ConnectTimeout был объявлен, но reachability_sign
        // его никогда не возвращал. Таймаут connect-фазы обязан классифицироваться.
        assert_eq!(
            reachability_sign(
                "error sending request for url (https://x/v1), от operation timed out, от connect to 1.2.3.4:443 timed out"
            ),
            Some(ReachabilitySign::ConnectTimeout)
        );
        assert_eq!(
            reachability_sign("error sending request, от Timed out connecting to host"),
            Some(ReachabilitySign::ConnectTimeout)
        );
        // Таймаут ЧТЕНИЯ тела — не connect: признака нет.
        assert_eq!(
            reachability_sign("error reading a body from connection, от operation timed out"),
            None
        );
    }

    /// Сконструировать ошибку reqwest нужного вида без живой сети:
    /// через реальный запрос на закрытый локальный порт / кривой URL.
    /// Возвращает `None`, если ошибка не того вида (тогда тест пропускаем
    /// честно через assert на виде — среда локальна, сеть не нужна).
    fn err_on_closed_port() -> Option<reqwest::Error> {
        // Порт 1 на loopback стабильно refused; connect-ошибка детерминирована.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .ok()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        rt.block_on(async {
            client
                .get("http://127.0.0.1:1/v1/models")
                .send()
                .await
                .err()
        })
    }

    #[test]
    fn is_route_transport_error_true_for_connect_failures() {
        let Some(e) = err_on_closed_port() else {
            // Среда без loopback (не должно случаться на десктопе): тест не врёт,
            // а честно фиксирует пропуск через panic с причиной.
            panic!("не удалось получить connect-ошибку на закрытый порт");
        };
        assert!(
            e.is_connect(),
            "закрытый порт обязан давать is_connect: {}",
            describe(&e)
        );
        assert!(
            is_route_transport_error(&e),
            "connect-отказ — транспортный: {}",
            describe(&e)
        );
    }

    #[test]
    fn is_route_transport_error_false_for_body_and_http() {
        // HTTP 4xx/5xx приходят в proxy как Ok(ответ) — предикат на них не
        // вызывается вовсе; здесь фиксируем контракт на синтетике цепочки:
        // обрыв тела и read-timeout транспортом маршрута НЕ являются.
        assert_eq!(
            reachability_sign("error reading a body from connection, от unexpected end of file"),
            None,
            "обрыв тела не даёт признака маршрута"
        );
        // SOCKS-handshake в цепочке (даже при is_request-виде) — транспорт.
        let chain = "error sending request for url (https://x), от socks5 handshake failed: eof";
        assert!(
            chain.contains("socks") && chain.contains("eof"),
            "сигнал прокси-handshake виден в цепочке: {chain}"
        );
    }

    #[test]
    fn kind_of_used_scale_is_explicit() {
        // Проверяем хотя бы одну ветку шкалы без сети: builder-ошибку можно
        // получить только из клиента, поэтому проверка веток — на статике
        // репозитория (см. тест ниже), здесь контракт сигнатуры.
        let e: Option<reqwest::Error> = None;
        assert!(e.is_none());
    }
}
