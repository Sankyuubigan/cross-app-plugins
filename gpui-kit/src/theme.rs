//! Тема кита: `setup_theme(mode, cx)` — одна строка для всего окна.
//!
//! ВАЖНО (урок VibeBridge): `Theme::change(mode)` сбрасывает colors на дефолт
//! registered-темы (apply_config), поэтому кастомная палитра ставится СТРОГО
//! после change — через `Theme::update` (не трогает mode, reconcile синхронизирует
//! semantic-токены, смена font_family пере-резолвит шрифты окна).

use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::{px, App, SharedString};

use crate::palette;

/// Шрифты (план спеца: Segoe UI 14px; mono — Consolas, паритет egui).
const FONT_UI: &str = "Segoe UI";
const FONT_MONO: &str = "Consolas";
const FONT_SIZE: f32 = 14.0;

/// Тема окна одной строкой: change + палитра кита поверх. Тёмная — SSOT-палитра
/// egui visuals; светлая — GitHub-light-аналог (черновик на утверждении).
/// Вызывать при старте окна и при переключении ☀/🌙.
pub fn setup_theme(mode: ThemeMode, cx: &mut App) {
    if mode.is_dark() {
        Theme::change(mode, None, cx);
        apply_dark_palette(cx);
        log::info!("my-gpui-kit: тема — тёмная палитра 4 слоёв (SSOT egui visuals)");
    } else {
        Theme::change(mode, None, cx);
        apply_light_palette(cx);
        log::info!("my-gpui-kit: тема — светлая палитра (GitHub-light, черновик)");
    }
}

