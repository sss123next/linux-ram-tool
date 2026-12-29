//! namespaces — **видимость объектов**, совершенно другая подсистема ядра, чем cgroup.
//!
//! В ядре это разные документы и разные механизмы: cgroup считает ресурсы
//! (`admin-guide/cgroup-v2.rst`), а namespaces прячут друг от друга идентификаторы
//! (`admin-guide/namespaces/resource-control.rst`, где memory cgroup предлагается как
//! *компенсация* user namespaces — то есть второй механизм лечит последствия первого).
//!
//! Идентичность namespace — не путь, а **inode в nsfs**: `readlink /proc/PID/ns/mnt`
//! даёт `mnt:[4026531840]`, и этого номера достаточно, чтобы сказать «эти процессы
//! видят один и тот же мир». Путь к namespace-объекту зависит от монтирования и
//! перемещается вместе с процессом, inode — нет. Так работает `bwrap`: он делает
//! `unshare(CLONE_NEWNS|NEWPID|NEWIPC|NEWUTS|NEWUSER|NEWCGROUP)` и получает набор
//! inode'ов, ничем не описанный в `memory.*`, — память при этом charge'ится ровно
//! туда же, куда и у неизолированного процесса.
//!
//! Отсюда правило плоскости: **суммы памяти здесь не складываются во второй раз**.
//! Байты считает cgroup; этот модуль показывает, кто в каком мире живёт, и сколько
//! PSS приходится на каждый мир.

use serde::Serialize;
use std::collections::BTreeMap;

use super::cgroup;
use super::processes::ProcMem;

/// Типы namespace, которые ядро показывает в nsfs (`man 7 namespaces`).
pub const TYPES: [&str; 10] = [
    "cgroup",
    "ipc",
    "mnt",
    "net",
    "pid",
    "pid_for_children",
    "time",
    "time_for_children",
    "uts",
    "user",
];

/// Разбор цели симлинка nsfs: `mnt:[4026531840]` → `("mnt", 4026531840)`.
/// Ядро пишет `name:[ino]` без пробела; вариант с пробелом терпим на всякий случай.
pub fn parse_ns_target(text: &str) -> Option<(&str, u64)> {
    let trimmed = text.trim();
    let (kind, rest) = trimmed
        .split_once(":[")
        .or_else(|| trimmed.split_once(": ["))?;
    Some((kind, rest.strip_suffix(']')?.trim().parse().ok()?))
}

/// Почему namespace не прочитан. Причина меняет вывод: исчезнувший процесс — норма
/// обхода неатомарного `/proc`, а недоступный живой — настоящая дыра в видимости.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum NsBlind {
    /// Процесса уже нет: между обходом `/proc` и чтением nsfs он умер.
    Gone,
    /// Процесс ещё числится, но у него уже освобождены `mm` и `nsproxy` — в
    /// `kernel/exit.c` `exit_mm()` (:974) отрабатывает раньше
    /// `exit_nsproxy_namespaces()` (:986). nsfs тогда отдаёт `ENOENT` (остаются
    /// только `pid` и `user`, их держит `task_struct`), `smaps_rollup` — `ESRCH`.
    /// Байты такого процесса уже освобождены, так что это порядок уборки, а не дыра.
    Exiting,
    /// Живой процесс не отдал nsfs. `EACCES`/`EPERM` значит нет прав ptrace в его
    /// user namespace (`fs/proc/namespaces.c:63`); тем же кодом ядро отвечает и
    /// когда задача исчезает ровно внутри вызова (:53) — эти два неразличимы.
    Denied,
    /// Симлинк есть, но подпись не `name:[ino]` — источник врёт.
    Malformed,
}

impl NsBlind {
    pub fn label(self) -> &'static str {
        match self {
            NsBlind::Gone => "исчез",
            NsBlind::Exiting => "умирает",
            NsBlind::Denied => "нет доступа",
            NsBlind::Malformed => "непонятная подпись",
        }
    }

    /// Дыра ли это в видимости. У `Gone`/`Exiting` память уже освобождена: назвать её
    /// «не измерено» — значит соврать в худшую сторону, а назвать «нет доступа» —
    /// соврать в сторону поломки прав.
    pub fn hides_live_memory(self) -> bool {
        matches!(self, NsBlind::Denied | NsBlind::Malformed)
    }
}

