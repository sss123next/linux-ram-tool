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
//! 4. **Удар идёт по задаче, а не по номеру.** PID ядро переиспользует, поэтому
//!    перед действием pid сверяется с моментом старта из снимка (`starttime_ticks`),
//!    а сигнал отправляется через `pidfd_open` + `pidfd_send_signal`. Без этого
//!    dry-run и два подтверждения бессмысленны: под номер успевает встать чужой
//!    процесс, и «подтверждено» относится уже к нему.
//!
//! Порядок ступеней — см. docs/PLAN.md §5.

use crate::t;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::ledger::{du, Availability, Snapshot};
use crate::tui::Plane;
use crate::view;

/// Ступени лестницы: чем меньше номер, тем легче откатить.
pub const LADDER: [&str; 10] = [
    "наблюдать",
    "остановить (SIGSTOP)",
    "ограничить memory.high",
    "заморозить (cgroup.freeze)",
    "сжать (memory.reclaim)",
    "освободить shmem",
    "остудить (madv_cold)",
    "выгрузить (madv_pageout)",
    "завершить (SIGTERM)",
    "убить (SIGKILL)",
];

/// Почему мягкие madvise-ступени могут быть закрыты даже «для root» — см.
/// `ledger::madvise_remote_allowed`.
const MADVISE_DENIED: &str = "process_madvise на чужом mm требует CAP_SYS_NICE в init user namespace (в своём userns способность не считается)";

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
    /// `MADV_COLD`: страницы уезжают в хвост LRU, обратный I/O не запускается —
    /// вернутся под давлением, если их никто не вытеснил.
    Chill {
        pid: u32,
    },
    Pageout {
        pid: u32,
    },
    /// Файл уже удалён, RAM держит дескриптор: обнуляем то, что ещё имеет имя.
    ReapGhosts {
        pid: u32,
    },
    /// Снять один узел с tmpfs. `path` — путь внутри самой filesystem'ы (не
    /// `/proc/...`), `at` — как до неё добраться: своей или через `/proc/<pid>/root`.
    /// `want` — `dev:ino` с момента замера: курсор мог простоять минуты, путь за
    /// это время переписывают, и удалять по устаревшему курсору — значит удалить
    /// подменённый файл.
    RemoveTmpfsFile {
        at: du::Place,
        path: String,
        want: Option<du::Stable>,
    },
    /// То же для поддерева: файлы раньше каталогов, каталоги — от глубоких к
    /// близким. Обход обязан пройти всё дерево, иначе не удаляется ничего.
    RemoveTmpfsTree {
        at: du::Place,
        path: String,
        want: Option<du::Stable>,
    },
    RemoveShm {
        shmid: u64,
    },
    /// Войти в namespace'ы цели (`setns`) и доложить, что видно изнутри. RAM не меняет.
    Enter {
        pid: u32,
    },
}

impl Action {
    pub fn ladder(&self) -> &'static str {
        match self {
            Action::Enter { .. } => LADDER[0],
            Action::Stop { .. } | Action::Resume { .. } => LADDER[1],
            Action::CapMemoryHigh { .. } => LADDER[2],
            Action::FreezeCgroup { .. } | Action::ThawCgroup { .. } => LADDER[3],
            Action::Reclaim { .. } => LADDER[4],
            Action::ReapGhosts { .. }
            | Action::RemoveTmpfsFile { .. }
            | Action::RemoveTmpfsTree { .. }
            | Action::RemoveShm { .. } => LADDER[5],
            Action::Pageout { .. } => LADDER[7],
            Action::Chill { .. } => LADDER[6],
            Action::Terminate { .. } => LADDER[8],
            Action::Kill { .. } | Action::KillCgroup { .. } => LADDER[9],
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
            Action::Chill { pid } => format!("MADV_COLD {pid}"),
            Action::Pageout { pid } => format!("MADV_PAGEOUT {pid}"),
            Action::ReapGhosts { pid } => format!("призраки pid {pid}"),
            Action::RemoveTmpfsFile { at, path, .. } => {
                format!("unlink {}{path}", place_via(*at))
            }
            Action::RemoveTmpfsTree { at, path, .. } => {
                format!("unlink -r {}{path}", place_via(*at))
            }
            Action::RemoveShm { shmid } => format!("shmctl(IPC_RMID) #{shmid}"),
            Action::Enter { pid } => format!("setns вход в namespace {pid}"),
        }
    }

    /// Обещание про память — **до** исполнения. `SIGSTOP` не освобождает ничего, и
    /// сказать это обязаны мы, а не пользователь, заметив это минуту спустя.
    pub fn effect(&self) -> &'static str {
        match self {
            Action::Stop { .. } | Action::FreezeCgroup { .. } => {
                t!("RAM не освобождает: только останавливает рост")
            }
            Action::Resume { .. } | Action::ThawCgroup { .. } => {
                t!("RAM не меняет: снимает заморозку")
            }
            Action::CapMemoryHigh { .. } => {
                t!("сразу не сбрасывает: прирост уходит в reclaim, OOM не вызывает")
            }
            Action::Reclaim { .. } => t!("возвращает до указанного объёма, платит CPU"),
            Action::Chill { .. } => {
                t!("RAM сразу не освобождает: страницы уходят в хвост LRU, под давлением")
            }
            Action::Pageout { .. } => t!("выгружает приватные страницы в swap, mlocked не трогает"),
            Action::ReapGhosts { .. } => t!("вернёт ровно размер удалённых файлов"),
            Action::RemoveTmpfsFile { .. } => {
                t!("вернёт занятое файлом, когда держатели закроют fd")
            }
            Action::RemoveTmpfsTree { .. } => {
                t!("вернёт занятое поддеревом, когда держатели закроют fd")
            }
            Action::RemoveShm { .. } => {
                t!("RMID: страницы уйдут после отсоединения всех держателей")
            }
            Action::Enter { .. } => {
                t!("RAM не меняет: только смотрим изнутри, мир не трогаем")
            }
            Action::Terminate { .. } => {
                t!("освободит всё, если процесс согласен умереть от SIGTERM")
            }
            Action::Kill { .. } => t!("освободит PSS и призраков безвозвратно"),
            Action::KillCgroup { .. } => t!("убьёт все процессы cgroup, включая невидимые в /proc"),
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
            Action::Chill { .. } | Action::Pageout { .. } => {
                if av.madvise_remote {
                    Ok(())
                } else {
                    Err(MADVISE_DENIED.into())
                }
            }
            // setns назовёт причину сам (EPERM/EINVAL по каждому namespace'у);
            // гадать по euid здесь нечего — отказ обязан быть услышан, а не придуман
            // заранее.
            Action::Enter { .. } => Ok(()),
            // Права на чтение `/proc/<pid>/root` и unlink внутри чужого mount
            // namespace ядро проверит само: выдумывать отказ по euid здесь —
            // значит отказать законному unlink своего же файла. `guard` + `check_identity`
            // в validate() достаточно, чтобы не ударить по переиспользованному pid.
            Action::RemoveTmpfsFile { .. } | Action::RemoveTmpfsTree { .. } => Ok(()),
            Action::RemoveShm { .. } => {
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
                "[{mode}] {} · {} · y исполнит, u снимет",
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
pub fn target_for(snap: &Snapshot, plane: Plane, sel: usize, tree: &view::Tree) -> Option<Action> {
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
            let ranked = view::plane_cgroups(snap, tree);
            let c = ranked.into_iter().nth(sel)?;
            Some(Action::KillCgroup {
                path: c.path.clone(),
            })
        }
        // Ряд плоскости tmpfs адресует не индекс в списке маунтов, а узел дерева:
        // только ряд знает, каталог под курсором или файл, и через чей
        // `/proc/<pid>/root` туда идти. Соответствие ряда цели считает `du_step` —
        // рядом с тем местом, где ряд построен, поэтому порядок не разъедется.
        Plane::Shmem => None,
    }
}

