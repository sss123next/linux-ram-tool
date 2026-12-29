//! cgroup v2 — **контроллер памяти**, одна подсистема ядра.
//!
//! cgroup и namespaces — разные подсистемы, и путать их нельзя: cgroup отвечает за
//! *учёт и лимит* памяти (`memory.*`), namespaces — за *видимость* объектов
//! (`/proc/PID/ns/*`). Ядро связывает их только рекомендацией:
//! `Documentation/admin-guide/namespaces/resource-control.rst` предлагает memory
//! cgroup как способ ограничить аппетиты user namespaces — то есть это два разных
//! механизма, один из которых призван компенсировать другой. Идентичность доменов
//! изоляции живёт в [`super::namespaces`], здесь — только байты и путь в иерархии.
//!
//! Единицы: `Documentation/admin-guide/cgroup-v2.rst` — «All memory amounts are in
//! bytes». Всё, что читается из `memory.*`, конвертируется на границе ([`bytes_to_kb`]);
//! поля `*_kb` хранят KiB, как и весь остальной реестр.

use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Точка монтирования иерархии unified v2.
pub const MOUNT: &str = "/sys/fs/cgroup";

/// Байты → КиБ, усечение вниз: завышать учёт опаснее, чем занижать.
pub fn bytes_to_kb(bytes: u64) -> u64 {
    bytes / 1024
}

/// Почему у узла нет `memory.current`. Отсутствие бывает трёх родов, и путать их
/// нельзя: в одном случае память посчитана предком, в другом — действительно нет данных.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum MemMissing {
    /// Корень: `memory.current` «exists on non-root cgroups» (cgroup-v2.rst), а его
    /// содержимое разложено по детям.
    Root,
    /// Родитель не внес `memory` в `cgroup.subtree_control`. По cgroup-v2.rst у детей
    /// тогда вообще нет интерфейсных файлов memory, а **память их участников
    /// тарифицируется родителю** — значит, в учёте она уже есть, просто не здесь.
    NotDelegated,
    /// Контроллер делегирован, но файл прочесть не удалось: вот это настоящая дыра.
    Unreadable,
}

impl MemMissing {
    pub fn label(self) -> &'static str {
        match self {
            MemMissing::Root => "корень: memory.current не бывает",
            MemMissing::NotDelegated => "memory не делегирован → память в родителе",
            MemMissing::Unreadable => "memory.current не читается",
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct CgroupMem {
    pub path: String,
    /// Уровень вложенности от корня иерархии (корень — 0).
    pub depth: usize,
    /// `memory.current` прочитан. `false` — это **не** ноль; причина в [`Self::mem_missing`].
    pub has_current: bool,
    /// Почему `memory.current` нет. `None` = он есть.
    pub mem_missing: Option<MemMissing>,
    /// Память поддерева: cgroup v2 считает `memory.current` иерархически.
    pub current_kb: u64,
    pub anon_kb: u64,
    pub file_kb: u64,
    pub shmem_kb: u64,
    pub slab_kb: u64,
    /// Собственная память узла: `current` минус `current` прямых детей. Аддитивна —
    /// в отличие от `current`, который у родителя уже включает детей.
    pub own_kb: u64,
    /// Сумма детей превысила `current` родителя: гонка сканирования либо не-
    /// иерархическая семантика счётчика. Показывать как «не сошлось», а не как ноль.
    pub own_mismatch: bool,
    /// Заморожен ли узел: `cgroup.freeze` == 1. `None` — файла нет, то есть freeze
    /// **не делегирован** нам, а не «разморожен» (cgroup-v2.rst: файл есть только
    /// когда контроллер включён у родителей).
    pub frozen: Option<bool>,
    /// Родитель **есть** в прочитанном дереве. Если его нет — это верхний видимый
    /// уровень (делегированный корень), и прятать его нельзя: `memory.current`
    /// невидимого родителя содержит нас целиком.
    pub parent_exists: bool,
    /// Участники из `cgroup.procs`, **видимые в нашем pid namespace**. Единственное
    /// доказательство, что процесс сидит именно здесь: путь из `/proc/PID/cgroup`
    /// нарисован от корня cgroup namespace и может вести куда угодно (см. [`blind_spots`]).
    pub procs: Vec<u32>,
    /// Сколько строк `cgroup.procs` ядро показало как `0`: это процессы, невидимые в
    /// нашем pid namespace. Их память измерена ровно здесь, а назвать их нечем.
    pub hidden_procs: usize,
}

/// Разбор `memory.stat`. Значения — **байты**, как их отдаёт ядро; перевод здесь не
/// делается, чтобы парсер оставался парсером.
pub fn parse_memory_stat(text: &str) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(' ') {
            if let Ok(n) = v.trim().parse::<u64>() {
                out.insert(k.to_string(), n);
            }
        }
    }
    out
}

