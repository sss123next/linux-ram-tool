//! Ядро: закрытая идентичность баланса.
//!
//! Поля из `/proc/meminfo` (`fs/proc/meminfo.c`) — основная статья. `Zspages`
//! дополнительно читается из `/proc/vmstat` (`nr_zspages`): страницы zsmalloc,
//! используемые zram, не представлены в meminfo.
//!
//! `MemTotal − MemFree = Σ BALANCE_FIELDS + unaccounted`
//!
//! `Shmem` в список НЕ входит: `Cached` уже включает его (`NR_FILE_PAGES`), добавление
//! дало бы двойной счёт. `Mapped`/`Unevictable`/`Mlocked`/`*HugePages` — пересекающиеся
//! срезы, показываются отдельно, в сумму не входят.

use serde::Serialize;

pub const BALANCE_FIELDS: &[&str] = &[
    "AnonPages",
    "Cached",
    "Buffers",
    "Slab",
    "PageTables",
    "SecPageTables",
    "KernelStack",
    "Percpu",
    "VmallocUsed",
    "Hugetlb",
    "Unaccepted",
    "Zswap",
    "GPUActive",
    "GPUReclaim",
    "Balloon",
    "HardwareCorrupted",
    "Bounce",
    "Zspages",
];

/// Слагаемое баланса. `None` — поле отсутствует в meminfo (другая конфигурация ядра),
/// что принципиально отличается от измеренного нуля.
#[derive(Debug, Serialize)]
pub struct Component {
    pub name: &'static str,
    pub kb: Option<u64>,
}

pub fn balance(mi: &super::meminfo::MemInfo) -> Vec<Component> {
    BALANCE_FIELDS
        .iter()
        .map(|name| Component {
            name,
            kb: mi.get(name),
        })
        .collect()
}

/// Сумма измеренных слагаемых; недоступные в неё не входят и попадут в `unaccounted`.
pub fn sum(components: &[Component]) -> u64 {
    components.iter().filter_map(|c| c.kb).sum()
}

/// Пересекающиеся срезы — для справки, не для суммы.
pub const SLICE_FIELDS: &[&str] = &[
    "Mapped",
    "Unevictable",
    "Mlocked",
    "Dirty",
    "Writeback",
    "AnonHugePages",
    "ShmemHugePages",
    "FileHugePages",
    "SwapCached",
];

pub fn slices(mi: &super::meminfo::MemInfo) -> Vec<Component> {
    SLICE_FIELDS
        .iter()
        .filter_map(|name| mi.get(name).map(|kb| Component { name, kb: Some(kb) }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::meminfo;

    #[test]
    fn test_balance_fields_exclude_shmem_to_avoid_double_count() {
        assert!(
            !BALANCE_FIELDS.contains(&"Shmem"),
            "Cached уже включает Shmem"
        );
        assert!(!BALANCE_FIELDS.contains(&"Mapped"));
        assert!(!BALANCE_FIELDS.contains(&"SReclaimable"), "входит в Slab");
    }

    #[test]
    fn test_balance_marks_absent_field_as_none_not_zero() {
        let mi = meminfo::parse("MemTotal: 1000 kB\nAnonPages: 100 kB\n");
        let b = balance(&mi);
        let anon = b.iter().find(|c| c.name == "AnonPages").unwrap();
        let gpu = b.iter().find(|c| c.name == "GPUActive").unwrap();
        assert_eq!(anon.kb, Some(100));
        assert_eq!(gpu.kb, None, "отсутствие поля ≠ ноль");
    }

    #[test]
    fn test_sum_ignores_unavailable_components() {
        let mi = meminfo::parse("AnonPages: 100 kB\nCached: 200 kB\nSlab: 50 kB\n");
        let b = balance(&mi);
        assert_eq!(sum(&b), 350);
    }

    #[test]
    fn test_slices_never_intersect_balance_fields() {
        let both: Vec<&&str> = SLICE_FIELDS
            .iter()
            .filter(|f| BALANCE_FIELDS.contains(f))
            .collect();
        assert!(both.is_empty(), "срез не может быть слагаемым: {both:?}");
    }
}
