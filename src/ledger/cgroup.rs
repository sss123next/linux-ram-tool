//! cgroup v2: `memory.current`/`memory.stat` — истина для контейнеров и чужих pid-namespace.

use serde::Serialize;
use std::path::Path;

#[derive(Debug, Default, Serialize)]
pub struct CgroupMem {
    pub path: String,
    pub current_kb: u64,
    pub anon_kb: u64,
    pub file_kb: u64,
    pub shmem_kb: u64,
    pub slab_kb: u64,
}

/// Разбор `memory.stat` (ключи в KiB).
pub fn parse_memory_stat(text: &str) -> std::collections::BTreeMap<String, u64> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(' ') {
            if let Ok(n) = v.trim().parse::<u64>() {
                out.insert(k.to_string(), n);
            }
        }
    }
    out
}

pub fn read_one(dir: &Path) -> Option<CgroupMem> {
    let current_kb: u64 = std::fs::read_to_string(dir.join("memory.current"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let stat =
        parse_memory_stat(&std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default());
    Some(CgroupMem {
        path: dir.to_string_lossy().into_owned(),
        current_kb,
        anon_kb: stat.get("anon").copied().unwrap_or(0),
        file_kb: stat.get("file").copied().unwrap_or(0),
        shmem_kb: stat.get("shmem").copied().unwrap_or(0),
        slab_kb: stat.get("slab_reclaimable").copied().unwrap_or(0)
            + stat.get("slab_unreclaimable").copied().unwrap_or(0),
    })
}

pub fn walk(root: &Path, out: &mut Vec<CgroupMem>) {
    if let Some(m) = read_one(root) {
        out.push(m);
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && p.join("memory.current").exists() {
                walk(&p, out);
            }
        }
    }
}

pub fn collect() -> Vec<CgroupMem> {
    let mut out = Vec::new();
    walk(Path::new("/sys/fs/cgroup"), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_memory_stat_extracts_anon_and_shmem() {
        let s = parse_memory_stat("anon 1024\nshmem 512\nslab_unreclaimable 64\ncorrupt x\n");
        assert_eq!(s.get("anon"), Some(&1024));
        assert_eq!(s.get("shmem"), Some(&512));
        assert!(!s.contains_key("corrupt"));
    }

    #[test]
    fn test_collect_sees_memory_controller_wherever_it_exists() {
        // Корень может не иметь memory.current (контроллер не в subtree_control) —
        // тогда истина только у потомков. Проверяем покрытие, а не конкретный путь.
        let c = collect();
        assert!(
            !c.is_empty(),
            "хотя бы один cgroup с памятью должен быть виден"
        );
        // Инвариант по cgroup-v2.rst: memory.current покрывает anon+file (+kernel/sock).
        // +2 KiB — допуск на усечение при переводе байт в KiB.
        assert!(
            c.iter().all(|m| m.anon_kb + m.file_kb <= m.current_kb + 2),
            "anon+file не может превышать memory.current"
        );
    }

    #[test]
    fn test_current_includes_shmem_not_only_anon() {
        // Память контейнера в чужом pid-namespace видна только здесь.
        let c = collect();
        assert!(c.iter().any(|m| m.current_kb > 0));
        assert!(
            c.iter().all(|m| m.shmem_kb <= m.current_kb + 2),
            "shmem входит в current, а не живёт отдельно"
        );
    }
}
