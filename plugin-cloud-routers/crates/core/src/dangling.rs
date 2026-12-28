//! Повисшие ссылки участников связок: модель исчезла у провайдера, провайдер
//! или ключ удалены, а связка на них ссылается.
//!
//! Повисшая ссылка — **состояние, а не ошибка конфигурации** (владелец,
//! 13.12.2026). Список моделей провайдера меняется без ведома связки, и
//! сохранение конфига не имеет права падать из-за участника, которого больше
//! нет: иначе «Обновить модели» отклоняет собственный результат, на диске
//! остаётся старый список, и каждое следующее обновление падает так же.
//!
//! Поэтому «что повисло» отделено от «что составлено неправильно»:
//!
//! | Вопрос | Кто отвечает | Последствие |
//! |---|---|---|
//! | Связка составлена правильно? (имя, участники, `key_ids`) | [`ComboConfig::validate`] | блокирует сохранение |
//! | На кого из связок больше нет? | [`ComboConfig::dangling`] | пометка, журнал, пропуск |
//!
//! «Пропала» нигде не хранится: отчёт каждый раз вычисляется сравнением
//! участника с текущим списком моделей провайдера. Модель вернулась — участник
//! оживает сам, без правки конфига.

use std::collections::HashSet;

use crate::config::{ComboConfig, ComboMember, GatewayConfig, ProviderConfig};

/// Что именно повисло в ссылке участника связки.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DanglingKind {
    /// Провайдера нет в конфиге.
    ProviderMissing,
    /// Модели нет в списке обнаруженных у провайдера.
    ModelMissing,
    /// Ключа из `key_ids` нет у провайдера.
    KeyMissing(String),
}

/// Участник связки с повисшей ссылкой.
///
/// Поля — полный адрес проблемы (связка, провайдер, модель, вид), поэтому два
/// отчёта можно вычитать: [`appeared`] показывает, что повисло именно сейчас.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DanglingMember {
    /// Имя связки.
    pub combo: String,
    /// id провайдера участника.
    pub provider_id: String,
    /// id модели участника.
    pub model_id: String,
    /// Что повисло.
    pub kind: DanglingKind,
}

impl DanglingMember {
    /// Текст проблемы для человека — тот же, что раньше отдавала валидация
    /// конфига: дверь пользователя приводит его в ответе `400`.
    pub fn message(&self) -> String {
        match &self.kind {
            DanglingKind::ProviderMissing => format!(
                "комбо «{}»: участник ссылается на провайдера «{}», которого нет в конфиге",
                self.combo, self.provider_id
            ),
            DanglingKind::ModelMissing => format!(
                "комбо «{}»: модель «{}» не обнаружена у провайдера «{}» — список моделей провайдера единственный источник правды",
                self.combo, self.model_id, self.provider_id
            ),
            DanglingKind::KeyMissing(id) => format!(
                "комбо «{}»: у участника «{}/{}» ключ «{}» не существует у провайдера «{}»",
                self.combo, self.provider_id, self.model_id, id, self.provider_id
            ),
        }
    }

    /// Короткое описание для журнала и тостов: какая связка и чего в ней
    /// больше нет. Полный текст двери — [`Self::message`].
    pub fn brief(&self) -> String {
        match &self.kind {
            DanglingKind::ProviderMissing => format!(
                "комбо «{}» → провайдера «{}» нет в конфиге (участник «{}»)",
                self.combo, self.provider_id, self.model_id
            ),
            DanglingKind::ModelMissing => format!(
                "комбо «{}» → модель «{}» не обнаружена у провайдера «{}»",
                self.combo, self.model_id, self.provider_id
            ),
            DanglingKind::KeyMissing(id) => format!(
                "комбо «{}» → у участника «{}/{}» нет ключа «{}»",
                self.combo, self.provider_id, self.model_id, id
            ),
        }
    }
}

/// Сколько повисших ссылок перечислять в одном предупреждении.
const SUMMARY_LIMIT: usize = 10;

/// Одно предупреждение о повисших ссылках: сколько их и какие.
///
/// Перечень урезан до [`SUMMARY_LIMIT`] — длинный список в журнале не
/// читают; число в начале и хвост «ещё N» говорят, что урезали.
pub fn summary(gone: &[DanglingMember]) -> String {
    let listed: Vec<String> = gone
        .iter()
        .take(SUMMARY_LIMIT)
        .map(DanglingMember::brief)
        .collect();
    let mut text = format!(
        "комбо-связки: повисших ссылок — {} (такие участники и ключи не используются, пока цель не вернётся): {}",
        gone.len(),
        listed.join("; ")
    );
    if gone.len() > SUMMARY_LIMIT {
        text.push_str(&format!("; ещё {}", gone.len() - SUMMARY_LIMIT));
    }
    text
}

