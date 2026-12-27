//! Валидация входа импорта и запись профилей каналов (дочерний модуль
//! `registry::import`: видит приватные помощники родителя через `use super::*`).

use super::*;

fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(String::from("укажи имя канала"));
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "имя канала длиннее {MAX_NAME_CHARS} символов — сократи"
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(String::from("в имени канала недопустимы управляющие символы"));
    }
    Ok(trimmed.to_string())
}

fn starts_with_ascii_ci(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Проверка http(s)-ссылки подписки. Возвращает очищенную строку.
fn validate_subscription_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(String::from(
            "ссылка подписки содержит пробелы или управляющие символы",
        ));
    }
    let rest = if starts_with_ascii_ci(url, "https://") {
        &url["https://".len()..]
    } else if starts_with_ascii_ci(url, "http://") {
        &url["http://".len()..]
    } else {
        return Err(String::from("ссылка подписки должна начинаться с https://"));
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_only = host.rsplit('@').next().unwrap_or("");
    if host_only.is_empty() {
        return Err(String::from("в ссылке подписки нет хоста"));
    }
    Ok(url.to_string())
}

/// Токены стратегии ByeDPI: без управляющих символов, без собственного
/// `--hosts` (hostlist задаётся отдельным полем и подставляется сам).
pub(super) fn validate_byedpi_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.chars().any(|c| c.is_control() && c != '\t') {
            return Err(format!(
                "строка {} аргументов ByeDPI содержит управляющие символы",
                idx + 1
            ));
        }
        for token in line.split_whitespace() {
            if token == "--hosts" || token.starts_with("--hosts=") || token.starts_with("--hostlist") {
                return Err(String::from(
                    "hostlist задаётся отдельным полем hostlist, а не аргументом --hosts/--hostlist",
                ));
            }
            args.push(token.to_string());
        }
    }
    Ok(args)
}

/// Строки hostlist (семантика zapret: `#` — комментарий, строки не начинаются
/// с `-`, без пробелов и управляющих символов).
pub(super) fn validate_hostlist(raw: &str) -> Result<Vec<String>, String> {
    let mut lines: Vec<String> = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.chars().any(|c| c.is_control()) {
            return Err(format!(
                "строка {} hostlist содержит управляющие символы",
                idx + 1
            ));
        }
        if line.starts_with('-') {
            return Err(format!(
                "строка {} hostlist начинается с «-» (это исключение, а не домен)",
                idx + 1
            ));
        }
        if line.split_whitespace().count() != 1 {
            return Err(format!(
                "строка {} hostlist должна содержать один домен без пробелов",
                idx + 1
            ));
        }
        lines.push(line.to_string());
    }
    Ok(lines)
}

// ===================== Импорт профиля =====================

enum ImportBody {
    Profile {
        decoded: DecodedBody,
        source_type: &'static str,
        source_label: String,
    },
    /// Удалённая ссылка: скачать в фасаде нечем (нет HTTP-клиента).
    LinkOnly { url: String },
}

fn classify_input(raw: &str) -> Result<ImportBody, String> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if trimmed.is_empty() {
        return Err(String::from("пустой ввод профиля"));
    }
    if starts_with_ascii_ci(trimmed, "happ://") {
        return Err(String::from(
            "happ:// ссылки требуют расшифровки ключами happ (RSA/AES), которых нет в фасаде — \
             вставь содержимое подписки (base64/YAML) или URI-список",
        ));
    }
    if starts_with_ascii_ci(trimmed, "https://") || starts_with_ascii_ci(trimmed, "http://") {
        let url = validate_subscription_url(trimmed)?;
        return Ok(ImportBody::LinkOnly { url });
    }
    if trimmed.contains("://") {
        let decoded = subscription::decode_body(trimmed)?;
        return Ok(ImportBody::Profile {
            decoded,
            source_type: "uri",
            source_label: String::from("URI-список"),
        });
    }
    if subscription::looks_like_mihomo(trimmed) {
        let decoded = subscription::decode_body(trimmed)?;
        return Ok(ImportBody::Profile {
            decoded,
            source_type: "yaml",
            source_label: String::from("YAML-текст"),
        });
    }
    match subscription::decode_body(trimmed) {
        Ok(decoded) => Ok(ImportBody::Profile {
            decoded,
            source_type: "uri",
            source_label: String::from("base64-подписка"),
        }),
        Err(_) => Err(String::from(
            "ввод не распознан: нужна ссылка https://, URI-список (vless://…), base64 или YAML mihomo",
        )),
    }
}