/// Тёмная палитра: слои (окно → карточка → поле), акценты, шрифт. Только после
/// `Theme::change(…, Dark)`.
fn apply_dark_palette(cx: &mut App) {
    Theme::update(cx, |t| {
        // Слои фона: окно → карточка (secondary/popover) → поле (input/list).
        t.colors.background = palette::c(palette::WINDOW_BG);
        t.colors.secondary = palette::c(palette::CARD_BG);
        t.colors.secondary_foreground = palette::c(palette::TEXT);
        t.colors.secondary_hover = palette::c(palette::SEC_HOVER);
        t.colors.secondary_active = palette::c(palette::SEC_ACTIVE);
        t.colors.popover = palette::c(palette::CARD_BG);
        t.colors.popover_foreground = palette::c(palette::TEXT);
        t.colors.input = palette::c(palette::FIELD_BG);
        t.colors.list = palette::c(palette::FIELD_BG);
        t.colors.list_even = palette::c(palette::FIELD_BG);
        t.colors.list_hover = palette::c(palette::SEC_BG);
        t.colors.list_head = palette::c(palette::CARD_BG);
        t.colors.list_active = palette::c(palette::SEC_ACTIVE);
        t.colors.list_active_border = palette::c(palette::PRIMARY);

        // Текст и рамки.
        t.colors.foreground = palette::c(palette::TEXT);
        // muted = слой карточек (CARD_BG), не FAINT (спец 02, Q2): FAINT = 0x16181E
        // сливается с окном 0x181A20 на 2/255 — upstream BubbleVariant::Secondary/Muted
        // и все «приглушённые плашки» ложились на фон незаметно (H2 регрессии).
        // FAINT остаётся для тонких зебра-полос, НЕ как токен «вторичной поверхности».
        t.colors.muted = palette::c(palette::CARD_BG);
        t.colors.muted_foreground = palette::c(palette::MUTED);
        t.colors.border = palette::c(palette::BORDER);
        t.colors.window_border = palette::c(palette::BORDER);

        // Дефолтные и вторичные кнопки (кнопка без варианта — как egui secondary).
        t.colors.button = palette::c(palette::SEC_BG);
        t.colors.button_foreground = palette::c(palette::TEXT);
        t.colors.button_hover = palette::c(palette::SEC_HOVER);
        t.colors.button_active = palette::c(palette::SEC_ACTIVE);
        t.colors.button_secondary = palette::c(palette::SEC_BG);
        t.colors.button_secondary_foreground = palette::c(palette::TEXT);
        t.colors.button_secondary_hover = palette::c(palette::SEC_HOVER);
        t.colors.button_secondary_active = palette::c(palette::SEC_ACTIVE);

        // Акценты: primary синий (главные действия, активная вкладка),
        // success зелёный (сохранение/применение).
        t.colors.primary = palette::c(palette::PRIMARY);
        t.colors.primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.primary_hover = palette::c(palette::PRIMARY_HOVER);
        t.colors.primary_active = palette::c(palette::PRIMARY);
        t.colors.button_primary = palette::c(palette::PRIMARY);
        t.colors.button_primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.button_primary_hover = palette::c(palette::PRIMARY_HOVER);
        t.colors.button_primary_active = palette::c(palette::PRIMARY);
        t.colors.success = palette::c(palette::SUCCESS);
        t.colors.success_foreground = palette::c(palette::ON_ACCENT);
        t.colors.success_hover = palette::c(palette::SUCCESS_HOVER);
        t.colors.success_active = palette::c(palette::SUCCESS);
        t.colors.button_success = palette::c(palette::SUCCESS);
        t.colors.button_success_foreground = palette::c(palette::ON_ACCENT);
        t.colors.button_success_hover = palette::c(palette::SUCCESS_HOVER);
        t.colors.button_success_active = palette::c(palette::SUCCESS);
        t.colors.accent = palette::c(palette::PRIMARY);
        t.colors.accent_foreground = palette::c(palette::ON_ACCENT);
        t.colors.selection = palette::c(palette::PRIMARY);
        t.colors.ring = palette::c(palette::PRIMARY);
        t.colors.link = palette::c(palette::PRIMARY);
        t.colors.link_hover = palette::c(palette::PRIMARY_HOVER);
        t.colors.link_active = palette::c(palette::PRIMARY);

        // Шапка/вкладки/скроллбар.
        t.colors.title_bar = palette::c(palette::WINDOW_BG);
        t.colors.title_bar_border = palette::c(palette::BORDER);
        t.colors.tab_bar = palette::c(palette::WINDOW_BG);
        t.colors.tab = palette::c(palette::WINDOW_BG);
        t.colors.tab_active = palette::c(palette::CARD_BG);
        t.colors.tab_foreground = palette::c(palette::TEXT);
        t.colors.tab_active_foreground = palette::c(palette::TEXT);
        t.colors.scrollbar = palette::c(palette::FIELD_BG);
        t.colors.scrollbar_thumb = palette::c(palette::SCROLL_THUMB);
        t.colors.scrollbar_thumb_hover = palette::c(palette::SCROLL_THUMB_HOVER);

        // Полнота SSOT (ответ спеца 01, Q1): sidebar*/danger*/warning*/info*
        // ОБЯЗАНЫ задаваться здесь. Без этого Theme::change оставляет
        // upstream-дефолты (#0a0a0a сайдбар, cyan-400 info…) — «франкенштейн».
        // sidebar = FIELD_BG (утопленная панель, как списки/поля), не #0a0a0a.
        t.colors.sidebar = palette::c(palette::FIELD_BG);
        t.colors.sidebar_foreground = palette::c(palette::TEXT);
        t.colors.sidebar_border = palette::c(palette::BORDER);
        t.colors.sidebar_accent = palette::c(palette::SEC_HOVER);
        t.colors.sidebar_accent_foreground = palette::c(palette::TEXT);
        t.colors.sidebar_primary = palette::c(palette::PRIMARY);
        t.colors.sidebar_primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.danger = palette::c(palette::DANGER);
        t.colors.danger_hover = palette::c(palette::DANGER_HOVER);
        t.colors.danger_active = palette::c(palette::DANGER_ACTIVE);
        t.colors.danger_foreground = palette::c(palette::DANGER_FG);
        t.colors.button_danger = palette::c(palette::DANGER);
        t.colors.button_danger_hover = palette::c(palette::DANGER_HOVER);
        t.colors.button_danger_active = palette::c(palette::DANGER_ACTIVE);
        t.colors.button_danger_foreground = palette::c(palette::DANGER_FG);
        t.colors.warning = palette::c(palette::WARNING);
        t.colors.warning_hover = palette::c(palette::WARNING_HOVER);
        t.colors.warning_active = palette::c(palette::WARNING_ACTIVE);
        t.colors.warning_foreground = palette::c(palette::WARNING_FG);
        t.colors.button_warning = palette::c(palette::WARNING);
        t.colors.button_warning_hover = palette::c(palette::WARNING_HOVER);
        t.colors.button_warning_active = palette::c(palette::WARNING_ACTIVE);
        t.colors.button_warning_foreground = palette::c(palette::WARNING_FG);
        t.colors.info = palette::c(palette::INFO);
        t.colors.info_hover = palette::c(palette::INFO_HOVER);
        t.colors.info_active = palette::c(palette::INFO_ACTIVE);
        t.colors.info_foreground = palette::c(palette::INFO_FG);

        apply_fonts(t);
    });
}

