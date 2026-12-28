//! Панель управления: освобождение памяти по лестнице эскалации.
//!
//! Три инварианта здесь важнее удобства:
//!
//! 1. **Разрешает проба, а не `euid`.** Мы можем быть root, а `/sys/fs/cgroup` —
//!    примонтирован read-only (норма для контейнера). Права берутся из `Availability`,
//!    которую `ledger` собрал фактическим `open(O_WRONLY)`.
//! 2. **По умолчанию dry-run.** Настоящее действие требует явного `--apply` (в CLI)
//!    или второго подтверждения той же клавишей (в TUI).
//! 3. **Ступени упорядочены по обратимости.** Призраков убираем до убийства,
//!    SIGTERM — до SIGKILL; `cgroup.kill` — единственный способ достать процессы,
//!    невидимые в нашем pid namespace.
//!
//! Порядок ступеней — см. docs/PLAN.md §5.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::ledger::{Availability, Snapshot};
use crate::tui::Plane;
use crate::view;

/// Ступени лестницы: чем меньше номер, тем легче откатить.
pub const LADDER: [&str; 9] = [
    "наблюдать",
    "остановить (SIGSTOP)",
    "ограничить memory.high",
    "заморозить (cgroup.freeze)",
    "сжать (memory.reclaim)",
    "освободить shmem",
    "выгрузить (madv_pageout)",
    "завершить (SIGTERM)",
    "убить (SIGKILL)",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Action {
    /// Единственный способ освободить память процессов из чужого pid namespace.
    KillCgroup {
        path: String,
    },
    Kill {
        pid: u32,
    },
    /// Файл уже удалён, RAM держит дескриптор: обнуляем то, что ещё имеет имя.
    ReapGhosts {
        pid: u32,
    },
    /// Удаление файла tmpfs внутри чужого mount namespace через `/proc/<pid>/root`.
    RemoveTmpfsFile {
        through_pid: u32,
        path: String,
    },
    RemoveShm {
        shmid: u64,
    },
}

impl Action {
    pub fn ladder(&self) -> &'static str {
        match self {
            Action::ReapGhosts { .. }
            | Action::RemoveTmpfsFile { .. }
            | Action::RemoveShm { .. } => LADDER[5],
            Action::Kill { .. } | Action::KillCgroup { .. } => LADDER[8],
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Action::KillCgroup { path } => format!("cgroup.kill {path}"),
            Action::Kill { pid } => format!("SIGKILL {pid}"),
            Action::ReapGhosts { pid } => format!("призраки pid {pid}"),
            Action::RemoveTmpfsFile { through_pid, path } => {
                format!("unlink {path} (через pid {through_pid})")
            }
            Action::RemoveShm { shmid } => format!("shmctl(IPC_RMID) #{shmid}"),
        }
    }

    /// Что способно отказать ещё до попытки. Отказ по пробe, не по «мы же root».
    pub fn gate(&self, av: &Availability) -> Result<(), String> {
        match self {
            Action::KillCgroup { .. } => {
                if av.cgroup_kill {
                    Ok(())
                } else if !av.cgroup_fs_writable {
                    Err("/sys/fs/cgroup read-only: cgroup.kill недоступен".into())
                } else {
                    Err("нет пишущего cgroup.kill".into())
                }
            }
            Action::Kill { .. } | Action::ReapGhosts { .. } => {
                if av.euid_root {
                    Ok(())
                } else {
                    Err("чужой процесс без root даст EPERM".into())
                }
            }
            Action::RemoveTmpfsFile { .. } | Action::RemoveShm { .. } => {
                if av.euid_root {
                    Ok(())
                } else {
                    Err("чужие namespace и SysV требуют root".into())
                }
            }
        }
    }
}

/// Двухшаговое подтверждение: сначала «что будет», потом «делай».
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    Staged(Action),
    Armed(Action),
}

impl Pending {
    pub fn action(&self) -> &Action {
        match self {
            Pending::Staged(a) | Pending::Armed(a) => a,
        }
    }

