    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "proxy-channels-registry-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    const VLESS: &str = "vless://11111111-2222-3333-4444-555555555555@secret-host.example:443?security=tls&type=tcp#Узел-1";

    #[test]
    fn import_yaml_writes_profile_and_active_and_hides_secrets_in_list() {
        let dir = temp_dir("yaml");
        let yaml = "proxies:\n  - name: n1\n    type: vless\n    server: secret-host.example\n    port: 443\n    uuid: 11111111-2222-3333-4444-555555555555\nproxy-groups: []\n";
        let out = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Мой канал"),
                yaml_text: Some(yaml.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт YAML");
        assert_eq!(out.id, "paid");
        assert!(out.enabled);
        assert!(out.fetched);
        assert!(yaml_path(&dir, "paid").is_file());
        assert!(dir.join(ACTIVE_YAML).is_file());

        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        assert_eq!(list.channels.len(), 1);
        let ch = &list.channels[0];
        assert_eq!(ch.kind, "paid");
        assert_eq!(ch.engine, "mihomo");
        assert!(ch.has_profile);
        let json = serde_json::to_string(&list).expect("json");
        assert!(
            !json.contains("secret-host.example"),
            "в ответе channels_list утёк хост профиля"
        );
        assert!(!json.contains("11111111-2222"), "в ответе утёк uuid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_uri_input_builds_profile() {
        let dir = temp_dir("uri");
        let out = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("URI-канал"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт URI");
        assert_eq!(out.nodes, 1);
        let text = std::fs::read_to_string(yaml_path(&dir, "paid")).unwrap();
        assert!(text.contains("proxies:"), "нет секции proxies");
        assert!(text.contains("secret-host.example"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_https_link_is_honest_not_fetched_and_never_returned() {
        let dir = temp_dir("link");
        let url = "https://sub.example/api/v1/client/subscribe?token=SUPERSECRETTOKEN";
        let out = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("По ссылке"),
                input: Some(url.to_string()),
                ..Default::default()
            },
        )
        .expect("ссылка");
        assert!(!out.fetched);
        assert!(!out.enabled);
        assert_eq!(out.nodes, 0);
        assert!(
            out.warnings.iter().any(|w| w.contains("не скачан")),
            "нет честного предупреждения: {:?}",
            out.warnings
        );
        let json = serde_json::to_string(&out).expect("json");
        assert!(!json.contains("SUPERSECRETTOKEN"), "URL утёк в ответ импорта");
        // URL лежит только в метаданных канала, наружу не отдаётся
        let meta = std::fs::read_to_string(meta_path(&dir, "paid")).unwrap();
        assert!(meta.contains("SUPERSECRETTOKEN"));

        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        let list_json = serde_json::to_string(&list).expect("json");
        assert!(!list_json.contains("SUPERSECRETTOKEN"));
        assert!(!list.channels[0].has_profile);
        assert!(list.channels[0].warnings.iter().any(|w| w.contains("профиль не найден")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_rejects_bad_input_and_duplicate_name() {
        let dir = temp_dir("bad");
        let err = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Пусто"),
                ..Default::default()
            },
        )
        .expect_err("пустой ввод должен падать");
        assert!(err.contains("нужен один из входов"), "{}", err);

        let err = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("happ"),
                input: Some(String::from("happ://crypt5/AAAA")),
                ..Default::default()
            },
        )
        .expect_err("happ:// без ключей должен падать");
        assert!(err.contains("happ://"), "{}", err);

        let err = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Мусор"),
                input: Some(String::from("просто текст без схемы")),
                ..Default::default()
            },
        )
        .expect_err("мусор должен падать");
        assert!(err.contains("не распознан"), "{}", err);

        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Канал"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("первый импорт");
        let err = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("канал"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect_err("дубль имени должен падать");
        assert!(err.contains("уже есть"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_byedpi_writes_args_and_hostlist_and_warns() {
        let dir = temp_dir("dpi");
        let out = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Обход DPI"),
                byedpi_args: Some(String::from("--disorder 1 --tlsrec 1+s")),
                hostlist: Some(String::from("youtube.com\ngooglevideo.com\n")),
                ..Default::default()
            },
        )
        .expect("импорт DPI");
        assert_eq!(out.kind, "dpi");
        assert!(out.warnings.iter().any(|w| w.contains("ByeDPI")));
        let args = std::fs::read_to_string(dpi_dir(&dir, "dpi").join("byedpi_args.txt")).unwrap();
        assert!(args.contains("--disorder 1 --tlsrec 1+s"));
        let hosts = std::fs::read_to_string(dpi_dir(&dir, "dpi").join("hostlist.txt")).unwrap();
        assert!(hosts.contains("youtube.com"));
        assert!(!dir.join(ACTIVE_YAML).is_file(), "DPI не пишет active.yaml");

        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        assert_eq!(list.channels[0].engine, "byedpi");
        assert!(list.channels[0].has_profile);

        let err = import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Плохой DPI"),
                byedpi_args: Some(String::from("--hosts /etc/passwd")),
                ..Default::default()
            },
        )
        .expect_err("--hosts в аргументах запрещён");
        assert!(err.contains("hostlist"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_byedpi_profile_updates_files_and_rejects_non_dpi() {
        let dir = temp_dir("byedpi-set");
        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("DPI"),
                byedpi_args: Some(String::from("--disorder 1")),
                ..Default::default()
            },
        )
        .expect("импорт DPI");
        let out = set_byedpi_profile(&dir, "dpi", "--oob 1 --split 2", "example.com")
            .expect("обновление профиля");
        assert_eq!(out.args, 4, "токены --oob 1 --split 2");
        assert_eq!(out.hostlist_lines, 1);
        let args = std::fs::read_to_string(dpi_dir(&dir, "dpi").join("byedpi_args.txt")).unwrap();
        assert!(args.contains("--oob 1 --split 2"));

        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Платный"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт paid");
        let err = set_byedpi_profile(&dir, "paid", "--disorder 1", "")
            .expect_err("paid-каналу ByeDPI-профиль не подходит");
        assert!(err.contains("только к DPI-каналу"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_switches_active_channel_and_delete_cleans_files() {
        let dir = temp_dir("enable-delete");
        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Первый"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт 1");
        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Второй"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт 2");
        let second_yaml = std::fs::read_to_string(yaml_path(&dir, "paid-2")).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(ACTIVE_YAML)).unwrap(),
            second_yaml,
            "активным должен стать последний импортированный канал"
        );

        let out = set_enabled(&dir, "paid", true).expect("включить первый");
        assert_eq!(out.active_channel.as_deref(), Some("paid"));
        let first_yaml = std::fs::read_to_string(yaml_path(&dir, "paid")).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join(ACTIVE_YAML)).unwrap(),
            first_yaml
        );

        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        let enabled: Vec<&str> = list
            .channels
            .iter()
            .filter(|c| c.enabled)
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(enabled, vec!["paid"], "включённым должен остаться ровно один канал");

        // выключение убирает active.yaml, т.к. он наш
        let off = set_enabled(&dir, "paid", false).expect("выключить");
        assert!(!off.enabled);
        assert!(!dir.join(ACTIVE_YAML).is_file());

        // удаление второго канала чистит его файлы
        let del = delete_channel(&dir, "paid-2").expect("удалить");
        assert!(del.deleted);
        assert!(!yaml_path(&dir, "paid-2").exists());
        assert!(!meta_path(&dir, "paid-2").exists());
        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        assert_eq!(list.channels.len(), 1);

        let err = delete_channel(&dir, "paid-2").expect_err("повторное удаление — ошибка");
        assert!(err.contains("не найден"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn channels_list_marks_running_from_snapshot() {
        let dir = temp_dir("running");
        import_profile(
            &dir,
            &ImportRequest {
                name: String::from("Канал"),
                input: Some(VLESS.to_string()),
                ..Default::default()
            },
        )
        .expect("импорт");
        let list = channels_list(
            &dir,
            &RunningSnapshot {
                ids: vec![String::from("paid")],
                active: Some(String::from("paid")),
            },
        )
        .expect("список");
        assert!(list.channels[0].running);
        assert_eq!(list.active_channel.as_deref(), Some("paid"));

        let list = channels_list(&dir, &RunningSnapshot::default()).expect("список");
        assert!(!list.channels[0].running);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn port_and_slot_are_allocated_without_collisions() {
        let dir = temp_dir("ports");
        for i in 0..3 {
            import_profile(
                &dir,
                &ImportRequest {
                    name: format!("Канал {i}"),
                    input: Some(VLESS.to_string()),
                    ..Default::default()
                },
            )
            .expect("импорт");
        }
        let reg = load_registry(&dir).expect("реестр");
        let mut ports: Vec<u64> = reg
            .instances
            .values()
            .filter_map(|v| v.get("port").and_then(|p| p.as_u64()))
            .collect();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), 3, "порты каналов должны быть уникальны");
        let _ = std::fs::remove_dir_all(&dir);
    }
