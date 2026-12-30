//! Дерево tmpfs: рекурсивные размеры и удаление — один обходчик на два входа.
//!
//! Входов ровно два, и оба ведут в одну и ту же память: каталоги наших tmpfs
//! (плоскость `tmpfs+shm`) и каталоги tmpfs внутри чужого mount namespace
//! (вкладка «tmpfs» окна домена, путь через `/proc/<pid>/root`). Путь внутрь
//! чужого namespace — тот же путь, та же ФС, те же байты RAM; два обходчика
//! означали бы два набора правил про съём, точки монтирования и чужие
//! суперблоки, и разошлись бы они молча.
//!
//! Мера — `st_blocks`, а не длина файла: `st_blocks` отвечает на вопрос «сколько
//! стоит извлечения», то есть именно на вопрос «сколько это RAM». Дырявый файл
//! или файл, чьи страницы выгрузили, держит 0 блоков при немалой длине — и обе
//! цифры показываются рядом, чтобы «0 КиБ» не читалось как «пустой файл».

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::inside::{distinct_volatile, errno_of, mounts_of, statvfs_kb};

/// Магия `statfs.f_type`, доказывающая, что ФС держит содержимое в RAM.
const TMPFS_MAGIC: u64 = 0x0102_1994;
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Где лежит путь. `Ours` — наш mount namespace, путь берётся как есть;
/// `Through(pid)` — чужой, и снаружи он `/proc/<pid>/root/<путь>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Place {
    Ours,
    Through(u32),
}

impl Place {
    /// Через какой pid идём: он же проверяется на права и идентичность цели.
    pub fn carrier(self) -> Option<u32> {
        match self {
            Place::Ours => None,
            Place::Through(pid) => Some(pid),
        }
    }

    /// Чей `mountinfo` читаем ради списка точек монтирования.
    pub fn probe_pid(self) -> u32 {
        self.carrier().unwrap_or_else(std::process::id)
    }

    /// Как путь выглядит снаружи — по нему и идём в файловую систему.
    pub fn outer(self, inner: &str) -> String {
        match self {
            Place::Ours => inner.to_owned(),
            Place::Through(pid) => format!("/proc/{pid}/root{inner}"),
        }
    }

    /// То же для пути, собранного из настоящих имён (без lossy), — им и удаляем.
    fn outer_path(self, inner: &Path) -> PathBuf {
        match self {
            Place::Ours => inner.to_path_buf(),
            Place::Through(pid) => Path::new("/proc")
                .join(pid.to_string())
                .join("root")
                .join(inner.strip_prefix("/").unwrap_or(inner)),
        }
    }
}

/// `st_dev` → `major:minor` в том же виде, что в `mountinfo`: та же идентичность
/// ФС, по которой мы уже различаем bind-монтирования (иначе одна память
/// посчиталась бы дважды).
pub fn dev_pair(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    (major, minor)
}

pub fn dev_str(dev: u64) -> String {
    let (major, minor) = dev_pair(dev);
    format!("{major}:{minor}")
}

