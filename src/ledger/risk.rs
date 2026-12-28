//! Запас до OOM — «дистанция», а не «давление».
//!
//! Наблюдение на этом хосте: `MemAvailable` 307 MiB при 126 GiB RAM и выбранном под
//! нуль swap — и при этом PSI `some avg10=0.02`. PSI измеряет **ожидание**, а его ещё
//! нет, когда памяти просто перестало хватать: oomd вот-вот начнёт резать, а счётчик
//! спокоен. Поэтому порог считается по памяти, а PSI — второй сигнал, не главный.
//!
//! Что именно «запас»: `MemAvailable` + свободный swap. Это оптимистичная граница
//! (страницы tmpfs, уезжая в swap, освобождают RAM окончательно), и мы называем её
//! границей, а не обещанием. При `vm.overcommit_memory=2` потолок ниже: он задан
//! `CommitLimit − Committed_AS`, и считать надо минимум из двух.

use serde::Serialize;

use super::meminfo::MemInfo;
use super::psi::Pressure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Level {
    Calm,
    Tight,
    Critical,
}

impl Level {
    pub fn text(self) -> &'static str {
        match self {
            Level::Calm => "запас есть",
            Level::Tight => "ТЕСНО",
            Level::Critical => "КРИТИЧЕСКИ",
        }
    }
}

/// Всё, что нужно, чтобы честно сказать «сколько ещё жить».
///
/// Поля-измерения — `Option`: отсутствие `MemAvailable` не имеет права превращаться
/// в ноль (ноль означал бы «всё кончилось»).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Risk {
    pub mem_total_kb: u64,
    pub mem_available_kb: Option<u64>,
    pub swap_total_kb: u64,
    pub swap_free_kb: Option<u64>,
    /// `MemAvailable` + свободный swap, урезанный разрешением на коммит. `None` —
    /// измерить нечем, и это не «покой».
    pub headroom_kb: Option<u64>,
    pub strict_commit: bool,
    pub commit_limit_kb: Option<u64>,
    pub committed_as_kb: Option<u64>,
    pub psi_some_avg10: Option<f64>,
    pub psi_full_avg10: Option<f64>,
    pub level: Level,
    /// PSI обещает покой, пока запас уже на исходе — тот самый ложно-спокойный случай.
    pub psi_blind: bool,
}

/// Критический запас — максимум из 512 MiB и 2% RAM: на машине в 126 GiB 512 MiB
/// сгорают за секунды, а на машине в 2 GiB 2% были бы обидно мало.
fn critical_floor(mem_total_kb: u64) -> u64 {
    (mem_total_kb / 50).max(512 * 1024)
}

fn tight_floor(mem_total_kb: u64) -> u64 {
    (mem_total_kb / 10).max(2 * 1024 * 1024)
}

/// Запас, отпущенный строгим overcommit'ом: сколько ещё можно закоммитить поверх
/// уже закоммиченного. `None` — полей нет (или режим не строгий).
fn commit_headroom(limit: Option<u64>, committed: Option<u64>) -> Option<u64> {
    Some(limit?.saturating_sub(committed?))
}

pub fn assess(mi: &MemInfo, strict_commit: bool, psi: Option<Pressure>) -> Risk {
    let mem_total_kb = mi.mem_total_kb();
    let mem_available_kb = mi.get("MemAvailable");
    let swap_total_kb = mi.get("SwapTotal").unwrap_or(0);
    // Свободного swap может не быть вовсе: это «0», а не «нет измерения». Отличие
    // SwapTotal==0 (свопа нет) от SwapTotal отсутствует (не прочитали) сохраняем.
    let swap_free_kb = mi.get("SwapFree");
    let commit_limit_kb = mi.get("CommitLimit");
    let committed_as_kb = mi.get("Committed_AS");

    let mut headroom_kb = match (mem_available_kb, swap_free_kb) {
        (Some(a), Some(s)) => Some(a.saturating_add(s)),
        (Some(a), None) => Some(a),
        // Без `MemAvailable` оценивать запас нечем: выдумывать её из MemFree —
        // тот же грех, что и `buff/cache` у `free`.
        (None, _) => None,
    };
    if strict_commit {
        if let Some(c) = commit_headroom(commit_limit_kb, committed_as_kb) {
            headroom_kb = Some(headroom_kb.map_or(c, |h| h.min(c)));
        }
    }

    let mut level = match headroom_kb {
        Some(h) if h <= critical_floor(mem_total_kb) => Level::Critical,
        Some(h) if h <= tight_floor(mem_total_kb) => Level::Tight,
        Some(_) => Level::Calm,
        None => Level::Tight,
    };
    if psi.map(|p| p.full_avg10 > 5.0).unwrap_or(false) {
        level = Level::Critical;
    } else if level == Level::Calm && psi.map(|p| p.some_avg10 > 2.0).unwrap_or(false) {
        level = Level::Tight;
    }

    Risk {
        mem_total_kb,
        mem_available_kb,
        swap_total_kb,
        swap_free_kb,
        headroom_kb,
        strict_commit,
        commit_limit_kb,
        committed_as_kb,
        psi_some_avg10: psi.map(|p| p.some_avg10),
        psi_full_avg10: psi.map(|p| p.full_avg10),
        psi_blind: level != Level::Calm && psi.map(|p| p.some_avg10 < 1.0).unwrap_or(false),
        level,
    }
}