/// Ступень над рядом обходчика tmpfs (`view::DuRow`).
///
/// Ряд и цель рождаются в одном проходе (`view::du_table`), поэтому `c` физически не
/// может удалить файл, которого под курсором нет. Идентичность узла ряд тоже несёт:
/// снятая позже `dev:ino` — отказ, а не удалённый вслепую чужой файл.
pub fn du_step(at: du::Place, row: &view::DuRow, key: char) -> Result<Action, String> {
    let r = match row {
        view::DuRow::File { inner, stable, .. }
        | view::DuRow::Leaf { inner, stable, .. } => match key {
            'c' => Ok(Action::RemoveTmpfsFile {
                at,
                path: inner.clone(),
                want: Some(*stable),
            }),
            _ => Err(format!(
                "{inner}: у узла одна ступень — `c` удалить, `{key}` здесь нет"
            )),
        },
        view::DuRow::Dir { inner, stable, .. } => match key {
            'c' => Ok(Action::RemoveTmpfsTree {
                at,
                path: inner.clone(),
                want: Some(*stable),
            }),
            _ => Err(format!(
                "{inner}: каталог снимается целиком по `c`; `{key}` здесь нет"
            )),
        },
        view::DuRow::Shm { shmid } => match key {
            'c' => Ok(Action::RemoveShm { shmid: *shmid }),
            _ => Err(format!("сегмент #{shmid}: одна ступень — `c` снять")),
        },
        view::DuRow::Fs { mountpoint } => Err(format!(
            "{mountpoint}: точка монтирования файлов не трогает; бить можно по узлу под ней (`Enter`)"
        )),
        view::DuRow::Up => Err(".. — это путь наверх, а не цель: ждём конкретный узел".into()),
        view::DuRow::Here { path } => Err(format!(
            "{path}: это место, где мы стои́м; удаляют узлы под ним, а не строку-заголовок"
        )),
        view::DuRow::Note(_) => {
            Err("служебная строка: она объясняет список, действий над ней нет".into())
        }
    };
    log::debug!("[du_step] at={at:?} row={row:?} key={key:?} => {r:?}");
    r
}

/// Ступень над рядом процессов окна домена (`view::InsideRow`).
///
/// Ряд окна адресован тем же, что ряд плоскости: задачей — **нашим** номером
/// (внутренний pid цели сигналу не годится). Файлы tmpfs живут другим рядом —
/// обходчиком (`du_step`), потому что только он знает, каталог это или файл, и через
/// чей `/proc/<pid>/root` до него идти; процессам окна носитель не нужен.
pub fn inside_step(row: &view::InsideRow, key: char) -> Result<Action, String> {
    match row {
        view::InsideRow::Pid(pid) => match key {
            'c' => Ok(Action::Kill { pid: *pid }),
            's' => Ok(if is_stopped(*pid) {
                Action::Resume { pid: *pid }
            } else {
                Action::Stop { pid: *pid }
            }),
            'o' => Ok(Action::Chill { pid: *pid }),
            'p' => Ok(Action::Pageout { pid: *pid }),
            _ => Err(format!(
                "процесс {pid}: у него ступени `s`, `o`, `p`, `c`, а не `{key}`"
            )),
        },
        view::InsideRow::Note => {
            Err("служебная строка: она объясняет список, действий над ней нет".into())
        }
    }
}

/// pid строки списка процессов (строки-служебники его не имеют).
fn pid_at(snap: &Snapshot, sel: usize) -> Option<u32> {
    view::ranked_processes(snap)
        .into_iter()
        .nth(sel)
        .map(|p| p.pid)
}

/// `s` — мягкая ступень над процессом: уже остановленный процесс нельзя «остановить»
/// повторно, для него единственное осмысленное действие — `SIGCONT`.
pub fn stop_toggle(snap: &Snapshot, sel: usize) -> Option<Action> {
    let pid = pid_at(snap, sel)?;
    Some(if is_stopped(pid) {
        Action::Resume { pid }
    } else {
        Action::Stop { pid }
    })
}

/// `o` — остудить (`MADV_COLD`): единственная ступень, которая вообще что-то делает
/// со страницами, не трогая процесс. Доступна там, где ядро даёт `process_madvise`
/// на чужом `mm` — см. `MADVISE_DENIED`.
pub fn chill_target(snap: &Snapshot, sel: usize) -> Option<Action> {
    Some(Action::Chill {
        pid: pid_at(snap, sel)?,
    })
}

/// `p` — выгрузить приватные страницы (`MADV_PAGEOUT`); требует свопа, иначе ядро
/// просто некуда их деть.
pub fn pageout_target(snap: &Snapshot, sel: usize) -> Option<Action> {
    Some(Action::Pageout {
        pid: pid_at(snap, sel)?,
    })
}

/// `f` — заморозка cgroup. Если он уже заморожен (сделано не нами), цель — разморозить.
pub fn freeze_toggle(snap: &Snapshot, sel: usize, tree: &view::Tree) -> Option<Action> {
    let path = view::plane_cgroups(snap, tree)
        .into_iter()
        .nth(sel)?
        .path
        .clone();
    Some(if cgroup_frozen(&path) == Some(true) {
        Action::ThawCgroup { path }
    } else {
        Action::FreezeCgroup { path }
    })
}

/// `h` — потолок роста: `memory.high` = текущий `memory.current`. Магия числа здесь
/// отсутствует: лимит «столько, сколько занято сейчас» означает «расти запрещено»,
/// и он не вызывает OOM, в отличие от `memory.max`.
pub fn cap_target(snap: &Snapshot, sel: usize, tree: &view::Tree) -> Option<Action> {
    let c = view::plane_cgroups(snap, tree).into_iter().nth(sel)?;
    Some(Action::CapMemoryHigh {
        path: c.path.clone(),
        kb: Some(c.current_kb),
    })
}

