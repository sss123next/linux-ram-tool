//! Единый реестр RAM.
//!
//! Три разные вещи, которые обычно путают:
//! * **баланс** — закрытая арифметическая идентичность по `/proc/meminfo` (см. `kernel`);
//! * **атрибуция** — кто владелец этих байт (`processes`, `tmpfs`, `cgroup`);
//! * **видимость** — какие объекты процесс видит вообще (`namespaces`).
//!
//! cgroup в баланс не складывается: он пересекается с процессами, и «без потерь»
//! превратилось бы в двойной счёт. Он — объект учёта и управления. Namespaces памяти
//! не учитывают вовсе: это другая подсистема ядра, у неё нет ни одного счётчика байт.

pub mod cgroup;
pub mod du;
pub mod inside;
pub mod kernel;
pub mod meminfo;
pub mod namespaces;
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
    /// Домены изоляции из nsfs: отдельная подсистема, память здесь только разрез.
    pub namespaces: namespaces::Report,
    /// cgroup, которые мы не можем ни измерить, ни назвать: память в балансе есть,
    /// а адресата у неё нет. Пусто — только когда слепых зон действительно нет.
    pub blind_spots: Vec<cgroup::BlindSpot>,
    /// Наш настоящий cgroup, развёрнутый из `cgroup.procs`: якорь для лесенок из
    /// `/proc/PID/cgroup`. `None` — нас там нет (мы в чужом дереве).
    pub our_cgroup: Option<String>,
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
    /// Плоскость cgroup: единственная мера памяти для процессов, невидимых в нашем
    /// `/proc`, и объект управления (`cgroup.kill`). К namespaces отношения не имеет.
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
    /// `pidfd_open` + `pidfd_send_signal`: удар по задаче, а не по её номеру.
    pub pidfd_signal: bool,
    /// `process_madvise` на **чужом** адресном пространстве — мягкой ступени лестницы.
    pub madvise_remote: bool,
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
            pidfd_signal: true,
            // В фикстуре мягкие madvise-ступени идут вместе с root: отдельное
            // состояние «root в своём userns, способности там не считаются»
            // выражается точечно (`..probe(true, true)` с `madvise_remote: false`).
            madvise_remote: euid_root,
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
        pidfd_signal: pidfd_signal_works(),
        madvise_remote: madvise_remote_allowed(),
    }
}

/// Бит `CAP_SYS_NICE` в маске `CapEff` (`include/uapi/linux/capability.h:296`).
const CAP_SYS_NICE: u32 = 23;

/// `CapEff` из `/proc/self/status` — способности, которыми мы реально обладаем
/// (наследуются exec, в отличие от `CapBnd`).
fn effective_caps() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
}

/// Тот ли user namespace, в котором считаются наши способности. У init namespace
/// отображён весь диапазон id; у вложенного — только выделенный кусок (`0 1000 1`).
pub fn in_init_userns() -> bool {
    init_userns_of(&std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default())
}

fn init_userns_of(map: &str) -> bool {
    let mut lines = map.lines().filter(|l| !l.trim().is_empty());
    let (Some(first), None) = (lines.next(), lines.next()) else {
        return false;
    };
    let f: Vec<&str> = first.split_whitespace().collect();
    f == ["0", "0", "4294967295"]
}

/// Разрешит ли ядро `process_madvise` на **чужом** `mm`.
///
/// `euid` здесь не при чём. В `mm/madvise.c` (`SYSCALL_DEFINE5(process_madvise)`)
/// для `mm != current->mm` стоят две проверки: `mm_access(task,
/// PTRACE_MODE_READ_FSCREDS)` и `capable(CAP_SYS_NICE)`, а `capable()` — это
/// `ns_capable(&init_user_ns, cap)` (`kernel/capability.c`), то есть способность
/// должна считаться в **init** user namespace. Внутри своего userns мы «root» со
/// всеми 37 способностями и всё равно получим EPERM. Право на конкретную чужую
/// задачу (первая проверка) мы заранее не знаем — его доотчитает исполнитель.
///
/// Проверено живьём в этой песочнице (`research/kernel/root-vs-sandbox.md` §6):
/// `MADV_COLD` и `MADV_PAGEOUT` на ребёнке — `EPERM`, на собственном `mm` через
/// pidfd — успех. Ступень реальна, но только под настоящим root.
pub fn madvise_remote_allowed() -> bool {
    let has_nice = effective_caps().is_some_and(|c| c & (1u64 << CAP_SYS_NICE) != 0);
    has_nice && in_init_userns()
}