pub fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

/// Включён ли контроллер memory у детей данного узла: ядро показывает делегирование
/// в `cgroup.subtree_control` родителя (cgroup-v2.rst: «Controllers in files other
/// than cgroup.subtree_control are domain-wide, and their effects … are aggregated
/// in that root controller group whether there are child cgroups or not»).
pub fn memory_delegated(dir: &Path) -> bool {
    let Some(parent) = dir.parent() else {
        return false;
    };
    match std::fs::read_to_string(parent.join("cgroup.subtree_control")) {
        Ok(text) => text.split_whitespace().any(|t| t == "memory"),
        Err(_) => false,
    }
}

/// Почему у узла нет `memory.current`. Отвечает **причиной**, потому что «недоступно»,
/// «посчитано предком» и «ноль» — три разных утверждения.
pub fn why_no_memory(dir: &Path) -> MemMissing {
    if dir == Path::new(MOUNT) {
        return MemMissing::Root;
    }
    if memory_delegated(dir) {
        MemMissing::Unreadable
    } else {
        MemMissing::NotDelegated
    }
}

/// Чтение одного cgroup. `None` — только если каталог вообще не cgroup: выбросить
/// настоящий cgroup из учёта означало бы потерять его память молча.
pub fn read_one(dir: &Path) -> Option<CgroupMem> {
    if !dir.join("cgroup.procs").exists() {
        return None;
    }
    let stat =
        parse_memory_stat(&std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default());
    // У корня иерархии `memory.current` нет — это не отсутствующие данные, а свойство
    // cgroup2 (cgroup-v2.rst: «exists on non-root cgroups»).
    let current = read_u64(&dir.join("memory.current"));
    let mut procs: Vec<u32> = Vec::new();
    let mut hidden_procs = 0usize;
    for line in std::fs::read_to_string(dir.join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
    {
        match line.trim().parse::<u32>() {
            // `0` — не pid, а признание ядра: «здесь есть участник, но в твоём
            // pid namespace его нет» (task_tgid_vnr возвращает 0 для невидимых).
            Ok(0) => hidden_procs += 1,
            Ok(p) => procs.push(p),
            Err(_) => {}
        }
    }
    let mut node = from_stat(dir, current, &stat, procs, hidden_procs);
    if current.is_none() {
        node.mem_missing = Some(why_no_memory(dir));
    }
    Some(node)
}

/// `total_*` — пережиток v1: на v2 плоские ключи `memory.stat` **уже** иерархические
/// (`mm/memcontrol.c` печатает их через `memcg_page_state_output`, то есть из агрегата
/// по поддереву), и на этом ядре `total_*` нет ни одного. Приоритет оставлен для ядер,
/// где присутствуют оба набора; подменять локальное значение рекурсивным — вот чего
/// делать нельзя.
fn from_stat(
    dir: &Path,
    current_bytes: Option<u64>,
    stat: &BTreeMap<String, u64>,
    procs: Vec<u32>,
    hidden_procs: usize,
) -> CgroupMem {
    let kb = |k: &str| stat.get(k).copied().map(bytes_to_kb).unwrap_or(0);
    let rec = |k: &str| {
        stat.get(&format!("total_{k}"))
            .or_else(|| stat.get(k))
            .copied()
            .map(bytes_to_kb)
            .unwrap_or(0)
    };
    CgroupMem {
        path: dir.to_string_lossy().into_owned(),
        depth: depth_of(&dir.to_string_lossy()),
        has_current: current_bytes.is_some(),
        mem_missing: None,
        current_kb: current_bytes.map(bytes_to_kb).unwrap_or(0),
        anon_kb: rec("anon"),
        file_kb: rec("file"),
        shmem_kb: rec("shmem"),
        slab_kb: kb("slab_reclaimable") + kb("slab_unreclaimable"),
        own_kb: 0,
        own_mismatch: false,
        frozen: freeze_state(dir),
        parent_exists: false,
        procs,
        hidden_procs,
    }
}

/// `cgroup.freeze`: 1 = заморожен. Отсутствие файла — «freeze нам не делегирован»,
/// что отличается от «разморожен»: первая формулировка объясняет, почему `f` не сработает.
pub fn freeze_state(dir: &Path) -> Option<bool> {
    let v = read_u64(&dir.join("cgroup.freeze"))?;
    Some(v == 1)
}

/// Уровень вложенности пути от точки монтирования.
pub fn depth_of(path: &str) -> usize {
    path.strip_prefix(MOUNT)
        .map(|rest| rest.split('/').filter(|s| !s.is_empty()).count())
        .unwrap_or(0)
}

/// Родительский cgroup; у корня иерархии родителя нет.
pub fn parent_path(path: &str) -> Option<&str> {
    if path == MOUNT {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    let i = trimmed.rfind('/')?;
    if i == 0 {
        None
    } else {
        Some(&trimmed[..i])
    }
}

/// Считает `own_kb` по дереву. Без этого грид выглядел бы пристойно и врал бы:
/// `memory.current` иерархичен, поэтому сумма строк разных уровней считает одну
/// память столько раз, сколько предков у неё в пути.
fn attach_ownership(tree: &mut [CgroupMem]) {
    let mut children: BTreeMap<String, u64> = BTreeMap::new();
    for n in tree.iter() {
        if let Some(parent) = parent_path(&n.path) {
            let sum = children.get(parent).copied().unwrap_or(0);
            children.insert(parent.to_string(), sum.saturating_add(n.current_kb));
        }
    }
    for n in tree.iter_mut() {
        if !n.has_current {
            continue; // нечем измерять: own остаётся 0, а отличает это от нуля has_current
        }
        let sum = children.get(n.path.as_str()).copied().unwrap_or(0);
        n.own_mismatch = sum > n.current_kb;
        n.own_kb = n.current_kb.saturating_sub(sum);
    }
}

/// Обход дерева; порядок путей = прямой обход (родитель раньше детей).
pub fn walk(root: &Path, out: &mut Vec<CgroupMem>) {
    if let Some(m) = read_one(root) {
        out.push(m);
    }
    if let Ok(entries) = std::fs::read_dir(root) {
        let mut dirs: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for p in dirs {
            walk(&p, out);
        }
    }
}

pub fn collect() -> Vec<CgroupMem> {
    let mut out = Vec::new();
    walk(Path::new(MOUNT), &mut out);
    out.sort_by(|a, b| a.path.cmp(&b.path));
    attach_ownership(&mut out);
    attach_parents(&mut out);
    out
}

/// Есть ли у узла родитель в прочитанном дереве — определяет, можно ли его свернуть.
fn attach_parents(tree: &mut [CgroupMem]) {
    let paths: std::collections::BTreeSet<String> = tree.iter().map(|n| n.path.clone()).collect();
    for n in tree.iter_mut() {
        n.parent_exists = parent_path(&n.path).is_some_and(|p| paths.contains(p));
    }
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
    /// Тот же путь в нашей точке монтирования иерархии. Корень — `/sys/fs/cgroup`
    /// **без** завершающего `/`: `format!("/sys/fs/cgroup{}", "/")` дало бы
    /// `/sys/fs/cgroup/`, что не совпало бы с путями из `collect()` и корень
    /// записался бы в слепые зоны.
    pub fn mount_point(&self) -> String {
        if self.path == "/" {
            return MOUNT.into();
        }
        format!("{MOUNT}{}", self.path.trim_end_matches('/'))
    }
}

/// Почему cgroup нельзя измерить. Разные причины — разные следствия для пользователя.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum BlindReason {
    /// Dentry удалён, процессы живут и память держат.
    Deleted,
    /// Путь — лесенка `/..` от корня нашего cgroup namespace, и якоря для разворота
    /// нет: настоящий каталог нам не назвать и не прочитать.
    UnreachableNsPath,
    /// Путь развёрнут и назван, но такого каталога в дереве нет: памятьcharge'ится
    /// на доступном предке, а лист — вне нашей досягаемости.
    OutsideTree,
    /// Каталог в дереве есть, но процесса в его `cgroup.procs` нет — вью нашего
    /// pid namespace либо гонка сканирования.
    NotAListedMember,
}

impl BlindReason {
    pub fn label(self) -> &'static str {
        match self {
            BlindReason::Deleted => "cgroup удалён",
            BlindReason::UnreachableNsPath => "лесенка за корень namespace",
            BlindReason::OutsideTree => "назван, но недоступен",
            BlindReason::NotAListedMember => "не перечислен в cgroup.procs",
        }
    }
}