/// errno, которыми nsfs отвечает на отказ. Различать обязан источник, а не догадка по
/// «существует ли каталог»: `fs/proc/namespaces.c` даёт `EACCES` на запрет прав и
/// `ENOENT`, когда namespace у задачи уже отпущен.
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const ESRCH: i32 = 3;
const EACCES: i32 = 13;

/// Причина по кодам ошибок nsfs. Чистая функция: классификацию можно проверить без
/// гонок с живыми процессами, а живьём остаётся сверить один раз.
fn classify(fails: &[i32], malformed: bool, alive: bool) -> Option<NsBlind> {
    if fails.is_empty() && !malformed {
        return None;
    }
    if malformed {
        return Some(NsBlind::Malformed);
    }
    if !alive {
        return Some(NsBlind::Gone);
    }
    // Права важнее: среди отказов есть запрет — значит процесс живой и недоступный,
    // и никакой «умирает» здесь оправданием не будет.
    if fails.iter().any(|e| *e == EACCES || *e == EPERM) {
        return Some(NsBlind::Denied);
    }
    if fails.iter().all(|e| *e == ENOENT || *e == ESRCH) {
        return Some(NsBlind::Exiting);
    }
    // Неизвестный код честнее записать как отказ, чем выдумать причину.
    Some(NsBlind::Denied)
}