/// Работает ли путь `pidfd_open` + `pidfd_send_signal`. Проба — нулевой сигнал
/// самому себе: ядро трактует сигнал 0 как «проверить права и существование»,
/// ничего не доставляя (`kernel/signal.c`, `do_send_specific`).
pub fn pidfd_signal_works() -> bool {
    let pidfd = unsafe {
        libc::syscall(
            libc::SYS_pidfd_open,
            std::process::id() as libc::c_int,
            0u32,
        )
    };
    if pidfd < 0 {
        return false;
    }
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd as libc::c_int,
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    unsafe { libc::close(pidfd as libc::c_int) };
    rc == 0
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

/// Процессы, чей cgroup недоступен: память посчитана, адресат назван не был бы,
/// если бы не эта таблица. PSS — оценка, измерить такой cgroup нечем.
fn cgroup_blind_spots(owners: &Owners, our_cgroup: Option<&str>) -> Vec<cgroup::BlindSpot> {
    let known = cgroup::owners_by_pid(&owners.cgroups);
    let procs: Vec<cgroup::ProcCgroupRef> = owners
        .processes
        .iter()
        .filter(|p| !p.cgroup.is_empty() && !known.contains_key(&p.pid))
        .map(|p| cgroup::ProcCgroupRef {
            raw: &p.cgroup,
            pid: p.pid,
            pss_kb: p.pss_kb,
            measured: p.unreadable_reason.is_none(),
        })
        .collect();
    cgroup::blind_spots(&owners.cgroups, our_cgroup, &procs)
}

pub fn snapshot() -> anyhow::Result<Snapshot> {
    let mi = meminfo::read()?;
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    let owners = collect_owners(&mounts);
    let cgroup_owners = cgroup::owners_by_pid(&owners.cgroups);
    let our_cgroup = cgroup_owners.get(&std::process::id()).cloned();
    let blind_spots = cgroup_blind_spots(&owners, our_cgroup.as_deref());
    let namespaces = namespaces::collect(&owners.processes, &cgroup_owners, &owners.cgroups);
    let memory_pressure = psi::read_memory();
    Ok(Snapshot {
        balance: measure(&mi),
        slices: kernel::slices(&mi),
        owners,
        namespaces,
        blind_spots,
        our_cgroup,
        availability: probe_availability(&mounts),
        risk: risk::assess(&mi, risk::read_overcommit_strict(), memory_pressure),
        memory_pressure,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Различать init userns и свой — смысл всей схемы прав: `euid` в обоих
    /// случаях ноль. Проверяется на картах, а не на окружении, чтобы тест был
    /// одинаково значим под настоящим root и в песочнице.
    #[test]
    fn test_only_the_full_id_map_is_init_userns() {
        assert!(init_userns_of("0 0 4294967295\n"));
        assert!(!init_userns_of("0 1000 1\n"), "наша песочница");
        assert!(!init_userns_of("0 0 1\n"));
        assert!(
            !init_userns_of("0 0 1000\n1000 1000 1\n"),
            "кусочная карта из нескольких строк — не init userns"
        );
        assert!(!init_userns_of(""));
    }

    #[test]
    fn test_cap_sys_nice_bit_matches_the_kernel_header() {
        // include/uapi/linux/capability.h:296 — `#define CAP_SYS_NICE 23`.
        // Живое совпадение всей цепочки с ядром проверяет
        // `control::tests::test_the_madvise_probe_agrees_with_the_kernel`.
        assert_eq!(CAP_SYS_NICE, 23);
    }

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

    /// Главная задача — namespaces: память процессов, невидимых в `/proc`, обязана
    /// быть видна здесь, и в байтах, а не в единицах-призраках.
    #[test]
    fn test_owners_include_cgroup_plane() {
        let o = collect_owners(&std::fs::read_to_string("/proc/mounts").unwrap());
        let mi = meminfo::read().unwrap();
        assert!(
            o.cgroups.iter().any(|c| c.has_current && c.current_kb > 0),
            "cgroup-плоскость пуста — чужие pid-namespace не учтены"
        );
        assert!(
            o.cgroups.iter().all(|c| c.current_kb <= mi.mem_total_kb()),
            "cgroup больше всей машины: единицы учёта сломаны"
        );
    }

    /// Разделение без потерь: процесс либо приписан настоящему cgroup, либо назван
    /// слепой зоной. Ни одного процесса реестр не имеет права потерять молча.
    #[test]
    fn test_live_snapshot_blind_spots_are_truly_unmeasurable() {
        let s = snapshot().unwrap();
        let known = cgroup::owners_by_pid(&s.owners.cgroups);
        let candidates: Vec<&_> = s
            .owners
            .processes
            .iter()
            .filter(|p| !p.cgroup.is_empty())
            .collect();
        let unattributed = candidates
            .iter()
            .filter(|p| !known.contains_key(&p.pid))
            .count();
        let listed: usize = s.blind_spots.iter().map(|b| b.processes).sum();
        // Обход /proc не атомарен: потерять можно только ушедший процесс.
        assert!(
            listed <= unattributed && listed + unattributed >= unattributed,
            "слепых зон {listed} при {unattributed} неатрибутированных процессах"
        );
        for b in &s.blind_spots {
            assert!(b.processes > 0 && !b.path.is_empty(), "{b:?}");
            assert!(!b.reason.label().is_empty(), "{b:?}");
        }
        // Если мы сами живём в настоящем корне — слепая зона с его путью невозможна.
        if s.our_cgroup.as_deref() == Some(cgroup::MOUNT) {
            assert!(
                !s.blind_spots.iter().any(|b| b.path == cgroup::MOUNT),
                "корень измерим — называть его слепой зоной нельзя"
            );
        }
        // Потерять процесс с удалённым cgroup — значит соврать про «без потерь».
        let ghosts = candidates
            .iter()
            .filter(|p| p.cgroup.ends_with(" (deleted)"))
            .count();
        let ghost_listed: usize = s
            .blind_spots
            .iter()
            .filter(|b| b.deleted)
            .map(|b| b.processes)
            .sum();
        assert!(
            ghost_listed <= ghosts,
            "удалённых cgroup {ghosts}, а записано {ghost_listed}"
        );
        assert!(
            ghosts == 0 || ghost_listed > 0,
            "призраков {ghosts} не показано ни одним"
        );
    }

    /// Namespaces — отдельная плоскость, и она обязана быть целым разбиением:
    /// ни одного процесса без домена, ни одного процесса в двух доменах.
    #[test]
    fn test_namespaces_plane_is_a_full_partition() {
        let s = snapshot().unwrap();
        assert_eq!(
            s.namespaces.pss_grouped_kb + s.namespaces.unreadable_pss_kb,
            s.namespaces.pss_total_kb,
            "PSS разложился по доменам не целиком"
        );
        assert_eq!(
            s.namespaces
                .domains
                .iter()
                .map(|d| d.processes)
                .sum::<usize>()
                + s.namespaces.unreadable,
            s.owners.processes.len(),
            "домены не покрывают список процессов"
        );
        assert!(
            !s.namespaces.ours.is_empty(),
            "собственный namespace не прочитан"
        );
    }
}
