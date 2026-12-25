//! Проверка подписи APK по отпечатку сертификата (APK Signature Scheme v2/v3).
//!
//! Зачем: Android при установке обновления сам требует совпадения подписи с уже
//! установленным приложением, но это не защищает от подмены APK ДО установки
//! (например, при откате на старую версию или на чужом устройстве/по ссылке).
//! `signingCertSha256` в конфиге `about-updates` фиксирует SHA-256 DER-сертификата
//! подписи: скачанный APK сверяется с пином до открытия системного установщика.
//!
//! Парсер намеренно не тянет Java/Android SDK: APK Signing Block лежит прямо
//! перед Central Directory ZIP, формат — длина-префиксные записи. Читаем только
//! EOCD, footer и сам блок (он маленький), остальной APK в память не грузим.
//!
//! Поддерживаются схемы v2 (`0x7109871A`) и v3 (`0xF05368C0`); v3 приоритетнее.
//! APK без v2/v3 (только v1/JAR-подпись) отвергается: это не тот формат,
//! который подписывает современный Android-тулчейн. ZIP64 отвергается честно.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

use sha2::{Digest, Sha256};

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD_MIN_LEN: usize = 22;
const MAX_COMMENT_LEN: usize = 0xffff;
const APK_SIG_BLOCK_MAGIC: &[u8; 16] = b"APK Sig Block 42";
const APK_SIG_BLOCK_MIN_SIZE: u64 = 32;
const MAX_SIGNING_BLOCK_SIZE: u64 = 64 * 1024 * 1024;
const SIG_SCHEME_V2_ID: u32 = 0x7109_871a;
const SIG_SCHEME_V3_ID: u32 = 0xf053_68c0;

/// Нормализовать SHA-256 сертификата к виду `64 hex lowercase` без разделителей.
///
/// Принимает форматы keytool (`83:C7:...`), с пробелами/дефисами и в любом
/// регистре; всё прочее (не 32 байта hex) — честная ошибка.
pub fn normalize_cert_sha256(raw: &str) -> Result<String, String> {
    let hex: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '\t' | '\n' | '\r'))
        .collect();
    if hex.len() != 64 {
        return Err(format!(
            "signingCertSha256 должен содержать 64 hex-символа (32 байта), получено {}",
            hex.len()
        ));
    }
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("signingCertSha256 содержит не-hex символы".to_string());
    }
    Ok(hex.to_ascii_lowercase())
}

fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| format!("APK: не удалось перейти к смещению {}: {}", offset, e))?;
    reader
        .read_exact(&mut buf)
        .map_err(|e| format!("APK: не удалось прочитать {} байт по смещению {}: {}", len, offset, e))?;
    Ok(buf)
}

fn find_eocd<R: Read + Seek>(reader: &mut R, file_len: u64) -> Result<u64, String> {
    if file_len < EOCD_MIN_LEN as u64 {
        return Err("APK: файл слишком мал для ZIP-архива".to_string());
    }
    let tail_len = file_len.min((EOCD_MIN_LEN + MAX_COMMENT_LEN) as u64) as usize;
    let tail_offset = file_len - tail_len as u64;
    let tail = read_at(reader, tail_offset, tail_len)?;
    let mut i = tail_len - EOCD_MIN_LEN;
    loop {
        if u32::from_le_bytes(tail[i..i + 4].try_into().unwrap()) == EOCD_SIG {
            let comment_len =
                u16::from_le_bytes(tail[i + 20..i + 22].try_into().unwrap()) as usize;
            if i + EOCD_MIN_LEN + comment_len == tail_len {
                return Ok(tail_offset + i as u64);
            }
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    Err("APK: не найден End of Central Directory (файл не является zip/APK)".to_string())
}

fn u32_at(data: &[u8], pos: usize, what: &str) -> Result<u32, String> {
    data.get(pos..pos + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("APK: обрезан блок подписи ({})", what))
}

fn u64_at(data: &[u8], pos: usize, what: &str) -> Result<u64, String> {
    data.get(pos..pos + 8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("APK: обрезан блок подписи ({})", what))
}

fn read_len_prefixed<'a>(
    data: &'a [u8],
    pos: &mut usize,
    what: &str,
) -> Result<&'a [u8], String> {
    let len = u32_at(data, *pos, what)? as usize;
    *pos += 4;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| format!("APK: переполнение длины ({})", what))?;
    let slice = data
        .get(*pos..end)
        .ok_or_else(|| format!("APK: обрезано поле ({})", what))?;
    *pos = end;
    Ok(slice)
}