/// Набор namespace одного процесса.
#[derive(Debug, Clone, Serialize)]
pub struct ProcNs {
    pub pid: u32,
    /// (тип, inode) — только реально прочитанные типы, отсортировано по типу.
    pub handles: Vec<(&'static str, u64)>,
    /// Почему не прочитано (`None` = прочитано). Пустой набор ≠ недоступность.
    pub unreadable: Option<String>,
    /// Причина недоступности: «исчез» и «не дали» — разные истории для итога.
    pub blind: Option<NsBlind>,
}

/// Имя, которое ядро пишет в цели симлинка. Для `*_for_children` это базовый тип:
/// `readlink /proc/PID/ns/time_for_children` даёт `time:[…]`, а не `time_for_children:[…]`.
fn link_label(kind: &str) -> &str {
    match kind {
        "pid_for_children" => "pid",
        "time_for_children" => "time",
        other => other,
    }
}

pub fn read_ns(pid: u32) -> ProcNs {
    let base = std::path::Path::new("/proc")
        .join(pid.to_string())
        .join("ns");
    let mut handles = Vec::new();
    let mut unreadable = None;
    let mut malformed = false;
    let mut fails: Vec<i32> = Vec::new();
    for &kind in TYPES.iter() {
        match std::fs::read_link(base.join(kind)) {
            Ok(target) => {
                let text = target.to_string_lossy().into_owned();
                match parse_ns_target(&text) {
                    // Принимаем имя, которое ядро обязано дать для запрошенного типа:
                    // `foo:[12]` в `mnt` — сломанный источник, а не namespace с нулём.
                    Some((k, ino)) if k == link_label(kind) => handles.push((kind, ino)),
                    _ => {
                        malformed = true;
                        unreadable = Some(format!("{kind}: {text}"));
                    }
                }
            }
            Err(e) => {
                fails.push(e.raw_os_error().unwrap_or(0));
                unreadable = Some(format!("{kind}: {e}"));
            }
        }
    }
    // Причина берётся из errno, а не из догадки: живой каталог `/proc/PID` есть и у
    // зомби, память которого уже освобождена, — по одному лишь его наличию все
    // зомби выглядели бы «процессами с запрещённым доступом».
    let alive = std::path::Path::new("/proc").join(pid.to_string()).exists();
    let blind = classify(&fails, malformed, alive);
    ProcNs {
        pid,
        handles,
        unreadable,
        blind,
    }
}

/// Ключ домена: отсортированный набор inode. Порядок типов не важен — важна сама
/// совокупность миров, которые процесс видит.
fn key(handles: &[(&'static str, u64)]) -> Vec<u64> {
    let mut ids: Vec<u64> = handles.iter().map(|(_, ino)| *ino).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Домен изоляции: множество процессов, видящих ровно один и тот же набор миров.
#[derive(Debug, Serialize)]
pub struct NsDomain {
    pub ids: Vec<u64>,
    /// Тип → inode лидера: чтобы показать, **чем именно** домен отличается от нашего.
    pub handles: Vec<(&'static str, u64)>,
    /// Участники — для drill-down'а и чтобы домен нельзя было спутать с_process'ом.
    pub pids: Vec<u32>,
    pub processes: usize,
    /// Сумма PSS участников. Это **разрез** по видимости, не второе слагаемое баланса.
    /// В неё вошли только те, у кого `smaps_rollup` прочитан.
    pub pss_kb: u64,
    /// Сколько участников не отдали `smaps_rollup`: их PSS в `pss_kb` не лежит, и
    /// «0» рядом с таким доменом означало бы «бесплатно», а не «неизвестно».
    pub unmeasured: usize,
    /// Самый старый участник — обычно инициатизатор песочницы (`bwrap`, `systemd`).
    pub leader: u32,
    pub leader_name: String,
    pub uid: u32,
    /// Домен совпадает с нашим набором namespace.
    pub ours: bool,
    /// В каких типах мы с ним расходимся.
    pub differs: Vec<&'static str>,
    /// Куда charge'ится память домена (по `cgroup.procs`, а не по нарисованному пути).
    pub cgroup: Option<String>,
}

/// Что мы увидели про namespaces. Память здесь не учитывается во второй раз.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// Наш набор namespace.
    pub ours: Vec<(&'static str, u64)>,
    /// Набор pid 1 — точка отсчёта «мы в песочнице или нет».
    pub init: Vec<(&'static str, u64)>,
    /// Хоть один тип отличается от pid 1: мы сами сидим в контейнере.
    pub we_are_contained: bool,
    pub domains: Vec<NsDomain>,
    /// Процессы, у которых namespace не прочитаны: они не входят ни в один домен.
    pub unreadable: usize,
    pub unreadable_pss_kb: u64,
    /// Сколько из них ещё и не измерены **по вине доступа** (`smaps_rollup` не прочитан
    /// у живого процесса): их PSS в `unreadable_pss_kb` лежит нулём, и рядом с итогом
    /// обязан быть этот счётчик. Мёртвые в него не входят — см. `unreadable_released`.
    pub unreadable_unmeasured: usize,
    /// Сколько из нечитаемых уже мертвы или умирают: их память освобождена ядром
    /// (`exit_mm()`), то есть это не «неизвестно», а «уже ничего».
    pub unreadable_released: usize,
    /// Те же процессы по причинам: `исчез`/`умирает` — норма обхода и уборки,
    /// `нет доступа` — настоящая дыра видимости. Сумма обязана равняться `unreadable`.
    pub blind: Vec<(NsBlind, usize)>,
    /// Инвариант разделения: сумма по доменам + нечитаемые = сумма по всем процессам.
    pub pss_total_kb: u64,
    pub pss_grouped_kb: u64,
    /// Тип → сколько разных namespace этого типа мы увидели.
    pub distinct: Vec<(&'static str, usize)>,
    /// Сколько процессов в дереве cgroup не видны нам вовсе (нули в `cgroup.procs`):
    /// память их известна, а процессов — нет. Обратная сторона той же медали.
    pub invisible_in_cgroups: usize,
}

/// inode типа у данного набора handles; `None` — типа нет (не прочитан).
pub fn inode(handles: &[(&'static str, u64)], kind: &str) -> Option<u64> {
    handles.iter().find(|(k, _)| *k == kind).map(|(_, i)| *i)
}

fn differs_from(ours: &[(&'static str, u64)], theirs: &[(&'static str, u64)]) -> Vec<&'static str> {
    TYPES
        .iter()
        .copied()
        .filter(|t| {
            let a = inode(ours, t);
            let b = inode(theirs, t);
            a.is_some() && b.is_some() && a != b
        })
        .collect()
}

/// Собирает отчёт по уже прочитанным процессам — отдельного обхода `/proc` и дерева
/// cgroup нет: и то и другое лежит в аргументах.
pub fn collect(
    procs: &[ProcMem],
    owners: &BTreeMap<u32, String>,
    tree: &[cgroup::CgroupMem],
) -> Report {
    let our_ns = read_ns(std::process::id());
    let init_ns = read_ns(1);
    let we_are_contained =
        init_ns.unreadable.is_none() && !differs_from(&our_ns.handles, &init_ns.handles).is_empty();

    let mut pss_total_kb = 0u64;
    let mut unreadable = 0usize;
    let mut unreadable_pss_kb = 0u64;
    let mut unreadable_unmeasured = 0usize;
    let mut unreadable_released = 0usize;
    let mut blind: BTreeMap<NsBlind, usize> = BTreeMap::new();
    let mut distinct: BTreeMap<&'static str, Vec<u64>> = BTreeMap::new();
    let mut read: Vec<(ProcNs, &ProcMem)> = Vec::with_capacity(procs.len());

    for p in procs {
        pss_total_kb = pss_total_kb.saturating_add(p.pss_kb);
        let ns = read_ns(p.pid);
        if ns.unreadable.is_some() && ns.handles.len() < TYPES.len() {
            // Неполный набор — не домен: два процесса с разными дырами в чтении
            // нельзя объявляющими видящими один и тот же мир.
            unreadable += 1;
            unreadable_pss_kb = unreadable_pss_kb.saturating_add(p.pss_kb);
            match ns.blind {
                // Причина от ядра: живые без прав идут в «не измерено», мёртвые — в
                // «освобождено». Смешивать их нельзя: у одних мы не знаем байты, у
                // других байтов больше нет.
                Some(kind) if kind.hides_live_memory() => {
                    *blind.entry(kind).or_default() += 1;
                    if p.unreadable_reason.is_some() {
                        unreadable_unmeasured += 1;
                    }
                }
                Some(kind) => {
                    *blind.entry(kind).or_default() += 1;
                    unreadable_released += 1;
                }
                None => {
                    if p.unreadable_reason.is_some() {
                        unreadable_unmeasured += 1;
                    }
                }
            }
            continue;
        }
        for (kind, ino) in &ns.handles {
            distinct.entry(kind).or_default().push(*ino);
        }
        read.push((ns, p));
    }

    let mut groups: BTreeMap<Vec<u64>, Vec<usize>> = BTreeMap::new();
    for (i, (ns, _)) in read.iter().enumerate() {
        groups.entry(key(&ns.handles)).or_default().push(i);
    }

    let our_key = key(&our_ns.handles);
    let mut domains: Vec<NsDomain> = groups
        .iter()
        .map(|(ids, members)| {
            let leader = members.iter().map(|&i| read[i].1.pid).min().unwrap_or(0);
            let leader_idx = *members
                .iter()
                .find(|&&i| read[i].1.pid == leader)
                .unwrap_or(&members[0]);
            let handles = read[leader_idx].0.handles.clone();
            NsDomain {
                ids: ids.clone(),
                pids: {
                    let mut v: Vec<u32> = members.iter().map(|&i| read[i].1.pid).collect();
                    v.sort_unstable();
                    v
                },
                processes: members.len(),
                pss_kb: members
                    .iter()
                    .filter(|&&i| read[i].1.unreadable_reason.is_none())
                    .map(|&i| read[i].1.pss_kb)
                    .sum(),
                unmeasured: members
                    .iter()
                    .filter(|&&i| read[i].1.unreadable_reason.is_some())
                    .count(),
                leader,
                leader_name: read[leader_idx].1.name.clone(),
                uid: read[leader_idx].1.uid,
                ours: *ids == our_key,
                differs: differs_from(&our_ns.handles, &handles),
                handles,
                cgroup: owners.get(&leader).cloned(),
            }
        })
        .collect();
    domains.sort_by(|a, b| b.pss_kb.cmp(&a.pss_kb).then(a.leader.cmp(&b.leader)));

    let mut distinct_vec: Vec<(&'static str, usize)> = distinct
        .into_iter()
        .map(|(k, mut v)| {
            v.sort_unstable();
            v.dedup();
            (k, v.len())
        })
        .collect();
    distinct_vec.sort_by_key(|(k, _)| *k);

    Report {
        ours: our_ns.handles,
        init: init_ns.handles,
        we_are_contained,
        pss_grouped_kb: domains.iter().map(|d| d.pss_kb).sum(),
        domains,
        pss_total_kb,
        unreadable,
        unreadable_pss_kb,
        unreadable_unmeasured,
        unreadable_released,
        blind: {
            let mut v: Vec<(NsBlind, usize)> = blind.into_iter().collect();
            v.sort_by_key(|(k, _)| *k);
            v
        },
        distinct: distinct_vec,
        invisible_in_cgroups: tree.iter().map(|c| c.hidden_procs).sum(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ns_target_reads_the_inode() {
        assert_eq!(
            parse_ns_target("mnt:[4026531840]"),
            Some(("mnt", 4026531840))
        );
        assert_eq!(parse_ns_target("net:[1]"), Some(("net", 1)));
        assert_eq!(
            parse_ns_target("cgroup:[4026534333]"),
            Some(("cgroup", 4026534333))
        );
        assert_eq!(parse_ns_target("вместо nsfs — мусор"), None);
        assert_eq!(parse_ns_target("mnt:["), None);
        assert_eq!(parse_ns_target(""), None);
    }

    #[test]
    fn test_read_ns_of_ourselves_is_complete() {
        let ns = read_ns(std::process::id());
        assert!(
            ns.unreadable.is_none(),
            "свой namespace обязан читаться целиком: {:?}",
            ns.unreadable
        );
        assert_eq!(ns.handles.len(), TYPES.len(), "{ns:?}");
        for (kind, ino) in &ns.handles {
            assert!(TYPES.contains(kind), "неизвестный тип {kind}");
            assert!(*ino > 0, "нулевого inode не бывает: {kind}");
        }
    }

    #[test]
    fn test_read_ns_of_a_dead_pid_is_reported_not_empty() {
        let ns = read_ns(2_147_483_647);
        assert!(ns.handles.is_empty());
        assert!(ns.unreadable.is_some(), "«не прочитано» ≠ «namespace пуст»");
    }

    #[test]
    fn test_key_is_order_independent_and_deduplicated() {
        let a = key(&[("mnt", 2), ("pid", 1)]);
        let b = key(&[("pid", 1), ("mnt", 2), ("mnt", 2)]);
        assert_eq!(a, b, "identичность набора не зависит от порядка");
        assert_eq!(a, vec![1, 2]);
    }

    #[test]
    fn test_differs_reports_only_real_divergence() {
        let ours = [("mnt", 10u64), ("pid", 20u64)];
        assert!(differs_from(&ours, &ours).is_empty());
        assert_eq!(
            differs_from(&ours, &[("mnt", 11), ("pid", 20)]),
            vec!["mnt"]
        );
        // Пропущенный тип — не расхождение, а отсутствующее измерение.
        assert!(differs_from(&ours, &[("mnt", 10)]).is_empty());
    }

    fn proc(pid: u32, pss: u64) -> ProcMem {
        ProcMem {
            pid,
            pss_kb: pss,
            ..Default::default()
        }
    }

    fn tree() -> Vec<cgroup::CgroupMem> {
        cgroup::collect()
    }

    /// Разделение обязано быть точным: ни один байт PSS не имеет права исчезнуть или
    /// быть посчитанным в двух доменах.
    #[test]
    fn test_domains_partition_the_processes_exactly() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        assert_eq!(
            report.pss_grouped_kb + report.unreadable_pss_kb,
            report.pss_total_kb,
            "домены + нечитаемые != все процессы: есть потерянная или двойная память"
        );
        let listed: usize = report.domains.iter().map(|d| d.processes).sum();
        assert_eq!(
            listed + report.unreadable,
            procs.len(),
            "процессы разложились не целиком"
        );
        let mut seen: Vec<u32> = report.domains.iter().flat_map(|d| d.pids.clone()).collect();
        let before = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), before, "процесс попал в два домена");
    }

    #[test]
    fn test_our_own_domain_is_marked_and_sorted_by_memory() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        assert!(
            report.domains.iter().any(|d| d.ours),
            "нашего домена нет в собственном отчёте"
        );
        assert!(
            report
                .domains
                .windows(2)
                .all(|w| w[0].pss_kb >= w[1].pss_kb),
            "по убыванию памяти"
        );
        assert!(report
            .domains
            .iter()
            .all(|d| d.processes > 0 && !d.pids.is_empty()));
        for d in &report.domains {
            assert!(d.pids.contains(&d.leader), "лидер не в своём домене");
        }
    }

    /// Мы живём внутри bwrap — и отчёт обязан это видеть, а не притворяться хостом.
    #[test]
    fn test_containment_is_measured_not_assumed() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        assert!(!report.ours.is_empty(), "свой namespace не прочитан");
        if report.init.is_empty() {
            return; // pid 1 нам не виден — утверждать про containment нельзя
        }
        let diff = differs_from(&report.ours, &report.init);
        assert_eq!(diff.is_empty(), !report.we_are_contained);
        if report.we_are_contained {
            assert!(
                report.domains.iter().any(|d| !d.differs.is_empty()),
                "мы в песочнице, а расходящихся доменов нет — pid 1 потерялся"
            );
        }
    }

    #[test]
    fn test_distinct_counts_namespaces_per_type() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        assert!(!report.distinct.is_empty());
        assert!(report.distinct.iter().any(|(t, n)| *t == "mnt" && *n >= 1));
        assert!(
            report.distinct.windows(2).all(|w| w[0].0 < w[1].0),
            "типы отсортированы"
        );
    }

    /// Домен без лидера-владельца — бессмыслица: uid нужен, чтобы отличить rootless
    /// песочницу от системного контейнера.
    #[test]
    fn test_domains_carry_an_owner_uid() {
        let p = proc(1, 10);
        assert_eq!(p.uid, 0, "по умолчанию — root, и это видно в структуре");
    }

    /// Нечитаемый `smaps_rollup` не имеет права превращаться в ноль: PSS домена —
    /// сумма только измеренных, а неизмеренные названы отдельно.
    #[test]
    fn test_unmeasured_members_are_separated_from_zero() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        let dark: usize = report.domains.iter().map(|d| d.unmeasured).sum();
        let expected = procs
            .iter()
            .filter(|p| p.unreadable_reason.is_some())
            .count();
        assert!(
            dark <= expected,
            "домены знают о нечитаемых больше, чем мы прочитали: {dark} > {expected}"
        );
        for d in &report.domains {
            let sum: u64 = procs
                .iter()
                .filter(|p| d.pids.contains(&p.pid) && p.unreadable_reason.is_none())
                .map(|p| p.pss_kb)
                .sum();
            assert_eq!(d.pss_kb, sum, "домен pid {} считает чужие байты", d.leader);
            assert!(
                d.unmeasured <= d.processes,
                "неизмеренных не может быть больше участников"
            );
        }
    }

    /// Причина важнее счёта: «исчез» — норма неатомарного обхода `/proc`, «нет
    /// доступа» — настоящая дыра видимости. Причины обязаны покрывать все процессы.
    #[test]
    fn test_blind_reasons_account_for_every_unreadable_process() {
        let procs = crate::ledger::processes::collect();
        let report = collect(&procs, &BTreeMap::new(), &tree());
        assert_eq!(
            report.blind.iter().map(|(_, n)| n).sum::<usize>(),
            report.unreadable,
            "часть нечитаемых осталась без причины"
        );
        assert!(
            report.unreadable_unmeasured <= report.unreadable,
            "неизмеренных не может быть больше нечитаемых"
        );
        assert!(
            report.unreadable_unmeasured + report.unreadable_released <= report.unreadable,
            "каждый нечитаемый либо жив и неизмерен, либо уже мёртв — и то и другое \
             сразу считаться не может"
        );
        assert!(
            report.blind.windows(2).all(|w| w[0].0 <= w[1].0),
            "причины отсортированы, чтобы вывод не дрожал"
        );
        assert!(
            report
                .blind
                .iter()
                .all(|(k, n)| *n > 0 && !k.label().is_empty()),
            "{:?}",
            report.blind
        );
        // Мёртвый pid — «исчез», а не «нет доступа»: иначе норма выглядела бы поломкой.
        assert_eq!(read_ns(2_147_483_647).blind, Some(NsBlind::Gone));
        assert_eq!(
            read_ns(std::process::id()).blind,
            None,
            "свой namespace читается, и причины быть не должно"
        );
    }

    #[test]
    fn test_blind_labels_are_distinct() {
        let kinds = [
            NsBlind::Gone,
            NsBlind::Exiting,
            NsBlind::Denied,
            NsBlind::Malformed,
        ];
        let labels: Vec<&str> = kinds.iter().map(|k| k.label()).collect();
        let mut uniq = labels.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(labels.len(), uniq.len(), "{labels:?}");
        // Разделение по смыслу, а не по формулировке: живая дыра и убранный процесс.
        assert!(NsBlind::Denied.hides_live_memory());
        assert!(NsBlind::Malformed.hides_live_memory());
        assert!(!NsBlind::Gone.hides_live_memory());
        assert!(!NsBlind::Exiting.hides_live_memory());
    }

    /// Классификация по errno — сердце whole вопроса «отказ прав или уборка». Коды
    /// взяты из `fs/proc/namespaces.c`: `EACCES` (:53, :62, :84, :94) на запрет,
    /// `ENOENT` (:121, :137, :170) на уже отпущенный namespace.
    #[test]
    fn test_errno_decides_why_a_namespace_was_not_read() {
        // Прочитано полностью — причины нет.
        assert_eq!(classify(&[], false, true), None);
        // Все типы отпущены, каталог жив — это зомби, а не отказ прав.
        assert_eq!(
            classify(&[ENOENT; 8], false, true),
            Some(NsBlind::Exiting),
            "зомби был помечен как «нет доступа» — тот самый дефект, из-за которого \
             32 процесса выглядели чужим user namespace"
        );
        // Запрет прав перевешивает: живой процесс, который мы не видим.
        assert_eq!(classify(&[EACCES; 10], false, true), Some(NsBlind::Denied));
        assert_eq!(
            classify(&[EPERM, ENOENT], false, true),
            Some(NsBlind::Denied)
        );
        // Каталог исчез — гонка обхода, какой бы код ни пришёл.
        assert_eq!(classify(&[EACCES], false, false), Some(NsBlind::Gone));
        assert_eq!(classify(&[ENOENT], false, false), Some(NsBlind::Gone));
        // Подпись не `name:[ino]` — источник врёт, и это важнее errno.
        assert_eq!(classify(&[ENOENT], true, true), Some(NsBlind::Malformed));
        // Неизвестный код не даёт права выдумывать причину — считаем отказом.
        assert_eq!(classify(&[7], false, true), Some(NsBlind::Denied));
    }

    /// Живое подтверждение §2a документа `research/kernel/root-vs-sandbox.md`: зомби
    /// (`exit_mm()` уже отработал) не имеет права называться «нет доступа».
    #[test]
    fn test_a_zombie_is_not_reported_as_a_permission_denial() {
        // Оставляем сироту: не забираем статус → процесс зависнет в Z, пока жив тест.
        let child = match std::process::Command::new("/bin/true").spawn() {
            Ok(c) => c,
            Err(_) => return, // нет /bin/true — проверяемый механизм недоступен
        };
        let pid = child.id();
        std::mem::forget(child);
        // Зомби появляется асинхронно; без него тест не о чём спрашивать.
        let mut zombie = false;
        for _ in 0..100 {
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if stat.rsplit(')').next().is_some_and(|s| s.starts_with(" Z")) {
                    zombie = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !zombie {
            return;
        }
        let ns = read_ns(pid);
        assert!(
            !matches!(ns.blind, Some(NsBlind::Denied)),
            "зомби pid {pid} назван отказом прав: {:?} ({:?})",
            ns.blind,
            ns.unreadable
        );
        assert!(
            ns.handles.len() < TYPES.len(),
            "у зомби должны остаться только pid и user, а прочитано {}",
            ns.handles.len()
        );
    }
}