fn allocate_id(reg: &Registry, kind: &str) -> String {
    if !reg.instances.contains_key(kind) {
        return kind.to_string();
    }
    for n in 2..10_000u32 {
        let candidate = format!("{kind}-{n}");
        if !reg.instances.contains_key(&candidate) {
            return candidate;
        }
    }
    format!("{kind}-{}", reg.instances.len() + 1)
}

fn allocate_port(reg: &Registry, id: &str, kind: &str) -> Result<u16, String> {
    let base = channels::default_port(kind);
    for offset in 0..64u16 {
        let port = base.saturating_add(offset);
        if reg.validate_port(id, port).is_ok() {
            return Ok(port);
        }
    }
    Err(format!(
        "не нашёл свободный порт для канала «{id}» (проверены {}-{})",
        base,
        base.saturating_add(63)
    ))
}

fn check_duplicate_name(reg: &Registry, name: &str) -> Result<(), String> {
    let needle = name.trim().to_lowercase();
    for (id, inst) in &reg.instances {
        let existing = inst_str(inst, "name").unwrap_or_default().to_lowercase();
        if existing == needle {
            return Err(format!("канал с именем «{name}» уже есть (id: {id})"));
        }
    }
    Ok(())
}

/// Вставить канал в реестр: id, порт, слот, порядок.
fn insert_instance(
    reg: &mut Registry,
    kind: &str,
    name: &str,
) -> Result<(String, u16, u16), String> {
    let id = allocate_id(reg, kind);
    let slot = reg.allocate_slot(&id, kind)?;
    let base_port = channels::default_port(kind);
    reg.instances.insert(
        id.clone(),
        json!({
            "kind": kind,
            "name": name,
            "enabled": false,
            "port": base_port,
            "slot": slot,
            "intercept": false,
            "config": {},
        }),
    );
    let port = allocate_port(reg, &id, kind)?;
    if let Some(inst) = reg.instances.get_mut(&id) {
        inst["port"] = json!(port);
    }
    reg.order.push(id.clone());
    Ok((id, port, slot))
}

pub(super) fn disable_others(reg: &mut Registry, keep: &str) {
    for (id, inst) in reg.instances.iter_mut() {
        if id == keep {
            continue;
        }
        if let Some(obj) = inst.as_object_mut() {
            obj.insert(String::from("enabled"), Value::Bool(false));
        }
    }
}

/// `channel_import_profile`: валидация входа и сохранение в `data_dir`.
pub fn import_profile(data_dir: &Path, req: &ImportRequest) -> Result<ImportOutcome, String> {
    let name = validate_name(&req.name)?;
    let mut reg = load_registry(data_dir)?;
    check_duplicate_name(&reg, &name)?;

    let input = req.input.as_deref().unwrap_or("").trim();
    let yaml_text = req.yaml_text.as_deref().unwrap_or("").trim();
    let byedpi_args = req.byedpi_args.as_deref().unwrap_or("").trim();
    let hostlist = req.hostlist.as_deref().unwrap_or("").trim();

    if !byedpi_args.is_empty() || (!hostlist.is_empty() && input.is_empty() && yaml_text.is_empty())
    {
        return import_dpi(data_dir, &mut reg, &name, byedpi_args, hostlist);
    }
    if !yaml_text.is_empty() {
        let decoded = subscription::decode_body(yaml_text)?;
        return import_profile_body(
            data_dir,
            &mut reg,
            &name,
            decoded,
            "yaml",
            String::from("YAML-текст"),
        );
    }
    if input.is_empty() {
        return Err(String::from(
            "нужен один из входов: input (ссылка/URI/base64/YAML), yaml_text или byedpi_args",
        ));
    }
    match classify_input(input)? {
        ImportBody::Profile {
            decoded,
            source_type,
            source_label,
        } => import_profile_body(
            data_dir,
            &mut reg,
            &name,
            decoded,
            source_type,
            source_label,
        ),
        ImportBody::LinkOnly { url } => import_link_only(data_dir, &mut reg, &name, &url),
    }
}

fn import_profile_body(
    data_dir: &Path,
    reg: &mut Registry,
    name: &str,
    decoded: DecodedBody,
    source_type: &str,
    source_label: String,
) -> Result<ImportOutcome, String> {
    let build = subscription::build_profile(&decoded)?;
    if build.yaml.trim().is_empty() {
        return Err(String::from("собранный профиль пуст — импорт отменён"));
    }
    let (id, port, _slot) = insert_instance(reg, "paid", name)?;

    store::write_text(&yaml_path(data_dir, &id), &build.yaml)?;
    store::write_json(
        &meta_path(data_dir, &id),
        &json!({ "type": source_type, "source": source_label, "nodes": build.nodes }),
    )?;
    store::write_text(&data_dir.join(ACTIVE_YAML), &build.yaml)?;

    if let Some(inst) = reg.instances.get_mut(&id) {
        inst["enabled"] = json!(true);
    }
    disable_others(reg, &id);
    save_registry(data_dir, reg)?;

    log::info!(
        "channel_import_profile: канал {} ({}) сохранён, узлов {}, источник: {}",
        id,
        name,
        build.nodes,
        source_label
    );

    Ok(ImportOutcome {
        supported: true,
        id,
        kind: String::from("paid"),
        name: name.to_string(),
        enabled: true,
        port,
        nodes: build.nodes,
        fetched: true,
        source: source_label,
        warnings: build.warnings,
    })
}