/// `vm.overcommit_memory == 2` — жёсткий учёт по `CommitLimit`.
pub fn read_overcommit_strict() -> bool {
    std::fs::read_to_string("/proc/sys/vm/overcommit_memory")
        .map(|s| s.trim() == "2")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024;
    const GIB: u64 = 1024 * MIB;

    fn mi(text: String) -> MemInfo {
        crate::ledger::meminfo::parse(&text)
    }

    /// Тот самый эпизод: 307 MiB запаса, swap выбран, PSI `some` 0.02.
    #[test]
    fn test_psi_silence_must_not_look_safe() {
        let m = mi(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: {} kB\nSwapFree: 0 kB\n",
            126 * GIB,
            307 * MIB,
            51 * GIB
        ));
        let psi = super::super::psi::parse_pressure(
            "some avg10=0.02 avg60=0.05 avg300=0.10 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .unwrap();
        let r = assess(&m, false, Some(psi));
        assert_eq!(r.headroom_kb, Some(307 * MIB), "свободного swap нет");
        assert_eq!(r.level, Level::Critical, "вот-вот начнётся oomkill");
        assert!(r.psi_blind, "PSI при 0.02 обязан быть назван слепым: {r:?}");
    }

    #[test]
    fn test_headroom_adds_free_swap_and_level_reacts() {
        let m = mi(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: {} kB\nSwapFree: {} kB\n",
            16 * GIB,
            GIB,
            8 * GIB,
            2 * GIB
        ));
        let r = assess(&m, false, None);
        assert_eq!(r.headroom_kb, Some(3 * GIB));
        assert_eq!(r.level, Level::Calm, "3 GiB из 16 — ещё не тесно");
        assert!(!r.psi_blind, "PSI недоступен — «слепоту» не выдумываем");
    }

    /// Давление может быть и при полном запасе: swap забит reclaim-ом.
    #[test]
    fn test_pressure_alone_can_raise_the_level() {
        let m = mi(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\nSwapFree: {} kB\n",
            16 * GIB,
            12 * GIB,
            4 * GIB
        ));
        let psi = super::super::psi::parse_pressure(
            "some avg10=9.00 avg60=9.00 avg300=9.00 total=1\nfull avg10=20.00 avg60=20.00 avg300=20.00 total=0\n",
        )
        .unwrap();
        let r = assess(&m, false, Some(psi));
        assert_eq!(
            r.level,
            Level::Critical,
            "full 20% — это останов, не «норма»"
        );
        assert!(!r.psi_blind);
    }

    #[test]
    fn test_strict_commit_caps_headroom() {
        let m = mi(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\nCommitLimit: {} kB\nCommitted_AS: {} kB\n",
            16 * GIB,
            GIB,
            4 * GIB,
            3900 * MIB
        ));
        let loose = assess(&m, false, None);
        let strict = assess(&m, true, None);
        assert_eq!(loose.headroom_kb, Some(GIB));
        assert_eq!(
            strict.headroom_kb,
            Some(4 * GIB - 3900 * MIB),
            "при overcommit=2 запас меньше, чем говорит MemAvailable"
        );
        assert_eq!(strict.level, Level::Critical);
    }

    /// Нет `MemAvailable` — не «ноль», а «не измерено»: уровень не обязан пугать,
    /// но и обнадеживать не обязан.
    #[test]
    fn test_missing_mem_available_is_not_zero() {
        let m = mi(format!(
            "MemTotal: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
            8 * GIB
        ));
        let r = assess(&m, false, None);
        assert_eq!(r.headroom_kb, None);
        assert_eq!(r.level, Level::Tight, "неизвестность не бывает покоем");
        assert!(!r.psi_blind);
    }

    #[test]
    fn test_absent_swap_is_not_a_missing_measurement() {
        let m = mi(format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
            16 * GIB,
            8 * GIB
        ));
        let r = assess(&m, false, None);
        assert_eq!(r.swap_total_kb, 0, "свопа нет — это измеренный ноль");
        assert_eq!(r.headroom_kb, Some(8 * GIB));
    }

    #[test]
    fn test_floors_scale_with_ram() {
        assert_eq!(
            critical_floor(2 * GIB),
            512 * MIB,
            "на маленькой — не меньше 512 MiB"
        );
        assert_eq!(critical_floor(126 * GIB), 126 * GIB / 50);
        assert_eq!(
            tight_floor(2 * GIB),
            2 * GIB,
            "2% от 2 GiB были бы издевательством"
        );
    }

    #[test]
    fn test_live_host_yields_a_computable_risk() {
        let m = crate::ledger::meminfo::read().unwrap();
        let r = assess(
            &m,
            read_overcommit_strict(),
            super::super::psi::read_memory(),
        );
        assert!(r.mem_total_kb > 0);
        assert!(
            r.headroom_kb.is_some() || r.mem_available_kb.is_none(),
            "MemAvailable на этом ядре есть ⇒ запас обязан считаться"
        );
        if let Some(h) = r.headroom_kb {
            assert!(
                h <= r.mem_total_kb + r.swap_total_kb,
                "запас больше всей RAM?"
            );
        }
    }
}
