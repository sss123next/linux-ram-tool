//! Единый реестр RAM.
//!
//! Две разные вещи, которые обычно путают:
//! * **баланс** — закрытая арифметическая идентичность по `/proc/meminfo` (см. `kernel`);
//! * **атрибуция** — кто владелец этих байт (`processes`, `tmpfs`, `cgroup`).
//!
//! cgroup в баланс не складывается: он пересекается с процессами, и «без потерь»
//! превратилось бы в двойной счёт. Он слой видимости namespaces и объект управления.

pub mod cgroup;
pub mod kernel;
pub mod meminfo;
pub mod processes;
pub mod psi;
pub mod risk;
pub mod tmpfs;

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub balance: Balance,
    /// Пересекающиеся срезы: для справки, никогда не складываются с балансом.
    pub slices: Vec<kernel::Component>,
    pub owners: Owners,
    /// cgroup процессов, недоступные нашему cgroup namespace: память в балансе есть,
    /// а адресата у неё нет. Пусто — только когда слепых зон действительно нет.
    pub blind_spots: Vec<cgroup::BlindSpot>,
    pub availability: Availability,
    /// Запас до OOM: по памяти, а не по PSI — PSI умеет молчать за минуту до oomd.
    pub risk: risk::Risk,
    /// Давление памяти; `None` — PSI выключен, и это не «нулевое давление».
    pub memory_pressure: Option<psi::Pressure>,
}

#[derive(Debug, Serialize)]
pub struct Balance {
    pub mem_total_kb: u64,
    pub mem_free_kb: u64,
    pub used_kb: u64,
    /// `MemAvailable` — оценка ядра про «можно ли забрать», а не измерение.
    /// В баланс не входит: это производная величина, а не слагаемое.
    pub mem_available_kb: Option<u64>,
    pub components: Vec<kernel::Component>,
    /// Сумма измеренных слагаемых.
    pub modelled_kb: u64,
    /// `used − modelled`. Нуль только при полном учёте; недоступные поля уходят сюда.
    pub unaccounted_kb: i64,
    /// Поля meminfo, которых нет в этой конфигурации ядра.
    pub missing_fields: Vec<&'static str>,
    /// Разрезы `Shmem` и «только файловый кэш» — показать, но не сложить в сумму.
    pub shmem_kb: Option<u64>,
    pub file_only_kb: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
pub struct Owners {
    pub processes: Vec<processes::ProcMem>,
    /// Плоскость namespaces: память процессов, невидимых в нашем `/proc`, видна только здесь.
    pub cgroups: Vec<cgroup::CgroupMem>,
    pub tmpfs: Vec<tmpfs::TmpfsMount>,
    pub sysv: Vec<tmpfs::SysvSegment>,
    /// Чтение `/proc/sysvipc/shm` запрещено или файла нет — отличается от «сегментов нет».
    pub sysv_unavailable: bool,
}

/// Возможности определяются пробой, а не `euid`: под root cgroup может быть read-only.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Availability {
    pub cgroup_fs_writable: bool,
    pub cgroup_kill: bool,
    pub memory_reclaim: bool,
    pub sysvipc_readable: bool,
    pub slabinfo_readable: bool,
    pub vmallocinfo_readable: bool,
    pub euid_root: bool,
}

impl Availability {
    /// Права как результат пробы, а не `euid`: `root` + read-only cgroup — реальная
    /// конфигурация контейнера, и тесты обязаны уметь её выразить.
    #[cfg(test)]
    pub fn probe(euid_root: bool, cgroup_rw: bool) -> Self {
        Availability {
            cgroup_fs_writable: cgroup_rw,
            cgroup_kill: cgroup_rw,
            memory_reclaim: cgroup_rw,
            sysvipc_readable: true,
            slabinfo_readable: true,
            vmallocinfo_readable: true,
            euid_root,
        }
    }
}

/// Флаг `ro` у mount-опций cgroup2 из текста `/proc/mounts`.
pub fn cgroup_mount_writable(mounts: &str) -> bool {
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 4 && f[1] == "/sys/fs/cgroup" {
            return !f[3].split(',').any(|o| o == "ro");
        }
    }
    false
}

fn readable(path: &str) -> bool {
    std::fs::File::open(path).is_ok()
}

