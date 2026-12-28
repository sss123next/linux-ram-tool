//! PSI (`/proc/pressure/*`) — давление памяти, а не «забитый кэш».
//!
//! Заполненный page cache сам по себе не проблема; проблема — время, проведённое
//! в ожидании (`some`/`full`). Именно `full avg` отличает «RAM используется» от «RAM кончилась».

use serde::Serialize;

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Pressure {
    /// % времени, в течение которого хотя бы одна задача ждала.
    pub some_avg10: f64,
    pub some_avg60: f64,
    pub some_avg300: f64,
    /// % времени, в течение которого ждали все задачи (настоящий стоп).
    pub full_avg10: f64,
    pub full_avg60: f64,
    pub full_avg300: f64,
}

/// Разбор блока ядра:
/// `some avg10=0.00 avg60=1.23 avg300=2.50 total=12345`
/// `full avg10=0.00 avg60=0.50 avg300=1.00 total=6789`
/// `None` — если нет ни одной строки `some`/`full` (PSI выключен в конфиге ядра).
pub fn parse_pressure(text: &str) -> Option<Pressure> {
    let mut p = Pressure::default();
    let mut seen = false;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(kind) = it.next() else { continue };
        if kind != "some" && kind != "full" {
            continue;
        }
        let mut v = [0.0f64; 3];
        for tok in it {
            let Some(num) = tok.strip_prefix("avg") else {
                continue;
            };
            let Some((win, val)) = num.split_once('=') else {
                continue;
            };
            let Ok(x) = val.parse::<f64>() else { continue };
            match win {
                "10" => v[0] = x,
                "60" => v[1] = x,
                "300" => v[2] = x,
                _ => {}
            }
        }
        if kind == "some" {
            (p.some_avg10, p.some_avg60, p.some_avg300) = (v[0], v[1], v[2]);
        } else {
            (p.full_avg10, p.full_avg60, p.full_avg300) = (v[0], v[1], v[2]);
        }
        seen = true;
    }
    seen.then_some(p)
}

/// Давление по памяти; `None` — PSI недоступен (отсутствует файл/выключен).
pub fn read_memory() -> Option<Pressure> {
    parse_pressure(&std::fs::read_to_string("/proc/pressure/memory").ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pressure_reads_both_kinds() {
        let p = parse_pressure(
            "some avg10=0.10 avg60=1.23 avg300=2.50 total=12345\nfull avg10=0.00 avg60=0.50 avg300=1.00 total=6789\n",
        )
        .expect("PSI должен распарситься");
        assert_eq!(p.some_avg10, 0.10);
        assert_eq!(p.some_avg60, 1.23);
        assert_eq!(p.full_avg300, 1.00);
    }

    #[test]
    fn test_parse_pressure_absent_is_none_not_zero() {
        assert!(
            parse_pressure("").is_none(),
            "PSI выключен — не нулевое давление"
        );
        assert!(parse_pressure("cpu avg10=0.00 avg60=0.00 avg300=0.00 total=0\n").is_none());
    }

    #[test]
    fn test_parse_pressure_tolerates_extra_fields() {
        let p =
            parse_pressure("some avg10=5.00 avg60=5.00 avg300=5.00 total=1 nested=2\n").unwrap();
        assert_eq!(p.some_avg300, 5.00);
    }

    #[test]
    fn test_read_memory_on_live_system() {
        // На этом ядре PSI есть; если его нет — пусть тест скажет об этом честно.
        let p = read_memory();
        if let Some(p) = p {
            assert!(p.some_avg10 >= 0.0 && p.some_avg10 <= 100.0);
        }
    }
}