/// Сертификаты первого подписанта из значения схемы v2/v3 (длина-префиксные
/// последовательности: signers → signer → signed data → certificates → cert).
fn certs_from_scheme_value(value: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    let mut pos = 0;
    let signers = read_len_prefixed(value, &mut pos, "signers")?;
    if pos != value.len() {
        return Err("APK: лишние байты после последовательности подписантов".to_string());
    }
    let mut sp = 0;
    let mut certs = Vec::new();
    while sp < signers.len() {
        let signer = read_len_prefixed(signers, &mut sp, "signer")?;
        let mut q = 0;
        let signed_data = read_len_prefixed(signer, &mut q, "signed data")?;
        let mut sd = 0;
        let _digests = read_len_prefixed(signed_data, &mut sd, "digests")?;
        let cert_seq = read_len_prefixed(signed_data, &mut sd, "certificates")?;
        let mut cp = 0;
        if cert_seq.is_empty() {
            return Err("APK: в подписанте нет сертификатов".to_string());
        }
        let cert = read_len_prefixed(cert_seq, &mut cp, "certificate")?;
        if cert.is_empty() {
            return Err("APK: пустой сертификат подписанта".to_string());
        }
        certs.push(cert.to_vec());
    }
    if certs.is_empty() {
        return Err("APK: нет ни одного подписанта".to_string());
    }
    Ok(certs)
}

/// SHA-256 сертификата подписи из APK Signing Block (v3 приоритетнее v2).
fn cert_sha256_from_reader<R: Read + Seek>(reader: &mut R) -> Result<String, String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("APK: не удалось определить размер файла: {}", e))?;
    let eocd_offset = find_eocd(reader, file_len)?;
    let eocd = read_at(reader, eocd_offset, EOCD_MIN_LEN)?;
    let cd_offset = u32_at(&eocd, 16, "central directory offset")? as u64;
    if cd_offset == 0xffff_ffff {
        return Err("APK: ZIP64 не поддерживается".to_string());
    }
    if cd_offset < APK_SIG_BLOCK_MIN_SIZE || cd_offset > eocd_offset {
        return Err("APK: некорректное смещение Central Directory".to_string());
    }

    let footer = read_at(reader, cd_offset - 24, 24)?;
    if &footer[8..24] != APK_SIG_BLOCK_MAGIC {
        return Err("APK: не найден APK Signing Block (подпись v2/v3 отсутствует)".to_string());
    }
    let size = u64_at(&footer, 0, "block size")?;
    let total = size
        .checked_add(8)
        .ok_or_else(|| "APK: переполнение размера блока подписи".to_string())?;
    if total < APK_SIG_BLOCK_MIN_SIZE || total > cd_offset {
        return Err("APK: некорректный размер APK Signing Block".to_string());
    }
    if total > MAX_SIGNING_BLOCK_SIZE {
        return Err(format!(
            "APK: APK Signing Block слишком велик ({} байт)",
            total
        ));
    }
    let block_start = cd_offset - total;
    let block = read_at(reader, block_start, total as usize)?;
    if u64_at(&block, 0, "leading size")? != size {
        return Err("APK: размеры APK Signing Block не совпадают".to_string());
    }

    let pairs = &block[8..block.len() - 24];
    let mut pos = 0;
    let mut v2: Option<&[u8]> = None;
    let mut v3: Option<&[u8]> = None;
    while pos < pairs.len() {
        let pair_len = u64_at(pairs, pos, "pair length")? as usize;
        pos += 8;
        if pair_len < 4 || pair_len > pairs.len() - pos {
            return Err("APK: некорректная запись APK Signing Block".to_string());
        }
        let id = u32_at(pairs, pos, "pair id")?;
        let value = &pairs[pos + 4..pos + pair_len];
        match id {
            SIG_SCHEME_V2_ID => v2 = Some(value),
            SIG_SCHEME_V3_ID => v3 = Some(value),
            _ => {}
        }
        pos += pair_len;
    }

    let value = v3
        .or(v2)
        .ok_or_else(|| "APK: нет блока подписи схемы v2/v3".to_string())?;
    let certs = certs_from_scheme_value(value)?;
    let mut hashes = Vec::new();
    for cert in &certs {
        hashes.push(hex_lower(&Sha256::digest(cert)));
    }
    let first = hashes[0].clone();
    if hashes.iter().any(|h| h != &first) {
        return Err("APK: подписанты имеют разные сертификаты".to_string());
    }
    Ok(first)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 DER-сертификата подписи APK (hex lowercase без разделителей).
