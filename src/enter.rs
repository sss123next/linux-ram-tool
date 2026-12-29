//! Настоящий вход в чужие namespace'ы: `setns` в `fork`-потомке.
//!
//! Наружный взгляд (`inside.rs`) читает домен через `/proc/<pid>/root/...` — то есть
//! проходит *наш* VFS, где часть чужих монтирований видна только через магическую
//! ссылку, а `st_dev` и вовсе врёт. Этот модуль делает то, чего снаружи не проверить:
//! входит в namespace'ы цели и показывает, что там видит *она*, сверяя с нашим
//! донесением.
//!
//! Почему `fork`, а не `setns` в текущем процессе: `setns(CLONE_NEWPID)` действует
//! только на детей, а влезать в чужой `mnt`/`net` программе, которая потом рисует TUI
//! и пишет журнал, — способ потерять собственные файлы.
//!
//! Порядок проходов выбран по факту, измеренному на живом `unshare -U`: вход в чужой
//! `user` namespace отнимает `CAP_SYS_ADMIN` в нашем, поэтому остальные после него
//! отвечают `EPERM`. Сначала берём всё, что даётся без `user`, затем входим в `user` и
//! повторяем то, что не взялось первым разом. Ошибка порядка выглядела бы как «мы не
//! можем в контейнер», хотя можем.
//!
//! Потомок не должен ничего унаследовать от нас, кроме pipe: поэтому он не аллоцирует
//! (пути и строки — на стеке) и не трогает `std::fs`. Это не паранойя: `fork` из
//! процесса с потоками копирует память, но не потоки, и любой захваченный в другой нити
//! мьютекс навечно остаётся захваченным.

use std::fs::File;
use std::io::Read;
use std::os::fd::FromRawFd;
use std::os::fd::RawFd;

/// Куда просимся. `mnt` — последним из «своих»: до `chroot` надо успеть получить всё
/// остальное; `user` вообще отдельно, вторым проходом.
const TARGETS: [(&str, libc::c_int); 7] = [
    ("ipc", libc::CLONE_NEWIPC),
    ("uts", libc::CLONE_NEWUTS),
    ("net", libc::CLONE_NEWNET),
    ("cgroup", libc::CLONE_NEWCGROUP),
    ("pid", libc::CLONE_NEWPID),
    ("mnt", libc::CLONE_NEWNS),
    ("user", libc::CLONE_NEWUSER),
];

/// Индекс `user` в `TARGETS` — он единственный идёт вторым проходом.
const USER: usize = TARGETS.len() - 1;
/// Позиции `pid` и `mnt` в `TARGETS`: от них зависит, имеет ли смысл смотреть внутрь.
const PID: usize = 4;
const MNT: usize = 5;

/// Что донёс потомок.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// По каждому namespace: чем кончился `setns` (`Ok` = вошли).
    pub entered: Vec<(String, Result<(), String>)>,
    /// Что удалось взять только после входа в чужой `user` namespace.
    pub via_user: Vec<String>,
    /// Задач изнутри (числовые каталоги чужого `/proc`); `None` — не смотрели.
    pub inner_tasks: Option<usize>,
    /// Записей в чужом `/dev/shm` изнутри.
    pub inner_shm: Option<usize>,
    /// Участников домена, сколько их насчитали *снаружи*.
    pub outer_tasks: usize,
    /// Записей в `/dev/shm` домена, сколько насчитали снаружи.
    pub outer_shm: Option<usize>,
    /// Почему внутрь не смотрели.
    pub skipped: Vec<String>,
}

impl Report {
    /// Ответ одной строкой: чем кончился каждый `setns` и сошлись ли числа.
    pub fn summary(&self) -> String {
        if !self.skipped.is_empty() && self.entered.is_empty() {
            return format!("вход не состоялся: {}", self.skipped.join("; "));
        }
        let mut parts = Vec::new();
        let ok: Vec<&str> = self
            .entered
            .iter()
            .filter(|(_, res)| res.is_ok())
            .map(|(k, _)| k.as_str())
            .collect();
        if ok.is_empty() {
            parts.push("ни в один namespace не вошли".into());
        } else {
            let mut line = format!("вошли в {}", ok.join(","));
            if !self.via_user.is_empty() {
                line.push_str(&format!(
                    " ({} — только после входа в user)",
                    self.via_user.join(",")
                ));
            }
            parts.push(line);
        }
        for (kind, result) in &self.entered {
            if let Err(e) = result {
                parts.push(format!("{kind}: {e}"));
            }
        }
        match (self.inner_tasks, self.outer_tasks) {
            (Some(inner), outer) if inner == outer => {
                parts.push(format!("задачи совпали: {inner}"))
            }
            (Some(inner), outer) => parts.push(format!(
                "задачи разошлись: изнутри {inner}, снаружи {outer} (домен живой, число \
                 меняется между замерами)"
            )),
            (None, outer) => parts.push(format!("задач изнутри не видно, снаружи {outer}")),
        }
        match (self.inner_shm, self.outer_shm) {
            (Some(i), Some(o)) if i == o => parts.push(format!("/dev/shm совпал: {i}")),
            (Some(i), Some(o)) => parts.push(format!("/dev/shm РАЗОШЕЛСЯ: / {i} vs /proc {o}")),
            (Some(i), None) => parts.push(format!("/dev/shm изнутри {i}, снаружи не видно")),
            _ => parts.push("shm изнутри недоступен".into()),
        }
        parts.join(" · ")
    }
}