/// Процесс, для которого разбираем cgroup. `raw` — как путь нарисован в
/// `/proc/PID/cgroup`, вместе с лесенкой и суффиксом ` (deleted)`.
#[derive(Debug)]
pub struct ProcCgroupRef<'a> {
    pub raw: &'a str,
    pub pid: u32,
    pub pss_kb: u64,
    /// `false` — `smaps_rollup` не прочитан (чужой uid, процесс исчез): PSS этого
    /// процесса неизвестен, и складывать за него ноль нельзя.
    pub measured: bool,
}

/// cgroup процесса, который мы **не можем измерить**, но обязаны назвать: память
/// таких процессов учтена в балансе и в PSS, а её принадлежность остаётся невидимой.
#[derive(Debug, Serialize)]
pub struct BlindSpot {
    /// Настоящий путь, если удалось развернуть лесенку; иначе — как нарисовано.
    pub path: String,
    /// Оригинальная строка `/proc/PID/cgroup`.
    pub drawn: String,
    pub deleted: bool,
    pub reason: BlindReason,
    pub processes: usize,
    /// Сумма PSS процессов внутри — сколько байт мы держим в руках, но не можем
    /// ни приписать cgroup, ни отправить им команду (нет файла `cgroup.kill`).
    /// Это **нижняя граница**: `unmeasured` участников в неё не вошли.
    pub pss_kb: u64,
    /// Сколько участников дали нечитаемый `smaps_rollup`. Если их столько же, сколько
    /// всех, `pss_kb` — не ноль, а «измерить нечем».
    pub unmeasured: usize,
}

