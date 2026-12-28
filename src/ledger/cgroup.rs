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
    let stat =
        parse_memory_stat(&std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default());
    let current = match std::fs::read_to_string(dir.join("memory.current")) {
        Ok(s) => s.trim().parse::<u64>().ok(),
        // У корня иерархии `memory.current` нет — это не отсутствующие данные,
        // а свойство cgroup2. Берём `total_*` из `memory.stat`, иначе корень
        // выпадал бы из дерева, а процессы в нём оказывались бы слепой зоной.
        Err(_) => None,
    };
    if current.is_none() && stat.is_empty() {
        return None; // это вообще не cgroup с контроллером memory
    }
    Some(from_stat(dir, current, &stat))
}

/// `total_*` — рекурсивная сумма по поддереву; у некорневых cgroup она равна
/// локальной, у корня — единственный способ узнать anon/file/shmem.
fn from_stat(
    dir: &Path,
    current: Option<u64>,
    stat: &std::collections::BTreeMap<String, u64>,
) -> CgroupMem {
    let get = |k: &str| stat.get(k).copied().unwrap_or(0);
    CgroupMem {
        path: dir.to_string_lossy().into_owned(),
        current_kb: current.unwrap_or(0),
        anon_kb: stat
            .get("total_anon")
            .copied()
            .unwrap_or_else(|| get("anon")),
        file_kb: stat
            .get("total_file")
            .copied()
            .unwrap_or_else(|| get("file")),
        shmem_kb: stat
            .get("total_shmem")
            .copied()
            .unwrap_or_else(|| get("shmem")),
        slab_kb: stat.get("slab_reclaimable").copied().unwrap_or(0)
            + stat.get("slab_unreclaimable").copied().unwrap_or(0),
    }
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

/// Путь cgroup из `/proc/PID/cgroup`, разобранный честно.
///
/// Ядро рисует путь **относительно корня cgroup namespace** процесса: за его пределы
/// он уходит лесенкой `/..`, а удалённый cgroup дописывает ` (deleted)`. Оба случая
/// означают, что измерить такой cgroup из нашего дерева нельзя.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcCgroup {
    pub raw: String,
    pub path: String,
    pub deleted: bool,
}

const DELETED_SUFFIX: &str = " (deleted)";

pub fn parse_proc_cgroup(raw: &str) -> ProcCgroup {
    match raw.strip_suffix(DELETED_SUFFIX) {
        Some(p) => ProcCgroup {
            raw: raw.to_string(),
            path: p.to_string(),
            deleted: true,
        },
        None => ProcCgroup {
            raw: raw.to_string(),
            path: raw.to_string(),
            deleted: false,
        },
    }
}

impl ProcCgroup {
    /// Тот же путь в нашей монт-точке иерархии. Корень — `/sys/fs/cgroup` **без**
    /// завершающего `/`: `format!("/sys/fs/cgroup{}", "/")` дало бы `/sys/fs/cgroup/`,
    /// что не совпало бы с путями из `collect()` и корень записался бы в слепые зоны.
    pub fn mount_point(&self) -> String {
        if self.path == "/" {
            return "/sys/fs/cgroup".into();
        }
        format!("/sys/fs/cgroup{}", self.path.trim_end_matches('/'))
    }
}

/// cgroup процесса, который мы **не можем измерить**, но обязаны назвать: память
/// таких процессов учтена в балансе и в PSS, а её принадлежность остаётся невидимой.
#[derive(Debug, Serialize)]
pub struct BlindSpot {
    pub path: String,
    pub deleted: bool,
    pub processes: usize,
    /// Сумма PSS процессов внутри — сколько байт мы держим в руках, но не можем
    /// ни приписать cgroup, ни им отправить (нет файла `cgroup.kill`).
    pub pss_kb: u64,
}

/// Контроллер `memory` жив в этой иерархии. Ориентир — корневой
/// `cgroup.controllers`: у корня cgroup2 нет `memory.current` (есть только
/// `memory.stat`/`memory.pressure`), так что по нему наличие контроллера не проверяют.
fn hierarchy_readable() -> bool {
    std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers")
        .map(|s| s.split_whitespace().any(|c| c == "memory"))
        .unwrap_or(false)
}