/// Светлая палитра (ЧЕРНОВИК — hex на утверждении владельца): та же структура
/// слоёв, GitHub-light-аналог. Только после `Theme::change(…, Light)`.
fn apply_light_palette(cx: &mut App) {
    Theme::update(cx, |t| {
        t.colors.background = palette::c(palette::L_WINDOW_BG);
        t.colors.secondary = palette::c(palette::L_CARD_BG);
        t.colors.secondary_foreground = palette::c(palette::L_TEXT);
        t.colors.secondary_hover = palette::c(palette::L_SEC_HOVER);
        t.colors.secondary_active = palette::c(palette::L_SEC_ACTIVE);
        t.colors.popover = palette::c(palette::L_CARD_BG);
        t.colors.popover_foreground = palette::c(palette::L_TEXT);
        t.colors.input = palette::c(palette::L_FIELD_BG);
        t.colors.list = palette::c(palette::L_FIELD_BG);
        t.colors.list_even = palette::c(palette::L_FIELD_BG);
        t.colors.list_hover = palette::c(palette::L_SEC_BG);
        t.colors.list_head = palette::c(palette::L_CARD_BG);
        t.colors.list_active = palette::c(palette::L_SEC_ACTIVE);
        t.colors.list_active_border = palette::c(palette::L_PRIMARY);

        t.colors.foreground = palette::c(palette::L_TEXT);
        // muted = card-light (слой карточек), не L_FAINT (та же логика, что тёмная).
        t.colors.muted = palette::c(palette::L_CARD_BG);
        t.colors.muted_foreground = palette::c(palette::L_MUTED);
        t.colors.border = palette::c(palette::L_BORDER);
        t.colors.window_border = palette::c(palette::L_BORDER);

        t.colors.button = palette::c(palette::L_SEC_BG);
        t.colors.button_foreground = palette::c(palette::L_TEXT);
        t.colors.button_hover = palette::c(palette::L_SEC_HOVER);
        t.colors.button_active = palette::c(palette::L_SEC_ACTIVE);
        t.colors.button_secondary = palette::c(palette::L_SEC_BG);
        t.colors.button_secondary_foreground = palette::c(palette::L_TEXT);
        t.colors.button_secondary_hover = palette::c(palette::L_SEC_HOVER);
        t.colors.button_secondary_active = palette::c(palette::L_SEC_ACTIVE);

        t.colors.primary = palette::c(palette::L_PRIMARY);
        t.colors.primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.primary_hover = palette::c(palette::L_PRIMARY_HOVER);
        t.colors.primary_active = palette::c(palette::L_PRIMARY);
        t.colors.button_primary = palette::c(palette::L_PRIMARY);
        t.colors.button_primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.button_primary_hover = palette::c(palette::L_PRIMARY_HOVER);
        t.colors.button_primary_active = palette::c(palette::L_PRIMARY);
        t.colors.success = palette::c(palette::L_SUCCESS);
        t.colors.success_foreground = palette::c(palette::ON_ACCENT);
        t.colors.success_hover = palette::c(palette::L_SUCCESS_HOVER);
        t.colors.success_active = palette::c(palette::L_SUCCESS);
        t.colors.button_success = palette::c(palette::L_SUCCESS);
        t.colors.button_success_foreground = palette::c(palette::ON_ACCENT);
        t.colors.button_success_hover = palette::c(palette::L_SUCCESS_HOVER);
        t.colors.button_success_active = palette::c(palette::L_SUCCESS);
        t.colors.accent = palette::c(palette::L_PRIMARY);
        t.colors.accent_foreground = palette::c(palette::ON_ACCENT);
        t.colors.selection = palette::c(palette::L_PRIMARY);
        t.colors.ring = palette::c(palette::L_PRIMARY);
        t.colors.link = palette::c(palette::L_PRIMARY);
        t.colors.link_hover = palette::c(palette::L_PRIMARY_HOVER);
        t.colors.link_active = palette::c(palette::L_PRIMARY);

        t.colors.title_bar = palette::c(palette::L_WINDOW_BG);
        t.colors.title_bar_border = palette::c(palette::L_BORDER);
        t.colors.tab_bar = palette::c(palette::L_WINDOW_BG);
        t.colors.tab = palette::c(palette::L_WINDOW_BG);
        t.colors.tab_active = palette::c(palette::L_CARD_BG);
        t.colors.tab_foreground = palette::c(palette::L_TEXT);
        t.colors.tab_active_foreground = palette::c(palette::L_TEXT);
        t.colors.scrollbar = palette::c(palette::L_FIELD_BG);
        t.colors.scrollbar_thumb = palette::c(palette::L_SCROLL_THUMB);
        t.colors.scrollbar_thumb_hover = palette::c(palette::L_SCROLL_THUMB_HOVER);

        // Полнота SSOT (ответ спеца 01, Q1): те же семейства, светлые hex.
        t.colors.sidebar = palette::c(palette::L_FIELD_BG);
        t.colors.sidebar_foreground = palette::c(palette::L_TEXT);
        t.colors.sidebar_border = palette::c(palette::L_BORDER);
        t.colors.sidebar_accent = palette::c(palette::L_SEC_HOVER);
        t.colors.sidebar_accent_foreground = palette::c(palette::L_TEXT);
        t.colors.sidebar_primary = palette::c(palette::L_PRIMARY);
        t.colors.sidebar_primary_foreground = palette::c(palette::ON_ACCENT);
        t.colors.danger = palette::c(palette::L_DANGER);
        t.colors.danger_hover = palette::c(palette::L_DANGER_HOVER);
        t.colors.danger_active = palette::c(palette::L_DANGER_ACTIVE);
        t.colors.danger_foreground = palette::c(palette::L_DANGER_FG);
        t.colors.button_danger = palette::c(palette::L_DANGER);
        t.colors.button_danger_hover = palette::c(palette::L_DANGER_HOVER);
        t.colors.button_danger_active = palette::c(palette::L_DANGER_ACTIVE);
        t.colors.button_danger_foreground = palette::c(palette::L_DANGER_FG);
        t.colors.warning = palette::c(palette::L_WARNING);
        t.colors.warning_hover = palette::c(palette::L_WARNING_HOVER);
        t.colors.warning_active = palette::c(palette::L_WARNING_ACTIVE);
        t.colors.warning_foreground = palette::c(palette::L_WARNING_FG);
        t.colors.button_warning = palette::c(palette::L_WARNING);
        t.colors.button_warning_hover = palette::c(palette::L_WARNING_HOVER);
        t.colors.button_warning_active = palette::c(palette::L_WARNING_ACTIVE);
        t.colors.button_warning_foreground = palette::c(palette::L_WARNING_FG);
        t.colors.info = palette::c(palette::L_INFO);
        t.colors.info_hover = palette::c(palette::L_INFO_HOVER);
        t.colors.info_active = palette::c(palette::L_INFO_ACTIVE);
        t.colors.info_foreground = palette::c(palette::L_INFO_FG);

        apply_fonts(t);
    });
}

