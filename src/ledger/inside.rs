//! «Вход» в чужой namespace без `setns`: что видно снаружи через `/proc`.
//!
//! Домен изоляции (плоскость namespaces) говорит, ЧТО процесс видит другой мир, но не
//! показывает, что в том мире лежит. Три канала дают содержимое, не входя внутрь:
//!
//! * `NStgid` в `/proc/PID/status` — номер задачи в каждом pid namespace по дороге от
//!   начального к внутреннему. Первое значение — номер на нашем уровне (им и бьём),
//!   последнее — как процесс называет сам себя; наш номер к тому же имя каталога
//!   `/proc/<PID>`. Перепутать концы цепочки — значит объявить чужой pid namespace
//!   своим («тот же номер, своего namespace нет») ровно на тех процессах, ради которых
//!   всё и делалось.
//! * `/proc/<LEADER>/mountinfo` — монтирования именно его mount namespace: нашего
//!   `/proc/mounts` для этого недостаточно, там чужих tmpfs нет и быть не может.
//! * `/proc/<LEADER>/root/<точка монтирования>` — корень его mount namespace: tmpfs
//!   оттуда и перечисляется, и измеряется `statvfs`-ом уже отсюда, без входа.
//!
//! Правило приоритета №1 действует и здесь: непрочитанное остаётся непрочитанным.
//! `mountinfo`, отказавший `EPERM`, — это `mounts_err`, а не пустой список маунтов;
//! недоступный каталог — `unreadable`, а не «пусто». Ноль там, где мы ничего не
//! узнали, — тот же грех, что и `buff/cache` у `free`.

use std::ffi::CString;
use std::path::Path;

use serde::Serialize;

/// Процесс глазами его собственного pid namespace.
#[derive(Debug, Clone, Serialize)]
pub struct InnerPid {
    /// Наш номер — им и управляем (сигнал, pidfd).
    pub outer: u32,
    /// Номер, который процесс видит сам — **последнее** значение цепочки `NStgid`
    /// (proc(5: первое — наш, начальный namespace). Взять первое — значит показать
    /// собственный номер как внутренний и объявить чужой pid namespace нашим.
    /// `None` — поле не прочитано: врать нечем, и «совпало» здесь показать нельзя.
    pub inner: Option<u32>,
    /// Сколько pid namespace в цепочке (1 = своего pid namespace нет).
    pub levels: usize,
    pub name: String,
    /// PSS из нашего снимка; `None` — `smaps_rollup` не отдан, и «0» был бы ложью.
    pub pss_kb: Option<u64>,
}

/// Одно монтирование чужого mount namespace (строка `mountinfo`).
#[derive(Debug, Clone, Serialize)]
pub struct InnerMount {
    pub mountpoint: String,
    pub fstype: String,
    pub source: String,
    /// `major:minor` — идентичность маунта: две записи с одним `dev` это одна ФС в
    /// двух точках (bind), а не две разные.
    pub dev: String,
    pub opts: String,
    /// tmpfs/ramfs: то, ради чего сюда вообще смотрим — RAM, а не диск.
    pub volatile: bool,
}

/// tmpfs внутри чужого namespace: измерение + содержимое верхнего уровня.
#[derive(Debug, Clone, Serialize)]
pub struct InnerTmpfs {
    pub mountpoint: String,
    /// `major:minor` — идентичность ФС: две точки с одним `dev` это **одна** tmpfs,
    /// а не две. Смешать их — значит посчитать одну память дважды.
    pub dev: String,
    /// Другие точки монтирования той же ФС (bind, повторный mount). Их память здесь
    /// уже учтена, и обязаны быть названы, а не показаны отдельными строками.
    pub also: Vec<String>,
    /// Путь, которым мы его видим (`/proc/<LEADER>/root/<mountpoint>`).
    pub via: String,
    /// Занято/всего в КиБ. `None` — `statvfs` не дал: путь есть, цифр нет.
    pub used_kb: Option<u64>,
    pub total_kb: Option<u64>,
    /// Крупнейшие файлы верхнего уровня, КиБ; `None` размер — это не файл.
    pub files: Vec<(String, Option<u64>)>,
    /// Файлов больше, чем показано: обрезать список решили мы, и обязаны сказать.
    pub truncated: bool,
    /// Записей в каталоге, если каталог прочитан.
    pub entries: Option<usize>,
    /// Почему содержимого не видно (`None` = видно).
    pub unreadable: Option<String>,
}