/// Вход в namespace'ы `pid`. Возвращает то, что реально удалось, а не то, что
/// планировалось: отказ по каждому namespace'у — часть ответа.
pub fn enter(pid: u32) -> Report {
    let mut report = Report::default();
    let mut fds = [0 as libc::c_int; 2];
    // Pipe создаём ДО fork: после него аллокации в потомке небезопасны.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        report.skipped.push("pipe не создан".into());
        return report;
    }
    let (rx, tx) = (fds[0], fds[1]);
    // SAFETY: обычный fork; потомок только читает и пишет в pipe, затем _exit.
    let child = unsafe { libc::fork() };
    if child < 0 {
        unsafe {
            libc::close(rx);
            libc::close(tx);
        }
        report.skipped.push("fork не удался".into());
        return report;
    }
    if child == 0 {
        unsafe {
            libc::close(rx);
            child_run(pid, tx);
        }
    }
    unsafe { libc::close(tx) };
    let mut raw = Vec::new();
    // SAFETY: rx — наш свежий дескриптор, больше нигде не закрыт.
    let mut pipe_in = unsafe { File::from_raw_fd(rx) };
    let _ = pipe_in.read_to_end(&mut raw);
    let mut status: libc::c_int = 0;
    unsafe { libc::waitpid(child, &mut status, 0) };
    parse(&mut report, &String::from_utf8_lossy(&raw));
    // Наружные замеры — ПОСЛЕ потомка: сравнение двух отсчётов, разнесённых на секунду,
    // выдавало бы расхождение там, где его нет.
    report.outer_tasks = outer_task_count(pid);
    report.outer_shm = outer_shm_entries(pid);
    report
}

/// Потомок: два прохода `setns`, `chroot` в новый корень и ещё один `fork` — тот, кто
/// уже окажется внутри чужого pid namespace. Контроль в рантайм родителя не
/// возвращается: только `libc` и стек.
unsafe fn child_run(pid: u32, tx: RawFd) -> ! {
    let mut path = [0u8; 64];
    let mut oks = [false; TARGETS.len()];
    let mut codes = [0 as libc::c_int; TARGETS.len()];
    let mut opened = [false; TARGETS.len()];
    let mut via_user = [false; TARGETS.len()];
    for i in 0..TARGETS.len() {
        if i == USER {
            continue;
        }
        let (kind, flag) = TARGETS[i];
        let (ok, code) = try_ns(&mut path, pid, kind, flag, &mut opened[i]);
        oks[i] = ok;
        codes[i] = code;
    }
    let (user_ok, user_code) = try_ns(
        &mut path,
        pid,
        TARGETS[USER].0,
        TARGETS[USER].1,
        &mut opened[USER],
    );
    oks[USER] = user_ok;
    codes[USER] = user_code;
    if user_ok {
        // Теперь мы в чужом user namespace: способности считаются в нём, и всё, что
        // раньше отвечало EPERM, берём заново.
        for i in 0..TARGETS.len() {
            if i == USER || oks[i] {
                continue;
            }
            let (kind, flag) = TARGETS[i];
            let (ok, code) = try_ns(&mut path, pid, kind, flag, &mut opened[i]);
            if ok {
                oks[i] = true;
                via_user[i] = true;
            } else {
                codes[i] = code;
            }
        }
    }
    for i in 0..TARGETS.len() {
        let kind = TARGETS[i].0;
        if oks[i] {
            tell(tx, b"ok ");
            tell(tx, kind.as_bytes());
            if via_user[i] {
                tell(tx, b" via_user");
            }
            tell(tx, b"\n");
        } else {
            tell(tx, b"no ");
            tell(tx, kind.as_bytes());
            if !opened[i] {
                tell(tx, b" open");
            }
            tell(tx, b" ");
            number(tx, codes[i]);
            tell(tx, b"\n");
        }
    }
    // setns(NEWNS) меняет дерево монтирований, но не наш корень: chroot("/") — именно
    // тот шаг, после которого «/» начинает означать корень цели.
    if !oks[MNT] {
        // Без чужого mnt наш /proc и наш /dev/shm: цифры были бы про нас, а не про цель.
        tell(tx, b"skip mnt\n");
        libc::_exit(0);
    }
    if libc::chroot(c"/".as_ptr()) != 0 {
        tell(tx, b"skip chroot ");
        errno_line(tx);
        tell(tx, b"\n");
        libc::_exit(0);
    }
    libc::chdir(c"/".as_ptr());
    let grand = libc::fork();
    if grand == 0 {
        grand_run(tx, oks[PID]);
        libc::_exit(0);
    }
    if grand > 0 {
        libc::waitpid(grand, std::ptr::null_mut(), 0);
    } else {
        tell(tx, b"skip fork2\n");
    }
    libc::_exit(0);
}