/// Шрифты: edit детектит смену font_family и сам пере-резолвит дефолтные
/// шрифты окна (resolve_default_font).
fn apply_fonts(t: &mut gpui_kit::component::theme::Theme) {
    t.font_family = SharedString::from(FONT_UI);
    t.font_size = px(FONT_SIZE);
    t.mono_font_family = SharedString::from(FONT_MONO);
    t.mono_font_size = px(FONT_SIZE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::component::theme::ActiveTheme as _;
    use gpui_kit::Hsla;

    /// ΔL двух Hsla: разница КАНАЛА Л СВЕТЛОТЫ (CIE L*, 0.0–1.0).
    /// Никаких коэффициентов «* 2.0» и никаких слагаемых h/s (спец 02, п.2.5):
    /// h — это угол тона, не яркость; прежняя формула пропускала 0x16181E
    /// против 0x181A20 («невидимый слой»), потому что s доумножалась вдвое.
    fn delta(a: Hsla, b: Hsla) -> f32 {
        (a.l - b.l).abs()
    }

    /// Полнота SSOT (ответ спеца 01, Q1/Q4): семейства sidebar*/danger*/
    /// warning*/info* обязаны задаваться нашей палитрой, а не оставаться
    /// upstream-дефолтами (dark sidebar #0a0a0a и т.п.), плюс ключевые слои
    /// обязаны различаться на глаз (регрессия aefdd6d: muted FAINT отличался
    /// от фона окна на 2/255).
    ///
    /// Как устроены Theme/ThemeMode/ThemeColor — codemap по форку (gpui-kit
    /// как каталог, не workspace-член): types в vendor gpui-component.
    /// Theme::change(mode, theme_id, cx) ставит upstream-дефолты; палитра —
    /// Theme::update после неё (setup_theme). В тесте — setup_theme на App.
    #[gpui_kit::test]
    fn dark_theme_is_complete_and_layered(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            setup_theme(ThemeMode::Dark, cx);
            let t = cx.theme();
            assert_eq!(t.colors.sidebar, palette::c(palette::FIELD_BG));
            assert_eq!(t.colors.danger, palette::c(palette::DANGER));
            assert_eq!(t.colors.warning, palette::c(palette::WARNING));
            assert_eq!(t.colors.info, palette::c(palette::INFO));
            assert_eq!(t.colors.button_danger, palette::c(palette::DANGER));
            assert_eq!(t.colors.button_warning, palette::c(palette::WARNING));
            assert!(delta(t.colors.muted, t.colors.background) > 0.02, "muted сливается с фоном");
            assert!(delta(t.colors.secondary, t.colors.background) > 0.02, "secondary сливается с фоном");
            assert!(delta(t.colors.sidebar, t.colors.background) > 0.02, "sidebar сливается с фоном");
            assert!(delta(t.colors.foreground, t.colors.muted_foreground) > 0.10, "текст не отличим от приглушённого");
        });
    }

    #[gpui_kit::test]
    fn light_theme_is_complete_and_layered(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            setup_theme(ThemeMode::Light, cx);
            let t = cx.theme();
            assert_eq!(t.colors.sidebar, palette::c(palette::L_FIELD_BG));
            assert_eq!(t.colors.danger, palette::c(palette::L_DANGER));
            assert_eq!(t.colors.warning, palette::c(palette::L_WARNING));
            assert_eq!(t.colors.info, palette::c(palette::L_INFO));
            assert_eq!(t.colors.button_danger, palette::c(palette::L_DANGER));
            assert_eq!(t.colors.button_warning, palette::c(palette::L_WARNING));
            assert!(delta(t.colors.muted, t.colors.background) > 0.02, "muted сливается с фоном");
            assert!(delta(t.colors.secondary, t.colors.background) > 0.02, "secondary сливается с фоном");
            assert!(delta(t.colors.sidebar, t.colors.background) > 0.02, "sidebar сливается с фоном");
            assert!(delta(t.colors.foreground, t.colors.muted_foreground) > 0.10, "текст не отличим от приглушённого");
        });
    }
}