    pub fn prompt(&self, dry_run: bool) -> String {
        let mode = if dry_run {
            "dry-run"
        } else {
            "БОЕВОЙ РЕЖИМ"
        };
        match self {
            Pending::Staged(a) => {
                format!("[{mode}] {} — повтори c для подтверждения", a.describe())
            }
            Pending::Armed(a) => format!(
                "[{mode}] {} — подтверждено, исполнения не отменить",
                a.describe()
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied(pub String);

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Цель действия для выделенной строки — минимальная подходящая ступень.
/// Если процесс держит удалённый файл, сначала пробуем освободить файл, а не убивать.
pub fn target_for(snap: &Snapshot, plane: Plane, sel: usize) -> Option<Action> {
    match plane {
        Plane::Balance | Plane::Caps => None,
        Plane::Processes => {
            let ranked = view::ranked_processes(snap);
            let p = ranked.into_iter().nth(sel)?;
            let pid = p.pid;
            Some(if p.deleted_holders.is_empty() {
                Action::Kill { pid }
            } else {
                Action::ReapGhosts { pid }
            })
        }
        Plane::Cgroup => {
            let ranked = view::ranked_cgroups(snap);
            let c = ranked.into_iter().nth(sel)?;
            Some(Action::KillCgroup {
                path: c.path.clone(),
            })
        }
        Plane::Shmem => {
            let mounts = view::ranked_tmpfs(snap);
            if let Some(_m) = mounts.get(sel) {
                // Файлы tmpfs покажем отдельно: без списка файла удалять нечего.
                None
            } else {
                let seg = snap.owners.sysv.get(sel - mounts.len())?;
                Some(Action::RemoveShm { shmid: seg.shmid })
            }
        }
    }
}

/// Защита от самоубийства: init, ядро, свои предки, свой pid.
#[derive(Debug, Clone)]
pub struct Guard {
    self_pid: u32,
    protected: Vec<u32>,
}

impl Default for Guard {
    fn default() -> Self {
        Self::current()
    }
}

impl Guard {
    pub fn current() -> Self {
        let self_pid = std::process::id();
        let mut protected = vec![0u32, 1, 2, self_pid];
        protected.extend(ancestors(self_pid));
        Guard {
            self_pid,
            protected,
        }
    }

    pub fn is_protected(&self, pid: u32) -> bool {
        self.protected.contains(&pid)
    }

    pub fn why(&self, pid: u32) -> String {
        if pid <= 1 {
            return "pid 0/1 — init убивать нельзя".into();
        }
        if pid == 2 {
            return "pid 2 — kthreadd, родитель ядерных потоков".into();
        }
        if pid == self.self_pid {
            return "это мы сами".into();
        }
        "наш предок: умрём вместе с сессией".into()
    }

    /// Родитель из `/proc/PID/status`; `None`, если процесс уже исчез.
    fn ppid(pid: u32) -> Option<u32> {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|l| {
                l.strip_prefix("PPid:")
                    .and_then(|v| v.trim().parse::<u32>().ok())
            })
    }

    /// Ядерные потоки: пустая `cmdline` **и** родитель — `kthreadd`. По одной лишь
    /// пустой `cmdline` нельзя: у только что запущенного нашего ребёнка она читается
    /// пустой в окне между `fork` и `exec`, и живой процесс уехал бы в отказ.
    pub fn is_kernel_thread(pid: u32) -> bool {
        let empty_cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| b.is_empty())
            .unwrap_or(false);
        empty_cmdline && Self::ppid(pid) == Some(2)
    }

    pub fn check(&self, pid: u32) -> Result<(), Denied> {
        if self.is_protected(pid) {
            return Err(Denied(self.why(pid)));
        }
        if Self::is_kernel_thread(pid) {
            return Err(Denied(format!(
                "pid {pid} — ядерный поток, сигнал игнорируется"
            )));
        }
        Ok(())
    }
}

fn ancestors(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = pid;
    for _ in 0..64 {
        let Some(ppid) = Guard::ppid(cur) else {
            break;
        };
        if ppid == 0 || out.contains(&ppid) {
            break;
        }
        out.push(ppid);
        cur = ppid;
    }
    out
}

/// tmpfs-точки из снимка — единственный полигон, где unlink вообще допустим.
pub fn tmpfs_roots(snap: &Snapshot) -> Vec<String> {
    snap.owners
        .tmpfs
        .iter()
        .map(|m| m.mountpoint.clone())
        .collect()
}

/// Проверка цели unlink: путь обязан лежать внутри tmpfs.
///
/// Для чужого mount namespace путь собирается как `/proc/<pid>/root` + путь внутри
/// namespace, и проверяется именно внутренняя часть.
pub fn check_tmpfs_target(path: &str, roots: &[String]) -> Result<PathBuf, Denied> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(Denied("только абсолютный путь".into()));
    }
    if path.contains("..") {
        return Err(Denied(".. в пути запрещён".into()));
    }
    let inner = match path.find("/root/") {
        Some(i) => path[i + "/root".len()..].to_string(),
        None => path.to_string(),
    };
    if roots.iter().any(|r| inner.starts_with(&format!("{r}/"))) {
        Ok(PathBuf::from(path))
    } else {
        Err(Denied(format!(
            "вне tmpfs: {inner} — unlink сжёг бы настоящий файл"
        )))
    }
}