pub fn apk_signing_cert_sha256(path: &std::path::Path) -> Result<String, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("APK: не удалось открыть {}: {}", path.display(), e))?;
    cert_sha256_from_reader(&mut file)
        .map_err(|e| format!("APK {}: {}", path.display(), e))
}

/// Проверить, что APK подписан сертификатом с указанным SHA-256.
///
/// Возвращает нормализованный фактический отпечаток; ошибка — при нечитаемом
/// APK, отсутствии v2/v3 или несовпадении с пином (fail-closed).
pub fn verify_apk_signing_cert(
    path: &std::path::Path,
    expected_sha256: &str,
) -> Result<String, String> {
    let expected = normalize_cert_sha256(expected_sha256)?;
    let actual = apk_signing_cert_sha256(path)?;
    if actual != expected {
        return Err(format!(
            "Подпись APK не совпадает с signingCertSha256: ожидался {}, фактический {}",
            expected, actual
        ));
    }
    Ok(actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lp(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
        out
    }

    /// Собрать значение схемы v2/v3 из DER-сертификатов подписантов.
    fn scheme_value(certs: &[&[u8]]) -> Vec<u8> {
        let mut signers = Vec::new();
        for cert in certs {
            let mut signed_data = Vec::new();
            signed_data.extend_from_slice(&lp(b"digests"));
            let mut cert_seq = Vec::new();
            cert_seq.extend_from_slice(&lp(cert));
            signed_data.extend_from_slice(&lp(&cert_seq));
            let mut signer = Vec::new();
            signer.extend_from_slice(&lp(&signed_data));
            // signatures + public key — парсер их пропускает, но пусть будут.
            signer.extend_from_slice(&lp(b""));
            signer.extend_from_slice(&lp(b"pubkey"));
            signers.extend_from_slice(&lp(&signer));
        }
        lp(&signers)
    }

    fn pair(id: u32, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((value.len() + 4) as u64).to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    /// Минимальный "APK": signing block + пустой central directory + EOCD.
    fn synthetic_apk(pairs: &[Vec<u8>]) -> Vec<u8> {
        let mut block = Vec::new();
        block.extend_from_slice(&[0xAA; 4]); // произвольное содержимое до блока
        let pairs_bytes: Vec<u8> = pairs.iter().flatten().copied().collect();
        let size = (pairs_bytes.len() + 24) as u64;
        let block_start = block.len() as u64;
        block.extend_from_slice(&size.to_le_bytes());
        block.extend_from_slice(&pairs_bytes);
        block.extend_from_slice(&size.to_le_bytes());
        block.extend_from_slice(APK_SIG_BLOCK_MAGIC);
        let cd_offset = block.len() as u64;
        let cd = [0u8; 0];
        let mut apk = block;
        apk.extend_from_slice(&cd);
        // EOCD: disk=0, cd_disk=0, entries=0, total=0, cd_size=0, cd_offset, comment=0
        apk.extend_from_slice(&EOCD_SIG.to_le_bytes());
        apk.extend_from_slice(&[0u8; 2]);
        apk.extend_from_slice(&[0u8; 2]);
        apk.extend_from_slice(&[0u8; 2]);
        apk.extend_from_slice(&[0u8; 2]);
        apk.extend_from_slice(&0u32.to_le_bytes());
        apk.extend_from_slice(&(cd_offset as u32).to_le_bytes());
        apk.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(cd_offset, block_start + size + 8);
        apk
    }

    #[test]
    fn normalize_accepts_keytool_colons_and_case() {
        let raw = "83:C7:CF:8F:CA:F0:D5:8E:C5:8B:04:71:94:E3:E6:AA:\
                   02:08:99:18:67:2F:B3:DC:4D:3F:36:17:BB:5B:A2:6F";
        let want = "83c7cf8fcaf0d58ec58b047194e3e6aa02089918672fb3dc4d3f3617bb5ba26f";
        assert_eq!(normalize_cert_sha256(raw).unwrap(), want);
        assert_eq!(normalize_cert_sha256(want).unwrap(), want);
        assert_eq!(
            normalize_cert_sha256("83 c7 cf 8f ca f0 d5 8e c5 8b 04 71 94 e3 e6 aa 02 08 99 18 67 2f b3 dc 4d 3f 36 17 bb 5b a2 6f").unwrap(),
            want
        );
    }

    #[test]
    fn normalize_rejects_wrong_length_and_non_hex() {
        assert!(normalize_cert_sha256("").is_err());
        assert!(normalize_cert_sha256(&"a".repeat(63)).is_err());
        assert!(normalize_cert_sha256(&"z".repeat(64)).is_err());
    }

    #[test]
    fn parses_v2_certificate_fingerprint() {
        let cert = b"fake-x509-der-bytes";
        let want = hex_lower(&Sha256::digest(cert));
        let apk = synthetic_apk(&[pair(SIG_SCHEME_V2_ID, &scheme_value(&[cert]))]);
        let got = cert_sha256_from_reader(&mut Cursor::new(&apk)).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn prefers_v3_and_ignores_unknown_pairs() {
        let v2_cert = b"v2-cert";
        let v3_cert = b"v3-cert-longer";
        let want = hex_lower(&Sha256::digest(v3_cert));
        let apk = synthetic_apk(&[
            pair(SIG_SCHEME_V2_ID, &scheme_value(&[v2_cert])),
            pair(0x4272_6577, b"verity padding"),
            pair(SIG_SCHEME_V3_ID, &scheme_value(&[v3_cert])),
        ]);
        let got = cert_sha256_from_reader(&mut Cursor::new(&apk)).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn rejects_apk_without_v2_v3_or_signing_block() {
        // Подпись только неизвестной схемой.
        let apk = synthetic_apk(&[pair(0x1234_5678, b"data")]);
        assert!(cert_sha256_from_reader(&mut Cursor::new(&apk)).is_err());

        // ZIP без APK Signing Block: перед Central Directory нет футера блока.
        let mut plain = vec![0u8; 32];
        plain.extend_from_slice(&EOCD_SIG.to_le_bytes());
        plain.extend_from_slice(&[0u8; 8]);
        plain.extend_from_slice(&0u32.to_le_bytes());
        plain.extend_from_slice(&32u32.to_le_bytes());
        plain.extend_from_slice(&[0u8; 2]);
        let err = cert_sha256_from_reader(&mut Cursor::new(&plain)).unwrap_err();
        assert!(err.contains("Signing Block"), "{}", err);

        // Не zip.
        assert!(cert_sha256_from_reader(&mut Cursor::new(b"not a zip at all")).is_err());
    }

    #[test]
    fn rejects_conflicting_signer_certificates() {
        let apk = synthetic_apk(&[pair(
            SIG_SCHEME_V2_ID,
            &scheme_value(&[b"cert-a", b"cert-b"]),
        )]);
        let err = cert_sha256_from_reader(&mut Cursor::new(&apk)).unwrap_err();
        assert!(err.contains("разные сертификаты"), "{}", err);
    }

    #[test]
    fn verify_apk_signing_cert_checks_pin() {
        let cert = b"fake-x509-der-bytes";
        let apk = synthetic_apk(&[pair(SIG_SCHEME_V2_ID, &scheme_value(&[cert]))]);
        let dir = std::env::temp_dir().join(format!(
            "about-updates-apk-sig-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.apk");
        std::fs::write(&path, &apk).unwrap();
        let want = hex_lower(&Sha256::digest(cert));
        assert_eq!(verify_apk_signing_cert(&path, &want).unwrap(), want);
        assert!(verify_apk_signing_cert(&path, &"0".repeat(64)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