/// Один `setns`: открыли `/proc/<pid>/ns/<kind>`, вошли. Возвращает (вошли, errno);
/// `opened` говорит, до `setns` вообще дошло или застряли на `open`.
unsafe fn try_ns(
    path: &mut [u8; 64],
    pid: u32,
    kind: &str,
    flag: libc::c_int,
    opened: &mut bool,
) -> (bool, libc::c_int) {
    let p = ns_path(path, pid, kind);
    let fd = libc::open(p.as_ptr().cast(), libc::O_RDONLY);
    if fd < 0 {
        *opened = false;
        return (false, *libc::__errno_location());
    }
    *opened = true;
    let rc = libc::setns(fd, flag);
    let err = *libc::__errno_location();
    libc::close(fd);
    (rc == 0, if rc == 0 { 0 } else { err })
}

/// Внук: сидит внутри чужих `mnt` (и `pid`, если пустили) и считает то, что видно.
/// Числа имеют смысл только про тот namespace, в который реально вошли.
unsafe fn grand_run(tx: RawFd, in_pid_ns: bool) {
    if !in_pid_ns {
        tell(tx, b"skip tasks pid\n");
    } else {
        match count_dir(c"/proc", true) {
            Some(n) => {
                tell(tx, b"tasks ");
                number(tx, n as libc::c_int);
                tell(tx, b"\n");
            }
            None => tell(tx, b"skip proc\n"),
        }
    }
    match count_dir(c"/dev/shm", false) {
        Some(n) => {
            tell(tx, b"shm ");
            number(tx, n as libc::c_int);
            tell(tx, b"\n");
        }
        None => tell(tx, b"skip shm\n"),
    }
}

/// `/proc/<pid>/ns/<kind>` на стеке, с завершающим нулём. Возвращает срез со нулём.
fn ns_path<'a>(buf: &'a mut [u8; 64], pid: u32, kind: &str) -> &'a [u8] {
    let mut n = 0usize;
    for b in b"/proc/" {
        buf[n] = *b;
        n += 1;
    }
    n = put_number(buf, n, pid);
    for b in b"/ns/" {
        buf[n] = *b;
        n += 1;
    }
    for b in kind.as_bytes() {
        buf[n] = *b;
        n += 1;
    }
    buf[n] = 0;
    &buf[..=n]
}