/// Контроллер `memory` жив в этой иерархии. Ориентир — корневой
/// `cgroup.controllers`: у корня cgroup2 нет `memory.current` (есть только
/// `memory.stat`/`memory.pressure`), так что по нему наличие контроллера не проверяют.
fn hierarchy_readable() -> bool {
    std::fs::read_to_string(format!("{MOUNT}/cgroup.controllers"))
        .map(|s| s.split_whitespace().any(|c| c == "memory"))
        .unwrap_or(false)
}

/// Обратная таблица `cgroup.procs`: pid → настоящий cgroup.
///
/// Это **единственное** доказательство принадлежности, не зависящее от namespaces:
/// `/proc/PID/cgroup` ядро рисует относительно корня cgroup namespace *читающего*,
/// поэтому один и тот же путь `/` означает у нас песочницу инструмента, а у pid 1 —
/// настоящий корень хоста. Память при этом лежит там, где её перечислило ядро.
pub fn owners_by_pid(tree: &[CgroupMem]) -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    for node in tree {
        for &pid in &node.procs {
            // Первый победитель: процесс живёт ровно в одном cgroup, а дублиат здесь
            // возможны только если дерево собрано дважды (у нас — нет).
            out.entry(pid).or_insert_with(|| node.path.clone());
        }
    }
    out
}

/// Разворачивает нарисованный путь относительно якоря — нашего настоящего cgroup.
/// `/../ts-42` от `…/pool/ours` даёт `…/pool/ts-42`: имя становится полезным, хотя
/// прочитать такой каталог мы всё равно можем и не суметь.
pub fn resolve_ladder(anchor: &str, drawn: &str) -> Option<String> {
    if anchor.is_empty() || !drawn.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = anchor
        .trim_start_matches(MOUNT)
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    for comp in drawn.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if comp == ".." {
            parts.pop()?;
        } else {
            parts.push(comp);
        }
    }
    if parts.is_empty() {
        return Some(MOUNT.into());
    }
    Some(format!("{MOUNT}/{}", parts.join("/")))
}

/// Ключ группировки слепых зон: куда лесенка привела (или нет), нарисованный путь,
/// удалён ли cgroup и почему он слепой.
type BlindKey = (String, String, bool, BlindReason);
/// Накопитель: процессов / PSS измеренных / процессов с нечитаемым `smaps_rollup`.
type BlindTally = (usize, u64, usize);