/// Доказательство, что ФС держит содержимое в RAM — `statfs.f_type`, а не
/// совпадение пути с чьим-то mountpoint'ом: bind и вложенный mount делают список
/// точек неподходящим судьёй. `Ok(None)` — ФС обычная, с диска не удаляем;
/// `Err` — тип не прочитан, а неизвестность удалять не разрешает.
pub fn volatile(at: Place, inner: &str) -> Result<Option<&'static str>, String> {
    let path = at.outer(inner);
    let c = match CString::new(path.as_bytes()) {
        Ok(c) => c,
        Err(_) => return Err("в пути есть NUL".to_owned()),
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` жив до конца вызова, `st` — корректный экземпляр структуры.
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(format!(
            "тип ФС под {inner} не прочитан: {}",
            errno_of(&std::io::Error::last_os_error())
        ));
    }
    Ok(match st.f_type as u64 {
        TMPFS_MAGIC => Some("tmpfs"),
        RAMFS_MAGIC => Some("ramfs"),
        _ => None,
    })
}

/// Точки монтирования того namespace. Список обязателен: без него нечем проверить,
/// что цель — не точка монтирования, поэтому ошибка чтения передаётся наружу, а не
/// превращается в пустой список («не прочитали» ≠ «точек нет»).
pub fn mount_points(at: Place) -> Result<Vec<String>, String> {
    Ok(mounts_of(at.probe_pid())?
        .into_iter()
        .map(|m| m.mountpoint)
        .collect())
}

/// Путь обязано быть возможно проверить: абсолютный, внутри namespace, без `..` и
/// без NUL. Имя, потерянное при переходе в UTF-8, не проходит тоже: им нельзя
/// оперировать, и показать его честно нельзя.
fn is_inner_path(inner: &str) -> bool {
    inner.starts_with('/')
        && !inner.split('/').any(|c| c == "..")
        && !inner.contains('\0')
        && Path::new(inner).to_string_lossy() == inner
}

/// Чем является запись. `Special` — fifo, сокет, устройство: места почти не
/// занимает, и удалять его можно, но назвать его «файлом» значит соврать.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Special,
}

/// Идентичность узла на момент замера. Курсор мог простоять минуты: путь за это
/// время переписывают, а удалять по устаревшему курсору — значит удалить не то.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Stable {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub name: String,
    /// Путь внутри namespace: `mountpoint/…`. Он же — аргумент удаления.
    pub inner: String,
    pub kind: Kind,
    /// RAM: блоки этого узла, а для каталога — сумма детей.
    pub hold_kb: u64,
    /// Длина файла; для каталога — сумма длин детей. Это не RAM и показывается
    /// отдельной колонкой: дырявый файл занимает 0 при метра в гигабайт.
    pub apparent_kb: u64,
    pub stable: Stable,
    /// `None` — внутрь не заходили (срез по бюджету, чужая ФС, глубина).
    pub children: Option<Vec<Entry>>,
    /// Записей в каталоге всего — их могло быть больше, чем показано.
    pub entries: Option<usize>,
    /// Почему внутрь не пустили / почему имя непонятно.
    pub denied: Option<String>,
    /// Другая ФС внутри дерева (вложенный mount): не считаем, не удаляем.
    pub foreign: bool,
    /// Сумма детей неполная — значит это «не меньше», а не «ровно».
    pub floor: bool,
}

impl Entry {
    pub fn dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    /// Куда можно нырнуть. В чужую ФС не ныряем: её память не наша и не наша
    /// ответственность, а удалять из неё — обещание, которого мы не давали.
    pub fn openable(&self) -> bool {
        self.kind == Kind::Dir && !self.foreign
    }
}

/// Предел обхода. Он живёт в пути нажатия клавиши, а не в опросе: даже двести
/// тысяч узлов — это доли секунды на машине, где в `/tmp` идёт сборка, и это предел
/// терпения, а не точности; сами пределы задают флаги `--du-budget`, `--du-depth`
/// и `--du-per-dir`. Срез обязан быть назван (`truncated`/`floor`), иначе сумма на
/// экране врёт в худшую сторону.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    pub nodes: usize,
    pub depth: u8,
    pub per_dir: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            nodes: 200_000,
            depth: 12,
            per_dir: 2000,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Scan {
    pub at: Place,
    pub inner: String,
    pub fstype: Option<&'static str>,
    /// Содержимое `inner`, отсортированное по занимаемой RAM.
    pub entries: Vec<Entry>,
    /// `statvfs` по самой ФС — независимая от суммы проверка: сумма детей обязана
    /// быть не больше занятого.
    pub used_kb: Option<u64>,
    pub total_kb: Option<u64>,
    pub visited: usize,
    pub truncated: bool,
    pub denied: usize,
    pub foreign: usize,
    pub err: Option<String>,
}

impl Scan {
    pub fn ok(&self) -> bool {
        self.err.is_none()
    }
}

fn child_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

struct Walk<'b> {
    budget: &'b Budget,
    visited: usize,
    truncated: bool,
    denied: usize,
    foreign: usize,
}

struct Listing {
    entries: Vec<Entry>,
    total: usize,
    denied: Option<String>,
    /// Обход здесь был неполным: прочитали не всё или не пустили внутрь — значит
    /// любая сумма ниже по дереву есть нижняя оценка.
    incomplete: bool,
}

/// Содержимое каталога одним проходом: каталоги считаются рекурсивно, записии
/// сортируются по RAM. Отказ прочитать каталог возвращается словами в `denied` —
/// пустой список без причины неотличим от пустого каталога.
fn list(at: Place, inner: &str, root_dev: u64, depth: u8, w: &mut Walk) -> Listing {
    let outer = at.outer(inner);
    let rd = match std::fs::read_dir(&outer) {
        Ok(rd) => rd,
        Err(e) => {
            w.denied += 1;
            return Listing {
                entries: Vec::new(),
                total: 0,
                denied: Some(errno_of(&e)),
                incomplete: true,
            };
        }
    };
    let mut entries: Vec<Entry> = Vec::new();
    let mut total = 0usize;
    let mut incomplete = false;
    for item in rd {
        let Ok(item) = item else {
            // dirent не прочитан: запись есть, имени нет. Молча её потерять —
            // значит занижать сумму; считаем и помечаем неполноту.
            total += 1;
            incomplete = true;
            continue;
        };
        total += 1;
        if w.visited >= w.budget.nodes || entries.len() >= w.budget.per_dir {
            w.truncated = true;
            incomplete = true;
            break;
        }
        w.visited += 1;
        let raw = item.file_name();
        let name = raw.to_string_lossy().into_owned();
        // Имя, потерянное при переходе в UTF-8, нельзя ни показать честно, ни
        // удалить тем же путём: называем его отдельным отказом и не идём внутрь.
        let name_ok = name.as_bytes() == raw.as_bytes();
        let child_inner = child_path(inner, &name);
        // `DirEntry::metadata` на Unix не идёт по симлинку — то, что нужно: тип
        // и размер должны принадлежать самой записи, а не её цели.
        let meta = match item.metadata() {
            Ok(meta) => meta,
            Err(e) => {
                entries.push(Entry {
                    name,
                    inner: child_inner,
                    kind: Kind::Special,
                    hold_kb: 0,
                    apparent_kb: 0,
                    stable: Stable { dev: 0, ino: 0 },
                    children: None,
                    entries: None,
                    denied: Some(errno_of(&e)),
                    foreign: false,
                    floor: true,
                });
                incomplete = true;
                continue;
            }
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() {
            Kind::Symlink
        } else if file_type.is_dir() {
            Kind::Dir
        } else if file_type.is_file() {
            Kind::File
        } else {
            Kind::Special
        };
        let dev = meta.dev();
        let foreign = kind == Kind::Dir && dev != root_dev;
        if foreign {
            w.foreign += 1;
        }
        let mut hold = meta.blocks() / 2;
        let mut apparent = meta.len().div_ceil(1024);
        let mut children = None;
        let mut n_entries = None;
        let mut denied = None;
        // Неполность считаем по каждому узлу отдельно: если срезали одного соседа,
        // остальные не обязаны притворяться «не меньше», чем они есть на самом деле.
        let mut cut = false;
        if kind == Kind::Dir {
            if foreign {
                denied = Some("другая ФС (вложенное монтирование): не наша RAM".to_owned());
                cut = true;
            } else if !name_ok {
                denied = Some("имя не читается как UTF-8: не считаем и не удаляем".to_owned());
                cut = true;
            } else if depth < w.budget.depth {
                let sub = list(at, &child_inner, root_dev, depth + 1, w);
                let sum_hold: u64 = sub.entries.iter().map(|c| c.hold_kb).sum();
                let sum_len: u64 = sub.entries.iter().map(|c| c.apparent_kb).sum();
                hold = hold.saturating_add(sum_hold);
                apparent = apparent.saturating_add(sum_len);
                cut = sub.incomplete;
                denied = sub.denied;
                n_entries = Some(sub.total);
                children = Some(sub.entries);
            } else {
                denied = Some("глубина обхода исчерпана: виден только этот уровень".to_owned());
                cut = true;
                w.truncated = true;
            }
        }
        incomplete |= cut;
        entries.push(Entry {
            name,
            inner: child_inner,
            kind,
            hold_kb: hold,
            apparent_kb: apparent,
            stable: Stable {
                dev,
                ino: meta.ino(),
            },
            children,
            entries: n_entries,
            denied,
            foreign,
            floor: cut,
        });
    }
    // Тяжёлое наверху — ровно как в ncdu: чинят ведь самое большое.
    entries.sort_by(|a, b| b.hold_kb.cmp(&a.hold_kb).then_with(|| a.name.cmp(&b.name)));
    // Записей больше, чем показано (срез по бюджету) — сумма ниже по дереву
    // обязана читаться как «не меньше».
    incomplete |= total > entries.len();
    Listing {
        entries,
        total,
        denied: None,
        incomplete,
    }
}

/// Обход дерева. Корнем обязана быть volatile-ФС — иначе мы обходим диск, а
/// обещали дерево в памяти, и удаление отсюда попало бы по диску.
pub fn scan(at: Place, inner: &str, budget: &Budget) -> Scan {
    let mut out = Scan {
        at,
        inner: inner.to_owned(),
        fstype: None,
        entries: Vec::new(),
        used_kb: None,
        total_kb: None,
        visited: 0,
        truncated: false,
        denied: 0,
        foreign: 0,
        err: None,
    };
    if !is_inner_path(inner) {
        out.err = Some("ждём абсолютный путь внутри namespace без «..»".to_owned());
        return out;
    }
    match volatile(at, inner) {
        Ok(Some(kind)) => out.fstype = Some(kind),
        Ok(None) => {
            out.err = Some(format!(
                "{inner} — не tmpfs/ramfs: дерево считаем и удаляем только в памяти"
            ));
            return out;
        }
        Err(e) => {
            out.err = Some(e);
            return out;
        }
    }
    let outer = at.outer(inner);
    let meta = match std::fs::metadata(&outer) {
        Ok(meta) => meta,
        Err(e) => {
            out.err = Some(format!("{outer}: {}", errno_of(&e)));
            return out;
        }
    };
    if !meta.is_dir() {
        out.err = Some(format!("{inner} — не каталог"));
        return out;
    }
    let mut w = Walk {
        budget,
        visited: 0,
        truncated: false,
        denied: 0,
        foreign: 0,
    };
    let listing = list(at, inner, meta.dev(), 1, &mut w);
    out.entries = listing.entries;
    out.visited = w.visited;
    out.truncated = w.truncated;
    out.denied = w.denied;
    out.foreign = w.foreign;
    // statvfs по ФС — независимая проверка суммы: занятое обязано быть не меньше
    // того, что набралось по дереву.
    if let Some((used, total)) = super::inside::statvfs_kb(&outer) {
        out.used_kb = Some(used);
        out.total_kb = Some(total);
    }
    out
}

/// Что разрешено удалять данным действием. Разделение принципиальное: unlink
/// каталога невозможен, а рекурсивный проход по файлу бессмысленен — и то и другое
/// обязано быть отказом, а не «ну мы как бы поняли».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    File,
    Tree,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Deletion {
    pub files: usize,
    pub dirs: usize,
    pub freed_kb: u64,
    /// Что не удалось удалить — с причиной по каждому.
    pub failed: Vec<(String, String)>,
    /// Что оставили намеренно: чужая ФС, каталог, который не опустел.
    pub skipped: Vec<(String, String)>,
    pub err: Option<String>,
}

impl Deletion {
    pub fn refused(&self) -> bool {
        self.err.is_some()
    }
}

/// Собирает дерево к удалению: файлы — в порядке обхода, каталоги — в обратном
/// (глубокие раньше, иначе `rmdir` упрётся в непустой каталог). `Err` — обход не
/// удалось пройти целиком: частичное удаление каталога оставило бы половину
/// дерева, поэтому такого случая мы не удаляем вовсе.
#[allow(clippy::too_many_arguments)] // рекурсия несёт состояние обхода; box'ить его в структуру ради lint'а дороже
fn plan(
    at: Place,
    inner: &Path,
    root_dev: u64,
    depth: u8,
    b: &Budget,
    w: &mut Walk,
    files: &mut Vec<(PathBuf, u64)>,
    dirs: &mut Vec<PathBuf>,
    skipped: &mut Vec<(String, String)>,
) -> Result<(), String> {
    if w.visited >= b.nodes || depth > b.depth {
        return Err("дерево больше бюджета обхода".to_owned());
    }
    let dir = at.outer_path(inner);
    let rd = std::fs::read_dir(&dir).map_err(|e| errno_of(&e))?;
    for item in rd {
        let Ok(item) = item else {
            return Err("dirent не прочитан: список неполон".to_owned());
        };
        w.visited += 1;
        if w.visited >= b.nodes {
            return Err("дерево больше бюджета обхода".to_owned());
        }
        let name = item.file_name();
        let child_inner = inner.join(&name);
        let meta = match item.metadata() {
            Ok(meta) => meta,
            Err(e) => return Err(errno_of(&e)),
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            if meta.dev() != root_dev {
                // Вложенный mount: его содержимое не наша RAM и не наша
                // ответственность — оставляем целиком, включая сам каталог.
                skipped.push((
                    child_inner.to_string_lossy().into_owned(),
                    "другая ФС (вложенное монтирование)".to_owned(),
                ));
                continue;
            }
            plan(
                at,
                &child_inner,
                root_dev,
                depth + 1,
                b,
                w,
                files,
                dirs,
                skipped,
            )?;
            dirs.push(child_inner);
            continue;
        }
        files.push((at.outer_path(&child_inner), meta.blocks() / 2));
    }
    Ok(())
}

fn unlink(path: &Path, shown: &str, out: &mut Deletion) {
    match std::fs::remove_file(path) {
        Ok(()) => {
            log::debug!("[du::unlink] OK path={path:?}");
            out.files += 1;
        }
        Err(e) => {
            let err = errno_of(&e);
            log::debug!("[du::unlink] FAIL path={path:?} err={err}");
            out.failed.push((shown.to_owned(), err));
        }
    }
}

/// Удаляет узел tmpfs. `want` — идентичность из замера: если узел под курсором
/// заменили, удалять нельзя даже по «правильному» пути. `budget` — тот же предел
/// обхода, что и у браузера: иначе экран покажет дерево побольше, а удаление
/// откажется словами «дерево больше бюджета обхода».
pub fn remove(
    at: Place,
    inner: &str,
    want: Option<Stable>,
    target: Target,
    budget: &Budget,
) -> Deletion {
    log::debug!("[du::remove] at={at:?} inner={inner:?} want={want:?} target={target:?}");
    let mut out = Deletion::default();
    if !is_inner_path(inner) {
        out.err = Some("ждём абсолютный путь внутри namespace без «..»".to_owned());
        log::debug!("[du::remove] FAIL is_inner_path");
        return out;
    }
    if inner == "/" {
        out.err = Some("корень namespace'а — не файл: ждём конкретный путь".to_owned());
        log::debug!("[du::remove] FAIL inner=/");
        return out;
    }
    // Сначала — самое грубое: не tmpfs. Проверка идёт до всего остального,
    // потому что она одна решает, имеем ли мы право тут что-либо удалять.
    match volatile(at, inner) {
        Ok(Some(kind)) => log::debug!("[du::remove] volatile OK kind={kind}"),
        Ok(None) => {
            out.err = Some(format!("{inner} — не tmpfs/ramfs: с диска не удаляем"));
            log::debug!("[du::remove] FAIL volatile=None");
            return out;
        }
        Err(e) => {
            log::debug!("[du::remove] FAIL volatile={e:?}");
            out.err = Some(e);
            return out;
        }
    }
    // Точка монтирования — не файл: удалив её содержимое, мы вычистили бы чужую
    // ФС целиком, а сама проверка без списка точек невозможна.
    let points = match mount_points(at) {
        Ok(points) => {
            log::debug!("[du::remove] mount_points OK count={}", points.len());
            points
        }
        Err(e) => {
            out.err = Some(format!("точки монтирования не прочитаны: {e}"));
            log::debug!("[du::remove] FAIL mount_points={e:?}");
            return out;
        }
    };
    if points.iter().any(|p| p == inner) {
        out.err = Some(format!(
            "{inner} — точка монтирования: файлы не трогаем, снимает маунты не этот инструмент"
        ));
        log::debug!("[du::remove] FAIL is_mountpoint");
        return out;
    }
    let shown = Path::new(inner);
    let outer = at.outer_path(shown);
    log::debug!("[du::remove] outer={outer:?}");
    let meta = match std::fs::symlink_metadata(&outer) {
        Ok(meta) => {
            log::debug!(
                "[du::remove] symlink_metadata OK dev={} ino={} is_dir={} blocks={}",
                meta.dev(),
                meta.ino(),
                meta.is_dir(),
                meta.blocks()
            );
            meta
        }
        Err(e) => {
            out.err = Some(format!("{}: {}", at.outer(inner), errno_of(&e)));
            log::debug!("[du::remove] FAIL symlink_metadata={e:?}");
            return out;
        }
    };
    if let Some(want) = want {
        if want.dev != meta.dev() || want.ino != meta.ino() {
            log::debug!(
                "[du::remove] FAIL want mismatch: dev {}≠{} ino {}≠{}",
                want.dev,
                meta.dev(),
                want.ino,
                meta.ino()
            );
            out.err = Some(format!(
                "{inner} — узел под курсором заменили с момента замера (inode {} → {}): снимите дерево заново (`e`)",
                want.ino,
                meta.ino()
            ));
            return out;
        }
        log::debug!(
            "[du::remove] want check OK dev={} ino={}",
            want.dev,
            want.ino
        );
    }
    let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
    match (target, is_dir) {
        (Target::File, true) => {
            out.err = Some(format!(
                "{inner} — каталог: файлы удаляем по одному, каталог целиком — отдельное действие"
            ));
            return out;
        }
        (Target::Tree, false) => {
            out.err = Some(format!(
                "{inner} — не каталог: для удаления файла не нужен рекурсивный проход"
            ));
            return out;
        }
        _ => {}
    }
    if !is_dir {
        // Симлинк удаляем как ссылку, а не как то, куда она ведёт: цель может
        // жить на диске или в чужом namespace.
        out.freed_kb = meta.blocks() / 2;
        unlink(&outer, inner, &mut out);
        return out;
    }
    if meta.ino() == 2 {
        out.err = Some(format!(
            "{inner} — корень самой ФС: его чистит тот, кто монтировал"
        ));
        return out;
    }
    let mut w = Walk {
        budget,
        visited: 0,
        truncated: false,
        denied: 0,
        foreign: 0,
    };
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    if let Err(e) = plan(
        at,
        shown,
        meta.dev(),
        1,
        budget,
        &mut w,
        &mut files,
        &mut dirs,
        &mut out.skipped,
    ) {
        // Срезанный или непрочитанный обход = частичное удаление. Отказ словами.
        out.err = Some(format!(
            "{inner} — дерево не обошлося целиком ({e}): удаляем по частям, иначе половина останется без счёта"
        ));
        return out;
    }
    let freed: u64 = files.iter().map(|(_, kb)| *kb).sum();
    for (path, _) in &files {
        let shown = path.to_string_lossy().into_owned();
        unlink(path, &shown, &mut out);
    }
    for dir in &dirs {
        let shown = dir.to_string_lossy().into_owned();
        match std::fs::remove_dir(at.outer_path(dir)) {
            Ok(()) => out.dirs += 1,
            Err(e) => out
                .skipped
                .push((shown, format!("каталог не опустел: {}", errno_of(&e)))),
        }
    }
    // Сам каталог — последним: до детей его удалить нельзя.
    match std::fs::remove_dir(outer.clone()) {
        Ok(()) => out.dirs += 1,
        Err(e) => out.failed.push((
            inner.to_owned(),
            format!("сам каталог не удалён: {}", errno_of(&e)),
        )),
    }
    out.freed_kb = freed;
    out
}

/// Одна уникальная volatile-ФС: точка, дубликаты точек (`bind`), измерение и путь,
/// которым мы её видим. Это верхний уровень браузера — и для наших tmpfs, и для
/// tmpfs внутри домена; различается только `Place`.
#[derive(Debug, Clone, Serialize)]
pub struct Root {
    pub mountpoint: String,
    pub dev: String,
    /// Другие точки той же ФС: та же память, вторая строка посчитала бы её дважды.
    pub also: Vec<String>,
    /// Путь, которым мы её видим (для домена — через `/proc/<pid>/root`).
    pub via: String,
    pub used_kb: Option<u64>,
    pub total_kb: Option<u64>,
    /// Почему не измерена — словами, а не нулём.
    pub unreadable: Option<String>,
}

/// Список volatile-ФС места, дедуплицированный по `major:minor` и упорядоченный по
/// занятому. Дедупликация обязательна: bind-монтирование той же tmpfs в другую
/// точку — это та же RAM, и вторая строка удвоила бы сумму.
pub fn volatile_roots(at: Place) -> (Vec<Root>, Option<String>) {
    let mounts = match mounts_of(at.probe_pid()) {
        Ok(m) => m,
        Err(e) => return (Vec::new(), Some(e)),
    };
    let mut roots = Vec::new();
    for (m, also) in distinct_volatile(&mounts) {
        let via = at.outer(&m.mountpoint);
        let (used_kb, total_kb, unreadable) = match statvfs_kb(&via) {
            Some((u, t)) => (Some(u), Some(t), None),
            None => (None, None, Some(format!("{via}: statvfs не прочитан"))),
        };
        roots.push(Root {
            mountpoint: m.mountpoint,
            dev: m.dev,
            also,
            via,
            used_kb,
            total_kb,
            unreadable,
        });
    }
    roots.sort_by(|a, b| {
        b.used_kb
            .unwrap_or(0)
            .cmp(&a.used_kb.unwrap_or(0))
            .then_with(|| a.mountpoint.cmp(&b.mountpoint))
    });
    (roots, None)
}

/// Куда можно вернуться: путь и курсор на нём. Без этого подъём из каталога
/// бросал бы курсор в начало списка — а после удаления файла там уже другой ряд.
#[derive(Debug, Clone)]
struct Frame {
    fs: Option<String>,
    path: Option<String>,
    cursor: usize,
}

/// Состояние ncdu-браузера: список filesystem'ов → дерево → дерево. Один и тот же
/// тип живёт в плоскости `tmpfs+shm` (`Place::Ours`) и во вкладке «tmpfs» окна
/// домена (`Place::Through(pid)`); различается только `at`, и потому навигация,
/// ряды и цели у обоих входов общие.
#[derive(Debug, Clone)]
pub struct Browser {
    pub at: Place,
    pub budget: Budget,
    pub roots: Vec<Root>,
    pub roots_err: Option<String>,
    /// `None` — наверху, список filesystem'ов. Иначе — путь того корня, внутри
    /// которого мы ходим (mountpoint ФС или путь, с которого начали обход).
    pub fs: Option<String>,
    /// Текущий каталог внутри дерева; `None` — корень дерева.
    pub path: Option<String>,
    pub scan: Option<Scan>,
    pub cursor: usize,
    history: Vec<Frame>,
}

impl Browser {
    pub fn new(at: Place) -> Self {
        Self::with_budget(at, Budget::default())
    }

    /// Тот же браузер с заданным пределом обхода (`--du-budget` и родня). Браузер
    /// и удаление обязаны ходить в один бюджет — иначе экран покажет дерево, а `c`
    /// откажется его удалять.
    pub fn with_budget(at: Place, budget: Budget) -> Self {
        let (roots, roots_err) = volatile_roots(at);
        Self {
            at,
            budget,
            roots,
            roots_err,
            fs: None,
            path: None,
            scan: None,
            cursor: 0,
            history: Vec::new(),
        }
    }

    pub fn on_fs_list(&self) -> bool {
        self.fs.is_none()
    }

    /// Что сейчас открыто — корень дерева или каталог в нём.
    pub fn current(&self) -> Option<&str> {
        self.path.as_deref().or(self.fs.as_deref())
    }

    /// ФС, внутри которой мы находимся — заголовок и независимая проверка суммы.
    pub fn root(&self) -> Option<&Root> {
        let fs = self.fs.as_deref()?;
        self.roots.iter().find(|r| r.mountpoint == fs)
    }

    fn frame(&self) -> Frame {
        Frame {
            fs: self.fs.clone(),
            path: self.path.clone(),
            cursor: self.cursor,
        }
    }

    /// Спуск: с списка filesystem'ов — по точке монтирования, внутри дерева — по
    /// пути каталога. Отказ не молчит: `scan.err` покажет причину рядом с тем же
    /// путём, на который надавили.
    pub fn enter(&mut self, inner: &str) {
        self.history.push(self.frame());
        if self.fs.is_none() {
            self.fs = Some(inner.to_owned());
            self.path = None;
        } else {
            self.path = Some(inner.to_owned());
        }
        self.cursor = 0;
        self.rescan();
    }

    /// Подъём — с курсором туда, где он стоял. `false` — выше уже некуда.
    pub fn leave(&mut self) -> bool {
        let Some(f) = self.history.pop() else {
            return false;
        };
        self.fs = f.fs;
        self.path = f.path;
        self.cursor = f.cursor;
        self.rescan();
        true
    }

    pub fn rescan(&mut self) {
        self.scan = self.current().map(|p| scan(self.at, p, &self.budget));
    }

    /// Дёшево и часто: список ФС и его занятость. Дерево переснимается только по
    /// `e` — обход в десятки тысяч узлов в опрос вставлять нельзя.
    pub fn refresh_roots(&mut self) {
        let (roots, err) = volatile_roots(self.at);
        self.roots = roots;
        self.roots_err = err;
    }

    pub fn clamp(&mut self, rows: usize) {
        self.cursor = if rows == 0 {
            0
        } else {
            self.cursor.min(rows - 1)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    /// Дерево для тестов живёт в `/dev/shm`: это tmpfs всегда, а не «повезёт с
    /// TMPDIR»; на диске наши же проверки отказались бы его трогать — верно, но
    /// бесполезно.
    fn sandbox(tag: &str) -> PathBuf {
        let dir =
            Path::new("/dev/shm").join(format!("linux-ram-tool-du-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("tmpfs должен быть смонтирован");
        dir
    }

    fn inner(dir: &Path) -> String {
        dir.to_string_lossy().into_owned()
    }

    fn file(path: &Path, kb: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![7u8; (kb as usize) * 1024]).unwrap();
        f.sync_all().ok();
    }

    fn hold_of<'a>(entries: &'a [Entry], name: &str) -> &'a Entry {
        entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("нет записи {name}"))
    }

    #[test]
    fn test_dev_pair_matches_mountinfo_encoding() {
        // Кодирование `st_dev` проверяем на настоящих данных: `major:minor` из
        // mountinfo обязан совпасть с нашим разбором, иначе дедупликация bind
        // монтирований молча развалится.
        let meta = fs::metadata("/dev/shm").expect("/dev/shm обязана быть");
        let text = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let dev = text
            .lines()
            .find(|l| l.split_whitespace().nth(4) == Some("/dev/shm"))
            .and_then(|l| l.split_whitespace().nth(2).map(str::to_owned));
        let Some(dev) = dev else { return };
        assert_eq!(
            dev_str(meta.dev()),
            dev,
            "разбор st_dev не тот, что в mountinfo"
        );
        assert_eq!(dev_pair(173), (0, 173));
    }

    #[test]
    fn test_scan_sums_directories_and_sorts_by_ram() {
        let root = sandbox("sum");
        file(&root.join("big.bin"), 64);
        file(&root.join("sub/deep/deeper.bin"), 32);
        file(&root.join("sub/small.bin"), 8);
        let scan = scan(Place::Ours, &inner(&root), &Budget::default());
        assert!(scan.ok(), "обход отказался: {:?}", scan.err);
        assert_eq!(scan.fstype, Some("tmpfs"));
        let sub = hold_of(&scan.entries, "sub");
        // Σ детей, а не только собственный dirent: ровно то, за чем обход.
        assert!(
            sub.hold_kb >= 40,
            "каталог не собрал детей: {}",
            sub.hold_kb
        );
        let deep = hold_of(sub.children.as_ref().unwrap(), "deep");
        assert!(deep.hold_kb >= 32);
        assert!(sub.apparent_kb >= 40, "длина каталога не собралась");
        assert_eq!(
            hold_of(&scan.entries, "big.bin").name,
            scan.entries[0].name,
            "самое тяжёлое обязано быть первым"
        );
        assert!(!sub.floor, "полный обход не имеет права быть «не меньше»");
        assert!(scan.visited > 3);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_scan_refuses_disk_and_names_the_reason() {
        // procfs — гарантированно не tmpfs, и отказ обязан называть причину, а не
        // возвращать пустой список.
        assert_eq!(volatile(Place::Ours, "/proc").unwrap(), None);
        let scan = scan(Place::Ours, "/proc", &Budget::default());
        let err = scan.err.expect("обход диска обязан быть отказом");
        assert!(err.contains("не tmpfs"), "отказ не называет причину: {err}");
        assert!(scan.entries.is_empty());
    }

    #[test]
    fn test_scan_reports_unreadable_dir_in_words() {
        // Не-каталог внутрь не пускает с конкретным errno — это тот же путь, что
        // и EACCES на чужом каталоге домена, и молчать он не обязан.
        let dev = fs::metadata("/etc").unwrap().dev();
        let b = Budget::default();
        let mut w = Walk {
            budget: &b,
            visited: 0,
            truncated: false,
            denied: 0,
            foreign: 0,
        };
        let listing = list(Place::Ours, "/etc/hostname", dev, 1, &mut w);
        let denied = listing.denied.expect("не-каталог обязан быть назван");
        assert!(denied.contains("ENOTDIR"), "нет имени ошибки: {denied}");
        assert!(listing.incomplete, "неполный обход обязан быть помечен");
    }

    #[test]
    fn test_scan_cut_by_budget_is_a_floor_not_a_sum() {
        let root = sandbox("cut");
        file(&root.join("a/a1.bin"), 16);
        file(&root.join("a/a2.bin"), 16);
        file(&root.join("a/a3.bin"), 16);
        file(&root.join("b.bin"), 16);
        let full = scan(Place::Ours, &inner(&root), &Budget::default());
        let tight = scan(
            Place::Ours,
            &inner(&root),
            &Budget {
                nodes: 2,
                depth: 12,
                per_dir: 10,
            },
        );
        assert!(tight.truncated, "срез обязан быть назван");
        let sum = |s: &Scan| s.entries.iter().map(|e| e.hold_kb).sum::<u64>();
        assert!(
            sum(&tight) < sum(&full),
            "срезанный обход не занижает сумму: {} против {}",
            sum(&tight),
            sum(&full)
        );
        assert!(
            tight.entries.iter().any(|e| e.floor),
            "заниженная сумма обязана быть помечена как «не меньше»"
        );
        assert!(
            full.entries.iter().all(|e| !e.floor),
            "полный обход не имеет права притворяться неполным"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_remove_refuses_mountpoint_and_disk() {
        let d = remove(
            Place::Ours,
            "/dev/shm",
            None,
            Target::Tree,
            &Budget::default(),
        );
        let err = d.err.expect("точку монтирования удалять нельзя");
        assert!(err.contains("точка монтирования"), "отказ не назван: {err}");
        assert_eq!(d.files, 0, "отказ обязан ничего не удалить");

        let d = remove(
            Place::Ours,
            "/proc/self",
            None,
            Target::File,
            &Budget::default(),
        );
        let err = d.err.expect("с диска не удаляем");
        assert!(err.contains("не tmpfs"), "отказ не назван: {err}");
    }

    #[test]
    fn test_remove_file_refuses_dirs_and_frees_the_bytes() {
        let root = sandbox("file");
        file(&root.join("sub/keep.bin"), 24);
        let dir_inner = inner(&root.join("sub"));
        let d = remove(
            Place::Ours,
            &dir_inner,
            None,
            Target::File,
            &Budget::default(),
        );
        let err = d.err.expect("каталог через unlink — отказ");
        assert!(err.contains("каталог"), "отказ не назван: {err}");

        let file_inner = inner(&root.join("sub/keep.bin"));
        let before = super::super::inside::statvfs_kb(&inner(&root)).unwrap().0;
        let d = remove(
            Place::Ours,
            &file_inner,
            None,
            Target::File,
            &Budget::default(),
        );
        assert!(!d.refused(), "удаление отказало: {:?}", d.err);
        assert_eq!(d.files, 1);
        assert!(
            d.freed_kb >= 24,
            "освобождение не посчитано: {}",
            d.freed_kb
        );
        assert!(!root.join("sub/keep.bin").exists());
        let after = super::super::inside::statvfs_kb(&inner(&root)).unwrap().0;
        assert!(after < before, "statvfs не увидел освобождения");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_remove_tree_deletes_deepest_first() {
        let root = sandbox("tree");
        file(&root.join("a/deep/one.bin"), 12);
        file(&root.join("a/deep/two.bin"), 12);
        file(&root.join("a/other.bin"), 12);
        let target = inner(&root.join("a"));
        let d = remove(Place::Ours, &target, None, Target::Tree, &Budget::default());
        assert!(!d.refused(), "удаление отказало: {:?}", d.err);
        assert_eq!(d.files, 3, "удалено файлов: {}", d.files);
        assert_eq!(d.dirs, 2, "удалено каталогов: {}", d.dirs);
        assert!(
            d.freed_kb >= 36,
            "не посчитано освобождение: {}",
            d.freed_kb
        );
        assert!(!root.join("a").exists(), "каталог обязан уйти последним");
        assert!(
            d.failed.is_empty() && d.skipped.is_empty(),
            "чистое удаление дало шум: {:?} {:?}",
            d.failed,
            d.skipped
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_remove_refuses_a_replaced_inode() {
        let root = sandbox("stale");
        file(&root.join("victim/keep.bin"), 8);
        let target = inner(&root.join("victim"));
        let meta = fs::symlink_metadata(&target).unwrap();
        let want = Stable {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        // Путь тот же, узел другой: курсор устарел, и удалять по нему нельзя.
        fs::remove_dir_all(root.join("victim")).unwrap();
        fs::create_dir_all(root.join("victim")).unwrap();
        file(&root.join("victim/new.bin"), 8);
        let d = remove(
            Place::Ours,
            &target,
            Some(want),
            Target::Tree,
            &Budget::default(),
        );
        let err = d.err.expect("устаревший курсор обязан быть отказом");
        assert!(err.contains("заменили"), "отказ не назван: {err}");
        assert!(root.join("victim/new.bin").exists(), "отказ что-то удалил");
        fs::remove_dir_all(&root).ok();
    }

    /// Настоящую вложенную точку монтирования без прав не сделать, поэтому
    /// проверяем сам предикат: каталог с другим `st_dev` обязан быть помечен чужим,
    /// не посчитан в нашу RAM и не обойдён — ровно то, что случится с bind-монтом
    /// диска внутри tmpfs домена.
    #[test]
    fn test_directory_on_another_device_is_marked_foreign() {
        let root = sandbox("foreign");
        file(&root.join("nest/inside.bin"), 16);
        file(&root.join("own.bin"), 8);
        let b = Budget::default();
        let mut ours = Walk {
            budget: &b,
            visited: 0,
            truncated: false,
            denied: 0,
            foreign: 0,
        };
        let real = list(
            Place::Ours,
            &inner(&root),
            fs::metadata(&root).unwrap().dev(),
            1,
            &mut ours,
        );
        let nest = hold_of(&real.entries, "nest");
        assert!(!nest.foreign, "свой каталог не обязан быть чужим");
        assert!(
            nest.hold_kb >= 16,
            "свой каталог обязан считаться: {}",
            nest.hold_kb
        );

        let mut alien = Walk {
            budget: &b,
            visited: 0,
            truncated: false,
            denied: 0,
            foreign: 0,
        };
        // «Корень на другой ФС» — как если бы весь этот каталог был другим монтированием.
        let claim = list(
            Place::Ours,
            &inner(&root),
            fs::metadata(&root).unwrap().dev() ^ 0o400,
            1,
            &mut alien,
        );
        let nest = hold_of(&claim.entries, "nest");
        assert!(nest.foreign, "чужая ФС не помечена");
        assert!(nest.children.is_none(), "внутрь чужой ФС идти нельзя");
        let reason = nest.denied.clone().expect("причина обязана быть названа");
        assert!(reason.contains("другая ФС"), "отказ не назван: {reason}");
        assert_eq!(alien.foreign, 1);
        assert!(
            nest.hold_kb < 16,
            "в чужую ФС не должно попасть ни байта: {}",
            nest.hold_kb
        );
        fs::remove_dir_all(&root).ok();
    }

    /// Список filesystem'ов: `major:minor` не повторяется (иначе одна и та же RAM
    /// досталась бы двум строкам), и неизмеренная обязана быть названа, а не
    /// показана нулём.
    #[test]
    fn test_volatile_roots_lists_each_superblock_once() {
        let (roots, err) = volatile_roots(Place::Ours);
        assert!(err.is_none(), "свой mountinfo читается: {err:?}");
        let mut devs: Vec<&str> = roots.iter().map(|r| r.dev.as_str()).collect();
        devs.sort_unstable();
        let n = devs.len();
        devs.dedup();
        assert_eq!(
            devs.len(),
            n,
            "tmpfs попала в список дважды через bind-маунт"
        );
        assert!(
            roots
                .windows(2)
                .all(|w| w[0].used_kb.unwrap_or(0) >= w[1].used_kb.unwrap_or(0)),
            "список не упорядочен по занятому"
        );
        for r in &roots {
            assert!(
                r.used_kb.is_some() || r.unreadable.is_some(),
                "нет ни измерения, ни причины: {r:?}"
            );
        }
    }

    /// Навигация: подъём возвращает не только путь, но и курсор — иначе после
    /// удаления файла курсор оказывался бы на чужом ряду, а `c` ждал бы не там.
    #[test]
    fn test_browser_remembers_where_you_came_from() {
        let root = sandbox("browse");
        file(&root.join("deep/deeper/x.bin"), 8);
        let mut b = Browser::new(Place::Ours);
        assert!(b.on_fs_list(), "браузер стартует со списка filesystem'ов");
        b.clamp(0);
        assert_eq!(b.cursor, 0, "на пустом списке курса нет");
        b.cursor = 3;
        b.enter(&inner(&root));
        assert!(b.scan.is_some(), "дерево не снято");
        assert_eq!(b.current(), Some(inner(&root)).as_deref());
        b.cursor = 2;
        b.enter(&inner(&root.join("deep")));
        assert_eq!(b.current(), Some(inner(&root.join("deep"))).as_deref());
        assert!(b.leave(), "из дерева обязан быть выход");
        assert_eq!(b.current(), Some(inner(&root)).as_deref());
        assert_eq!(b.cursor, 2, "курсор обязан вернуться туда, откуда ушли");
        b.cursor = 7;
        assert!(b.leave(), "из дерева обязан быть выход наверх");
        assert!(b.on_fs_list());
        assert_eq!(b.cursor, 3, "вернулись на список — и на тот же ряд");
        assert!(!b.leave(), "выше списка идти некуда: отказ, а не петля");
        fs::remove_dir_all(&root).ok();
    }
}