/// Результат попытки: что сделали, чем ответило ядро, сколько реально отпустило.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub action: String,
    pub step: &'static str,
    pub dry_run: bool,
    /// Строка errno: без неё «не сработало» нерасследуемо.
    pub detail: String,
    pub released_kb: i64,
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}{} {} → {}{}",
            if self.dry_run { "[dry-run] " } else { "" },
            self.step,
            self.action,
            self.detail,
            if self.released_kb != 0 {
                // Отрицательное здесь — норма: освобождение асинхронное, а рядом
                // чужие аллокации. Врать про «освобождено» на мгновенном снимке нельзя.
                format!(", used сейчас {:+} KiB", self.released_kb)
            } else {
                String::new()
            }
        )
    }
}

/// Журнал: только append. «Что я натворил» не должно переписываться.
#[derive(Debug, Default, Serialize)]
pub struct Journal {
    pub entries: Vec<Outcome>,
}

impl Journal {
    pub fn push(&mut self, o: Outcome) {
        self.entries.push(o);
    }

    pub fn append_jsonl(&self, path: &Path) -> anyhow::Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        for e in &self.entries {
            writeln!(f, "{}", serde_json::to_string(e)?)?;
        }
        Ok(())
    }
}

/// Контекст исполнения: права (из пробы), защита, полигон unlink, отсчёт RAM.
pub struct Engine {
    pub av: Availability,
    pub guard: Guard,
    pub roots: Vec<String>,
    /// `used_kb` до действия — эффект измеряем, а не предполагаем.
    pub used_before_kb: u64,
}

impl Engine {
    pub fn new(snap: &Snapshot) -> Self {
        Engine {
            av: snap.availability.clone(),
            guard: Guard::current(),
            roots: tmpfs_roots(snap),
            used_before_kb: snap.balance.used_kb,
        }
    }

    /// Разрешить — или объяснить отказ до всякой попытки.
    pub fn validate(&self, a: &Action) -> Result<(), Denied> {
        a.gate(&self.av).map_err(Denied)?;
        match a {
            Action::Kill { pid } | Action::ReapGhosts { pid } => self.guard.check(*pid),
            Action::RemoveTmpfsFile { through_pid, path } => {
                self.guard.check(*through_pid)?;
                check_tmpfs_target(path, &self.roots).map(|_| ())
            }
            Action::RemoveShm { .. } | Action::KillCgroup { .. } => Ok(()),
        }
    }