/// `x` — попросить ядро вернуть четверть текущего потребления cgroup.
pub fn reclaim_target(snap: &Snapshot, sel: usize, tree: &view::Tree) -> Option<Action> {
    let c = view::plane_cgroups(snap, tree).into_iter().nth(sel)?;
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
        t!("наш предок: умрём вместе с сессией").into()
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

/// Полигон unlink для действия **через** чужой mount namespace: volatile-точки самого
/// лидера (пусто, если его mountinfo не прочитан).
///
/// Наш список описывает наш mount namespace: tmpfs, примонтированный внутри чужого
/// к `/tmp/сборка`, в нём отсутствует, и проверка только по нему отказала бы
/// законному unlink'у с «вне tmpfs». mountinfo лидера — тот же взгляд на мир, из
/// которого взят путь, поэтому он и задаёт границы вместе с нашим списком.
pub fn tmpfs_roots_through(through_pid: u32) -> Vec<String> {
    crate::ledger::inside::mounts_of(through_pid)
        .map(|mounts| {
            mounts
                .into_iter()
                .filter(|m| m.volatile)
                .map(|m| m.mountpoint)
                .collect()
        })
        .unwrap_or_default()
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

/// Отчёт об удалении в одну строку: снятое, освобождённое и каждое имя, которое не
/// снялось, — со своей причиной. «ok» без имён было бы обещанием, а не отчётом.
fn du_report(d: du::Deletion) -> String {
    if let Some(e) = &d.err {
        return format!("отказ: {e}");
    }
    let mut s = format!(
        "ok: снято файлов {} каталогов {}, освобождено {}",
        d.files,
        d.dirs,
        view::hum_u(d.freed_kb)
    );
    for (kind, items) in [("не снялось", &d.failed), ("оставлено", &d.skipped)] {
        for (name, why) in items.iter().take(4) {
            s.push_str(&format!(" · {kind} {name}: {why}"));
        }
        if items.len() > 4 {
            s.push_str(&format!(" · …ещё {}", items.len() - 4));
        }
    }
    s
}

/// Приписка к описанию действия: через чей `/proc/<pid>/root` пойдём.
fn place_via(at: du::Place) -> String {
    match at.carrier() {
        Some(pid) => format!("(через pid {pid}) "),
        None => String::new(),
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
    /// Предел обхода деревьев tmpfs (`--du-budget`, `--du-depth`, `--du-per-dir`).
    /// Удаление обязано ходить в тот же бюджет, что и браузер на экране: иначе
    /// дерево посмотрится, а удалить его откажутся.
    pub du_budget: du::Budget,
    /// Момент старта каждого процесса из снимка. Нужен, чтобы понять: номер, по
    /// которому мы целимся, всё ещё принадлежит той же задаче.
    identity: HashMap<u32, u64>,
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
            du_budget: du::Budget::default(),
            identity: snap
                .owners
                .processes
                .iter()
                .filter_map(|p| p.starttime_ticks.map(|st| (p.pid, st)))
                .collect(),
            reverts: Vec::new(),
        }
    }

    /// Не уехал ли номер под другую задачу с момента снимка. Отказываем только по
    /// доказанной подмене: несовпадение моментально убивает смысл «подтверждено»,
    /// а отсутствие данных (`stat` не прочитан) — не доказательство подмены.
    fn check_identity(&self, pid: u32) -> Result<(), Denied> {
        let Some(recorded) = self.identity.get(&pid).copied() else {
            return Ok(());
        };
        match crate::ledger::processes::starttime(pid) {
            Some(now) if now == recorded => Ok(()),
            Some(now) => Err(Denied(format!(
                "pid {pid} переиспользован: цель стартовала в такт {recorded}, сейчас там такт {now}"
            ))),
            None => Ok(()),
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
            | Action::Chill { pid }
            | Action::Pageout { pid } => {
                self.guard.check(*pid)?;
                self.check_identity(*pid)
            }
            Action::RemoveTmpfsFile { at, path, .. } | Action::RemoveTmpfsTree { at, path, .. } => {
                let mut roots = self.roots.clone();
                if let Some(pid) = at.carrier() {
                    self.guard.check(pid)?;
                    self.check_identity(pid)?;
                    roots.extend(tmpfs_roots_through(pid));
                }
                check_tmpfs_target(&at.outer(path), &roots).map(|_| ())
            }
            Action::RemoveShm { .. } => Ok(()),
            // Входим в тот же процесс, что показали: проверка на переиспользование
            // pid обязательна и для наблюдения — иначе докладываем про чужого.
            Action::Enter { pid } => {
                self.guard.check(*pid)?;
                self.check_identity(*pid)
            }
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
            Action::Chill { pid } => madvise_pid(*pid, libc::MADV_COLD, "MADV_COLD"),
            Action::Pageout { pid } => madvise_pid(*pid, libc::MADV_PAGEOUT, "MADV_PAGEOUT"),
            Action::ReapGhosts { pid } => reap_ghosts(*pid),
            Action::RemoveTmpfsFile { at, path, want } => du_report(du::remove(
                *at,
                path,
                *want,
                du::Target::File,
                &self.du_budget,
            )),
            Action::RemoveTmpfsTree { at, path, want } => du_report(du::remove(
                *at,
                path,
                *want,
                du::Target::Tree,
                &self.du_budget,
            )),
            Action::RemoveShm { shmid } => shm_rmid(*shmid),
            Action::Enter { pid } => crate::enter::enter(*pid).summary(),
        };
        // Откат стопа не зависит от прежнего состояния, поэтому здесь; `freeze` и
        // `memory.high` уточняют его в своей ветке — там надо помнить прежнее значение.
        // `ok` здесь — начало токена: канал («ok (pidfd)», «ok (kill: …)») пишется
        // рядом, и на факт доставки сигнала он не влияет.
        if o.detail.starts_with("ok") {
            if let Action::Stop { pid } = a {
                self.reverts
                    .push((a.describe(), Action::Resume { pid: *pid }));
            }
        }
        // Наблюдение изнутри память не освобождает: мерить сдвиг `used` здесь —
        // сочинять цифру, которой нет.
        if matches!(a, Action::Enter { .. }) {
            return o;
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

/// Удар по задаче, а не по номеру: `pidfd_open` закрепляет цель за `struct pid`, и
/// между «посмотрели», «подтвердили» и «ударили» номер не успевает перейти другой
/// задаче. Право проверяет тот же `check_kill_permission`, что и `kill(2)`, поэтому
/// отказ приходит тот же самый — выигрываем только в идентичности цели.
fn signal(pid: u32, sig: i32) -> String {
    match signal_via_pidfd(pid, sig) {
        Ok(()) => "ok (pidfd)".into(),
        Err(e) if pidfd_falls_back(&e) => {
            let via_kill = errno_str(unsafe { libc::kill(pid as libc::pid_t, sig) });
            if via_kill == "ok" {
                t!(
                    "ok (kill: pidfd закрыт — {})",
                    strerror(e.raw_os_error().unwrap_or(0))
                )
            } else {
                via_kill
            }
        }
        Err(e) => errno_of(&e),
    }
}

fn signal_via_pidfd(pid: u32, sig: i32) -> std::io::Result<()> {
    let fd = pidfd_of(pid)?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd as libc::c_int,
            sig,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    let r = if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    };
    unsafe { libc::close(fd) };
    r
}

/// Когда старый путь через `kill` ещё имеет смысл: самого syscall нет (`ENOSYS` —
/// ядро старше 5.1) или его вырезал seccomp-фильтр песочницы (`EPERM`/`EACCES`:
/// у `pidfd_open` проверки прав нет вообще, значит отказывает фильтр). `ESRCH` и
/// `EINVAL` — про цель, а не про механизм: запасной путь не найдёт процесс, которого
/// нет, и не придумает ему существование.
fn pidfd_falls_back(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EPERM) | Some(libc::EACCES)
    )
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

/// Приватная анонимная область: адрес, длина и имя из `maps` — чтобы отказ ядра
/// было на что указать, а не «errno 14» в пустоту.
struct AnonRange {
    start: usize,
    len: usize,
    name: String,
}

/// Приватные анонимные маппинги — единственные, чью выгрузку корректно просить у
/// чужого адреса: файловые страницы принадлежат не процессу, а кэшу. Анонимность
/// определяется по паре `00:00` + inode 0, а не по отсутствию имени: `[heap]`,
/// `[stack]` и `[anon:scudo:…]` — настоящая память процесса, просто подписанная,
/// и молча пропускать их означало бы «выгрузили» половину адреса.
///
/// Границы VMA не склеиваем: ядро идёт по VMA, и диапазон, перешагнувший границу
/// (стек плюс сразу примыкающий к нему vdso), роняет весь вызов — вместе со
/// здоровой кучей. Дальность пакета обеспечивает `IOV_CHUNK`, а не склейка.
fn private_anon_ranges(pid: u32) -> Vec<AnonRange> {
    let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else {
        return Vec::new();
    };
    anon_ranges_of(&maps)
}

/// Псевдообласти, которые ядро пришило к адресному пространству само: это не RAM
/// процесса. У `vsyscall` адрес вообще фиксированный (`0xffffffffff600000`) и лежит
/// выше пользовательского предела, а `import_iovec` проверяет адреса пакета разом
/// (`access_ok`) — одна такая строка отбивает **весь** вызов в EFAULT, маскируя
/// настоящий отказ остальных областей.
fn kernel_mapping(name: &str) -> bool {
    matches!(
        name,
        "[vsyscall]" | "[vdso]" | "[vvar]" | "[vvar_vclock]" | "[uprobes]" | "[security-inventory]"
    )
}

fn anon_ranges_of(maps: &str) -> Vec<AnonRange> {
    let mut out = Vec::new();
    for line in maps.lines() {
        // addr perms offset dev inode [name]
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 5 || f[3] != "00:00" || f[4] != "0" {
            continue;
        }
        // приватный (`p`) — общий анонимный маппинг принадлежит не только этому процессу
        if f[1].chars().nth(3) != Some('p') {
            continue;
        }
        let name = f.get(5).copied().unwrap_or("?");
        if kernel_mapping(name) {
            continue;
        }
        let Some((s, e)) = f[0].split_once('-') else {
            continue;
        };
        if let (Ok(start), Ok(end)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16)) {
            if end > start {
                out.push(AnonRange {
                    start,
                    len: end - start,
                    name: name.to_string(),
                });
            }
        }
    }
    out
}

/// Дескриптор задачи. `pidfd_open` ищет pid через `find_vpid` (`kernel/pid.c`), то
/// есть в **нашем** pid namespace — того же процесса, что показывает `/proc`.
fn pidfd_of(pid: u32) -> std::io::Result<i32> {
    let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, i32::try_from(pid).unwrap_or(-1), 0u32) };
    if rc < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(rc as i32)
    }
}