fn put_number(buf: &mut [u8; 64], mut n: usize, mut v: u32) -> usize {
    let mut digits = [b'0'; 10];
    let mut len = 0usize;
    loop {
        digits[len] = b'0' + (v % 10) as u8;
        len += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while len > 0 {
        len -= 1;
        buf[n] = digits[len];
        n += 1;
    }
    n
}

unsafe fn tell(tx: RawFd, s: &[u8]) {
    let mut off = 0usize;
    while off < s.len() {
        let n = libc::write(tx, s[off..].as_ptr().cast(), s.len() - off);
        if n <= 0 {
            return;
        }
        off += n as usize;
    }
}

unsafe fn number(tx: RawFd, v: libc::c_int) {
    let mut buf = [0u8; 64];
    let n = put_number(&mut buf, 0, v.unsigned_abs());
    tell(tx, &buf[..n]);
}

unsafe fn errno_line(tx: RawFd) {
    number(tx, *libc::__errno_location());
}

/// Подсчёт записей каталога циклом `getdents64`, без `std::fs` — потомку нельзя аллоцировать.
/// `digits` — считать только числовые имена: в `/proc` помимо задач лежит `sys`, `fs`,
/// `self` и прочее, и сравнение с наружным числом процессов иначе врёт.
unsafe fn count_dir(path: &std::ffi::CStr, digits: bool) -> Option<usize> {
    let fd = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY);
    if fd < 0 {
        return None;
    }
    let mut buf = [0u8; 8192];
    let mut total = 0usize;
    loop {
        // struct linux_dirent64 = u64 ino, u64 off, u16 reclen, u8 type, name[19..].
        // `getdents64` в `libc` не объявлен, а обёртка glibc есть не везде — идём
        // напрямую через syscall.
        let n = libc::syscall(
            libc::SYS_getdents64,
            fd,
            buf.as_mut_ptr(),
            buf.len() as libc::c_uint,
        );
        if n <= 0 {
            break;
        }
        let n = n as usize;
        let mut off = 0usize;
        while off + 20 <= n {
            let reclen = u16::from_le_bytes([buf[off + 16], buf[off + 17]]) as usize;
            if reclen < 21 || off + reclen > n {
                break;
            }
            let raw = &buf[off + 19..off + reclen];
            let name = &raw[..raw.iter().position(|&c| c == 0).unwrap_or(raw.len())];
            let counts = !name.is_empty()
                && name != b"."
                && name != b".."
                && (!digits || name.iter().all(|c| c.is_ascii_digit()));
            if counts {
                total += 1;
            }
            off += reclen;
        }
        if n < buf.len() {
            break;
        }
    }
    libc::close(fd);
    Some(total)
}

fn parse(report: &mut Report, text: &str) {
    for line in text.lines() {
        let p: Vec<&str> = line.split(' ').collect();
        match p.as_slice() {
            ["ok", kind, ..] => {
                report.entered.push(((*kind).into(), Ok(())));
                if p.len() > 2 && p[2] == "via_user" {
                    report.via_user.push((*kind).into());
                }
            }
            // `no <kind> <errno>` — отказало `setns`; `no <kind> open <errno>` — не
            // открылся сам `/proc/<pid>/ns/*`. Различать обязаны: «нет цели» и
            // «нет прав» — разные ответы.
            ["no", kind, tail @ ..] => {
                let (stage, code) = match tail {
                    [code] => ("", *code),
                    [stage, code] => (*stage, *code),
                    _ => continue,
                };
                let mut msg = errno(code);
                if stage == "open" {
                    msg.push_str(" (не открыть ns)");
                }
                report.entered.push(((*kind).into(), Err(msg)));
            }
            ["tasks", n, ..] => report.inner_tasks = n.parse().ok(),
            ["shm", n, ..] => report.inner_shm = n.parse().ok(),
            ["skip", why @ ..] if !why.is_empty() => report.skipped.push(why.join(" ")),
            _ => {}
        }
    }
    if report.entered.is_empty() && report.skipped.is_empty() {
        report.skipped.push("потомок молчал".into());
    }
}

fn errno(code: &str) -> String {
    let Ok(n) = code.parse::<libc::c_int>() else {
        return code.into();
    };
    let name = match n {
        libc::EPERM => "EPERM",
        libc::ENOENT => "ENOENT",
        libc::EACCES => "EACCES",
        libc::EINVAL => "EINVAL",
        _ => "?",
    };
    // EINVAL — штатный ответ на попытку войти в *свой* user или pid namespace.
    format!("{name} (errno {n})")
}

/// Сколько задач наружу видит домен `pid`: участников считаем по общему inode'у
/// `ns/pid` — тем же мерилом, что и снимок.
fn outer_task_count(pid: u32) -> usize {
    let Some(shared) = ns_ino(&pid.to_string(), "pid") else {
        return 0;
    };
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut n = 0;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if ns_ino(&name, "pid") == Some(shared) {
            n += 1;
        }
    }
    n
}

fn ns_ino(pid: &str, kind: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}/ns/{kind}"))
        .ok()
        .map(|m| m.ino())
}