    /// Исполнить; `dry_run` — только сказать, что бы сделали.
    pub fn run(&self, a: &Action, dry_run: bool) -> Outcome {
        let mut o = Outcome {
            action: a.describe(),
            step: a.ladder(),
            dry_run,
            detail: String::new(),
            released_kb: 0,
        };
        if let Err(d) = self.validate(a) {
            o.detail = format!("отказ: {d}");
            return o;
        }
        if dry_run {
            o.detail = "разрешено, не выполнено".into();
            return o;
        }
        o.detail = match a {
            Action::Kill { pid } => {
                errno_str(unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) })
            }
            Action::ReapGhosts { pid } => reap_ghosts(*pid),
            Action::KillCgroup { path } => write_file(&cgroup_file(path, "cgroup.kill"), "1"),
            Action::RemoveTmpfsFile { through_pid, path } => {
                match std::fs::remove_file(format!("/proc/{through_pid}/root{path}")) {
                    Ok(()) => "ok".into(),
                    Err(e) => errno_of(&e),
                }
            }
            Action::RemoveShm { shmid } => shm_rmid(*shmid),
        };
        // Мгновенный сдвиг `used`: ядро освобождает страницы асинхронно, поэтому
        // ноль здесь — не «не сработало», а «ещё не дошло». Освежение снимка покажет факт.
        o.released_kb = crate::ledger::meminfo::read()
            .map(|mi| self.used_before_kb as i64 - used_kb(&mi) as i64)
            .unwrap_or(0);
        o
    }
}

fn used_kb(mi: &crate::ledger::meminfo::MemInfo) -> u64 {
    mi.mem_total_kb()
        .saturating_sub(mi.get("MemFree").unwrap_or(0))
}

fn cgroup_file(path: &str, name: &str) -> String {
    format!("{}/{name}", path.trim_end_matches('/'))
}

fn write_file(path: &str, value: &str) -> String {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| {
            f.write_all(value.as_bytes())?;
            f.flush()
        }) {
        Ok(()) => "ok".into(),
        Err(e) => errno_of(&e),
    }
}

fn errno_of(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => format!("errno {n} ({}), {e}", strerror(n)),
        None => e.to_string(),
    }
}

fn errno_str(rc: i32) -> String {
    if rc == 0 {
        "ok".into()
    } else {
        errno_of(&std::io::Error::last_os_error())
    }
}

/// Человекочитаемое имя errno: `errno 1` бесполезно в журнале.
fn strerror(n: i32) -> String {
    unsafe {
        let s = libc::strerror(n);
        if s.is_null() {
            return format!("errno {n}");
        }
        std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
    }
}

/// Призраки: обнуляем удалённые shm-маппинги, у которых ещё осталось имя.
/// memfd имени не имеет — там RAM отдаст только смерть держателя, и это честно
/// возвращается в `detail`, а не притворяется успехом.
fn reap_ghosts(pid: u32) -> String {
    let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else {
        return "errno 3 (ESRCH: нет maps)".into();
    };
    let mut zeroed = 0usize;
    let mut held = 0usize;
    for (path, deleted, _) in crate::ledger::tmpfs::shm_holders(&maps, pid) {
        if !deleted {
            continue;
        }
        let real = format!("/proc/{pid}/root{path}");
        if Path::new(&real).exists() {
            match std::fs::File::open(&real).and_then(|f| f.set_len(0)) {
                Ok(()) => zeroed += 1,
                Err(_) => held += 1,
            }
        } else {
            held += 1;
        }
    }
    format!("обнулено {zeroed}, удерживается держателем {held}")
}

