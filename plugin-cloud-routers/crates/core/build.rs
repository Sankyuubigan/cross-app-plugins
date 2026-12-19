// SSOT версии gateway: <host-base>+<hash8 исходников gateway+core>.
//
// host-base — YY.M.P версия хоста, приходит от rust-build-toolkit через env
// GATEWAY_HOST_VERSION. Без env остаётся `dev` — но это допустимо только для
// debug-сборки и для потребителей core, которые не являются бинарём шлюза
// (хост компилирует core через plugin-cloud-routers). Release-бинарь шлюза без
// версии хоста собрать нельзя: это проверяет crates/gateway/build.rs.
// hash8 — FNV-1a 64-bit по отсортированным путям и содержимому:
//   crates/gateway/src/**, crates/core/src/**, crates/gateway/assets/** (дашборд
//   и relay-воркеры вкомпилированы include_str! — их правка меняет бинарь),
//   Cargo.toml gateway и core, build.rs самого core (изменение формулы версии —
//   тоже изменение кода). Скрытые файлы/каталоги (кэши .codemap и т.п.) не
//   хэшируются: это не содержимое шлюза.
// Не попадают target/, .git, mtime, абсолютные пути и внешнее состояние машины:
// одинаковые исходники дают одинаковую строку на любой машине (иначе бейдж
// обновления горел бы вечно).

use std::fs;
use std::path::{Path, PathBuf};

const HASHED_DIRS: [&str; 3] = [
    "crates/gateway/assets",
    "crates/gateway/src",
    "crates/core/src",
];
const HASHED_FILES: [&str; 3] = [
    "crates/gateway/Cargo.toml",
    "crates/core/Cargo.toml",
    "crates/core/build.rs",
];

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let hidden = p
            .file_name()
            .map(|n| n.to_string_lossy().starts_with('.'))
            .unwrap_or(false);
        if hidden {
            continue;
        }
        if p.is_dir() {
            collect(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn hash_sources(root: &Path) -> String {
    let mut files = Vec::new();
    for d in HASHED_DIRS {
        collect(&root.join(d), &mut files);
    }
    for f in HASHED_FILES {
        let p = root.join(f);
        if p.is_file() {
            files.push(p);
        }
    }
    files.sort();

    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for p in &files {
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        feed(rel.as_bytes());
        match fs::read(p) {
            Ok(bytes) => feed(&bytes),
            Err(e) => panic!(
                "cloud-routers-core version: не прочитан исходник {}: {}",
                p.display(),
                e
            ),
        }
    }
    format!("{:016x}", h)[..8].to_string()
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("plugin-cloud-routers root")
        .to_path_buf();
    let hash = hash_sources(&root);
    let host_base = std::env::var("GATEWAY_HOST_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.contains('+'))
        // Без env — debug-сборка или не-шлюзовой потребитель core. `dev`
        // физически не даёт такой сборке назваться релизом; release-бинарь
        // шлюза без env не соберётся (crates/gateway/build.rs).
        .unwrap_or_else(|| "dev".to_string());
    let version = format!("{}+{}", host_base, hash);

    // Время сборки — вторая ось порядка версий (BuildRank, эпоха 2). Без него
    // две сборки с разным кодом неразличимы по «новее/старее»: хэш — это
    // идентификатор, а не порядок. env — только override для воспроизводимых
    // сборок; по умолчанию берём текущее время, поэтому toolkit не обязан
    // ничего прокидывать.
    let built_at: u64 = std::env::var("GATEWAY_BUILT_AT")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });

    println!("cargo:rustc-env=GATEWAY_VERSION={}", version);
    println!("cargo:rustc-env=GATEWAY_HOST_BASE={}", host_base);
    println!("cargo:rustc-env=GATEWAY_BUILT_AT={}", built_at);
    for d in HASHED_DIRS {
        println!("cargo:rerun-if-changed={}", root.join(d).display());
    }
    for f in HASHED_FILES {
        println!("cargo:rerun-if-changed={}", root.join(f).display());
    }
    println!("cargo:rerun-if-env-changed=GATEWAY_HOST_VERSION");
    println!("cargo:rerun-if-env-changed=GATEWAY_BUILT_AT");
}
