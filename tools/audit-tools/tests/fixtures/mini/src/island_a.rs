//! Мёртвый цикл-остров: A -> B -> A, снаружи не вызывается ни один.

pub fn start() {
    crate::island_b::pump();
}

pub fn only_here() {}