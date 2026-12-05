use super::*;

fn tokens(text: &str) -> usize {
    count_text(text).unwrap().tokens
}

fn tokens_site(text: &str) -> usize {
    count_text_normalized(text).unwrap().tokens
}

// Эталоны сняты Python-трансформером на google/gemma-4-E2B-it
// (add_special_tokens=false) — Rust-токенизатор обязан дать те же числа.
#[test]
fn golden_ascii_samples() {
    assert_eq!(tokens("hello world"), 2);
    assert_eq!(tokens("fn main() { println!(\"hello\"); }"), 9);
    assert_eq!(tokens("127849"), 6);
    assert_eq!(
        tokens("<<<FILE: src/main.rs>>>\nfn main() {}\n<<<END_FILE: src/main.rs>>>"),
        26
    );
}

#[test]
fn golden_utf8_samples() {
    assert_eq!(tokens("Привет, мир!"), 4);
    assert_eq!(tokens("Содержимое выбранных файлов:"), 7);
}

#[test]
fn empty_text_is_zero() {
    let c = count_text("").unwrap();
    assert_eq!(c.tokens, 0);
    assert_eq!(c.chars, 0);
    assert_eq!(c.raw_tokens, None);
}

#[test]
fn chars_are_unicode_not_bytes() {
    let c = count_text("Привет").unwrap();
    assert_eq!(c.chars, 6);
}

#[test]
fn file_count_and_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pack.md");
    std::fs::write(&path, "hello world").unwrap();
    let c = count_file(&path).unwrap();
    assert_eq!(
        c,
        TokenCount {
            tokens: 2,
            chars: 11,
            raw_tokens: None
        }
    );

    let err = count_file(&dir.path().join("nope.md")).unwrap_err();
    assert!(err.contains("nope.md"), "{err}");
}

#[test]
fn repeated_calls_are_stable() {
    let a = count_text("stable text").unwrap();
    let b = count_text("stable text").unwrap();
    assert_eq!(a, b);
    assert_eq!(a.tokens, 2);
}

// Эталоны Python Gemma 4: "a\r\nb" = 4, "a\nb" = 3; "x\r\ny\r\nz" = 7, LF = 5.
#[test]
fn normalization_matches_site_numbers() {
    assert_eq!(tokens_site("a\r\nb"), 3);
    assert_eq!(tokens_site("x\r\ny\r\nz"), 5);
    assert_eq!(tokens_site("a\r\n\r\nb"), 3);
    // без CRLF нормализация ничего не меняет и raw_tokens не заполняется
    let c = count_text_normalized("hello world").unwrap();
    assert_eq!(
        c,
        TokenCount {
            tokens: 2,
            chars: 11,
            raw_tokens: None
        }
    );
}

#[test]
fn raw_tokens_reports_crlf_overhead() {
    let c = count_text_normalized("a\r\nb").unwrap();
    assert_eq!(c.tokens, 3);
    assert_eq!(c.raw_tokens, Some(4));
}

#[test]
fn file_with_crlf_counts_like_site() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("win.md");
    std::fs::write(&path, b"a\r\nb").unwrap();
    let c = count_file(&path).unwrap();
    assert_eq!(c.tokens, 3);
    assert_eq!(c.raw_tokens, Some(4));
}

#[test]
fn lone_cr_is_normalized_too() {
    // Старый Mac-стиль: одиночный \r = перевод строки.
    assert_eq!(tokens_site("a\rb"), 3);
    assert!(normalize_newlines("a\rb").as_ref() == "a\nb");
}

#[test]
fn normalize_borrows_when_no_cr() {
    assert!(matches!(normalize_newlines("plain"), Cow::Borrowed(_)));
    assert!(matches!(normalize_newlines("a\rb"), Cow::Owned(_)));
}

// ── Counter: реестр и имена ────────────────────────────────────────────────