/// Записи `current`, которых не было в `previous`, — в порядке `current`.
///
/// Один и тот же вопрос в двух дверях: что повисло именно сейчас (журнал
/// изменения конфига) и какие повисшие ссылки новые (дверь пользователя:
/// уже повисшие в сохранённой связке разрешены, свежие — нет).
pub fn appeared(previous: &[DanglingMember], current: &[DanglingMember]) -> Vec<DanglingMember> {
    let known: HashSet<&DanglingMember> = previous.iter().collect();
    current
        .iter()
        .filter(|d| !known.contains(d))
        .cloned()
        .collect()
}

impl ComboMember {
    /// Модель участника всё ещё обнаружена у его провайдера: провайдер есть в
    /// конфиге и модель числится в его `models`.
    ///
    /// Единственный предикат «участник ещё существует». Его же использует
    /// маршрутизация связки, поэтому пометка и пропуск не могут разъехаться.
    pub fn model_discovered(&self, providers: &[ProviderConfig]) -> bool {
        providers
            .iter()
            .find(|p| p.id == self.provider_id)
            .is_some_and(|p| p.models.iter().any(|m| m.id == self.model_id))
    }
}

impl ComboConfig {
    /// Участники связки с повисшей ссылкой — в порядке участников.
    ///
    /// Отчёт, а не валидация: он не запрещает сохранение (см. [`Self::validate`]).
    /// Питает дверь пользователя, журнал и пометки дашборда.
    pub fn dangling(&self, providers: &[ProviderConfig]) -> Vec<DanglingMember> {
        let mut gone = Vec::new();
        for member in &self.members {
            let entry = |kind: DanglingKind| DanglingMember {
                combo: self.name.clone(),
                provider_id: member.provider_id.clone(),
                model_id: member.model_id.clone(),
                kind,
            };
            let Some(p) = providers.iter().find(|p| p.id == member.provider_id) else {
                gone.push(entry(DanglingKind::ProviderMissing));
                continue;
            };
            if !member.model_discovered(providers) {
                gone.push(entry(DanglingKind::ModelMissing));
            }
            if let Some(ids) = &member.key_ids {
                gone.extend(
                    ids.iter()
                        .filter(|id| !p.keys.iter().any(|k| k.id == **id))
                        .map(|id| entry(DanglingKind::KeyMissing(id.clone()))),
                );
            }
        }
        gone
    }
}

impl GatewayConfig {
    /// Все участники связок конфига с повисшей ссылкой — по всем связкам.
    pub fn dangling_members(&self) -> Vec<DanglingMember> {
        self.combos
            .iter()
            .flat_map(|c| c.dangling(&self.providers))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AccountKey, DiscoveredModel};

