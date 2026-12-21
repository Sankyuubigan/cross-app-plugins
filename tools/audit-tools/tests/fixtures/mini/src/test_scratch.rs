//! Tier 3 «Т»: файл не матчится тест-глобами, но подключён только из #[cfg(test)].

pub fn make_scratch_dir() -> String {
    "scratch".into()
}