/// Больше `UIO_MAXIOV` (`include/uapi/linux/uio.h:46`) за вызов не принимают, а
/// областей у крупного процесса десятки тысяч: отсюда пакеты.
const IOV_CHUNK: usize = 1024;

/// Отказов подряд без единого успеха, после которых долбить бессмысленно: отказал
/// канал (pidfd, права), а не отдельная область.
const REFUSAL_STOP: usize = 16;

fn errno_now() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

/// Сколько целых первых iovec покрывает `bytes`.
///
/// Ядро продвигает итератор только по удачным элементам (`mm/madvise.c
/// vector_madvise`), поэтому частичный возврат всегда кратен длине целых iovec и
/// однозначно переводится в их число.
fn whole_iovs(iovs: &[libc::iovec], bytes: usize) -> usize {
    let mut acc = 0usize;
    let mut n = 0usize;
    for v in iovs {
        match acc.checked_add(v.iov_len) {
            Some(sum) if sum <= bytes => {
                acc = sum;
                n += 1;
            }
            _ => break,
        }
    }
    n
}

/// Один адрес отдельным вызовом: `0` — обработан, иначе настоящий errno отказа.
fn madvise_one(pidfd: i32, iov: &libc::iovec, behavior: i32) -> i32 {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_process_madvise,
            pidfd,
            iov as *const libc::iovec,
            1usize,
            behavior,
            0u32,
        )
    };
    if rc < 0 {
        errno_now()
    } else {
        0
    }
}

/// Пакет адресов одним `process_madvise`.
///
/// `Ok(n)` — все `n` адресов пакета обработаны. `Err((n, errno))` — `n` первых
/// прошли, а следующий отбит с этим errno; `n` всегда меньше длины пакета.
///
/// Подвох `vector_madvise`: при частичном успехе возвращается число
/// **обработанных байт** (`ret = (total_len - iov_iter_count(iter)) ?: ret`), и
/// errno после такого возврата — мусор от предыдущего системного вызова. Честный
/// errno даёт только одинокий повтор спорного адреса: один iovec либо обрабатывается
/// целиком, либо падает с настоящей ошибкой.
fn madvise_batch(pidfd: i32, iovs: &[libc::iovec], behavior: i32) -> Result<usize, (usize, i32)> {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_process_madvise,
            pidfd,
            iovs.as_ptr(),
            iovs.len(),
            behavior,
            0u32,
        )
    };
    if rc < 0 {
        return Err((0, errno_now()));
    }
    let done = whole_iovs(iovs, rc as usize);
    if done >= iovs.len() {
        return Ok(iovs.len());
    }
    Err((done, madvise_one(pidfd, &iovs[done], behavior)))
}

