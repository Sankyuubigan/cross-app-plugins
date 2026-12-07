//! Асцендент (система домов Whole Sign) — порт `agents/astrologist/tools/houses.ts`
//! 1-в-1 (геометрия из Swiss Ephemeris `swehouse.c`: Asc1/Asc2/fix_asc_polar).
//!
//! Входные углы ТРОПИЧЕСКИЕ: `armc` — прямое восхождение MC (звёздное время
//! в градусах + восточная долгота), `eps_rad` — истинная наклонность (рад),
//! `geolat` — широта (градусы). Сидерическую лагну получает вызывающий:
//! `asc_sidereal = asc_tropical − айанамша`.

const VERY_SMALL: f64 = 1e-10;

fn sind(deg: f64) -> f64 {
    (deg * (std::f64::consts::PI / 180.0)).sin()
}
fn cosd(deg: f64) -> f64 {
    (deg * (std::f64::consts::PI / 180.0)).cos()
}
fn tand(deg: f64) -> f64 {
    (deg * (std::f64::consts::PI / 180.0)).tan()
}
fn atand(x: f64) -> f64 {
    x.atan() * (180.0 / std::f64::consts::PI)
}

/// `swe_degnorm` (локальная копия, как `degnormH` в TS).
pub fn degnorm_h(x: f64) -> f64 {
    let mut y = x % 360.0;
    if y.abs() < 1e-13 {
        y = 0.0;
    }
    if y < 0.0 {
        y += 360.0;
    }
    y
}

/// Asc2 — базовая ветка сферической тригонометрии (порт swehouse.c).
fn asc2(x: f64, f: f64, sine: f64, cose: f64) -> f64 {
    let mut ass = -tand(f) * sine + cose * cosd(x);
    if ass.abs() < VERY_SMALL {
        ass = 0.0;
    }
    let mut sinx = sind(x);
    if sinx.abs() < VERY_SMALL {
        sinx = 0.0;
    }
    if sinx == 0.0 {
        ass = if ass < 0.0 { -VERY_SMALL } else { VERY_SMALL };
        return if ass < 0.0 { 180.0 + ass } else { ass };
    }
    if ass == 0.0 {
        return if sinx < 0.0 { -90.0 } else { 90.0 };
    }
    ass = atand(sinx / ass);
    if ass < 0.0 {
        ass = 180.0 + ass;
    }
    ass
}

/// Asc1 — асцендент для точки x1 (порт swehouse.c с квадрантами).
fn asc1(x1: f64, f: f64, sine: f64, cose: f64) -> f64 {
    let x = degnorm_h(x1);
    let n = (x / 90.0).floor() + 1.0; // квадрант 1..4
    if (90.0 - f).abs() < VERY_SMALL {
        return 180.0; // близко к северному полюсу
    }
    if (90.0 + f).abs() < VERY_SMALL {
        return 0.0; // близко к южному полюсу
    }
    let mut ass = if n == 1.0 {
        asc2(x, f, sine, cose)
    } else if n == 2.0 {
        180.0 - asc2(180.0 - x, -f, sine, cose)
    } else if n == 3.0 {
        180.0 + asc2(x - 180.0, -f, sine, cose)
    } else {
        360.0 - asc2(360.0 - x, f, sine, cose)
    };
    ass = degnorm_h(ass);
    // Защита от накопленной погрешности на кардинальных точках (порт).
    if (ass - 90.0).abs() < VERY_SMALL {
        ass = 90.0;
    }
    if (ass - 180.0).abs() < VERY_SMALL {
        ass = 180.0;
    }
    if (ass - 270.0).abs() < VERY_SMALL {
        ass = 270.0;
    }
    if (ass - 360.0).abs() < VERY_SMALL {
        ass = 0.0;
    }
    ass
}

/// Коррекция полярных широт (порт `fix_asc_polar`).
fn fix_asc_polar(asc: f64, armc: f64, eps: f64, geolat: f64) -> f64 {
    let mut asc = asc;
    let demc = atand(sind(armc) * tand((eps * 180.0) / std::f64::consts::PI));
    if geolat >= 0.0 && 90.0 - geolat + demc < 0.0 {
        asc = degnorm_h(asc + 180.0);
    }
    if geolat < 0.0 && -90.0 - geolat + demc > 0.0 {
        asc = degnorm_h(asc + 180.0);
    }
    asc
}

/// Тропический асцендент в градусах.
/// `armc` — звёздное время в градусах, `eps_rad` — истинная наклонность (рад),
/// `geolat` — широта в градусах. Семантика swehouse.c:
/// `asc = Asc1(armc + 90, geolat, sin(eps), cos(eps))`.
pub fn tropical_ascendant(armc: f64, eps_rad: f64, geolat: f64) -> f64 {
    let sine = eps_rad.sin();
    let cose = eps_rad.cos();
    let asc = asc1(degnorm_h(armc + 90.0), geolat, sine, cose);
    fix_asc_polar(asc, degnorm_h(armc), eps_rad, geolat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degnorm_h_wraps() {
        assert_eq!(degnorm_h(0.0), 0.0);
        assert!((degnorm_h(-30.0) - 330.0).abs() < 1e-12);
        assert!((degnorm_h(390.0) - 30.0).abs() < 1e-12);
    }

    #[test]
    fn ascendant_is_in_range_and_moves_with_armc() {
        let eps = 23.44_f64.to_radians();
        let a = tropical_ascendant(100.0, eps, 55.75);
        let b = tropical_ascendant(110.0, eps, 55.75);
        assert!((0.0..360.0).contains(&a));
        assert!((0.0..360.0).contains(&b));
        assert!((a - b).abs() > 1e-6, "асцендент обязан зависеть от ARMС");
    }

    #[test]
    fn poles_are_handled_without_nan() {
        // Порт обязан отдать конечное число на полюсах (спец-ветки Asc1 +
        // fix_asc_polar); конкретное значение — свойство геометрии, не контракт.
        let eps = 23.44_f64.to_radians();
        let north = tropical_ascendant(100.0, eps, 90.0);
        let south = tropical_ascendant(100.0, eps, -90.0);
        assert!(
            north.is_finite() && (0.0..360.0).contains(&north),
            "{north}"
        );
        assert!(
            south.is_finite() && (0.0..360.0).contains(&south),
            "{south}"
        );
    }
}