/// Записей в tmpfs домена под `/dev/shm` — снаружи, через leader.
fn outer_shm_entries(pid: u32) -> Option<usize> {
    let mounts = crate::ledger::inside::mounts_of(pid).ok()?;
    let mount = mounts
        .iter()
        .find(|m| m.volatile && m.mountpoint == "/dev/shm")?;
    let real = format!("/proc/{pid}/root{}", mount.mountpoint);
    Some(std::fs::read_dir(&real).ok()?.count())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Голый вызов обязан отработать на собственном pid: это единственная цель, в
    /// namespace'ы которой мы точно имеем право войти.
    #[test]
    fn test_enter_own_pid_answers_every_namespace() {
        let r = enter(std::process::id());
        assert!(
            !r.entered.is_empty() || !r.skipped.is_empty(),
            "ни входа, ни причины отказа: {r:?}"
        );
        if r.skipped.is_empty() {
            assert_eq!(
                r.entered.len(),
                TARGETS.len(),
                "ответ по каждому namespace'у"
            );
            // В собственный mnt войти можно; в собственный user — нельзя (EINVAL), и это
            // не баг, а документированное поведение setns.
            let mnt = r
                .entered
                .iter()
                .find(|(k, _)| k == "mnt")
                .map(|(_, res)| res.is_ok());
            assert_eq!(mnt, Some(true), "свой mnt обязан пустить: {r:?}");
        }
    }

    /// Сверка с наружным взглядом: свой pid-домен = все числовые каталоги `/proc`.
    #[test]
    fn test_outer_task_count_is_plausible() {
        let n = outer_task_count(std::process::id());
        assert!((10..100_000).contains(&n), "в домене нашего pid: {n} задач");
    }

    #[test]
    fn test_summary_names_the_refusal_and_the_mismatch() {
        let r = Report {
            entered: vec![
                ("mnt".into(), Ok(())),
                ("pid".into(), Err("EINVAL (errno 22)".into())),
            ],
            inner_tasks: Some(4),
            outer_tasks: 9,
            inner_shm: Some(2),
            outer_shm: Some(5),
            ..Default::default()
        };
        let s = r.summary();
        assert!(s.contains("вошли в mnt"), "{s}");
        assert!(s.contains("pid: EINVAL"), "{s}");
        assert!(s.contains("разошлись"), "расхождение видно: {s}");
        assert!(s.contains("изнутри 4"), "{s}");
        assert!(s.contains("РАЗОШЕЛСЯ"), "{s}");
    }

    /// Второй проход после `user` обязан быть назван: без него ответ читается как
    /// «мы не смогли», хотя смогли — просто не с первого раза.
    #[test]
    fn test_second_pass_is_marked_as_such() {
        let mut r = Report::default();
        // Так выглядит итог двух проходов: по каждому namespace ровно одна строка.
        parse(&mut r, "ok user\nok pid via_user\nok mnt\nskip tasks pid\n");
        assert!(r.via_user.contains(&"pid".to_string()), "{r:?}");
        assert_eq!(
            r.entered.iter().filter(|(k, _)| k == "pid").count(),
            1,
            "namespace не должен дублироваться: {r:?}"
        );
        r.outer_tasks = 3;
        let s = r.summary();
        assert!(s.contains("только после входа в user"), "{s}");
    }

    /// Пустой ответ потомка не должен выглядеть как успех.
    #[test]
    fn test_silence_is_a_refusal_not_a_zero() {
        let mut r = Report::default();
        parse(&mut r, "");
        assert!(!r.skipped.is_empty(), "{r:?}");
        assert!(r.summary().contains("вход не состоялся"), "{}", r.summary());
    }

    /// `open` и `setns` — разные отказы: «нет цели» не должно выглядеть как «нет прав».
    #[test]
    fn test_open_failure_is_not_reported_as_permission() {
        let mut r = Report::default();
        parse(&mut r, "no mnt open 2\n");
        let s = r.entered[0]
            .1
            .as_ref()
            .expect_err("отказ обязан быть назван");
        assert!(s.contains("ENOENT") && s.contains("не открыть"), "{s}");
    }

    /// Без чужого pid namespace считать задачи бессмысленно — потомок обязан это сказать.
    #[test]
    fn test_tasks_without_pid_ns_are_declined() {
        let mut r = Report::default();
        parse(&mut r, "ok mnt\nskip tasks pid\n");
        assert_eq!(r.inner_tasks, None, "{r:?}");
        assert!(
            r.summary().contains("задач изнутри не видно"),
            "{}",
            r.summary()
        );
    }

    #[test]
    fn test_ns_path_layout() {
        let mut buf = [0u8; 64];
        assert_eq!(ns_path(&mut buf, 4242, "net"), b"/proc/4242/ns/net\0");
        assert_eq!(ns_path(&mut buf, 1, "mnt"), b"/proc/1/ns/mnt\0");
    }
}