    fn provider(id: &str, models: &[&str], keys: &[&str]) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: id.into(),
            base_url: format!("https://{id}.example.com/v1"),
            is_enabled: true,
            relay_id: None,
            keys: keys
                .iter()
                .map(|k| AccountKey {
                    uid: format!("uid-{k}"),
                    id: k.to_string(),
                    key: format!("sk-{k}"),
                    is_active: true,
                    name: None,
                })
                .collect(),
            models: models
                .iter()
                .map(|m| DiscoveredModel {
                    id: m.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn member(provider_id: &str, model_id: &str, key_ids: Option<Vec<&str>>) -> ComboMember {
        ComboMember {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            key_ids: key_ids.map(|ids| ids.iter().map(|k| k.to_string()).collect()),
        }
    }

    fn combo(name: &str, members: Vec<ComboMember>) -> ComboConfig {
        ComboConfig {
            name: name.into(),
            members,
            retry: None,
        }
    }

    #[test]
    fn alive_members_are_not_reported() {
        let providers = vec![provider("groq", &["m1"], &["k1", "k2"])];
        let c = combo(
            "fast",
            vec![
                member("groq", "m1", None),
                member("groq", "m1", Some(vec!["k2"])),
            ],
        );
        assert!(
            c.dangling(&providers).is_empty(),
            "живые участники не попадают в отчёт"
        );
    }

    #[test]
    fn vanished_provider_model_and_key_are_reported_with_their_kind() {
        let providers = vec![provider("groq", &["m1"], &["k1"])];
        let c = combo(
            "fast",
            vec![
                member("ghost", "m1", None),
                member("groq", "gone", Some(vec!["k1", "lost"])),
            ],
        );
        let entry = |provider_id: &str, model_id: &str, kind: DanglingKind| DanglingMember {
            combo: "fast".into(),
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            kind,
        };
        assert_eq!(
            c.dangling(&providers),
            vec![
                entry("ghost", "m1", DanglingKind::ProviderMissing),
                entry("groq", "gone", DanglingKind::ModelMissing),
                entry("groq", "gone", DanglingKind::KeyMissing("lost".into())),
            ]
        );
    }

    #[test]
    fn message_names_the_combo_and_the_missing_thing() {
        // Тексты — контракт двери пользователя: их же она приводит в ответе 400.
        let texts = |kind: DanglingKind| {
            DanglingMember {
                combo: "fast".into(),
                provider_id: "groq".into(),
                model_id: "m1".into(),
                kind,
            }
            .message()
        };
        assert_eq!(
            texts(DanglingKind::ProviderMissing),
            "комбо «fast»: участник ссылается на провайдера «groq», которого нет в конфиге"
        );
        assert_eq!(
            texts(DanglingKind::ModelMissing),
            "комбо «fast»: модель «m1» не обнаружена у провайдера «groq» — список моделей провайдера единственный источник правды"
        );
        assert_eq!(
            texts(DanglingKind::KeyMissing("k9".into())),
            "комбо «fast»: у участника «groq/m1» ключ «k9» не существует у провайдера «groq»"
        );
    }

    #[test]
    fn brief_names_the_combo_and_the_lost_target() {
        let brief = |kind: DanglingKind| {
            DanglingMember {
                combo: "chain".into(),
                provider_id: "mock".into(),
                model_id: "m1".into(),
                kind,
            }
            .brief()
        };
        assert_eq!(
            brief(DanglingKind::ProviderMissing),
            "комбо «chain» → провайдера «mock» нет в конфиге (участник «m1»)"
        );
        assert_eq!(
            brief(DanglingKind::ModelMissing),
            "комбо «chain» → модель «m1» не обнаружена у провайдера «mock»"
        );
        assert_eq!(
            brief(DanglingKind::KeyMissing("k9".into())),
            "комбо «chain» → у участника «mock/m1» нет ключа «k9»"
        );
    }

    #[test]
    fn summary_counts_everything_but_lists_a_bounded_number() {
        let gone: Vec<DanglingMember> = (1..=12)
            .map(|n| DanglingMember {
                combo: "chain".into(),
                provider_id: "mock".into(),
                model_id: format!("m{n}"),
                kind: DanglingKind::ModelMissing,
            })
            .collect();

        let text = summary(&gone);
        assert!(
            text.starts_with("комбо-связки: повисших ссылок — 12"),
            "{text}"
        );
        assert!(text.contains("«m10»"), "{text}");
        for hidden in ["«m11»", "«m12»"] {
            assert!(!text.contains(hidden), "перечень урезан: {text}");
        }
        assert!(text.ends_with("ещё 2"), "{text}");

        // Укладывается в лимит — хвоста «ещё» нет.
        let text = summary(&gone[..SUMMARY_LIMIT]);
        assert!(text.contains("«m10»") && !text.contains("ещё"), "{text}");
    }

    #[test]
    fn config_report_spans_all_combos() {
        let mut cfg = GatewayConfig::default();
        cfg.providers.push(provider("groq", &["m1"], &["k1"]));
        cfg.combos
            .push(combo("fast", vec![member("groq", "m1", None)]));
        cfg.combos
            .push(combo("slow", vec![member("groq", "gone", None)]));

        let gone = cfg.dangling_members();
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert_eq!(gone[0].combo, "slow");
        assert_eq!(gone[0].kind, DanglingKind::ModelMissing);
    }

    #[test]
    fn appeared_keeps_only_new_entries() {
        let entry = |combo_name: &str, model_id: &str| DanglingMember {
            combo: combo_name.into(),
            provider_id: "groq".into(),
            model_id: model_id.into(),
            kind: DanglingKind::ModelMissing,
        };
        let before = vec![entry("fast", "m1")];
        let after = vec![
            entry("fast", "m1"),
            entry("fast", "m2"),
            entry("slow", "m1"),
        ];

        let fresh = appeared(&before, &after);
        assert_eq!(
            fresh,
            vec![entry("fast", "m2"), entry("slow", "m1")],
            "уже известная запись не считается новой"
        );
        assert!(
            appeared(&after, &before).is_empty(),
            "разность направленная"
        );
    }
}