fn writable_file(pattern: &str) -> bool {
    // Достаточно одного существующего экземпляра: файлы контроллера однотипны.
    use std::path::Path;
    fn walk(dir: &Path, name: &str, depth: u32) -> bool {
        if depth > 3 {
            return false;
        }
        if dir.join(name).exists() {
            if let Ok(f) = std::fs::OpenOptions::new().write(true).open(dir.join(name)) {
                drop(f);
                return true;
            }
            return false;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && walk(&p, name, depth + 1) {
                    return true;
                }
            }
        }
        false
    }
    walk(Path::new("/sys/fs/cgroup"), pattern, 0)
}

pub fn probe_availability(mounts: &str) -> Availability {
    Availability {
        cgroup_fs_writable: cgroup_mount_writable(mounts),
        cgroup_kill: writable_file("cgroup.kill"),
        memory_reclaim: writable_file("memory.reclaim"),
        sysvipc_readable: readable("/proc/sysvipc/shm"),
        slabinfo_readable: readable("/proc/slabinfo"),
        vmallocinfo_readable: readable("/proc/vmallocinfo"),
        euid_root: unsafe { libc::geteuid() } == 0,
    }
}

pub fn measure(mi: &meminfo::MemInfo) -> Balance {
    let components = kernel::balance(mi);
    let mem_total_kb = mi.mem_total_kb();
    let mem_free_kb = mi.get("MemFree").unwrap_or(0);
    let used_kb = mem_total_kb.saturating_sub(mem_free_kb);
    let modelled_kb = kernel::sum(&components);
    let missing_fields: Vec<&'static str> = components
        .iter()
        .filter(|c| c.kb.is_none())
        .map(|c| c.name)
        .collect();
    Balance {
        mem_total_kb,
        mem_free_kb,
        used_kb,
        mem_available_kb: mi.get("MemAvailable"),
        components,
        missing_fields,
        shmem_kb: mi.get("Shmem"),
        file_only_kb: match (mi.get("Cached"), mi.get("Shmem")) {
            (Some(c), Some(s)) => Some(c.saturating_sub(s)),
            _ => None,
        },
        modelled_kb,
        unaccounted_kb: used_kb as i64 - modelled_kb as i64,
    }
}

pub fn collect_owners(mounts: &str) -> Owners {
    let tmpfs_mounts = tmpfs::parse_mounts(mounts)
        .into_iter()
        .map(|(mp, _)| measure_tmpfs(&mp))
        .collect();
    let (sysv, sysv_unavailable) = match std::fs::read_to_string("/proc/sysvipc/shm") {
        Ok(t) => (tmpfs::parse_sysvipc_shm(&t), false),
        Err(_) => (Vec::new(), true),
    };
    Owners {
        processes: processes::collect(),
        cgroups: cgroup::collect(),
        tmpfs: tmpfs_mounts,
        sysv,
        sysv_unavailable,
    }
}

fn measure_tmpfs(mountpoint: &str) -> tmpfs::TmpfsMount {
    let path = std::ffi::CString::new(mountpoint.as_bytes()).unwrap();
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut s as *mut _) == 0 {
            let total_kb = (s.f_blocks as u64) * (s.f_frsize as u64) / 1024;
            let free_kb = (s.f_bfree as u64) * (s.f_frsize as u64) / 1024;
            return tmpfs::TmpfsMount {
                mountpoint: mountpoint.to_string(),
                used_kb: total_kb.saturating_sub(free_kb),
                total_kb,
            };
        }
    }
    tmpfs::TmpfsMount {
        mountpoint: mountpoint.to_string(),
        used_kb: 0,
        total_kb: 0,
    }
}

/// cgroup процессов, которых мы не видим в своём дереве. PSS берём как оценку:
/// измерить такой cgroup нечем, но назвать его обязаны — иначе «без потерь» врёт.
fn cgroup_blind_spots(owners: &Owners) -> Vec<cgroup::BlindSpot> {
    let procs: Vec<(&str, u64)> = owners
        .processes
        .iter()
        .map(|p| (p.cgroup.as_str(), p.pss_kb))
        .collect();
    cgroup::blind_spots(&owners.cgroups, &procs)
}

