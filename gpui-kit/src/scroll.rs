//! Переиспользуемые bounded-списки: один владелец скролла на область.
//!
//! Голый `overflow_y_scroll` в flex-контейнере не даёт ни полосы, ни колеса —
//! только `overflow_*_scrollbar()` ставит `track_scroll` и видимую полосу.
//! Плюс `max_h`/`min_h_0`: без пары flexible child не сжимается и скролла нет.
//! Все списки хостов идут через эти функции — SSOT ограничений.

use gpui_kit::{
    component::scroll::ScrollableElement as _, AnyElement, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, div, px,
};

/// Вертикальный список с верхней границей высоты и полосой прокрутки.
///
/// `id` должен быть уникален внутри окна; он фиксирует позицию скролла.
/// Возвращает `AnyElement`: вызовы с разными наборами children имеют один тип.
pub fn v_scroll_list(
    id: impl Into<SharedString>,
    max_h: f32,
    children: impl IntoIterator<Item = impl IntoElement>,
) -> AnyElement {
    let mut list = div()
        .id(id.into())
        .flex()
        .flex_col()
        .gap_1()
        .max_h(px(max_h))
        .min_h_0()
        .overflow_y_scrollbar();
    for child in children {
        list = list.child(child);
    }
    list.into_any_element()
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