#[test]
fn gemma_is_default_and_first() {
    assert_eq!(Counter::default(), Counter::Gemma);
    assert_eq!(Counter::all()[0], Counter::Gemma);
    assert_eq!(Counter::Gemma.name(), TOKENIZER_NAME);
    assert!(Counter::Gemma.label().contains("Gemma"));
    assert_eq!(Counter::Gemma.to_string(), TOKENIZER_NAME);
}

#[test]
fn counter_methods_match_free_functions() {
    let text = "hello world";
    assert_eq!(
        Counter::Gemma.count_text(text).unwrap(),
        count_text(text).unwrap()
    );
    assert_eq!(
        Counter::Gemma.count_text_normalized(text).unwrap(),
        count_text_normalized(text).unwrap()
    );
}

#[test]
fn counter_normalizes_like_site() {
    let c = Counter::Gemma.count_text_normalized("a\r\nb").unwrap();
    assert_eq!(c.tokens, 3);
    assert_eq!(c.raw_tokens, Some(4));
}

// ── o200k (фича) ───────────────────────────────────────────────────────────

/// Эталоны сняты Python `tiktoken.get_encoding("o200k_base")` (0.10.0),
/// `encode(text, disallowed_special=())` — тот же режим, что encode_ordinary.
#[cfg(feature = "o200k")]
#[test]
fn o200k_golden_samples() {
    let count = |s: &str| Counter::O200k.count_text(s).unwrap().tokens;
    assert_eq!(count("hello world"), 2);
    assert_eq!(count("fn main() { println!(\"hello\"); }"), 9);
    assert_eq!(count("127849"), 2);
    assert_eq!(
        count("<<<FILE: src/main.rs>>>\nfn main() {}\n<<<END_FILE: src/main.rs>>>"),
        20
    );
    assert_eq!(count("Привет, мир!"), 5);
    assert_eq!(count("Содержимое выбранных файлов:"), 7);
    assert_eq!(count("a\nb"), 3);
    assert_eq!(count(""), 0);
}

#[cfg(feature = "o200k")]
#[test]
fn o200k_registered_after_gemma() {
    assert_eq!(Counter::all(), &[Counter::Gemma, Counter::O200k]);
    assert_eq!(Counter::O200k.name(), O200K_NAME);
    assert!(Counter::O200k.label().contains("o200k"));
    assert_eq!(Counter::O200k.to_string(), O200K_NAME);
    // Counter — Hash: годится ключом кэша хоста.
    let mut set = std::collections::HashSet::new();
    set.insert(Counter::Gemma);
    set.insert(Counter::O200k);
    set.insert(Counter::Gemma);
    assert_eq!(set.len(), 2);
}

#[cfg(feature = "o200k")]
#[test]
fn counters_differ_on_code_and_russian() {
    // Смысл фичи: на смеси кода и русского Gemma и o200k расходятся
    // (эталоны Python: o200k = 21, Gemma = 22).
    let text = "fn main() { println!(\"hello\"); }\nСодержимое выбранных файлов: Привет, мир!";
    let gemma = Counter::Gemma.count_text(text).unwrap().tokens;
    let o200k = Counter::O200k.count_text(text).unwrap().tokens;
    assert_eq!((gemma, o200k), (22, 21));
    assert_ne!(gemma, o200k, "счётчики не должны совпадать на этом тексте");
}

#[cfg(all(feature = "o200k", feature = "serde"))]
#[test]
fn counter_serde_is_lowercase() {
    let gemma = serde_json::to_string(&Counter::Gemma).unwrap();
    let o200k = serde_json::to_string(&Counter::O200k).unwrap();
    assert_eq!(gemma, "\"gemma\"");
    assert_eq!(o200k, "\"o200k\"");
    assert_eq!(
        serde_json::from_str::<Counter>("\"gemma\"").unwrap(),
        Counter::Gemma
    );
    assert_eq!(
        serde_json::from_str::<Counter>("\"o200k\"").unwrap(),
        Counter::O200k
    );
}