/// `shmctl(shmid, IPC_RMID, NULL)`: ставит маркер разрушения; страницы уйдут,
/// когда отсоединятся все держатели.
fn shm_rmid(shmid: u64) -> String {
    errno_str(unsafe { libc::shmctl(shmid as libc::c_int, libc::IPC_RMID, std::ptr::null_mut()) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::fixture::snapshot;

    /// Детерминированные права: та же проба, что и в бою, а не отдельная правда.
    fn av(root: bool, cgroup_rw: bool) -> Availability {
        Availability::probe(root, cgroup_rw)
    }

    fn engine() -> Engine {
        Engine::new(&snapshot())
    }

    #[test]
    fn test_readonly_cgroup_denies_kill_by_probe_not_euid() {
        let a = Action::KillCgroup {
            path: "/sys/fs/cgroup/foo".into(),
        };
        let e = a.gate(&av(true, false)).unwrap_err();
        assert!(e.contains("read-only"), "причина обязана быть названа: {e}");
        assert!(a.gate(&av(true, true)).is_ok());
    }

    #[test]
    fn test_rootless_denied_on_foreign_process() {
        assert!(Action::Kill { pid: 123 }.gate(&av(false, true)).is_err());
        assert!(Action::Kill { pid: 123 }.gate(&av(true, true)).is_ok());
    }

    #[test]
    fn test_guard_protects_init_self_and_parent() {
        let g = Guard::current();
        assert!(g.is_protected(1));
        assert!(g.is_protected(2));
        assert!(g.is_protected(std::process::id()));
        let ppid = std::fs::read_to_string(format!("/proc/{}/status", std::process::id()))
            .unwrap()
            .lines()
            .find_map(|l| {
                l.strip_prefix("PPid:")
                    .and_then(|v| v.trim().parse::<u32>().ok())
            })
            .unwrap();
        assert!(g.is_protected(ppid), "родитель обязан быть защищён");
        assert!(g.check(1).unwrap_err().0.contains("init"));
    }

    #[test]
    fn test_tmpfs_target_rejects_real_fs_and_dotdot() {
        let roots = vec!["/dev/shm".to_string(), "/run".to_string()];
        assert!(check_tmpfs_target("/etc/passwd", &roots).is_err());
        assert!(check_tmpfs_target("/dev/shm/../etc/passwd", &roots).is_err());
        assert!(check_tmpfs_target("relative", &roots).is_err());
        assert!(check_tmpfs_target("/dev/shm/x", &roots).is_ok());
        assert!(
            check_tmpfs_target("/proc/9/root/dev/shm/x", &roots).is_ok(),
            "чужой namespace — законная цель"
        );
        assert!(check_tmpfs_target("/proc/9/root/etc/passwd", &roots).is_err());
    }

    #[test]
    fn test_engine_blocks_protected_pid_before_any_syscall() {
        let e = engine();
        assert!(e
            .validate(&Action::Kill { pid: 1 })
            .unwrap_err()
            .0
            .contains("init"));
        // Dry-run на защищённой цели обязан показать отказ, а не «разрешено».
        let o = e.run(&Action::Kill { pid: 1 }, true);
        assert!(o.detail.contains("отказ"), "{o}");
    }

    #[test]
    fn test_dry_run_never_touches_anything() {
        let e = engine();
        let o = e.run(&Action::Kill { pid: 2_147_483_646 }, true);
        assert!(o.dry_run);
        assert!(o.detail.contains("не выполнено"), "{o}");
        assert_eq!(o.released_kb, 0);
    }

    #[test]
    fn test_execute_reports_errno_and_measures_shift() {
        let e = engine();
        // Реальный syscall на собственном ребёнке: безопасно и проверяемо.
        // По PATH, а не `/bin/sleep` — в NixOS `/bin` не существует.
        let mut child = std::process::Command::new("sleep")
            .arg("31")
            .spawn()
            .expect("sleep");
        let pid = child.id();
        let o = e.run(&Action::Kill { pid }, false);
        assert_eq!(o.detail, "ok", "SIGKILL своего ребёнка обязан пройти: {o}");
        let _ = child.wait();
        assert_eq!(o.step, LADDER[8]);
    }

    /// Регрессия на гонку fork→exec: пустая `cmdline` у живого процесса — ещё не
    /// признак ядерного потока; иначе guard сам себя лишает законной цели.
    #[test]
    fn test_live_child_is_not_a_kernel_thread() {
        let mut child = std::process::Command::new("sleep")
            .arg("31")
            .spawn()
            .expect("sleep");
        let g = Guard::current();
        let verdict = g.check(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(verdict.is_ok(), "живой ребёнок отвергнут: {verdict:?}");
        // Настоящий поток kthreadd обязан распознаваться.
        let kthread = (3..4096u32).find(|p| {
            std::fs::read(format!("/proc/{p}/cmdline"))
                .map(|b| b.is_empty())
                .unwrap_or(false)
                && Guard::ppid(*p) == Some(2)
        });
        if let Some(pid) = kthread {
            assert!(Guard::is_kernel_thread(pid), "pid {pid} — поток ядра");
        }
    }

    #[test]
    fn test_target_prefers_reaping_over_kill() {
        let snap = snapshot();
        // В фикстуре pid 10 (индекс в ranked-порядке) держит удалённый файл.
        let ranked = view::ranked_processes(&snap);
        let idx = ranked
            .iter()
            .position(|p| p.pid == 10)
            .expect("держатель призраков");
        match target_for(&snap, Plane::Processes, idx) {
            Some(Action::ReapGhosts { pid }) => assert_eq!(pid, 10),
            other => panic!("ожидался ReapGhosts, получено {other:?}"),
        }
        // Обычный процесс — сразу верхняя ступень, нижние здесь не помогут.
        let plain = ranked.iter().position(|p| p.pid == 60).unwrap();
        assert!(matches!(
            target_for(&snap, Plane::Processes, plain),
            Some(Action::Kill { .. })
        ));
        assert!(target_for(&snap, Plane::Balance, 0).is_none());
        assert!(matches!(
            target_for(&snap, Plane::Cgroup, 0),
            Some(Action::KillCgroup { .. })
        ));
    }

    #[test]
    fn test_pending_prompt_names_mode() {
        let p = Pending::Staged(Action::Kill { pid: 42 });
        assert!(p.prompt(true).contains("dry-run"));
        assert!(p.prompt(false).contains("БОЕВОЙ"));
        assert!(matches!(p, Pending::Staged(a) if a == Action::Kill { pid: 42 }));
    }

    #[test]
    fn test_journal_appends_jsonl() {
        let dir = std::env::temp_dir().join(format!("lrt-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut j = Journal::default();
        j.push(Outcome {
            action: "SIGKILL 4242".into(),
            step: LADDER[8],
            dry_run: false,
            detail: "errno 3 (ESRCH)".into(),
            released_kb: -12,
        });
        let f = dir.join("j.jsonl");
        j.append_jsonl(&f).unwrap();
        j.append_jsonl(&f).unwrap();
        let t = std::fs::read_to_string(&f).unwrap();
        assert_eq!(
            t.lines().count(),
            2,
            "журнал обязан дописывать, а не затирать"
        );
        assert!(t.contains("ESRCH"), "{t}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ladder_ordered_by_reversibility() {
        assert_eq!(LADDER[0], "наблюдать");
        assert_eq!(LADDER[8], "убить (SIGKILL)");
        let ghosts = LADDER.iter().position(|s| s.contains("shmem")).unwrap();
        let kill = LADDER.iter().position(|s| s.contains("SIGKILL")).unwrap();
        assert!(ghosts < kill, "призраков убираем до убийства");
    }

    #[test]
    fn test_strerror_names_errno() {
        // Формулировка glibc — «Operation not permitted», не «permission denied»;
        // завязываться на дословный текст нельзя, проверяем что это не числовой откат.
        let eperm = strerror(1);
        let esrch = strerror(3);
        assert!(!eperm.is_empty() && !esrch.is_empty());
        assert_ne!(
            eperm,
            format!("errno {n}", n = 1),
            "получено число вместо имени: {eperm}"
        );
        assert_ne!(eperm, esrch, "разные errno обязаны различаться");
    }
}