/// `pidfd_open` + `process_madvise`: попросить ядро поработать со страницами
/// **чужого** процесса, не убивая его — обычный `madvise` видит только собственное
/// адресное пространство. Набор поведения строго ограничен (`mm/madvise.c
/// process_madvise_remote_valid`): COLD/PAGEOUT/WILLNEED/COLLAPSE; `MADV_DONTNEED`
/// чужой памяти запрещён, и мы его не предлагаем.
///
/// Число в ответе — **обработанные байты адреса**, а не освобождённые: PAGEOUT не
/// трогает mlock и то, для чего нет свопа. Приписывать ему «свободно столько-то»
/// было бы враньем, поэтому в тексте всегда обе величины — обработано и запрошено,
/// а каждая отказавшая область названа именем и errno.
fn madvise_pid(pid: u32, behavior: i32, label: &str) -> String {
    let Ok(pidfd) = pidfd_of(pid) else {
        return errno_of(&std::io::Error::last_os_error());
    };
    let ranges = private_anon_ranges(pid);
    if ranges.is_empty() {
        unsafe { libc::close(pidfd) };
        return format!("{label}: у {pid} нет приватных анонимных областей");
    }
    let asked: usize = ranges.iter().map(|r| r.len).sum();
    let mut applied = 0usize;
    let mut done = 0usize;
    // Отказавшие области, сгруппированные по errno: (errno, сколько, имя первой).
    let mut refused: Vec<(i32, usize, String)> = Vec::new();
    let mut halted: Option<(i32, &AnonRange)> = None;
    let mut streak = 0usize;
    // Режим «по одному адресу»: включается, если пакет отбивается целиком, хотя сам
    // адрес рабочий (см. разбор внутри цикла).
    let mut solo = false;
    for chunk in ranges.chunks(IOV_CHUNK) {
        let iovs: Vec<libc::iovec> = chunk
            .iter()
            .map(|r| libc::iovec {
                iov_base: r.start as *mut libc::c_void,
                iov_len: r.len,
            })
            .collect();
        let mut at = 0usize;
        while at < chunk.len() {
            let hi = if solo { at + 1 } else { chunk.len() };
            let (mut n, mut errno) = match madvise_batch(pidfd, &iovs[at..hi], behavior) {
                Ok(n) => (n, 0),
                Err(n_e) => n_e,
            };
            // Пакет отбит целиком до первого адреса — дело рук одного соседа:
            // `import_iovec` проверяет весь список разом (`access_ok`), и адрес
            // выше пользовательского предела роняет вызов целиком, маскируя настоящий
            // отказ. Одинокий повтор спорного адреса различает эти два отказа: прошёл
            // — виноват список, идём по одному адресу и не теряем остальное.
            if n == 0
                && errno != 0
                && !solo
                && applied == 0
                && madvise_one(pidfd, &iovs[at], behavior) == 0
            {
                solo = true;
                n = 1;
                errno = 0;
            }
            applied += n;
            done += chunk[at..at + n].iter().map(|r| r.len).sum::<usize>();
            at += n;
            if errno == 0 {
                streak = 0;
                break;
            }
            let bad = &chunk[at];
            streak += 1;
            if applied == 0 || streak >= REFUSAL_STOP {
                halted = Some((errno, bad));
                break;
            }
            match refused.iter_mut().find(|(e, _, _)| *e == errno) {
                Some(slot) => slot.1 += 1,
                None => refused.push((errno, 1, bad.name.clone())),
            }
            at += 1;
        }
        if halted.is_some() {
            break;
        }
    }
    unsafe { libc::close(pidfd) };
    if applied == 0 {
        // Ни одного адреса — это отказ всего канала, а не «ноль байт освобождено».
        let errno = halted
            .map(|(e, _)| e)
            .or_else(|| refused.first().map(|(e, _, _)| *e))
            .unwrap_or(libc::ENODATA);
        let base = errno_of(&std::io::Error::from_raw_os_error(errno));
        // Отказ по адресу (а не по правам) безымянный бессмысленен: без области его
        // не отличить от отказа канала.
        return match halted {
            Some((libc::EFAULT, r)) | Some((libc::EINVAL, r)) | Some((libc::ENOMEM, r)) => {
                format!("{base}, адрес «{}» 0x{:x}+{:#x}", r.name, r.start, r.len)
            }
            _ => base,
        };
    }
    let (verb, note) = match behavior {
        libc::MADV_COLD => (
            "остужено",
            "страницы ещё в RAM — ядро сбросит их при давлении",
        ),
        libc::MADV_PAGEOUT => ("выгружено", "без свопа страница осталась в RAM"),
        _ => (
            "обработано",
            "поведение вне набора process_madvise_remote_valid",
        ),
    };
    let mut s = format!(
        "{label}: {verb} {} из {} адресов в {applied} областях ({note})",
        view::hum_u((done / 1024) as u64),
        view::hum_u((asked / 1024) as u64),
    );
    for (errno, n, name) in &refused {
        s = format!(
            "{s}, пропущено {n} («{name}»): errno {errno} ({})",
            strerror(*errno)
        );
    }
    if let Some((errno, r)) = &halted {
        s = format!(
            "{s}, остановлено на «{}» 0x{:x}+{:#x}: errno {errno} ({})",
            r.name,
            r.start,
            r.len,
            strerror(*errno)
        );
    }
    s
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

    /// `root` внутри своего user namespace — это ещё не `process_madvise`: ядро
    /// требует `CAP_SYS_NICE`, посчитанный в init userns (`mm/madvise.c`,
    /// `capable()` = `ns_capable(&init_user_ns, ..)`). Состояние «uid 0, способности
    /// есть, а ступень закрыта» обязано быть выразимо в правах, иначе gate снова
    /// начнёт выводиться из `euid`.
    #[test]
    fn test_root_in_userns_is_not_enough_for_soft_steps() {
        let rootless_caps = Availability {
            madvise_remote: false,
            ..av(true, true)
        };
        for a in [Action::Chill { pid: 7 }, Action::Pageout { pid: 7 }] {
            let e = a.gate(&rootless_caps).unwrap_err();
            assert!(
                e.contains("init user namespace"),
                "причина обязана быть настоящей, а не «мы не root»: {e}"
            );
            assert!(a.gate(&av(true, true)).is_ok());
        }
    }

    /// Порядок боли: охладить легче, чем выгрузить; выгрузить легче, чем убить.
    #[test]
    fn test_soft_steps_sit_below_the_kill() {
        let idx = |a: &Action| LADDER.iter().position(|s| *s == a.ladder()).unwrap();
        let chill = idx(&Action::Chill { pid: 7 });
        let pageout = idx(&Action::Pageout { pid: 7 });
        let term = idx(&Action::Terminate { pid: 7 });
        let kill = idx(&Action::Kill { pid: 7 });
        assert!(chill < pageout, "MADV_COLD обязана быть мягче PAGEOUT");
        assert!(pageout < term, "выгрузка обязана быть мягче SIGTERM");
        assert!(term < kill, "SIGTERM обязана быть мягче SIGKILL");
        // Мягкая ступень обратимости не обещает: страницы назад не вернуть.
        assert!(Action::Chill { pid: 7 }.revert().is_none());
    }

    /// Запасной путь только по «механизма нет», а не по «цели нет».
    #[test]
    fn test_only_a_missing_channel_sends_the_signal_back_to_kill() {
        for code in [libc::ENOSYS, libc::EPERM, libc::EACCES] {
            let e = std::io::Error::from_raw_os_error(code);
            assert!(pidfd_falls_back(&e), "errno {code} — это про канал");
        }
        for code in [libc::ESRCH, libc::EINVAL, libc::EPERM + 1] {
            let e = std::io::Error::from_raw_os_error(code);
            assert!(!pidfd_falls_back(&e), "errno {code} — это про цель");
        }
    }

    /// Живой удар: сигнал обязан дойти до конкретной задачи, а журнал — хранить,
    /// каким путём он шёл. Проба и исполнение обязаны согласиться.
    #[test]
    fn test_signal_goes_through_pidfd_when_the_probe_says_so() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = spawn_sleep();
        let detail = signal(child.id(), libc::SIGKILL);
        assert!(detail.starts_with("ok"), "сигнал не дошёл: {detail}");
        assert_eq!(
            detail.contains("pidfd"),
            crate::ledger::pidfd_signal_works(),
            "проба и исполнение разошлись: {detail}"
        );
        let st = child.wait().expect("дождаться ребёнка");
        assert_eq!(
            st.signal(),
            Some(libc::SIGKILL),
            "умер не от SIGKILL: {st:?}"
        );
    }

    /// Проба построена по тексту `mm/madvise.c`; проверяем не любимый errno, а
    /// совпадение модели с ядром. Расхождение — красный тест, а не молчаливая
    /// ступень, которая «должна была работать».
    #[test]
    fn test_the_madvise_probe_agrees_with_the_kernel() {
        let mut child = spawn_sleep();
        assert!(
            !private_anon_ranges(child.id()).is_empty(),
            "не увидели адресов ребёнка — проверять нечего"
        );
        let detail = madvise_pid(child.id(), libc::MADV_COLD, "MADV_COLD");
        let refused = detail.contains("errno");
        assert_eq!(
            crate::ledger::madvise_remote_allowed(),
            !refused,
            "проба говорит «{}», ядро ответило «{detail}»",
            crate::ledger::madvise_remote_allowed()
        );
        let _ = signal(child.id(), libc::SIGKILL);
        let _ = child.wait();
    }

    /// Единственный случай, который ядро открывает всем без исключений: `mm ==
    /// current->mm`, то есть свой адрес через pidfd. Если он откажет — значит дело
    /// не в правах, а в нашем вызове (номер, iovec, `flags`), и этот тест отделён
    /// от прошлого именно поэтому.
    #[test]
    fn test_madvise_reaches_our_own_address_space() {
        // Границы строго по странице: ядро разбирает iovec как VMA-диапазон и на
        // неровном адресе отвечает EINVAL целиком, без частичного прогона.
        let len = 4usize << 20;
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "не отображали себе память");
        unsafe { libc::memset(p, 1, len) };
        let iov = libc::iovec {
            iov_base: p,
            iov_len: len,
        };
        let pidfd = pidfd_of(std::process::id()).expect("pidfd себя");
        for beh in [libc::MADV_COLD, libc::MADV_PAGEOUT] {
            assert_eq!(madvise_one(pidfd, &iov, beh), 0, "свой mm отказал");
        }
        unsafe { libc::close(pidfd) };
        unsafe { libc::munmap(p, len) };
    }

    /// Несовпадение момента старта — единственное доказательство подмены номера,
    /// которое у нас есть. Его отсутствие доказательством подмены не считается.
    #[test]
    fn test_a_restarted_pid_is_refused_and_an_absent_one_is_not() {
        let mut e = engine();
        assert!(
            e.check_identity(424_242).is_ok(),
            "нет данных — нет и отказа"
        );
        let me = std::process::id();
        let real = crate::ledger::processes::starttime(me).expect("свой stat читается");
        e.identity.insert(me, real);
        assert!(
            e.check_identity(me).is_ok(),
            "живой процесс с известным моментом старта не может быть «подменён»"
        );
        e.identity.insert(me, real ^ 7);
        let d = e.check_identity(me).unwrap_err().0;
        assert!(
            d.contains("переиспользован"),
            "отказ обязан назвать причину: {d}"
        );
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

    /// Границу unlink задаёт mountinfo того самого pid, через который мы идём: tmpfs
    /// чужого namespace в нашем списке точек отсутствует, и проверка только по нему
    /// отказала бы законному unlink'у.
    #[test]
    fn test_tmpfs_roots_come_from_the_targets_own_mountinfo() {
        let me = std::process::id();
        let roots = tmpfs_roots_through(me);
        assert!(
            roots.iter().any(|r| r == "/dev/shm"),
            "volatile-точки своего mountinfo обязаны быть названы: {roots:?}"
        );
        // Мёртвый pid: mountinfo не прочитан — границей остаётся наш список, а не
        // «всё разрешено».
        assert!(
            tmpfs_roots_through(4_000_000).is_empty(),
            "не прочитанный mountinfo не имеет права расширять полигон"
        );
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

    /// Клавиши `?` и карта: проверяем только что `?` живёт и возвращает `true`
    /// без ошибки — её карта растёт в `draw()`, не в клавишах.
    #[test]
    fn test_effect_is_translated_in_en() {
        let _lock = crate::i18n::lock_language();
        assert!(
            crate::i18n::set("en"),
            "английский каталог обязан собираться"
        );
        for (action, expected) in [
            (Action::Stop { pid: 1 } as Action, "free"),
            (
                Action::FreezeCgroup {
                    path: "/sys/fs/cgroup/x".into(),
                },
                "free",
            ),
            (Action::Resume { pid: 1 }, "lifts"),
            (
                Action::ThawCgroup {
                    path: "/sys/fs/cgroup/x".into(),
                },
                "lifts",
            ),
            (
                Action::CapMemoryHigh {
                    path: "/sys/fs/cgroup/x".into(),
                    kb: Some(1),
                },
                "reclaim",
            ),
            (
                Action::Reclaim {
                    path: "/sys/fs/cgroup/x".into(),
                    kb: 1,
                },
                "returns",
            ),
            (Action::Chill { pid: 1 }, "tail"),
            (Action::Pageout { pid: 1 }, "mlocked"),
            (Action::ReapGhosts { pid: 1 }, "deleted"),
            (
                Action::RemoveTmpfsFile {
                    at: du::Place::Ours,
                    path: "/dev/shm/x".into(),
                    want: None,
                },
                "holders",
            ),
            (
                Action::RemoveTmpfsTree {
                    at: du::Place::Ours,
                    path: "/dev/shm/x".into(),
                    want: None,
                },
                "holders",
            ),
            (Action::RemoveShm { shmid: 1 }, "RMID"),
            (Action::Enter { pid: 1 }, "peering"),
            (Action::Terminate { pid: 1 }, "SIGTERM"),
            (Action::Kill { pid: 1 }, "irrevocably"),
            (
                Action::KillCgroup {
                    path: "/sys/fs/cgroup/x".into(),
                },
                "invisible",
            ),
        ] {
            let eff = action.effect();
            assert!(
                eff.contains(expected),
                "effect {eff:?} не содержит {expected:?} для {action:?}"
            );
            assert!(
                !eff.chars()
                    .any(|c| matches!(c, '\u{0400}'..='\u{04FF}' | '\u{0500}'..='\u{052F}')),
                "effect {eff:?} содержит кириллицу для {action:?}"
            );
        }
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
            Action::Enter { pid: 7 },
        ] {
            assert!(a.revert().is_none(), "{a:?} необратим");
        }
    }

    /// Наблюдение — нижняя ступень: оно не освобождает память и не имеет отката,
    /// зато обязано назвать причину, с которой `setns` не пустил.
    #[test]
    fn test_enter_is_the_bottom_step_and_names_the_refusal() {
        assert_eq!(Action::Enter { pid: 7 }.ladder(), LADDER[0]);
        assert!(Action::Enter { pid: 7 }.effect().contains("не меняет"));
        let mut e = engine();
        let o = e.run(&Action::Enter { pid: 999_999 }, false);
        assert_eq!(o.step, LADDER[0], "{o}");
        assert!(
            o.detail.contains("ENOENT") || o.detail.contains("не состоялся"),
            "несуществующий pid обязан быть назван: {o}"
        );
        // Себя в наблюдение не пускаем: guard считает нас защищённой мишенью, и это
        // верно — свой namespace-набор изучают не через setns.
        let me = e.run(
            &Action::Enter {
                pid: std::process::id(),
            },
            false,
        );
        assert!(me.detail.starts_with("отказ"), "{me}");
        // Наблюдение не освобождает память — врать сдвигом `used` нечем.
        assert_eq!(o.released_kb, 0, "{o}");
    }

    /// Реальный `setns`: ребёнок живёт в наших namespace'ах, значит вход в них открыт
    /// и цифры изнутри обязаны сойтись с наружным подсчётом (или честно разойтись).
    #[test]
    fn test_enter_a_child_reports_the_view_from_inside() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Enter { pid }, false);
        let _ = child.wait();
        assert_eq!(o.step, LADDER[0], "{o}");
        assert!(!o.detail.starts_with("отказ"), "{o}");
        assert!(
            o.detail.contains("задачи"),
            "обязаны сравнить внутреннее с наружным: {o}"
        );
    }

    #[test]
    fn test_execute_reports_errno_and_measures_shift() {
        let mut e = engine();
        // Реальный syscall на собственном ребёнке: безопасно и проверяемо.
        // По PATH, а не `/bin/sleep` — в NixOS `/bin` не существует.
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Kill { pid }, false);
        assert!(
            o.detail.starts_with("ok"),
            "SIGKILL своего ребёнка обязан пройти: {o}"
        );
        let _ = child.wait();
        assert_eq!(o.step, LADDER[9]);
    }

    /// Ступень 2 в бою: процесс обязан встать и обязаны его разморозить.
    #[test]
    fn test_stop_then_resume_on_our_own_child() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        let o = e.run(&Action::Stop { pid }, false);
        assert!(o.detail.starts_with("ok"), "SIGSTOP: {o}");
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

    /// Мягкая ступень на живом процессе. Исход здесь **не** задан: чужое `mm` ядро
    /// отдаёт только владеющему `CAP_SYS_NICE` в **начальном** user namespace
    /// (`capable()`, а не `ns_capable()`), а наша песочница — вложенная (`uid_map
    /// 0 1000 1`), и полный `CapEff` её не спасает (проверено зондой: `EPERM`, хотя
    /// `CapEff = 0x1ffffffffff`). Поэтому проверка проверяет не «успех», а честность:
    /// либо область обработана, либо назван errno — и то и другое обязано
    /// соответствовать пробе прав.
    #[test]
    fn test_soft_step_reports_the_kernel_verdict() {
        let mut e = engine();
        let mut child = spawn_sleep();
        let pid = child.id();
        assert!(
            private_anon_ranges(pid)
                .iter()
                .all(|r| r.start < 0xffff_0000_0000_0000),
            "адрес ядра просочился в список выгрузки"
        );
        let o = e.run(&Action::Pageout { pid }, false);
        e.run(&Action::Kill { pid }, false);
        let _ = child.wait();
        assert!(o.step == LADDER[7], "{o}");
        let worked = o.detail.contains("выгружено");
        let refused = o.detail.contains("errno");
        assert!(worked || refused, "ни обработки, ни отказа: {o}");
        assert_ne!(worked, refused, "двойной ответ: {o}");
        assert_eq!(worked, crate::ledger::madvise_remote_allowed(), "{o}");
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
        let cg = view::plane_cgroups(&snap, &view::Tree::default());
        let path = cg[0].path.clone();
        assert_eq!(
            cap_target(&snap, 0, &view::Tree::default()),
            Some(Action::CapMemoryHigh {
                path: path.clone(),
                kb: Some(cg[0].current_kb),
            }),
            "потолок = текущий current, без выдуманного числа"
        );
        assert_eq!(
            reclaim_target(&snap, 0, &view::Tree::default()),
            Some(Action::Reclaim {
                path: path.clone(),
                kb: cg[0].current_kb / 4,
            })
        );
        // Такого cgroup в /sys нет ⇒ замороженным он не считается.
        assert_eq!(
            freeze_toggle(&snap, 0, &view::Tree::default()),
            Some(Action::FreezeCgroup { path })
        );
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
        assert!(ranges.iter().all(|r| r.len > 0 && !r.name.is_empty()));
        assert!(private_anon_ranges(2_147_483_646).is_empty());
    }

    /// Именованные анонимные области — настоящая память процесса. По прежнему
    /// признаку «имени нет» `[heap]`, `[stack]` и `[anon:…]` молча выпадали, и
    /// ступень рапортовала про выгрузку половины адреса.
    #[test]
    fn test_named_anon_ranges_are_not_skipped() {
        let maps = "\
55d32ec00000-55d32ec21000 rw-p 00000000 00:00 0 
55d32ec21000-55d32ec42000 rw-p 00000000 00:00 0 [heap]
7f0c34000000-7f0c34021000 rw-s 00000000 00:00 0 /dev/shm/blob
7ffd12340000-7ffd12361000 rw-p 00000000 00:00 0 [stack]
7f0c33f00000-7f0c33f01000 rw-p 00000000 00:00 0 [anon:scudo:primary]
7ffd12400000-7ffd12401000 r--p 00000000 00:00 0 [vvar]
7ffd12401000-7ffd12402000 r-xp 00000000 00:00 0 [vdso]
ffffffffff600000-ffffffffff601000 r-xp 00000000 00:00 0 [vsyscall]
7f0c33e00000-7f0c33e25000 r--p 00000000 08:01 12345 /lib/libc.so.6
";
        let got: Vec<(usize, usize, String)> = anon_ranges_of(maps)
            .into_iter()
            .map(|r| (r.start, r.len, r.name))
            .collect();
        assert_eq!(
            got,
            vec![
                (0x55d3_2ec0_0000, 0x21000, "?".into()),
                (0x55d3_2ec2_1000, 0x21000, "[heap]".into()),
                (0x7ffd_1234_0000, 0x21000, "[stack]".into()),
                (0x7f0c_33f0_0000, 0x1000, "[anon:scudo:primary]".into()),
            ],
            "общий (`s`) анонимный маппинг и файл — не наша память; `[vvar]`, `[vdso]` \
             и `[vsyscall]` — страницы, которые ядро пришило само"
        );
        // `[vsyscall]` — не просто лишняя строка: её адрес выше пользовательского
        // предела, и `import_iovec` из-за неё отбивает ВЕСЬ пакет в EFAULT, маскируя
        // настоящий отказ. Проверка держит это на месте и на живых `maps`.
        assert!(
            !got.iter().any(|r| r.0 >= 0xffff_0000_0000_0000),
            "адрес ядра в списке: {got:?}"
        );
        // Ядро берёт iovec как VMA-диапазон: кривая граница = EINVAL всему вызову.
        // Из `maps` границы приходят постранично — инвариант на месте.
        assert!(
            got.iter().all(|r| r.0 % 4096 == 0 && r.1 % 4096 == 0),
            "непостраничная граница: {got:?}"
        );
    }

    /// Соседние области не склеиваем: ядро идёт по VMA, и адрес через границу
    /// (стек плюс сразу примыкающий vdso) роняет весь вызов в EFAULT — вместе со
    /// здоровой кучей. Дальность пакета даёт `IOV_CHUNK`, а не склейка.
    #[test]
    fn test_anon_ranges_never_bridge_a_vma_boundary() {
        let maps = "\
7f0000000000-7f0000001000 rw-p 00000000 00:00 0 
7f0000001000-7f0000002000 rw-p 00000000 00:00 0 
";
        let ranges = anon_ranges_of(maps);
        assert_eq!(ranges.len(), 2, "граница VMA обязана остаться границей");
        assert_eq!(ranges[0].len, 0x1000);
        assert_eq!(ranges[1].start, 0x7f00_0000_1000);
    }

    /// Частичный возврат `vector_madvise` раскладывается в число удачных iovec:
    /// ядро продвигает итератор только целиком по удачным элементам.
    #[test]
    fn test_whole_iovs_decodes_the_kernel_byte_count() {
        let iov = |n: usize| libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: n,
        };
        let iovs = [iov(0x1000), iov(0x2000), iov(0x1000)];
        assert_eq!(whole_iovs(&iovs, 0), 0, "ни одного");
        assert_eq!(whole_iovs(&iovs, 0x1000), 1);
        assert_eq!(whole_iovs(&iovs, 0x3000), 2);
        assert_eq!(whole_iovs(&iovs, 0x4000), 3, "весь пакет");
        assert_eq!(whole_iovs(&iovs, 0x3001), 2, "в чужой iovec не заглядываем");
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
        match target_for(&snap, Plane::Processes, idx, &view::Tree::default()) {
            Some(Action::ReapGhosts { pid }) => assert_eq!(pid, 10),
            other => panic!("ожидался ReapGhosts, получено {other:?}"),
        }
        // Обычный процесс — сразу верхняя ступень, нижние здесь не помогут.
        let plain = ranked.iter().position(|p| p.pid == 60).unwrap();
        assert!(matches!(
            target_for(&snap, Plane::Processes, plain, &view::Tree::default()),
            Some(Action::Kill { .. })
        ));
        assert!(target_for(&snap, Plane::Balance, 0, &view::Tree::default()).is_none());
        assert!(matches!(
            target_for(&snap, Plane::Cgroup, 0, &view::Tree::default()),
            Some(Action::KillCgroup { .. })
        ));
    }

    /// Ключ порядка — «держит» (PSS + swap), и цели обязаны идти за ним: ряд,
    /// поднятый подкачанной памятью, — ровно тот ряд, по которому прилетит `i`.
    /// Разъедутся — ударится не по выделенной строке, и молча.
    #[test]
    fn test_target_follows_the_row_lifted_by_swap() {
        const MIB: u64 = 1024;
        let mut snap = snapshot();
        let light = snap
            .owners
            .processes
            .iter()
            .position(|p| p.pss_kb == MIB && p.unreadable_reason.is_none())
            .expect("в фикстуре есть процесс с 1 MiB");
        snap.owners.processes[light].swap_kb = 400 * MIB;
        let want = snap.owners.processes[light].pid;
        let g = view::process_grid(&snap, 300);
        let row = g
            .rows
            .iter()
            .position(|r| r.get(0) == want.to_string())
            .expect("ряд с процессом виден в сетке");
        assert_eq!(row, 0, "поднятый swap процесс обязан идти первым и в гриде");
        assert!(matches!(
            target_for(&snap, Plane::Processes, row, &view::Tree::default()),
            Some(Action::Kill { pid }) if pid == want
        ));
        match stop_toggle(&snap, row) {
            Some(Action::Stop { pid }) | Some(Action::Resume { pid }) => {
                assert_eq!(pid, want, "мягкая цель обязана быть по ряду курсора")
            }
            other => panic!("у ряда 0 обязана быть цель: {other:?}"),
        }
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
            step: LADDER[9],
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
        assert_eq!(LADDER[9], "убить (SIGKILL)");
        let ghosts = LADDER.iter().position(|s| s.contains("shmem")).unwrap();
        let kill = LADDER.iter().position(|s| s.contains("SIGKILL")).unwrap();
        assert!(ghosts < kill, "призраков убираем до убийства");
        // Каждая ступень 1..9 представлена хотя бы одним действием.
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
                    Action::Chill { pid: 1 },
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
