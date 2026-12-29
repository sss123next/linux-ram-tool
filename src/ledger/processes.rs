//! Процессы: `/proc/*/smaps_rollup` → PSS/USS/RSS, `/proc/*/maps` → держатели shmem.
//! Rootless: setuid-процессы не читаемы — явная пометка, не молчание.

use serde::Serialize;
use std::path::Path;

use super::tmpfs;

#[derive(Debug, Default, Serialize)]
pub struct ProcMem {
    pub pid: u32,
    pub name: String,
    pub exe: String,
    pub pss_kb: u64,
    pub uss_kb: u64,
    pub rss_kb: u64,
    pub swap_kb: u64,
    /// Реальный (effective) uid — чтобы отличить rootless-песочницу от системного
    /// контейнера: у bwrap без `--disable-userns` все процессы принадлежат nobody.
    pub uid: u32,
    /// Чей cgroup — единственная нить, связывающая процесс с плоскостью namespaces.
    pub cgroup: String,
    /// `/dev/shm/*`, memfd и SysV, замапленные этим процессом: память переживает его.
    pub shm_holders: Vec<String>,
    /// То же, но файл уже удалён (`(deleted)`): RAM держит дескриптор, в `du` файла нет.
    pub deleted_holders: Vec<String>,
    /// Почему память не прочитана (пусто = прочитано)
    pub unreadable_reason: Option<String>,
}

/// Разбор `smaps_rollup`-подобного текста: ключ → значение в KiB.
/// Значения приходят с единицами (`1762 kB`) — берём первый токен, как в meminfo.
pub fn parse_smaps(text: &str) -> std::collections::BTreeMap<String, u64> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if let Some(n) = v
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                out.insert(k.trim().to_string(), n);
            }
        }
    }
    out
}

pub fn read_one(pid: u32) -> ProcMem {
    let base = Path::new("/proc").join(pid.to_string());
    let mut m = ProcMem {
        pid,
        ..Default::default()
    };
    m.name = std::fs::read_to_string(base.join("comm"))
        .unwrap_or_default()
        .trim()
        .to_string();
    m.exe = std::fs::read_link(base.join("exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "?".into());
    m.cgroup = std::fs::read_to_string(base.join("cgroup"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("")
        .to_string();
    match std::fs::read_to_string(base.join("smaps_rollup")) {
        Ok(t) => {
            let f = parse_smaps(&t);
            m.pss_kb = f.get("Pss").copied().unwrap_or(0);
            m.uss_kb = f.get("Private_Dirty").copied().unwrap_or(0);
            m.rss_kb = f.get("Rss").copied().unwrap_or(0);
        }
        Err(e) => m.unreadable_reason = Some(format!("{e}")),
    }
    let status = std::fs::read_to_string(base.join("status")).ok();
    m.swap_kb = status
        .as_deref()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("VmSwap:")
                    .and_then(|v| v.split_whitespace().next()?.parse().ok())
            })
        })
        .unwrap_or(0);
    // Uid:\treal\teffective\tsaved\tfs — берём effective: он и решает, чья песочница.
    m.uid = status
        .as_deref()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("Uid:")
                    .and_then(|v| v.split_whitespace().nth(1)?.parse().ok())
            })
        })
        .unwrap_or(0);
    // maps дешёвый (одна строка на маппинг) в отличие от smaps: держатели shmem видны всегда.
    if let Ok(t) = std::fs::read_to_string(base.join("maps")) {
        for (path, deleted, _) in tmpfs::shm_holders(&t, pid) {
            if deleted {
                m.deleted_holders.push(path);
            } else {
                m.shm_holders.push(path);
            }
        }
    }
    m
}

pub fn all_pids() -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Ok(pid) = n.parse::<u32>() {
                out.push(pid);
            }
        }
    }
    out.sort_unstable();
    out
}

pub fn collect() -> Vec<ProcMem> {
    all_pids().into_iter().map(read_one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_smaps_reads_kib_values() {
        let f = parse_smaps(
            "Pss:                12345 kB\nRss:                 99 kB\nBogus:                  x\n",
        );
        assert_eq!(f.get("Pss"), Some(&12_345));
        assert_eq!(f.get("Rss"), Some(&99));
        assert!(!f.contains_key("Bogus"));
    }

    #[test]
    fn test_parse_smaps_empty() {
        assert!(parse_smaps("").is_empty());
    }

    #[test]
    fn test_collect_covers_init() {
        let procs = collect();
        assert!(!procs.is_empty());
        assert!(procs.iter().any(|p| p.pid == 1));
    }

    #[test]
    fn test_unreadable_is_reported_not_silent() {
        // PID, которого точно нет — должен дать пометку, а не пустоту.
        let m = read_one(2_147_483_647);
        assert!(m.unreadable_reason.is_some());
    }

    /// uid нужен плоскости namespaces: без него rootless-песочница неотличима от
    /// системного контейнера, а «кто это запустил» — единственный след.
    #[test]
    fn test_read_one_reports_the_effective_uid() {
        let me = read_one(std::process::id());
        assert_eq!(me.uid, unsafe { libc::geteuid() }, "{me:?}");
        assert!(!me.name.is_empty(), "comm обязан читаться у себя");
    }
}
