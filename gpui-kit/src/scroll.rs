//! Списки с прокруткой: один владелец жеста на область.
//!
//! Голый `track_scroll` + `overflow_y_scroll` участвует только в bubble-фазе
//! `ScrollEvent` и не останавливает проброс: вложенный список прокручивает
//! вместе с собой и внешнюю страницу. `gpui_base::ScrollBounce` реализует
//! платформенную семантику («самый внутренний список под курсором забирает
//! жест целиком»): в capture-фазе области заявляют владение, действует
//! только последняя (самая внутренняя) и вызывает `stop_propagation`.
//!
//! Поэтому ВСЕ вертикальные списки хоста — и страница, и вложенные списки —
//! должны идти через [`scroll_list`]. Тогда жест колеса над внутренним
//! списком прокручивает именно его, а страница стоит.
//!
//! Позиция скролла живёт в постоянном `ScrollHandle` вызывающего (между
//! ре-рендерами), а полоса прокрутки вынесена в колонку-гутер справа
//! (`ScrollbarMode::Always`): она не рисуется поверх карточек и видна всегда.

use gpui_kit::base::ScrollBounce;
use gpui_kit::component::scroll::{
    ScrollableElement as _, Scrollbar, ScrollbarAxis, ScrollbarMode,
};
use gpui_kit::{
    div, px, AnyElement, ElementId, InteractiveElement as _, IntoElement, ParentElement as _,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _,
};

/// Вертикальный список на постоянном `ScrollHandle`.
///
/// * `max_h: None` — список занимает всю доступную высоту родителя
///   (страницы, доска, инспектор);
/// * `max_h: Some(h)` — вложенный список: растёт по контенту, но не выше `h`,
///   дальше прокручивается сам и забирает жест колеса у внешней страницы.
///
/// `id` должен быть уникален внутри окна: он фиксирует позицию скролла.
pub fn scroll_list(
    id: impl Into<SharedString>,
    handle: &ScrollHandle,
    max_h: Option<f32>,
    children: Vec<AnyElement>,
) -> AnyElement {
    let id = id.into();
    let area_id: ElementId = SharedString::from(format!("{id}_area")).into();
    let bounce_id: ElementId = SharedString::from(format!("{id}_bounce")).into();
    let scrollbar_id = SharedString::from(format!("{id}_scrollbar"));

    // Высота области должна быть определённой: `max_h` ставится на саму
    // скроллируемую область, а не на внешнюю обёртку. Иначе процентная
    // высота контента резолвится в auto, область растёт по контенту и
    // переполнения (а значит и скролла) не возникает вовсе.
    let mut area = div()
        .id(area_id)
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_2()
        .pl_1()
        .pr_2()
        .track_scroll(handle)
        .overflow_y_scroll()
        .children(children);
    if let Some(max_h) = max_h {
        area = area.max_h(px(max_h));
    }

    let mut wrapper = div().flex().flex_row().flex_1().min_h_0().min_w_0();
    if max_h.is_some() {
        // Вложенный список не тянется на всю высоту родителя: его высота —
        // по контенту, с потолком `max_h` на области.
        wrapper = wrapper.flex_none();
    }

    // Ползунок живёт в собственной колонке-гутере справа, а не overlay'ем
    // поверх списка: карточки оканчиваются до него и никогда не перекрываются.
    wrapper
        .child(ScrollBounce::new(bounce_id, handle, area))
        .child(
            div()
                .relative()
                .flex_shrink_0()
                .w(Scrollbar::width())
                .h_full()
                .child(
                    Scrollbar::new(handle)
                        .id(scrollbar_id)
                        .axis(ScrollbarAxis::Vertical)
                        .mode(ScrollbarMode::Always)
                        .viewport_from_layout(),
                ),
        )
        .into_any_element()
}

/// Горизонтальный ряд кнопок/фильтров с полосой прокрутки по X.
pub fn h_scroll_row(
    id: impl Into<SharedString>,
    children: impl IntoIterator<Item = impl IntoElement>,
) -> AnyElement {
    let mut row = div()
        .id(id.into())
        .flex()
        .flex_row()
        .gap_2()
        .min_w_0()
        .overflow_x_scrollbar();
    for child in children {
        row = row.child(child);
    }
    row.into_any_element()
}