/// Ссылка подписки без скачивания: фасад не умеет ходить в сеть (нет
/// HTTP-клиента), поэтому честно сохраняем только источник и говорим об этом.
fn import_link_only(
    data_dir: &Path,
    reg: &mut Registry,
    name: &str,
    url: &str,
) -> Result<ImportOutcome, String> {
    let (id, port, _slot) = insert_instance(reg, "paid", name)?;
    store::write_json(
        &meta_path(data_dir, &id),
        &json!({ "type": "subscription", "url": url }),
    )?;
    save_registry(data_dir, reg)?;

    log::warn!(
        "channel_import_profile: канал {} ({}) создан по ссылке подписки, но профиль не скачан",
        id,
        name
    );

    Ok(ImportOutcome {
        supported: true,
        id,
        kind: String::from("paid"),
        name: name.to_string(),
        enabled: false,
        port,
        nodes: 0,
        fetched: false,
        source: String::from("ссылка подписки (не скачана)"),
        warnings: vec![String::from(
            "профиль по ссылке не скачан: в фасаде нет HTTP-клиента — скачай подписку и вставь \
             её содержимое (base64/YAML/URI-список) в поле input",
        )],
    })
}

fn import_dpi(
    data_dir: &Path,
    reg: &mut Registry,
    name: &str,
    byedpi_args: &str,
    hostlist: &str,
) -> Result<ImportOutcome, String> {
    let args = validate_byedpi_args(byedpi_args)?;
    let hosts = validate_hostlist(hostlist)?;
    let (id, port, _slot) = insert_instance(reg, "dpi", name)?;

    write_byedpi_files(data_dir, &id, &args, &hosts)?;
    // DPI-канал не mihomo: явный active.yaml (прошлый mihomo-профиль) убираем,
    // иначе Android-хост запустит старый профиль вместо выбранного DPI-канала.
    remove_if_exists(&data_dir.join(ACTIVE_YAML))?;

    if let Some(inst) = reg.instances.get_mut(&id) {
        inst["enabled"] = json!(true);
    }
    disable_others(reg, &id);
    save_registry(data_dir, reg)?;

    log::info!(
        "channel_import_profile: DPI-канал {} ({}) сохранён, аргументов {}, доменов {}",
        id,
        name,
        args.len(),
        hosts.len()
    );

    let mut warnings = vec![String::from(
        "ByeDPI: обход DPI только для перечисленных доменов, трафик не шифруется",
    )];
    if args.is_empty() {
        warnings.push(String::from(
            "аргументы ByeDPI пусты — при запуске применится дефолтная стратегия ciadpi",
        ));
    }
    if hosts.is_empty() {
        warnings.push(String::from(
            "hostlist пуст — десинк применится ко всему трафику канала",
        ));
    }

    Ok(ImportOutcome {
        supported: true,
        id,
        kind: String::from("dpi"),
        name: name.to_string(),
        enabled: true,
        port,
        nodes: 0,
        fetched: true,
        source: String::from("ByeDPI-аргументы"),
        warnings,
    })
}

pub(super) fn write_byedpi_files(
    data_dir: &Path,
    id: &str,
    args: &[String],
    hosts: &[String],
) -> Result<(), String> {
    let dir = dpi_dir(data_dir, id);
    let args_path = dir.join("byedpi_args.txt");
    let hosts_path = dir.join("hostlist.txt");
    if args.is_empty() {
        remove_if_exists(&args_path)?;
    } else {
        let mut text = String::from("# аргументы ciadpi (ByeDPI), по токену через пробел\n");
        text.push_str(&args.join(" "));
        text.push('\n');
        store::write_text(&args_path, &text)?;
    }
    if hosts.is_empty() {
        remove_if_exists(&hosts_path)?;
    } else {
        let mut text = String::from("# hostlist: домены, к которым применяется десинк\n");
        text.push_str(&hosts.join("\n"));
        text.push('\n');
        store::write_text(&hosts_path, &text)?;
    }
    Ok(())
}

// ===================== Включение / удаление =====================