/// Что узнали про домен, не входя в него. Любое `*_err` важнее любого нуля.
#[derive(Debug, Clone, Serialize)]
pub struct Inside {
    pub leader: u32,
    /// Свой ли pid namespace: если нет, внутренние номера равны нашим, и показывать
    /// их рядом бессмысленно — это надо сказать, а не путать двумя колонками.
    pub own_pid_ns: bool,
    pub pids: Vec<InnerPid>,
    /// Почему прочитано меньше участников, чем в домене.
    pub pids_err: Option<String>,
    pub mounts: Vec<InnerMount>,
    pub mounts_err: Option<String>,
    pub tmpfs: Vec<InnerTmpfs>,
    /// Маунтов tmpfs/ramfs всего. Если их больше, чем записей в `tmpfs`, часть точек —
    /// одна и та же ФС: память показана один раз, а не по числу точек.
    pub volatile_mounts: usize,
    /// Отказ при доступе к `/proc/<LEADER>/root` вообще.
    pub root_err: Option<String>,
    /// Сколько участников домена мы вообще попробовали прочитать.
    pub probed: usize,
}

// Файл верхнего уровня: имя и размер в КиБ. `None` размера — это не файл
// (каталог, сокет, dev-узел), а не «пустой файл».
pub type Files = Vec<(String, Option<u64>)>;

/// Сколько файлов tmpfs показывать на маунт: чужое дерево в интерфейсе обходить
/// дорого, а «показаны крупнейшие N из M» честнее молчаливого обрезания.
pub const MAX_FILES: usize = 12;

/// Разбор поля `NStgid:` — цепочка номеров **от начального namespace к внутреннему**
/// (proc(5): «the first field is the PID in the namespace initially seen», то есть
/// нашим; последний — тот, что процесс видит сам). Перепутать порядок — значит
/// выдать собственный номер за внутренний и объявить чужое pid namespace нашим.
pub fn parse_nstgid(status: &str) -> Option<Vec<u32>> {
    let line = status.lines().find(|l| l.starts_with("NStgid:"))?;
    let nums: Vec<u32> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    (!nums.is_empty()).then_some(nums)
}

/// `/proc/<PID>/mountinfo` → монтирования. Формат (`fs/namespace.c:show_mountinfo`):
/// `id parent major:minor root mountpoint opts [opts…] - fstype source superopts`.
/// Границу режет одиночный `-`: опциональных полей может не быть вовсе, и резать по
/// фиксированному индексу — значит потерять fstype именно там, где их нет.
pub fn parse_mountinfo(text: &str) -> Vec<InnerMount> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let Some(sep) = f.iter().position(|&x| x == "-") else {
            continue;
        };
        // До `-` обязательных полей ровно 6, после — минимум fstype и source.
        if sep < 6 || f.len() < sep + 3 {
            continue;
        }
        let fstype = f[sep + 1];
        out.push(InnerMount {
            mountpoint: unescape_octal(f[4]),
            fstype: fstype.to_string(),
            source: unescape_octal(f[sep + 2]),
            dev: f[2].to_string(),
            opts: f[5].to_string(),
            volatile: fstype == "tmpfs" || fstype == "ramfs",
        });
    }
    out
}

/// Цифра восьмеричного экранирования. `u8::is_ascii_octdigit` в этом toolchain ещё
/// нестабилен, а путать `8`/`9` с цифрой нельзя: ядро ими не экранирует.
fn octdigit(b: u8) -> Option<u32> {
    (b'0'..=b'7').contains(&b).then(|| (b - b'0') as u32)
}

/// Ядро экранирует в путях пробелы и переводы строк восьмеричными последовательностями
/// (`\040`), иначе `mountinfo` нельзя было бы разобрать по пробелам.
fn unescape_octal(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let first = b.get(i + 1).and_then(|c| octdigit(*c));
        if b[i] != b'\\' || first.is_none() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let mut val = 0u32;
        let mut j = i + 1;
        while j < b.len() && j < i + 4 {
            let Some(d) = octdigit(b[j]) else { break };
            val = val * 8 + d;
            j += 1;
        }
        out.push(val as u8);
        i = j;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn errno_of(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{} ({})", e, errno_name(code)),
        None => e.to_string(),
    }
}

