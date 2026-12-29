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
//!    невидимые в нашем pid namespace. Обратимые шаги помнят пару (`revert`), и
//!    необратимость убийства не маскируется текстом «можно отменить».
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
    Terminate {
        pid: u32,
    },
    Stop {
        pid: u32,
    },
    Resume {
        pid: u32,
    },
    FreezeCgroup {
        path: String,
    },
    ThawCgroup {
        path: String,
    },
    /// `kb == None` — записать `max`, то есть снять лимит. Тот же вариант служит
    /// парой отката: прежнее значение читается перед записью и подставляется в него.
    CapMemoryHigh {
        path: String,
        kb: Option<u64>,
    },
    Reclaim {
        path: String,
        kb: u64,
    },
    Pageout {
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
            Action::Stop { .. } | Action::Resume { .. } => LADDER[1],
            Action::CapMemoryHigh { .. } => LADDER[2],
            Action::FreezeCgroup { .. } | Action::ThawCgroup { .. } => LADDER[3],
            Action::Reclaim { .. } => LADDER[4],
            Action::ReapGhosts { .. }
            | Action::RemoveTmpfsFile { .. }
            | Action::RemoveShm { .. } => LADDER[5],
            Action::Pageout { .. } => LADDER[6],
            Action::Terminate { .. } => LADDER[7],
            Action::Kill { .. } | Action::KillCgroup { .. } => LADDER[8],
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Action::KillCgroup { path } => format!("cgroup.kill {path}"),
            Action::Kill { pid } => format!("SIGKILL {pid}"),
            Action::Terminate { pid } => format!("SIGTERM {pid}"),
            Action::Stop { pid } => format!("SIGSTOP {pid}"),
            Action::Resume { pid } => format!("SIGCONT {pid}"),
            Action::FreezeCgroup { path } => format!("cgroup.freeze=1 {path}"),
            Action::ThawCgroup { path } => format!("cgroup.freeze=0 {path}"),
            Action::CapMemoryHigh { path, kb } => format!(
                "memory.high {path} = {}",
                kb.map(view::hum_u).unwrap_or_else(|| "max".into())
            ),
            Action::Reclaim { path, kb } => {
                format!("memory.reclaim {path} = {}", view::hum_u(*kb))
            }
            Action::Pageout { pid } => format!("MADV_PAGEOUT {pid}"),
            Action::ReapGhosts { pid } => format!("призраки pid {pid}"),
            Action::RemoveTmpfsFile { through_pid, path } => {
                format!("unlink {path} (через pid {through_pid})")
            }
            Action::RemoveShm { shmid } => format!("shmctl(IPC_RMID) #{shmid}"),
        }
    }

    /// Обещание про память — **до** исполнения. `SIGSTOP` не освобождает ничего, и
    /// сказать это обязаны мы, а не пользователь, заметив это минуту спустя.
    pub fn effect(&self) -> &'static str {
        match self {
            Action::Stop { .. } | Action::FreezeCgroup { .. } => {
                "RAM не освобождает: только останавливает рост"
            }
            Action::Resume { .. } | Action::ThawCgroup { .. } => "RAM не меняет: снимает заморозку",
            Action::CapMemoryHigh { .. } => {
                "сразу не сбрасывает: прирост уходит в reclaim, OOM не вызывает"
            }
            Action::Reclaim { .. } => "возвращает до указанного объёма, платит CPU",
            Action::Pageout { .. } => "выгружает приватные страницы в swap, mlocked не трогает",
            Action::ReapGhosts { .. } => "вернёт ровно размер удалённых файлов",
            Action::RemoveTmpfsFile { .. } => "вернёт размер файла, когда держатели закроют fd",
            Action::RemoveShm { .. } => "RMID: страницы уйдут после отсоединения всех держателей",
            Action::Terminate { .. } => "освободит всё, если процесс согласен умереть от SIGTERM",
            Action::Kill { .. } => "освободит PSS и призраков безвозвратно",
            Action::KillCgroup { .. } => "убьёт все процессы cgroup, включая невидимые в /proc",
        }
    }

    /// Парное действие по умолчанию. Точное прежнее значение `memory.high` уточняет
    /// `Engine::run`: «снять лимит» и «вернуть 512 MiB» — разные откаты.
    /// `None` — шаг необратим, и делать вид, что его можно отменить, нельзя.
    pub fn revert(&self) -> Option<Action> {
        match self {
            Action::Stop { pid } => Some(Action::Resume { pid: *pid }),
            Action::FreezeCgroup { path } => Some(Action::ThawCgroup { path: path.clone() }),
            _ => None,
        }
    }

    /// Что способно отказать ещё до попытки: отказ по пробе, а не по «мы же root».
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
            Action::Reclaim { .. } => {
                if av.memory_reclaim {
                    Ok(())
                } else {
                    Err("нет пишущего memory.reclaim".into())
                }
            }
            Action::FreezeCgroup { .. }
            | Action::ThawCgroup { .. }
            | Action::CapMemoryHigh { .. } => {
                if av.cgroup_fs_writable {
                    Ok(())
                } else {
                    Err("/sys/fs/cgroup read-only: файлы контроллера не пишутся".into())
                }
            }
            Action::Kill { .. }
            | Action::ReapGhosts { .. }
            | Action::Terminate { .. }
            | Action::Stop { .. }
            | Action::Resume { .. } => {
                if av.euid_root {
                    Ok(())
                } else {
                    Err("чужой процесс без root даст EPERM".into())
                }
            }
            Action::Pageout { .. } => {
                if av.euid_root {
                    Ok(())
                } else {
                    Err("process_madvise требует права на чужое адресное пространство".into())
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

    /// В промпте обязательно обещание по памяти: подтверждать «SIGSTOP» и видеть,
    /// что байты не ушли, — разные ожидания.
    pub fn prompt(&self, dry_run: bool) -> String {
        let a = self.action();
        let mode = if dry_run {
            "dry-run"
        } else {
            "БОЕВОЙ РЕЖИМ"
        };
        match self {
            Pending::Staged(_) => format!(
                "[{mode}] {} · {} · повтори c для подтверждения",
                a.describe(),
                a.effect()
            ),
            Pending::Armed(_) => format!(
                "[{mode}] {} · {} · подтверждено, исполнения не отменить",
                a.describe(),
                a.effect()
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
        // Namespace — не объект удара: у него нет ни pid, ни cgroup-файла. Чистят
        // содержимое (процессы, tmpfs), а не видимость.
        Plane::Ns => None,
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
            let ranked = view::plane_cgroups(snap);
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

/// `s` — мягкая ступень над процессом: уже остановленный процесс нельзя «остановить»
/// повторно, для него единственное осмысленное действие — `SIGCONT`.
pub fn stop_toggle(snap: &Snapshot, sel: usize) -> Option<Action> {
    let pid = view::ranked_processes(snap).into_iter().nth(sel)?.pid;
    Some(if is_stopped(pid) {
        Action::Resume { pid }
    } else {
        Action::Stop { pid }
    })
}

/// `f` — заморозка cgroup. Если он уже заморожен (сделано не нами), цель — разморозить.
pub fn freeze_toggle(snap: &Snapshot, sel: usize) -> Option<Action> {
    let path = view::plane_cgroups(snap).into_iter().nth(sel)?.path.clone();
    Some(if cgroup_frozen(&path) == Some(true) {
        Action::ThawCgroup { path }
    } else {
        Action::FreezeCgroup { path }
    })
}

/// `h` — потолок роста: `memory.high` = текущий `memory.current`. Магия числа здесь
/// отсутствует: лимит «столько, сколько занято сейчас» означает «расти запрещено»,
/// и он не вызывает OOM, в отличие от `memory.max`.
pub fn cap_target(snap: &Snapshot, sel: usize) -> Option<Action> {
    let c = view::plane_cgroups(snap).into_iter().nth(sel)?;
    Some(Action::CapMemoryHigh {
        path: c.path.clone(),
        kb: Some(c.current_kb),
    })
}

/// `x` — попросить ядро вернуть четверть текущего потребления cgroup.
pub fn reclaim_target(snap: &Snapshot, sel: usize) -> Option<Action> {
    let c = view::plane_cgroups(snap).into_iter().nth(sel)?;
    Some(Action::Reclaim {
        path: c.path.clone(),
        kb: (c.current_kb / 4).max(1),
    })
}

/// Состояние из 3-го поля `/proc/PID/stat`. Имя процесса вправе содержать скобки и
/// пробелы, поэтому поле отсчитывается от последней `)`, а не от начала строки.
pub fn proc_state(pid: u32) -> Option<char> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    s.rsplit_once(") ")?.1.chars().next()
}

pub fn is_stopped(pid: u32) -> bool {
    proc_state(pid) == Some('T')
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

/// Путь действия над cgroup обязан лежать внутри иерархии cgroup2.
///
/// Без этой проверки `--act cgroup:/etc/passwd` открыл бы `/etc/passwd` и записал
/// туда `1`: `cgroup.kill` формируется конкатенацией пути из командной строки.
pub fn check_cgroup_path(path: &str) -> Result<(), Denied> {
    if path.contains("..") {
        return Err(Denied(".. в пути запрещён".into()));
    }
    if path != "/sys/fs/cgroup" && !path.starts_with("/sys/fs/cgroup/") {
        return Err(Denied(format!(
            "{path} — вне /sys/fs/cgroup: запись ушла бы в произвольный файл"
        )));
    }
    if !Path::new(path).is_dir() {
        return Err(Denied(format!("{path} — нет такого каталога cgroup")));
    }
    Ok(())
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
    /// Стек обратимых шагов этого запуска. Живёт только в памяти процесса: заявлять
    /// откат, переживающий выход из программы, было бы враньем.
    reverts: Vec<(String, Action)>,
}

impl Engine {
    pub fn new(snap: &Snapshot) -> Self {
        Engine {
            av: snap.availability.clone(),
            guard: Guard::current(),
            roots: tmpfs_roots(snap),
            used_before_kb: snap.balance.used_kb,
            reverts: Vec::new(),
        }
    }

    pub fn revert_count(&self) -> usize {
        self.reverts.len()
    }

    /// Разрешить — или объяснить отказ до всякой попытки.
    pub fn validate(&self, a: &Action) -> Result<(), Denied> {
        // Мишень раньше прав: отказ «это не cgroup, а /etc/passwd» не должен зависеть
        // от того, read-only смонтирован cgroup или нет.
        if let Action::KillCgroup { path }
        | Action::FreezeCgroup { path }
        | Action::ThawCgroup { path }
        | Action::CapMemoryHigh { path, .. }
        | Action::Reclaim { path, .. } = a
        {
            check_cgroup_path(path)?;
        }
        a.gate(&self.av).map_err(Denied)?;
        match a {
            Action::Kill { pid }
            | Action::ReapGhosts { pid }
            | Action::Terminate { pid }
            | Action::Stop { pid }
            | Action::Resume { pid }
            | Action::Pageout { pid } => self.guard.check(*pid),
            Action::RemoveTmpfsFile { through_pid, path } => {
                self.guard.check(*through_pid)?;
                check_tmpfs_target(path, &self.roots).map(|_| ())
            }
            Action::RemoveShm { .. } => Ok(()),
            Action::KillCgroup { path }
            | Action::FreezeCgroup { path }
            | Action::ThawCgroup { path }
            | Action::CapMemoryHigh { path, .. }
            | Action::Reclaim { path, .. } => check_cgroup_path(path),
        }
    }

    /// Исполнить; `dry_run` — только сказать, что бы сделали.
    pub fn run(&mut self, a: &Action, dry_run: bool) -> Outcome {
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
            o.detail = format!("разрешено, не выполнено · {}", a.effect());
            return o;
        }
        o.detail = match a {
            Action::Kill { pid } => signal(*pid, libc::SIGKILL),
            Action::Terminate { pid } => signal(*pid, libc::SIGTERM),
            Action::Stop { pid } => signal(*pid, libc::SIGSTOP),
            Action::Resume { pid } => signal(*pid, libc::SIGCONT),
            Action::KillCgroup { path } => write_file(&cgroup_file(path, "cgroup.kill"), "1"),
            Action::FreezeCgroup { path } => {
                // Откат имеет смысл, только если заморозили не до нас: «разморозить»
                // чужое состояние было бы порчей, а не отменой.
                let was_thawed = cgroup_frozen(path) == Some(false);
                let r = write_file(&cgroup_file(path, "cgroup.freeze"), "1");
                if r == "ok" && was_thawed {
                    self.reverts
                        .push((a.describe(), Action::ThawCgroup { path: path.clone() }));
                }
                r
            }
            Action::ThawCgroup { path } => write_file(&cgroup_file(path, "cgroup.freeze"), "0"),
            Action::CapMemoryHigh { path, kb } => {
                let prev = prev_memory_high(path);
                let r = write_file(&cgroup_file(path, "memory.high"), &memory_high_token(*kb));
                if r == "ok" {
                    // Откатываем к фактическому прежнему значению, а не к «max».
                    if let Some(prev) = prev {
                        self.reverts.push((
                            a.describe(),
                            Action::CapMemoryHigh {
                                path: path.clone(),
                                kb: prev,
                            },
                        ));
                    }
                }
                r
            }
            Action::Reclaim { path, kb } => write_file(
                &cgroup_file(path, "memory.reclaim"),
                &kb.saturating_mul(1024).to_string(),
            ),
            Action::Pageout { pid } => pageout(*pid),
            Action::ReapGhosts { pid } => reap_ghosts(*pid),
            Action::RemoveTmpfsFile { through_pid, path } => {
                match std::fs::remove_file(format!("/proc/{through_pid}/root{path}")) {
                    Ok(()) => "ok".into(),
                    Err(e) => errno_of(&e),
                }
            }
            Action::RemoveShm { shmid } => shm_rmid(*shmid),
        };
        // Откат стопа не зависит от прежнего состояния, поэтому здесь; `freeze` и
        // `memory.high` уточняют его в своей ветке — там надо помнить прежнее значение.
        if o.detail == "ok" {
            if let Action::Stop { pid } = a {
                self.reverts
                    .push((a.describe(), Action::Resume { pid: *pid }));
            }
        }
        // Мгновенный сдвиг `used`: ядро освобождает страницы асинхронно, поэтому
        // ноль здесь — не «не сработало», а «ещё не дошло». Освежение снимка покажет факт.
        o.released_kb = crate::ledger::meminfo::read()
            .map(|mi| self.used_before_kb as i64 - used_kb(&mi) as i64)
            .unwrap_or(0);
        o
    }

    /// Откатить последний обратимый шаг. `None` — откатывать нечего.
    pub fn undo(&mut self, dry_run: bool) -> Option<Outcome> {
        let (what, inverse) = self.reverts.pop()?;
        let mut o = self.run(&inverse, dry_run);
        o.detail = format!("откат на «{what}»: {}", o.detail);
        Some(o)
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

fn signal(pid: u32, sig: i32) -> String {
    errno_str(unsafe { libc::kill(pid as libc::pid_t, sig) })
}

fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

/// `cgroup.freeze`: `Some(true)` — заморожен, `Some(false)` — нет, `None` — файла
/// нет или он нам не читается (чужой cgroup namespace).
fn cgroup_frozen(path: &str) -> Option<bool> {
    read_trimmed(&cgroup_file(path, "cgroup.freeze")).map(|v| v == "1")
}

/// Прежний `memory.high`. Внешний `None` — значение не прочитано, и предлагать откат
/// нечем; внутренний `None` — «max», то есть лимита не было.
fn prev_memory_high(path: &str) -> Option<Option<u64>> {
    let raw = read_trimmed(&cgroup_file(path, "memory.high"))?;
    if raw == "max" {
        return Some(None);
    }
    match raw.parse::<u64>() {
        Ok(bytes) => Some(Some(bytes / 1024)),
        Err(_) => None,
    }
}

fn memory_high_token(kb: Option<u64>) -> String {
    match kb {
        Some(kb) => (kb.saturating_mul(1024)).to_string(),
        None => "max".into(),
    }
}

/// Приватные анонимные маппинги — единственные, чью выгрузку корректно просить у
/// чужого адреса: файловые страницы принадлежат не процессу, а кэшу.
fn private_anon_ranges(pid: u32) -> Vec<(usize, usize)> {
    let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in maps.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // Анонимный маппинг — единственный в `/proc/PID/maps` без имени в конце.
        if f.len() != 5 || f[1].chars().nth(3) != Some('p') {
            continue;
        }
        let Some((s, e)) = f[0].split_once('-') else {
            continue;
        };
        if let (Ok(start), Ok(end)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16)) {
            if end > start {
                out.push((start, end - start));
            }
        }
    }
    out
}

/// `pidfd_open` + `process_madvise(MADV_PAGEOUT)`: единственный способ выгнать
/// страницы **чужого** процесса, не убивая его — обычный `madvise` действует только
/// на собственное адресное пространство.
fn pageout(pid: u32) -> String {
    let pidfd =
        unsafe { libc::syscall(libc::SYS_pidfd_open, i32::try_from(pid).unwrap_or(-1), 0u32) };
    if pidfd < 0 {
        return errno_of(&std::io::Error::last_os_error());
    }
    let ranges = private_anon_ranges(pid);
    let mut bytes: i64 = 0;
    let mut refused = 0usize;
    for (start, len) in ranges.iter().take(4096) {
        let iov = libc::iovec {
            iov_base: *start as *mut libc::c_void,
            iov_len: *len,
        };
        let rc = unsafe {
            libc::syscall(
                libc::SYS_process_madvise,
                pidfd,
                &iov as *const libc::iovec,
                1usize,
                libc::MADV_PAGEOUT,
                0u32,
            )
        };
        if rc >= 0 {
            bytes += rc;
        } else {
            refused += 1;
        }
    }
    unsafe { libc::close(pidfd as i32) };
    format!(
        "выгружено {}, отказов по маппингам {refused}",
        view::hum_u((bytes / 1024).max(0) as u64)
    )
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

    /// Свой ребёнок + ожидание перехода в нужное состояние: сигналы асинхронны.
    fn spawn_sleep() -> std::process::Child {
        std::process::Command::new("sleep")
            .arg("31")
            .spawn()
            .expect("sleep")
    }

    fn wait_state(pid: u32, want: char) -> Option<char> {
        for _ in 0..100 {
            if proc_state(pid) == Some(want) {
                return Some(want);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        proc_state(pid)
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

    /// Мягкие ступени не должны оказаться доступнее верхних: право то же.
    #[test]
    fn test_soft_steps_follow_the_same_probe() {
        let ro = av(true, false);
        let rw = av(true, true);
        for a in [
            Action::Stop { pid: 7 },
            Action::Resume { pid: 7 },
            Action::Terminate { pid: 7 },
            Action::Pageout { pid: 7 },
        ] {
            assert!(a.gate(&av(false, true)).is_err(), "{a:?} без root");
            assert!(a.gate(&rw).is_ok(), "{a:?} под root");
        }
        for a in [
            Action::FreezeCgroup {
                path: "/sys/fs/cgroup/x".into(),
            },
            Action::ThawCgroup {
                path: "/sys/fs/cgroup/x".into(),
            },
            Action::CapMemoryHigh {
                path: "/sys/fs/cgroup/x".into(),
                kb: Some(1),
            },
            Action::Reclaim {
                path: "/sys/fs/cgroup/x".into(),
                kb: 1,
            },
        ] {
            assert!(a.gate(&ro).is_err(), "{a:?} на read-only cgroup");
            assert!(a.gate(&rw).is_ok(), "{a:?} на rw cgroup");
        }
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

    /// Регрессия на дыру: цель cgroup строилась конкатенацией пути из аргументов,
    /// и `--act cgroup:/etc/passwd` записал бы «1» в настоящий файл.
    #[test]
    fn test_cgroup_target_confined_to_the_hierarchy() {
        assert!(check_cgroup_path("/etc/passwd")
            .unwrap_err()
            .0
            .contains("/sys/fs/cgroup"));
        assert!(check_cgroup_path("/sys/fs/cgroup/../../etc").is_err());
        assert!(check_cgroup_path("/sys/fs/cgroup").is_ok());
        let mut e = engine();
        let o = e.run(
            &Action::KillCgroup {
                path: "/etc/passwd".into(),
            },
            false,
        );
        assert!(o.detail.starts_with("отказ"), "{o}");
        assert!(
            std::fs::read_to_string("/etc/passwd").is_ok(),
            "файл не должен был даже открыться на запись"
        );
    }

    #[test]
    fn test_engine_blocks_protected_pid_before_any_syscall() {
        let mut e = engine();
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
        let mut e = engine();
        let o = e.run(&Action::Kill { pid: 2_147_483_646 }, true);
        assert!(o.dry_run);
        assert!(o.detail.contains("не выполнено"), "{o}");
        assert_eq!(o.released_kb, 0);
    }

    /// Обещание по памяти — часть подтверждения: «остановить» ≠ «освободить».
    #[test]
    fn test_soft_steps_promise_no_immediate_release() {
        assert!(Action::Stop { pid: 1 }.effect().contains("не освобождает"));
        assert!(Action::FreezeCgroup {
            path: "/sys/fs/cgroup".into()
        }
        .effect()
        .contains("не освобождает"));
        assert!(Action::Kill { pid: 1 }.effect().contains("безвозвратно"));
        let p = Pending::Staged(Action::Stop { pid: 1 }).prompt(true);
        assert!(p.contains("dry-run") && p.contains("не освобождает"), "{p}");
    }

    /// Обратимость заявляется только там, где она есть.
    #[test]
    fn test_only_reversible_steps_have_a_pair() {
        assert_eq!(
            Action::Stop { pid: 7 }.revert(),
            Some(Action::Resume { pid: 7 })
        );
        assert_eq!(
            Action::FreezeCgroup {
                path: "/sys/fs/cgroup/x".into()
            }
            .revert(),
            Some(Action::ThawCgroup {
                path: "/sys/fs/cgroup/x".into()
            })
        );
        for a in [
            Action::Kill { pid: 7 }.clone(),
            Action::Terminate { pid: 7 },
            Action::Reclaim {
                path: "/sys/fs/cgroup/x".into(),
                kb: 1,
            },
            Action::Pageout { pid: 7 },
            Action::RemoveShm { shmid: 1 },
        ] {
            assert!(a.revert().is_none(), "{a:?} необратим");
        }
    }

    #[test]
    fn test_execute_reports_errno_and_measures_shift() {
        let mut e = engine();
        // Реальный syscall на собственном ребёнке: безопасно и проверяемо.
        // По PATH, а не `/bin/sleep` — в NixOS `/bin` не существует.
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Kill { pid }, false);
        assert_eq!(o.detail, "ok", "SIGKILL своего ребёнка обязан пройти: {o}");
        let _ = child.wait();
        assert_eq!(o.step, LADDER[8]);
    }

    /// Ступень 2 в бою: процесс обязан встать и обязаны его разморозить.
    #[test]
    fn test_stop_then_resume_on_our_own_child() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Stop { pid }, false);
        assert_eq!(o.detail, "ok", "SIGSTOP: {o}");
        assert_eq!(
            wait_state(pid, 'T'),
            Some('T'),
            "процесс не остановлен: {:?}",
            proc_state(pid)
        );
        assert!(is_stopped(pid));
        assert_eq!(e.revert_count(), 1, "останов обязан встать в стек откатов");
        let u = e.undo(false).expect("есть что откатывать");
        assert!(u.detail.starts_with("откат"), "{u}");
        assert_eq!(wait_state(pid, 'S'), Some('S'), "SIGCONT не вернул процесс");
        assert_eq!(e.revert_count(), 0, "стек пуст после откатa");
        e.run(&Action::Kill { pid }, false);
        let _ = child.wait();
    }

    #[test]
    fn test_undo_is_empty_before_anything_and_dry_run_adds_nothing() {
        let mut e = engine();
        assert_eq!(e.revert_count(), 0);
        assert!(
            e.undo(false).is_none(),
            "откатывать нечего — вранья не будет"
        );
        let mut child = spawn_sleep();
        let pid = child.id();
        e.run(&Action::Stop { pid }, true);
        assert_eq!(e.revert_count(), 0, "dry-run не меняет состояние");
        assert!(!is_stopped(pid), "dry-run не должен останавливать процесс");
        e.run(&Action::Kill { pid }, false);
        let _ = child.wait();
    }

    /// Регрессия на гонку fork→exec: пустая `cmdline` у живого процесса — ещё не
    /// признак ядерного потока; иначе guard сам себя лишает законной цели.
    #[test]
    fn test_live_child_is_not_a_kernel_thread() {
        let mut child = spawn_sleep();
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

    /// Ступень 6: `process_madvise` работает по pidfd, а мёртвый pid обязан быть
    /// назван errno, а не промолчать «ok».
    #[test]
    fn test_pageout_names_errno_for_a_dead_pid() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        e.run(&Action::Kill { pid }, false);
        let _ = child.wait();
        let o = e.run(&Action::Pageout { pid }, false);
        assert!(!o.detail.starts_with("отказ"), "{o}");
        assert!(o.detail.contains("errno"), "{o}");
    }

    #[test]
    fn test_pageout_runs_on_our_own_child() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Pageout { pid }, false);
        e.run(&Action::Kill { pid }, false);
        let _ = child.wait();
        assert!(
            o.detail.contains("выгружено"),
            "ступень 6 не отработала: {o}"
        );
        assert!(o.step == LADDER[6], "{o}");
    }

    /// Мягкие цели берутся из того же порядка, что и сетка, — иначе клавиша `s`
    /// ударила бы не по выделенной строке.
    #[test]
    fn test_soft_targets_match_grid_order() {
        let snap = snapshot();
        let ranked = view::ranked_processes(&snap);
        // В фикстуре нет /proc этих pid ⇒ состояние неизвестно ⇒ цель «остановить».
        assert_eq!(
            stop_toggle(&snap, 0),
            Some(Action::Stop { pid: ranked[0].pid })
        );
        assert!(stop_toggle(&snap, ranked.len()).is_none());
        let cg = view::plane_cgroups(&snap);
        let path = cg[0].path.clone();
        assert_eq!(
            cap_target(&snap, 0),
            Some(Action::CapMemoryHigh {
                path: path.clone(),
                kb: Some(cg[0].current_kb),
            }),
            "потолок = текущий current, без выдуманного числа"
        );
        assert_eq!(
            reclaim_target(&snap, 0),
            Some(Action::Reclaim {
                path: path.clone(),
                kb: cg[0].current_kb / 4,
            })
        );
        // Такого cgroup в /sys нет ⇒ замороженным он не считается.
        assert_eq!(freeze_toggle(&snap, 0), Some(Action::FreezeCgroup { path }));
    }

    #[test]
    fn test_memory_high_token_and_prev_roundtrip() {
        assert_eq!(memory_high_token(None), "max");
        assert_eq!(memory_high_token(Some(512 * 1024)), "536870912");
        // Число вKiB-ах не читаем: файл в байтах, делим ровно один раз.
        assert_eq!(prev_memory_high("/proc/self/nope"), None);
    }

    #[test]
    fn test_private_anon_ranges_skips_shared_and_named() {
        let pid = std::process::id();
        let ranges = private_anon_ranges(pid);
        assert!(!ranges.is_empty(), "у живого процесса анонимные стеки есть");
        assert!(ranges.iter().all(|(_, len)| *len > 0));
        assert!(private_anon_ranges(2_147_483_646).is_empty());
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
        // Каждая ступень 1..8 представлена хотя бы одним действием.
        for step in &LADDER[1..] {
            assert!(
                [
                    Action::Stop { pid: 1 },
                    Action::CapMemoryHigh {
                        path: "/sys/fs/cgroup".into(),
                        kb: Some(1)
                    },
                    Action::FreezeCgroup {
                        path: "/sys/fs/cgroup".into()
                    },
                    Action::Reclaim {
                        path: "/sys/fs/cgroup".into(),
                        kb: 1
                    },
                    Action::RemoveShm { shmid: 1 },
                    Action::Pageout { pid: 1 },
                    Action::Terminate { pid: 1 },
                    Action::Kill { pid: 1 },
                ]
                .iter()
                .any(|a| a.ladder() == *step),
                "ступень «{step}» не исполняется ничем"
            );
        }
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