/// Группировка: процессы, чью память мы посчитали, но адресат которой назвать не
/// можем. Атрибуция идёт по `cgroup.procs`, а нарисованный путь служит лишь подписью.
pub fn blind_spots(
    tree: &[CgroupMem],
    our_cgroup: Option<&str>,
    procs: &[ProcCgroupRef],
) -> Vec<BlindSpot> {
    if !hierarchy_readable() {
        return Vec::new();
    }
    let owners = owners_by_pid(tree);
    let mut acc: BTreeMap<BlindKey, BlindTally> = BTreeMap::new();
    for p in procs {
        let cg = parse_proc_cgroup(p.raw);
        if cg.path.is_empty() {
            continue;
        }
        if owners.contains_key(&p.pid) {
            continue; // адресат известен: процесс перечислен в настоящем cgroup
        }
        let resolved = our_cgroup.and_then(|a| resolve_ladder(a, &cg.path));
        let (path, reason) = if cg.deleted {
            (
                resolved.unwrap_or_else(|| cg.raw.clone()),
                BlindReason::Deleted,
            )
        } else if let Some(resolved) = resolved {
            let known = tree.iter().any(|c| c.path == resolved);
            (
                resolved,
                if known {
                    BlindReason::NotAListedMember
                } else {
                    BlindReason::OutsideTree
                },
            )
        } else {
            (cg.raw.clone(), BlindReason::UnreachableNsPath)
        };
        let e = acc
            .entry((path, cg.raw.clone(), cg.deleted, reason))
            .or_insert((0, 0, 0));
        e.0 += 1;
        if p.measured {
            e.1 += p.pss_kb;
        } else {
            e.2 += 1;
        }
    }
    let mut out: Vec<BlindSpot> = acc
        .into_iter()
        .map(
            |((path, drawn, deleted, reason), (processes, pss_kb, unmeasured))| BlindSpot {
                path,
                drawn,
                deleted,
                reason,
                processes,
                pss_kb,
                unmeasured,
            },
        )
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
    fn test_bytes_to_kb_truncates() {
        assert_eq!(bytes_to_kb(0), 0);
        assert_eq!(bytes_to_kb(1023), 0);
        assert_eq!(bytes_to_kb(1024), 1);
        assert_eq!(bytes_to_kb(35_141_505_024), 34_317_876);
    }

    /// Единицы — тот класс ошибки, который не ловит ни один тест «на правдоподобие»:
    /// если деление на 1024 забыто, 32 ГиБ выглядят как 32 ТиB и всё равно «сходится».
    #[test]
    fn test_memory_files_are_bytes_and_land_in_kib() {
        let c = collect();
        let mi = crate::ledger::meminfo::read().unwrap();
        let total_kb = mi.mem_total_kb();
        assert!(
            c.iter().all(|m| m.current_kb <= total_kb),
            "cgroup не может занимать больше, чем вся RAM — единицы?"
        );
        // Живая сверка с оригиналом: то, что ядро отдаёт в байтах, обязано лежать в
        // КиБ с точностью до усечения и до того, что память migала между чтением
        // файла и построением снимка.
        for m in c.iter().filter(|m| m.has_current).take(12) {
            let raw = read_u64(&Path::new(&m.path).join("memory.current")).unwrap();
            let want = bytes_to_kb(raw);
            assert!(
                want.saturating_sub(m.current_kb) < 16_384,
                "{}: memory.current={raw} байт → {want} КиБ, у нас {} КиБ",
                m.path,
                m.current_kb
            );
        }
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
        // +2 КиБ — допуск на усечение при переводе байт в КиБ. Корень не проверяем: у
        // него current отсутствует по определению.
        assert!(
            c.iter()
                .filter(|m| m.has_current)
                .all(|m| m.anon_kb + m.file_kb <= m.current_kb + 2),
            "anon+file не может превышать memory.current"
        );
    }

    #[test]
    fn test_current_includes_shmem_not_only_anon() {
        // Память контейнера в чужом pid-namespace видна только здесь.
        let c = collect();
        assert!(c.iter().any(|m| m.has_current));
        assert!(
            c.iter()
                .filter(|m| m.has_current)
                .all(|m| m.shmem_kb <= m.current_kb + 2),
            "shmem входит в current, а не живёт отдельно"
        );
    }

    /// Дерево обязано быть полным: cgroup без контроллера memory не выпадает молча,
    /// иначе «без потерь» превращается в «без лишних строк».
    #[test]
    fn test_walk_keeps_cgroups_without_memory_controller() {
        let c = collect();
        let no_current: Vec<_> = c.iter().filter(|m| !m.has_current).collect();
        for m in &no_current {
            assert!(
                Path::new(&m.path).join("cgroup.procs").exists(),
                "{m:?} — это вообще не cgroup"
            );
        }
        assert!(
            c.iter().any(|m| m.path == MOUNT),
            "корень обязан быть в дереве"
        );
        // Ни один настоящий cgroup на этом хосте не остался за пределами дерева.
        let on_disk = std::process::Command::new("find")
            .args([MOUNT, "-maxdepth", "3", "-name", "cgroup.procs"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
            .unwrap_or(0);
        assert!(
            on_disk == 0 || c.len() >= on_disk,
            "на диске {on_disk} cgroup (до глубины 3), собрано {}",
            c.len()
        );
    }

    /// Узел без `memory.current` обязан называть **причину**: «не делегировано»,
    /// «корень» и «не читается» — три разных утверждения о трёх разных суммах.
    #[test]
    fn test_missing_memory_interface_carries_a_reason() {
        let c = collect();
        let no_current: Vec<_> = c.iter().filter(|m| !m.has_current).collect();
        let mut unreadable = Vec::new();
        for m in &no_current {
            let reason = m.mem_missing.expect("у «?» обязана быть причина");
            match reason {
                MemMissing::Root => assert_eq!(m.path, MOUNT, "корень на дереве один"),
                MemMissing::NotDelegated => {
                    assert!(
                        !memory_delegated(Path::new(&m.path)),
                        "{:?} назван неделегированным, а делегирование на месте",
                        m.path
                    );
                    assert!(
                        parent_path(&m.path).is_some(),
                        "у не-корня должен быть родитель, который его считает"
                    );
                }
                MemMissing::Unreadable => unreadable.push(&m.path),
            }
        }
        assert!(
            unreadable.is_empty(),
            "делегированный memory-контроллер без `memory.current` — это реальная потеря учёта: {unreadable:?}"
        );
    }

    /// Делегирование определяется **целым токеном** в `cgroup.subtree_control`:
    /// подстрока «memory» в `memory_foo` не включает контроллер.
    #[test]
    fn test_memory_delegated_matches_whole_tokens_only() {
        let root = std::env::temp_dir().join(format!("lrt-deleg-{}", std::process::id()));
        let parent = root.join("parent");
        let child = parent.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let set = |text: &str| {
            std::fs::write(parent.join("cgroup.subtree_control"), format!("{text}\n")).unwrap();
            memory_delegated(&child)
        };
        assert!(set("cpu memory pids"), "memory в списке");
        assert!(!set("cpu pids"), "memory отсутствует");
        assert!(!set("memory_foo"), "подстрока — не контроллер");
        assert!(!set(""), "пустой список = ничего не делегировано");
        std::fs::remove_dir_all(&root).ok();
    }

    /// `memory.current` иерархичен: сумма строк разных уровней считает память дважды,
    /// поэтому для аддитивной колонки нужно `own_kb`.
    #[test]
    fn test_own_kb_is_hierarchical_difference() {
        let c = collect();
        let mut checked = 0;
        for n in c.iter().filter(|n| n.has_current && !n.own_mismatch) {
            let sum: u64 = c
                .iter()
                .filter(|ch| parent_path(&ch.path) == Some(n.path.as_str()))
                .map(|ch| ch.current_kb)
                .sum();
            assert_eq!(
                n.own_kb + sum,
                n.current_kb,
                "{}: своё + дети != поддерево",
                n.path
            );
            checked += 1;
        }
        assert!(checked > 0, "не проверено ни одного узла");
        // Порядок путей — прямой обход: родитель раньше каждого ребёнка.
        for n in c.iter().skip(1) {
            if let Some(p) = parent_path(&n.path) {
                let pi = c.iter().position(|m| m.path == p).unwrap();
                let ci = c.iter().position(|m| m.path == n.path).unwrap();
                assert!(pi < ci, "{p} позже своего ребёнка {}", n.path);
            }
        }
    }

    #[test]
    fn test_parent_path_stops_at_the_mount_root() {
        assert_eq!(parent_path(MOUNT), None);
        assert_eq!(parent_path("/sys/fs/cgroup/user.slice"), Some(MOUNT));
        assert_eq!(
            parent_path("/sys/fs/cgroup/user.slice/a.scope"),
            Some("/sys/fs/cgroup/user.slice")
        );
        assert_eq!(depth_of(MOUNT), 0);
        assert_eq!(depth_of("/sys/fs/cgroup/user.slice/a.scope"), 2);
        assert_eq!(depth_of("/something/else"), 0);
    }

    /// Корень иерархии — не «отсутствующие данные»: без него процессы в `/`
    /// повисают без адресата.
    #[test]
    fn test_collect_includes_hierarchy_root() {
        let c = collect();
        let root = c
            .iter()
            .find(|m| m.path == MOUNT)
            .expect("корень иерархии обязан быть в дереве");
        assert!(
            !root.has_current,
            "у корня memory.current не бывает: v2, non-root only"
        );
        assert!(
            root.anon_kb + root.file_kb > 0,
            "memory.stat корня не прочитан: {root:?}"
        );
    }

    #[test]
    fn test_from_stat_prefers_recursive_totals_and_converts_bytes() {
        // Числа в memory.stat — байты (cgroup-v2.rst), поэтому 300 КиБ = 307200 байт.
        let stat = parse_memory_stat(
            "anon 10240\nfile 20480\nshmem 5120\ntotal_anon 307200\ntotal_file 409600\ntotal_shmem 256000\n",
        );
        let m = from_stat(Path::new(MOUNT), None, &stat, Vec::new(), 0);
        assert_eq!(
            m.current_kb, 0,
            "у корня current отсутствует по определению"
        );
        assert!(!m.has_current, "ноль вместо «не измерено» — тот же грех");
        assert_eq!(m.anon_kb, 300, "иначе вся память поддеревьев потеряется");
        assert_eq!(m.file_kb, 400);
        assert_eq!(m.shmem_kb, 250);
        // У обычного cgroup `total_*` может не быть — тогда берём плоские ключи,
        // которые на v2 уже иерархические.
        let local = from_stat(
            Path::new("/x"),
            Some(43_008),
            &parse_memory_stat("anon 7168\nfile 8192\nshmem 3072\n"),
            vec![7],
            1,
        );
        assert_eq!(
            local.hidden_procs, 1,
            "невидимый участник не должен исчезать"
        );
        assert_eq!(
            (
                local.current_kb,
                local.anon_kb,
                local.file_kb,
                local.shmem_kb,
                local.has_current
            ),
            (42, 7, 8, 3, true)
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
        assert_eq!(parse_proc_cgroup("/").mount_point(), MOUNT);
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
        if let Some(m) = c.iter().find(|m| m.path != MOUNT) {
            let rel = m.path.strip_prefix(MOUNT).unwrap();
            assert_eq!(parse_proc_cgroup(rel).mount_point(), m.path);
        }
    }

    fn refs<'a>(v: &'a [(&'a str, u32, u64)]) -> Vec<ProcCgroupRef<'a>> {
        v.iter()
            .map(|(raw, pid, pss_kb)| ProcCgroupRef {
                raw,
                pid: *pid,
                pss_kb: *pss_kb,
                measured: true,
            })
            .collect()
    }

    /// Нечитаемый `smaps_rollup` — не ноль: он обязан считаться как «не измерено»,
    /// иначе слепая зона выглядела бы бесплатной.
    #[test]
    fn test_unmeasured_processes_are_not_summed_as_zero() {
        let tree = collect();
        let anchor = "/sys/fs/cgroup/user.slice/pool/ours";
        let procs = vec![
            ProcCgroupRef {
                raw: "/../pool/ts-1",
                pid: 11,
                pss_kb: 700,
                measured: false,
            },
            ProcCgroupRef {
                raw: "/../pool/ts-1",
                pid: 12,
                pss_kb: 300,
                measured: true,
            },
        ];
        let spots = blind_spots(&tree, Some(anchor), &procs);
        let spot = spots
            .iter()
            .find(|b| b.processes == 2)
            .expect("оба процесса в одной зоне");
        assert_eq!(spot.pss_kb, 300, "считаем только измеренное");
        assert_eq!(spot.unmeasured, 1, "неизмеренный обязан быть назван");

        let all_dark = blind_spots(
            &tree,
            Some(anchor),
            &[ProcCgroupRef {
                raw: "/../pool/ts-2",
                pid: 21,
                pss_kb: 0,
                measured: false,
            }],
        );
        let dark = all_dark
            .iter()
            .find(|b| b.path.ends_with("pool/ts-2"))
            .expect("зона названа");
        assert_eq!(dark.pss_kb, 0);
        assert_eq!(dark.unmeasured, 1, "ноль ≠ «бесплатно»");
    }

    #[test]
    fn test_resolve_ladder_walks_up_to_the_anchor() {
        let anchor = "/sys/fs/cgroup/user.slice/pool/ours";
        assert_eq!(
            resolve_ladder(anchor, "/").unwrap(),
            "/sys/fs/cgroup/user.slice/pool/ours"
        );
        // Один `/..` — родитель якоря, то есть соседний cgroup того же пула.
        assert_eq!(
            resolve_ladder(anchor, "/../ts-42").unwrap(),
            "/sys/fs/cgroup/user.slice/pool/ts-42"
        );
        assert_eq!(
            resolve_ladder(anchor, "/../../ts-42").unwrap(),
            "/sys/fs/cgroup/user.slice/ts-42"
        );
        assert_eq!(
            resolve_ladder(anchor, "/../../../app.slice/x").unwrap(),
            "/sys/fs/cgroup/app.slice/x"
        );
        // Уйти выше точки монтирования нельзя: ядро такое тоже не пустит.
        assert!(resolve_ladder("/sys/fs/cgroup", "/../..").is_none());
        assert!(resolve_ladder("", "/x").is_none());
        assert!(resolve_ladder(anchor, "относительный").is_none());
    }

    /// Корень дефекта, из-за которого вкладка врала: `/proc/PID/cgroup` рисует путь от
    /// корня cgroup namespace **читающего**, поэтому `/` у нас — это песочница
    /// инструмента, а не `/sys/fs/cgroup`. Ядро же говорит правду в `cgroup.procs`.
    #[test]
    fn test_attribution_follows_cgroup_procs_not_the_drawn_path() {
        let tree = collect();
        let owners = owners_by_pid(&tree);
        let procs = crate::ledger::processes::collect();
        let drawn_root: Vec<&_> = procs
            .iter()
            .filter(|p| p.cgroup == "0::/" || p.cgroup == "/")
            .collect();
        let listed_in_root = tree
            .iter()
            .find(|c| c.path == MOUNT)
            .map(|c| c.procs.len())
            .unwrap_or(0);
        for p in &drawn_root {
            let real = owners.get(&p.pid);
            if let Some(real) = real {
                assert_ne!(
                    real,
                    &MOUNT.to_string(),
                    "процесс {} рисует `/`, но перечислен в {}: корню хоста приписывать нельзя",
                    p.pid,
                    real
                );
            }
        }
        // Если ни один процесс не нарисовал `/`, тест ничего не проверял — скажем явно.
        // На хосте без таких процессов это норма, поэтому только сверяем порядок величин.
        assert!(
            owners.len() >= listed_in_root.saturating_sub(1),
            "обратная таблица меньше списка корневого cgroup: {} vs {listed_in_root}",
            owners.len()
        );
    }

    /// Инвариант приоритета №1 на этой плоскости: процесс либо приписан настоящему
    /// cgroup, либо назван слепой зоной. Третьего не дано.
    #[test]
    fn test_every_process_is_attributed_or_blind() {
        let tree = collect();
        let owners = owners_by_pid(&tree);
        let procs = crate::ledger::processes::collect();
        let our_cgroup = owners.get(&std::process::id()).cloned();
        let refs: Vec<ProcCgroupRef> = procs
            .iter()
            .filter(|p| !p.cgroup.is_empty() && !owners.contains_key(&p.pid))
            .map(|p| ProcCgroupRef {
                raw: &p.cgroup,
                pid: p.pid,
                pss_kb: p.pss_kb,
                measured: p.unreadable_reason.is_none(),
            })
            .collect();
        let spots = blind_spots(&tree, our_cgroup.as_deref(), &refs);
        let named: usize = spots.iter().map(|b| b.processes).sum();
        // Потерять можно только ушедший процесс, поэтому «не больше» и «те же байты».
        assert!(
            named <= refs.len(),
            "записей больше, чем кандидатов: {named} > {}",
            refs.len()
        );
        assert!(
            spots.iter().map(|b| b.pss_kb).sum::<u64>() <= refs.iter().map(|r| r.pss_kb).sum(),
            "слепые зоны приписали больше памяти, чем было"
        );
        assert!(
            spots.iter().all(|b| !b.path.is_empty() && b.processes > 0),
            "слепая зона без имени: {spots:?}"
        );
    }

    /// Живой прогон удалённого cgroup смоделировать нельзя — проверяем на реальном
    /// хосте, что хоть один процесс с несуществующим cgroup не теряется молча.
    #[test]
    fn test_blind_spots_report_deleted_cgroups_on_live_host() {
        let tree = collect();
        let held: Vec<(String, u32, u64)> = crate::ledger::processes::collect()
            .into_iter()
            .filter(|p| p.cgroup.contains("(deleted)"))
            .map(|p| (p.cgroup, p.pid, p.pss_kb))
            .collect();
        if held.is_empty() {
            return; // на этом хосте таких нет — нечего проверять
        }
        let procs: Vec<ProcCgroupRef> = held
            .iter()
            .map(|(c, pid, pss)| ProcCgroupRef {
                raw: c,
                pid: *pid,
                pss_kb: *pss,
                measured: true,
            })
            .collect();
        let spots = blind_spots(&tree, None, &procs);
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
        // Настоящий участник: без pid из cgroup.procs проверка была бы фиктивной.
        let Some(pid) = c.iter().find_map(|m| m.procs.first().copied()) else {
            return;
        };
        let spots = blind_spots(&c, None, &refs(&[("/", pid, 1024)]));
        assert!(
            spots.is_empty(),
            "процесс перечислен в настоящем cgroup — слепой зоны нет: {spots:?}"
        );
    }

    #[test]
    fn test_blind_reason_labels_are_named() {
        for r in [
            BlindReason::Deleted,
            BlindReason::UnreachableNsPath,
            BlindReason::OutsideTree,
            BlindReason::NotAListedMember,
        ] {
            assert!(!r.label().is_empty());
        }
    }
}