/// Только те коды, чей смысл меняет вывод: `EPERM`/`EACCES` — «не дали», `ENOENT` —
/// «уже нет». Сводить их к одному сообщению нельзя.
fn errno_name(code: i32) -> &'static str {
    match code {
        libc::EPERM => "EPERM",
        libc::EACCES => "EACCES",
        libc::ENOENT => "ENOENT",
        libc::ESRCH => "ESRCH",
        libc::ENOTDIR => "ENOTDIR",
        libc::ELOOP => "ELOOP",
        libc::EOVERFLOW => "EOVERFLOW",
        libc::ENXIO => "ENXIO",
        _ => "errno",
    }
}

/// Внутренние номера участников домена. `pss` берётся из нашего же снимка, чтобы
/// «внутри» не было оторвано от «сколько».
pub fn inner_pids(
    pids: &[u32],
    pss: &dyn Fn(u32) -> Option<u64>,
) -> (Vec<InnerPid>, Option<String>) {
    let mut out = Vec::new();
    let mut denied = 0usize;
    let mut gone = 0usize;
    for &pid in pids {
        let path = Path::new("/proc").join(pid.to_string()).join("status");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let chain = parse_nstgid(&text);
                out.push(InnerPid {
                    outer: pid,
                    inner: chain.as_deref().and_then(|c| c.last()).copied(),
                    levels: chain.map_or(0, |c| c.len()),
                    name: text
                        .lines()
                        .find_map(|l| l.strip_prefix("Name:"))
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    pss_kb: pss(pid),
                });
            }
            Err(e) => match e.raw_os_error() {
                Some(libc::EACCES) | Some(libc::EPERM) => denied += 1,
                Some(libc::ENOENT) | Some(libc::ESRCH) => gone += 1,
                _ => denied += 1,
            },
        }
    }
    let mut why = Vec::new();
    if denied > 0 {
        why.push(format!(
            "не прочитано {denied} ({})",
            errno_name(libc::EACCES)
        ));
    }
    if gone > 0 {
        why.push(format!("исчезло {gone} ({})", errno_name(libc::ENOENT)));
    }
    let err = (!why.is_empty()).then(|| why.join(" · "));
    (out, err)
}

/// Монтирования чужого mount namespace.
pub fn mounts_of(leader: u32) -> Result<Vec<InnerMount>, String> {
    let path = Path::new("/proc")
        .join(leader.to_string())
        .join("mountinfo");
    let text = std::fs::read_to_string(&path).map_err(|e| errno_of(&e))?;
    Ok(parse_mountinfo(&text))
}