pub fn snapshot() -> anyhow::Result<Snapshot> {
    let mi = meminfo::read()?;
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    let owners = collect_owners(&mounts);
    let blind_spots = cgroup_blind_spots(&owners);
    let memory_pressure = psi::read_memory();
    Ok(Snapshot {
        balance: measure(&mi),
        slices: kernel::slices(&mi),
        owners,
        blind_spots,
        availability: probe_availability(&mounts),
        risk: risk::assess(&mi, risk::read_overcommit_strict(), memory_pressure),
        memory_pressure,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_measure_satisfies_identity_exactly() {
        let mi = meminfo::read().unwrap();
        let b = measure(&mi);
        assert!(b.used_kb > 0);
        assert_eq!(b.used_kb as i64 - b.modelled_kb as i64, b.unaccounted_kb);
    }

    #[test]
    fn test_measured_model_dominates_used_on_live_system() {
        let mi = meminfo::read().unwrap();
        let b = measure(&mi);
        // Модель обязана объяснять бо́льшую часть: иначе реестр слеп, как free.
        assert!(
            b.modelled_kb * 4 > b.used_kb * 3,
            "modelled={} used={}",
            b.modelled_kb,
            b.used_kb
        );
    }

    #[test]
    fn test_file_only_is_cached_minus_shmem_not_cached() {
        let mi = meminfo::parse("Cached: 900 kB\nShmem: 700 kB\n");
        let b = measure(&mi);
        assert_eq!(b.file_only_kb, Some(200));
        assert_eq!(b.shmem_kb, Some(700));
    }

    #[test]
    fn test_cgroup_mount_writable_reads_ro_flag() {
        assert!(!cgroup_mount_writable(
            "cgroup2 /sys/fs/cgroup cgroup2 ro,seclabel 0 0"
        ));
        assert!(cgroup_mount_writable(
            "cgroup2 /sys/fs/cgroup cgroup2 rw,seclabel 0 0"
        ));
        assert!(!cgroup_mount_writable("proc /proc proc rw 0 0"));
    }

    #[test]
    fn test_sysv_absence_is_distinguished_from_unreadable() {
        let o = collect_owners(&std::fs::read_to_string("/proc/mounts").unwrap());
        if o.sysv_unavailable {
            assert!(
                o.sysv.is_empty(),
                "недоступный источник не должен притворяться пустым"
            );
        }
    }

    #[test]
    fn test_owners_include_processes_with_nonzero_pss() {
        let o = collect_owners(&std::fs::read_to_string("/proc/mounts").unwrap());
        assert!(
            o.processes.iter().any(|p| p.pss_kb > 0),
            "PSS обязан читаться"
        );
    }

    /// Главная задача — namespaces: память, невидимая в `/proc`, обязана быть видна здесь.
    #[test]
    fn test_owners_include_cgroup_plane() {
        let o = collect_owners(&std::fs::read_to_string("/proc/mounts").unwrap());
        assert!(
            o.cgroups.iter().any(|c| c.current_kb > 0),
            "cgroup-плоскость пуста — namespaces не учтены"
        );
    }

    /// Слепые зоны обязана порождать сама реальность, а не наша фантазия.
    #[test]
    fn test_live_snapshot_blind_spots_are_truly_unmeasurable() {
        let s = snapshot().unwrap();
        assert!(
            !s.blind_spots.iter().any(|b| b.path == "/"),
            "корень иерархии измерим — называть его слепой зоной нельзя"
        );
        for b in &s.blind_spots {
            let full = cgroup::parse_proc_cgroup(&b.path).mount_point();
            assert!(
                b.deleted || !std::path::Path::new(&full).is_dir(),
                "{b:?} измерим — называть его слепой зоной нельзя"
            );
            assert!(b.processes > 0 && !b.path.is_empty(), "{b:?}");
        }
        // Потерять процесс с удалённым cgroup — значит соврать про «без потерь».
        let ghosts = s
            .owners
            .processes
            .iter()
            .filter(|p| p.cgroup.ends_with(" (deleted)"))
            .count();
        let listed: usize = s
            .blind_spots
            .iter()
            .filter(|b| b.deleted)
            .map(|b| b.processes)
            .sum();
        assert_eq!(ghosts, listed, "учёт удалённых cgroup неполон");
    }
}