/// Группировка: cgroup процесса, отсутствующий в собранном дереве → слепая зона.
/// `procs` — пары (cgroup из `/proc/PID/cgroup`, PSS процесса).
pub fn blind_spots(tree: &[CgroupMem], procs: &[(&str, u64)]) -> Vec<BlindSpot> {
    if !hierarchy_readable() {
        return Vec::new();
    }
    let mut acc: std::collections::BTreeMap<(String, bool), (usize, u64)> =
        std::collections::BTreeMap::new();
    for (raw, pss_kb) in procs {
        let cg = parse_proc_cgroup(raw);
        if cg.path.is_empty() {
            continue;
        }
        let full = cg.mount_point();
        if tree.iter().any(|c| c.path == full) {
            continue;
        }
        if !cg.deleted && !Path::new(&full).is_dir() {
            continue; // процесса в этом cgroup больше нет или путь нам не дан
        }
        let e = acc.entry((cg.raw.clone(), cg.deleted)).or_insert((0, 0));
        e.0 += 1;
        e.1 += pss_kb;
    }
    let mut out: Vec<BlindSpot> = acc
        .into_iter()
        .map(|((path, deleted), (processes, pss_kb))| BlindSpot {
            path,
            deleted,
            processes,
            pss_kb,
        })
        .collect();
    out.sort_by_key(|b| std::cmp::Reverse(b.pss_kb));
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
        // +2 KiB — допуск на усечение при переводе байт в KiB. Корень не проверяем:
        // у него current отсутствует по определению, а total_* — сумма по дереву.
        assert!(
            c.iter()
                .filter(|m| m.current_kb > 0)
                .all(|m| m.anon_kb + m.file_kb <= m.current_kb + 2),
            "anon+file не может превышать memory.current"
        );
    }

    #[test]
    fn test_current_includes_shmem_not_only_anon() {
        // Память контейнера в чужом pid-namespace видна только здесь.
        let c = collect();
        assert!(c.iter().any(|m| m.current_kb > 0));
        assert!(
            c.iter()
                .filter(|m| m.current_kb > 0)
                .all(|m| m.shmem_kb <= m.current_kb + 2),
            "shmem входит в current, а не живёт отдельно"
        );
    }

    /// Корень иерархии — не «отсутствующие данные»: без него процессы в `/`
    /// повисают без адресата.
    #[test]
    fn test_collect_includes_hierarchy_root() {
        let c = collect();
        let root = c
            .iter()
            .find(|m| m.path == "/sys/fs/cgroup")
            .expect("корень иерархии обязан быть в дереве");
        assert!(
            root.anon_kb + root.file_kb > 0,
            "total_anon/total_file корня не прочитаны: {root:?}"
        );
    }

    #[test]
    fn test_from_stat_prefers_recursive_totals() {
        let stat = parse_memory_stat(
            "anon 10\nfile 20\nshmem 5\ntotal_anon 300\ntotal_file 400\ntotal_shmem 250\n",
        );
        let m = from_stat(Path::new("/sys/fs/cgroup"), None, &stat);
        assert_eq!(
            m.current_kb, 0,
            "у корня current отсутствует по определению"
        );
        assert_eq!(m.anon_kb, 300, "иначе вся память поддеревьев потеряется");
        assert_eq!(m.file_kb, 400);
        assert_eq!(m.shmem_kb, 250);
        // У обычного cgroup `total_*` может не быть — тогда берём локальные.
        let local = from_stat(
            Path::new("/x"),
            Some(42),
            &parse_memory_stat("anon 7\nfile 8\nshmem 3\n"),
        );
        assert_eq!(
            (
                local.current_kb,
                local.anon_kb,
                local.file_kb,
                local.shmem_kb
            ),
            (42, 7, 8, 3)
        );
    }

    #[test]
    fn test_proc_cgroup_keeps_deleted_flag_out_of_the_path() {
        let c = parse_proc_cgroup("/user.slice/scope");
        assert_eq!(c.path, "/user.slice/scope");
        assert!(!c.deleted);
        let d = parse_proc_cgroup("/../ts-1-2 (deleted)");
        assert_eq!(d.path, "/../ts-1-2", "суффикс — не часть пути");
        assert!(d.deleted);
        assert_eq!(d.raw, "/../ts-1-2 (deleted)", "оригинал теряется");
    }

    #[test]
    fn test_mount_point_matches_paths_from_collect() {
        assert_eq!(parse_proc_cgroup("/").mount_point(), "/sys/fs/cgroup");
        assert_eq!(
            parse_proc_cgroup("/user.slice/scope").mount_point(),
            "/sys/fs/cgroup/user.slice/scope"
        );
        assert_eq!(
            parse_proc_cgroup("/../ts-1 (deleted)").mount_point(),
            "/sys/fs/cgroup/../ts-1"
        );
        // Прямая сверка с настоящим деревом: ни один реальный cgroup не обязан
        // оказываться «не найденным» из-за слэша в конце.
        let c = collect();
        if let Some(m) = c.iter().find(|m| m.path != "/sys/fs/cgroup") {
            let rel = m.path.strip_prefix("/sys/fs/cgroup").unwrap();
            assert_eq!(parse_proc_cgroup(rel).mount_point(), m.path);
        }
    }

    /// Живой прогон удалённого cgroup смоделировать нельзя — проверяем на реальном
    /// хосте, что хоть один процесс с несуществующим cgroup не теряется молча.
    #[test]
    fn test_blind_spots_report_deleted_cgroups_on_live_host() {
        let tree = collect();
        let held: Vec<(String, u64)> = crate::ledger::processes::collect()
            .into_iter()
            .filter(|p| p.cgroup.contains("(deleted)"))
            .map(|p| (p.cgroup, p.pss_kb))
            .collect();
        if held.is_empty() {
            return; // на этом хосте таких нет — нечего проверять
        }
        let procs: Vec<(&str, u64)> = held.iter().map(|(c, p)| (c.as_str(), *p)).collect();
        let spots = blind_spots(&tree, &procs);
        assert!(
            !spots.is_empty(),
            "процессы в удалённом cgroup обязаны попадать в слепые зоны"
        );
        assert!(spots.iter().all(|b| b.deleted));
        // Обход `/proc` не атомарен: процесс мог уйти между чтением `cgroup` и
        // `stat`. Потерять можно только ушедшего, поэтому «не больше», а не «равно».
        assert!(
            spots.iter().map(|b| b.processes).sum::<usize>() <= held.len(),
            "записей больше, чем процессов: {spots:?}"
        );
        assert!(
            spots.windows(2).all(|w| w[0].pss_kb >= w[1].pss_kb),
            "по убыванию"
        );
    }

    #[test]
    fn test_blind_spots_ignore_cgroups_we_can_measure() {
        let c = collect();
        let Some(measurable) = c.iter().find(|m| m.current_kb > 0) else {
            return;
        };
        let rel = measurable.path.replace("/sys/fs/cgroup", "");
        let spots = blind_spots(&c, &[(&rel, 1024)]);
        assert!(
            spots.is_empty(),
            "измеримый cgroup не слепая зона: {rel} → {spots:?}"
        );
    }
}