/// Занято/всего в КиБ через `statvfs` по пути, который виден снаружи.
pub fn statvfs_kb(path: &str) -> Option<(u64, u64)> {
    let c = CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` жив до конца вызова, `st` — корректный экземпляр структуры.
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let b = st.f_frsize as u64;
    let total = (st.f_blocks as u64).checked_mul(b)? / 1024;
    // `f_bfree`, а не `f_bavail`: резерв root'а занят файлом и для учёта RAM потерян
    // так же, как обычные блоки. `df`-овское «доступно» здесь не про память.
    let free = (st.f_bfree as u64).checked_mul(b)? / 1024;
    Some((total.saturating_sub(free), total))
}

/// Содержимое верхнего уровня каталога внутри чужого tmpfs: записи отсортированы по
/// размеру, каталоги и прочее идут без размера — размер не-файла это не «ноль».
pub fn list_dir(path: &str) -> Result<(Files, usize), String> {
    let mut files = Vec::new();
    let mut n = 0usize;
    let rd = std::fs::read_dir(path).map_err(|e| errno_of(&e))?;
    for entry in rd.flatten() {
        n += 1;
        let size = entry.metadata().ok().and_then(|m| {
            m.is_file()
                // КиБ с округлением вверх: файл в 1 байт занимает страницу, и 0 тут
                // означал бы «пусто», которого нет.
                .then(|| m.len().div_ceil(1024))
        });
        files.push((entry.file_name().to_string_lossy().into_owned(), size));
    }
    files.sort_by(|a, b| {
        b.1.unwrap_or(0)
            .cmp(&a.1.unwrap_or(0))
            .then_with(|| a.0.cmp(&b.0))
    });
    Ok((files, n))
}

/// Разные `major:minor` — разные tmpfs; одинаковые — **одна и та же память** в
/// нескольких точках (bind, повторный mount, общий маунт). Считать её по точкам —
/// значит посчитать один RAM дважды, поэтому первичной делаем самую короткую точку,
/// а остальные перечисляем при ней: они названы, но не сложены.
pub fn distinct_volatile(mounts: &[InnerMount]) -> Vec<(InnerMount, Vec<String>)> {
    let mut v: Vec<&InnerMount> = mounts.iter().filter(|m| m.volatile).collect();
    v.sort_by(|a, b| {
        a.mountpoint
            .len()
            .cmp(&b.mountpoint.len())
            .then_with(|| a.mountpoint.cmp(&b.mountpoint))
    });
    let mut out: Vec<(InnerMount, Vec<String>)> = Vec::new();
    for m in v {
        match out.iter_mut().find(|(p, _)| p.dev == m.dev) {
            Some((_, also)) => also.push(m.mountpoint.clone()),
            None => out.push((m.clone(), Vec::new())),
        }
    }
    out
}

/// Что домен держит в tmpfs — по уникальным суперблокам, а не по точкам монтирования.
#[derive(Debug, Clone, Default, Serialize)]
pub struct VolatileFootprint {
    /// (`major:minor`, занято КиБ) — только то, что удалось измерить.
    pub measured: Vec<(String, u64)>,
    /// Суперблоков, размер которых не отдали: цифра домена становится оценкой снизу.
    pub blind: usize,
    /// Уникальных volatile-суперблоков, видимых из домена, вместе со слепыми.
    pub mounts: usize,
}

/// RAM уникальных tmpfs домена: только `mountinfo` + `statvfs`, без обхода каталогов.
/// Плоскость namespaces переснимается каждые несколько секунд, и читать ради порядка
/// строк содержимое каждого tmpfs — платить readdir'ом за то, что нужно только в
/// окне домена (`inspect`, открывается по `e`).
///
/// `Err` — `mountinfo` не отдан (чужой домен без прав ptrace). У такого домена нет
/// «нуля tmpfs»: у него нет измерения, и смешивать их нельзя.
pub fn volatile_footprint(leader: u32) -> Result<VolatileFootprint, String> {
    let mounts = mounts_of(leader)?;
    let mut out = VolatileFootprint::default();
    for (m, _also) in distinct_volatile(&mounts) {
        out.mounts += 1;
        // Ключ — `major:minor`: tmpfs в двух точках (bind, повторный mount) — одна
        // память, и посчитать её надо один раз (`distinct_volatile`).
        match statvfs_kb(&format!("/proc/{leader}/root{}", m.mountpoint)) {
            Some((used, _total)) => out.measured.push((m.dev, used)),
            None => out.blind += 1,
        }
    }
    Ok(out)
}

/// Полная картина домена: участники, маунты, tmpfs с измерением и содержимым.
pub fn inspect(
    leader: u32,
    members: &[u32],
    own_pid_ns: bool,
    pss: &dyn Fn(u32) -> Option<u64>,
) -> Inside {
    let (pids, pids_err) = inner_pids(members, pss);
    let (mounts, mounts_err) = match mounts_of(leader) {
        Ok(m) => (m, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let volatile_mounts = mounts.iter().filter(|m| m.volatile).count();
    let mut tmpfs = Vec::new();
    let mut root_err = None;
    for (m, also) in distinct_volatile(&mounts) {
        let via = format!("/proc/{leader}/root{}", m.mountpoint);
        let (used_kb, total_kb) =
            statvfs_kb(&via).map_or((None, None), |(u, t)| (Some(u), Some(t)));
        let (mut files, entries, unreadable) = match list_dir(&via) {
            Ok((f, n)) => (f, Some(n), None),
            Err(e) => {
                root_err = Some(e.clone());
                (Vec::new(), None, Some(e))
            }
        };
        let truncated = files.len() > MAX_FILES;
        files.truncate(MAX_FILES);
        tmpfs.push(InnerTmpfs {
            mountpoint: m.mountpoint,
            dev: m.dev,
            also,
            via,
            used_kb,
            total_kb,
            files,
            truncated,
            entries,
            unreadable,
        });
    }
    Inside {
        leader,
        own_pid_ns,
        pids,
        pids_err,
        mounts,
        mounts_err,
        tmpfs,
        volatile_mounts,
        root_err,
        probed: members.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Живой вызов (свой `mountinfo` всегда отдаётся): каждый суперблок либо измерен,
    /// либо назван слепым, и `major:minor` не повторяется — иначе bind-маунт плодит
    /// из одной RAM две, а на этой сумме строится порядок доменов.
    #[test]
    fn test_volatile_footprint_counts_each_superblock_once() {
        let fp = volatile_footprint(std::process::id()).expect("свой mountinfo читается");
        assert_eq!(
            fp.measured.len() + fp.blind,
            fp.mounts,
            "нет ни измеренного, ни имени: {fp:?}"
        );
        let mut devs: Vec<&str> = fp.measured.iter().map(|(d, _)| d.as_str()).collect();
        devs.sort_unstable();
        let n = devs.len();
        devs.dedup();
        assert_eq!(devs.len(), n, "tmpfs посчитана дважды через bind-маунт");
    }

    /// Строка `mountinfo` по образцу ядра: обязательные поля + опциональные до `-`.
    fn line(id: &str, mp: &str, fstype: &str, src: &str, extra: &str) -> String {
        format!("{id} 28 0:37 / {mp} rw,relatime{extra} - {fstype} {src} rw\n")
    }

    #[test]
    fn test_mountinfo_is_cut_by_the_dash_separator() {
        let text = format!(
            "{}{}{}36 35 0:31 / /sys/fs/cgroup noatime - cgroup2 cgroup rw\n",
            line("30", "/shm", "tmpfs", "tmpfs", ""),
            line("31", "/tmp", "tmpfs", "tmpfs", " master:1"),
            line("32", "/run", "ramfs", "none", " shared:17 master:9"),
        );
        let m = parse_mountinfo(&text);
        assert_eq!(m.len(), 4, "{m:?}");
        assert_eq!(m[0].mountpoint, "/shm");
        assert_eq!(m[0].dev, "0:37");
        assert!(m[0].volatile, "tmpfs — RAM, смотреть сюда");
        assert!(m[2].volatile, "ramfs — тоже RAM");
        assert!(!m[3].volatile, "cgroup2 — не tmpfs");
        assert_eq!(m[2].source, "none");
        assert_eq!(m[1].opts, "rw,relatime");
    }

    #[test]
    fn test_garbage_lines_are_skipped_not_padded_with_zeroes() {
        let m = parse_mountinfo("мусор\n30 28 0:37 /\n31 28 0:38 /x rw - tmpfs\n");
        assert!(
            m.is_empty(),
            "неполная строка не имеет права дать маунт: {m:?}"
        );
    }

    #[test]
    fn test_octal_escapes_in_mountpoints() {
        let text = line("30", "/my\\040dir", "tmpfs", "tmpfs", "");
        let m = parse_mountinfo(&text);
        assert_eq!(
            m[0].mountpoint, "/my dir",
            "пробел ядро экранирует восьмерично"
        );
    }

    #[test]
    fn test_nstgid_chain_runs_from_our_number_inward() {
        // proc(5) и живой `/proc`: цепочка идёт от начального namespace к внутреннему.
        // Для процесса `/proc/4242`, сидящего в чужом pid namespace и видящего себя
        // как 7, поле выглядит так: `NStgid: 4242   7`. Первый номер — наш (им и
        // управляем), последний — тот, что процесс видит сам.
        let status = "Name:\tbash\nPid:\t4242\nNStgid:\t4242\t7\n";
        let chain = parse_nstgid(status).unwrap();
        assert_eq!(chain, vec![4242, 7], "порядок цепочки менять нельзя");
        assert_eq!(
            chain.first().copied(),
            Some(4242),
            "первый номер — наш, он же адрес сигнала"
        );
        assert_eq!(
            chain.last().copied(),
            Some(7),
            "внутренний номер — последний: взять первый — значит показать наш номер как чужой"
        );
        assert_eq!(
            parse_nstgid("Name:\tx\nPid:\t1\n"),
            None,
            "нет поля — нет внутренних номеров, а не pid 1"
        );
        assert_eq!(
            parse_nstgid("NStgid:\tне-число\n"),
            None,
            "нечисловое значение — сломанный источник"
        );
    }

    #[test]
    fn test_dir_listing_ranks_by_size_and_names_its_refusal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big"), vec![7u8; 4096]).unwrap();
        std::fs::write(dir.path().join("small"), b"x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let (files, n) = list_dir(&dir.path().to_string_lossy()).unwrap();
        assert_eq!(n, 3, "подкаталог — тоже запись каталога");
        assert_eq!(files[0].0, "big");
        assert_eq!(files[0].1, Some(4), "4 КиБ");
        assert_eq!(files[1].1, Some(1), "1 байт — это 1 КиБ, а не 0");
        assert_eq!(files[2].1, None, "каталог — не файл, размера нет");
        let e = list_dir("/proc/1/root/no-such-dir-here").unwrap_err();
        assert!(e.contains("ENOENT"), "отказ обязан быть назван кодом: {e}");
    }

    #[test]
    fn test_statvfs_measures_or_says_nothing_but_never_zero() {
        let (used, total) = statvfs_kb("/dev/shm").expect("/dev/shm обязан измеряться");
        assert!(total > 0 && used <= total, "{used}/{total}");
        assert!(
            statvfs_kb("/definitely/not/here").is_none(),
            "несуществующий путь не имеет права дать «занято 0»"
        );
    }

    #[test]
    fn test_our_own_mountinfo_is_real_data_not_an_empty_list() {
        // Живой прогон разбора на собственных данных: если `/proc` не нашёлся, разбирать
        // нечего и тест обязан упасть, а не пройти на пустом ожидании.
        let me = std::process::id();
        let m = mounts_of(me).expect("свой mountinfo читается всегда");
        assert!(!m.is_empty(), "у нас точно есть монтирования");
        assert!(
            m.iter().any(|x| x.mountpoint == "/proc"),
            "/proc обязан быть в mountinfo: {m:?}"
        );
    }

    #[test]
    fn test_inner_pids_reports_what_was_not_read() {
        let me = std::process::id();
        let (v, err) = inner_pids(&[me, u32::MAX], &|_| Some(10));
        assert_eq!(v.len(), 1, "свой процесс прочитан: {v:?}");
        assert_eq!(v[0].outer, me);
        assert_eq!(v[0].pss_kb, Some(10));
        assert!(
            v[0].levels >= 1,
            "цепочка pid namespace обязана быть: {:?}",
            v[0]
        );
        assert!(
            err.is_some(),
            "несуществующий pid обязан быть упомянут, а не проглочен"
        );
        let why = err.expect("причина отказа обязана быть названа");
        assert!(why.contains("исчезло"), "причина: {why}");
    }

    /// Одна tmpfs в трёх точках — это **одна** память. Считать её по точкам — увести
    /// учёт в плюс; такой ошибки мы не прощаем даже `free`, а у себя тем более.
    #[test]
    fn test_same_tmpfs_in_several_places_counts_once() {
        let text = format!(
            "{}{}{}{}",
            line("30", "/dev/shm", "tmpfs", "tmpfs", ""),
            line("31", "/x/y/z", "tmpfs", "tmpfs", " master:1"),
            line("32", "/a", "tmpfs", "tmpfs", ""),
            line("33", "/etc", "ext4", "/dev/sda1", ""),
        );
        let m = parse_mountinfo(&text);
        let g = distinct_volatile(&m);
        assert_eq!(g.len(), 1, "три точки одного dev — одна запись ФС: {g:?}");
        assert_eq!(g[0].0.mountpoint, "/a", "первичная точка — самая короткая");
        assert_eq!(
            g[0].1.len(),
            2,
            "остальные обязаны быть названы: {:?}",
            g[0].1
        );
        assert!(
            !g[0].1.contains(&"/a".to_string()),
            "первичная не дублируется"
        );
        assert_eq!(g[0].0.dev, "0:37");
    }
}
