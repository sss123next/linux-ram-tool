//! Представление реестра в текстовую сетку.
//!
//! Специально отделено от ratatui: сетка (`Vec<Vec<String>>`) — чистая функция от
//! снапшота, поэтому проверяется тестами без терминала, а стилизация — уже слой TUI.
//! Числа нигде не округляются «в пользу картины»: `unaccounted` — отдельная строка.

use crate::ledger::Snapshot;

pub struct Grid {
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Grid {
    pub fn new(header: &[&str]) -> Self {
        Grid {
            header: header.iter().map(|s| s.to_string()).collect(),
            rows: Vec::new(),
        }
    }
    pub fn push(&mut self, cells: Vec<String>) {
        self.rows.push(cells);
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Человекочитаемые KiB без фальшивого «0»: недоступное значение — `?`.
pub fn hum(kb: Option<u64>) -> String {
    let Some(kb) = kb else { return "?".into() };
    let v = kb as f64;
    // Пороги 1024-вые: память измеряется двоичными единицами, десятичные Гб тут врали бы.
    if v >= 1024.0 * 1024.0 {
        format!("{:.1} GiB", v / (1024.0 * 1024.0))
    } else if v >= 1024.0 {
        format!("{:.1} MiB", v / 1024.0)
    } else {
        format!("{kb} KiB")
    }
}

pub fn hum_u(kb: u64) -> String {
    hum(Some(kb))
}

/// Строка-итог для шапки: честная арифметика вместо «free: available».
pub fn summary_lines(s: &Snapshot) -> Vec<String> {
    let mut out = balance_lines(s);
    out.extend(risk_lines(&s.risk));
    out
}

/// Арифметика баланса — без строки риска: так проще проверять и порядок строк,
/// и то, что «НЕ УЧТЕНО» обязана называться всегда.
fn balance_lines(s: &Snapshot) -> Vec<String> {
    let b = &s.balance;
    let mut out = vec![format!(
        "used {} = посчитано {} + НЕ УЧТЕНО {}",
        hum_u(b.used_kb),
        hum_u(b.modelled_kb),
        hum_u(b.unaccounted_kb.unsigned_abs())
    )];
    out.push(format!(
        "MemAvailable {} (оценка ядра) | Shmem {} — несбрасываем, это не «buff/cache»",
        hum(b.mem_available_kb),
        hum(b.shmem_kb)
    ));
    match s.memory_pressure {
        Some(p) => out.push(format!(
            "PSI memory some {:.1}/{:.1}/{:.1} full {:.1}/{:.1}/{:.1} % (10/60/300 c)",
            p.some_avg10, p.some_avg60, p.some_avg300, p.full_avg10, p.full_avg60, p.full_avg300
        )),
        None => out.push("PSI memory недоступен (не «нулевое давление»)".into()),
    }
    out
}

/// Итог баланса + все слагаемые + явно выраженный остаток.
/// Дистанция до OOM — то, по чему решают, что делать в ближайшие секунды.
///
/// Отдельная функция от `&Risk`, а не от `&Snapshot`: её обязан видеть тест на
/// синтетике (307 MiB при 126 GiB и PSI `some` 0.02), а не только на живой машине.
pub fn risk_lines(r: &crate::ledger::risk::Risk) -> Vec<String> {
    use crate::ledger::risk::Level;
    let mut out = vec![match r.headroom_kb {
        Some(h) => format!(
            "запас до OOM {} (MemAvailable {} + свободный swap {}) — {}",
            hum_u(h),
            hum(r.mem_available_kb),
            hum_u(r.swap_free_kb.unwrap_or(0)),
            r.level.text()
        ),
        None => format!(
            "запас до OOM неизмерим (MemAvailable {} · swap {}) — НЕ «покой»",
            hum(r.mem_available_kb),
            hum_u(r.swap_total_kb)
        ),
    }];
    if r.psi_blind {
        out.push(format!(
            "  ↳ PSI молчит (some {:.2}%) при запасе уровня «{}» — считать по памяти",
            r.psi_some_avg10.unwrap_or(0.0),
            r.level.text()
        ));
    }
    if r.strict_commit {
        out.push(format!(
            "  ↳ overcommit=2: потолок CommitLimit {} − Committed_AS {}",
            hum(r.commit_limit_kb),
            hum(r.committed_as_kb)
        ));
    }
    if r.level == Level::Calm {
        out.push("  ↳ покой по запасу и давлению; действия не требуются".into());
    }
    out
}

pub fn balance_grid(s: &Snapshot) -> Grid {
    let b = &s.balance;
    let mut g = Grid::new(&["компонент", "память", "доля used"]);
    let pct = |kb: i64| {
        if b.used_kb == 0 {
            "—".to_string()
        } else {
            format!("{:.1}%", kb as f64 * 100.0 / b.used_kb as f64)
        }
    };
    g.push(vec![
        "MemTotal".into(),
        hum_u(b.mem_total_kb),
        "100%".into(),
    ]);
    g.push(vec![
        "MemFree".into(),
        hum_u(b.mem_free_kb),
        pct(b.mem_free_kb as i64),
    ]);
    g.push(vec![
        "использовано".into(),
        hum_u(b.used_kb),
        pct(b.used_kb as i64),
    ]);
    for c in &b.components {
        // Пропущенные нули только для отсутствующих полей — иначе «0» выглядит как факт.
        if c.kb == Some(0) {
            continue;
        }
        g.push(vec![
            c.name.into(),
            hum(c.kb),
            pct(c.kb.unwrap_or(0) as i64),
        ]);
    }
    g.push(vec![
        "посчитано".into(),
        hum_u(b.modelled_kb),
        pct(b.modelled_kb as i64),
    ]);
    g.push(vec![
        "НЕ УЧТЕНО".into(),
        hum_u(b.unaccounted_kb.unsigned_abs()),
        pct(b.unaccounted_kb),
    ]);
    // Разрезы, которые нельзя складывать.
    g.push(vec!["".into(), "".into(), "".into()]);
    g.push(vec![
        "-- Shmem внутри Cached (не складывать)".into(),
        hum(b.shmem_kb),
        String::new(),
    ]);
    g.push(vec![
        "-- файловый кэш (Cached − Shmem)".into(),
        hum(b.file_only_kb),
        String::new(),
    ]);
    for c in &s.slices {
        g.push(vec![format!("-- {}", c.name), hum(c.kb), String::new()]);
    }
    if !b.missing_fields.is_empty() {
        g.push(vec![
            "-- нет в этом ядре".into(),
            b.missing_fields.join(" "),
            String::new(),
        ]);
    }
    g
}

/// Процессы: PSS как основная метрика (RSS суммирует общие страницы и врёт).
pub fn process_grid(s: &Snapshot, limit: usize) -> Grid {
    let procs = ranked_processes(s);
    let mut g = Grid::new(&["pid", "процесс", "PSS", "USS", "RSS", "swap"]);
    for p in procs.iter().take(limit) {
        g.push(vec![
            p.pid.to_string(),
            p.name.clone(),
            hum_u(p.pss_kb),
            hum_u(p.uss_kb),
            hum_u(p.rss_kb),
            hum_u(p.swap_kb),
        ]);
    }
    let hidden = procs.len().saturating_sub(limit);
    if hidden > 0 {
        let rest: u64 = procs.iter().skip(limit).map(|p| p.pss_kb).sum();
        g.push(vec![
            format!("…ещё {hidden}"),
            String::new(),
            hum_u(rest),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    let unreadable = s
        .owners
        .processes
        .iter()
        .filter(|p| p.unreadable_reason.is_some())
        .count();
    if unreadable > 0 {
        g.push(vec![
            format!("не читаемо: {unreadable} (rootless?)"),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    g
}

/// cgroup — плоскость namespaces: то, чего нет в `/proc`.
pub fn cgroup_grid(s: &Snapshot, limit: usize) -> Grid {
    let mut cs: Vec<_> = s
        .owners
        .cgroups
        .iter()
        .filter(|c| c.current_kb > 0)
        .collect();
    cs.sort_by_key(|c| std::cmp::Reverse(c.current_kb));
    let mut g = Grid::new(&["cgroup", "current", "anon", "file", "shmem", "slab"]);
    for c in cs.iter().take(limit) {
        g.push(vec![
            c.path.replace("/sys/fs/cgroup", ""),
            hum_u(c.current_kb),
            hum_u(c.anon_kb),
            hum_u(c.file_kb),
            hum_u(c.shmem_kb),
            hum_u(c.slab_kb),
        ]);
    }
    let hidden = cs.len().saturating_sub(limit);
    if hidden > 0 {
        let rest: u64 = cs.iter().skip(limit).map(|c| c.current_kb).sum();
        g.push(vec![
            format!("…ещё {hidden}"),
            hum_u(rest),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    // Отдельная итоговая строка: память этих cgroup в балансе есть, а измерить их
    // нашему namespace нечем. «? » под `current` — честное «неизмеримо», не ноль.
    if !s.blind_spots.is_empty() {
        let pss: u64 = s.blind_spots.iter().map(|b| b.pss_kb).sum();
        let procs: usize = s.blind_spots.iter().map(|b| b.processes).sum();
        g.push(vec![
            format!(
                "! СЛЕПАЯ ЗОНА · {} cgroup · {} proc · PSS {}",
                s.blind_spots.len(),
                procs,
                hum_u(pss)
            ),
            "?".into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
    }
    g
}

/// tmpfs + SysV shm: память без процесса-владельца.
pub fn shmem_grid(s: &Snapshot) -> Grid {
    let mut g = Grid::new(&["источник", "занято", "размер/ ceiling", "примечание"]);
    let mut t: Vec<_> = s.owners.tmpfs.iter().collect();
    t.sort_by_key(|m| std::cmp::Reverse(m.used_kb));
    for m in t {
        g.push(vec![
            format!("tmpfs {}", m.mountpoint),
            hum_u(m.used_kb),
            hum_u(m.total_kb),
            String::new(),
        ]);
    }
    if s.owners.sysv_unavailable {
        g.push(vec![
            "SysV shm".into(),
            "нет данных".into(),
            String::new(),
            "/proc/sysvipc/shm недоступен".into(),
        ]);
    } else if s.owners.sysv.is_empty() {
        g.push(vec![
            "SysV shm".into(),
            "0".into(),
            String::new(),
            "сегментов нет".into(),
        ]);
    } else {
        let page_kb = crate::ledger::tmpfs::page_size_kb();
        for seg in &s.owners.sysv {
            g.push(vec![
                format!("SysV #{} key={:#x}", seg.shmid, seg.key),
                hum_u(seg.resident_bytes(page_kb * 1024) / 1024),
                hum_u(seg.size_bytes / 1024),
                format!(
                    "nattch={} swap={}",
                    seg.nattch,
                    hum_u(seg.swapped_bytes(page_kb * 1024) / 1024)
                ),
            ]);
        }
    }
    g
}

/// Матрица возможностей: что доступно данному запуску, а что нет и почему.
pub fn cap_grid(s: &Snapshot) -> Grid {
    let a = &s.availability;
    let yes = |b: bool| {
        if b {
            "да".to_string()
        } else {
            "нет".to_string()
        }
    };
    let mut g = Grid::new(&["возможность", "есть", "комментарий"]);
    g.push(vec![
        "euid==0".into(),
        yes(a.euid_root),
        "сам по себе ничего не гарантирует".into(),
    ]);
    g.push(vec![
        "cgroup rw".into(),
        yes(a.cgroup_fs_writable),
        if a.cgroup_fs_writable {
            String::new()
        } else {
            "read-only: kill/лимиты недоступны".into()
        },
    ]);
    g.push(vec![
        "cgroup.kill".into(),
        yes(a.cgroup_kill),
        "убийство невидимых в /proc".into(),
    ]);
    g.push(vec![
        "memory.reclaim".into(),
        yes(a.memory_reclaim),
        "принудительный возврат памяти".into(),
    ]);
    g.push(vec![
        "/proc/sysvipc/shm".into(),
        yes(a.sysvipc_readable),
        String::new(),
    ]);
    g.push(vec![
        "/proc/slabinfo".into(),
        yes(a.slabinfo_readable),
        "без него slab_detail пуст".into(),
    ]);
    g.push(vec![
        "/proc/vmallocinfo".into(),
        yes(a.vmallocinfo_readable),
        "кандидат в unaccounted".into(),
    ]);
    g
}

/// Drill-down: что известно про конкретную строку.
///
/// Это не «ещё одна таблица», а ответ на вопрос «почему столько и кто держит»:
/// для shmem-держателей важно, что RAM не освобождается смертью процесса, а для
/// `(deleted)` — что файла уже нет, а память есть.
pub fn process_detail(s: &Snapshot, sel: usize) -> Vec<String> {
    let ranked = ranked_processes(s);
    let Some(p) = ranked.get(sel) else {
        return vec!["служебная строка (итог скрытой массы или нечитаемые)".into()];
    };
    let mut out = vec![
        format!("pid {} · {} · {}", p.pid, p.name, p.exe),
        format!(
            "PSS {} · USS {} · RSS {} · swap {}",
            hum_u(p.pss_kb),
            hum_u(p.uss_kb),
            hum_u(p.rss_kb),
            hum_u(p.swap_kb)
        ),
        format!(
            "cgroup {}",
            if p.cgroup.is_empty() { "?" } else { &p.cgroup }
        ),
    ];
    if !p.shm_holders.is_empty() {
        out.push(format!("держит shmem: {}", p.shm_holders.join(", ")));
        out.push("  ↳ RAM переживёт этот процесс: держатель — файл в tmpfs".into());
    }
    if !p.deleted_holders.is_empty() {
        out.push(format!(
            "ПРИЗРАКИ: {} {}",
            p.deleted_holders.len(),
            p.deleted_holders.join(", ")
        ));
        out.push("  ↳ файл уже удалён, память удерживает дескриптор; в `du` его нет".into());
    }
    if let Some(r) = &p.unreadable_reason {
        out.push(format!("не читаемо: {r}"));
    }
    out
}

pub fn cgroup_detail(s: &Snapshot, sel: usize) -> Vec<String> {
    let mut cs: Vec<_> = s
        .owners
        .cgroups
        .iter()
        .filter(|c| c.current_kb > 0)
        .collect();
    cs.sort_by_key(|c| std::cmp::Reverse(c.current_kb));
    let Some(c) = cs.get(sel) else {
        // Последняя строка плоскости — итоговая «СЛЕПАЯ ЗОНА»: перечисляем адресатов,
        // которых не видно. Действия на них нет и быть не может — файла нет.
        if s.blind_spots.is_empty() {
            return vec!["нет строки".into()];
        }
        let total: u64 = s.blind_spots.iter().map(|b| b.pss_kb).sum();
        let mut out = vec![
            format!(
                "СЛЕПАЯ ЗОНА namespaces: {} cgroup, суммарно PSS {}",
                s.blind_spots.len(),
                hum_u(total)
            ),
            "cgroup недоступен нашему cgroup namespace: ни memory.current, ни cgroup.kill".into(),
        ];
        for b in s.blind_spots.iter().take(12) {
            out.push(format!(
                "  ↳ {} — {} proc, PSS {}{}",
                b.path,
                b.processes,
                hum_u(b.pss_kb),
                if b.deleted {
                    " · cgroup уже удалён"
                } else {
                    ""
                }
            ));
        }
        if s.blind_spots.len() > 12 {
            out.push(format!("  ↳ …ещё {}", s.blind_spots.len() - 12));
        }
        return out;
    };
    let mut out = vec![
        c.path.clone(),
        format!(
            "current {} = anon {} + file {} (из них shmem {}) + slab {}",
            hum_u(c.current_kb),
            hum_u(c.anon_kb),
            hum_u(c.file_kb),
            hum_u(c.shmem_kb),
            hum_u(c.slab_kb)
        ),
    ];
    if c.shmem_kb > 0 {
        out.push(format!(
            "  ↳ shmem {} — файлы tmpfs этого контейнера; их не видно в нашем /proc/mounts",
            hum_u(c.shmem_kb)
        ));
    }
    // Процессы чужого pid namespace здесь не перечислимы — это и есть причина,
    // по которой существует cgroup-плоскость.
    out.push("  ↳ процессы могут быть невидимы в /proc (чужой pid namespace)".into());
    out
}

pub fn shmem_detail(s: &Snapshot, sel: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut mounts: Vec<_> = s.owners.tmpfs.iter().collect();
    mounts.sort_by_key(|m| std::cmp::Reverse(m.used_kb));
    if let Some(m) = mounts.get(sel) {
        out.push(format!(
            "tmpfs {} — занято {} из {}",
            m.mountpoint,
            hum_u(m.used_kb),
            hum_u(m.total_kb)
        ));
        out.push("  ↳ это RAM: swap для tmpfs отдельный, сброс кэша его не касается".into());
        // Кто держит файлы этого маунта, включая удалённые.
        let mut holders: Vec<String> = Vec::new();
        for p in &s.owners.processes {
            for h in &p.shm_holders {
                if h.starts_with(&m.mountpoint) {
                    holders.push(format!("{} (pid {})", h, p.pid));
                }
            }
            for h in &p.deleted_holders {
                if h.starts_with(&m.mountpoint) {
                    holders.push(format!("{} (deleted, pid {})", h, p.pid));
                }
            }
        }
        if holders.is_empty() {
            out.push("  ↳ держатели не найдены в читаемом /proc (rootless?)".into());
        } else {
            for h in holders.iter().take(12) {
                out.push(format!("  · {h}"));
            }
            if holders.len() > 12 {
                out.push(format!("  · …ещё {}", holders.len() - 12));
            }
        }
        return out;
    }
    if let Some(seg) = s.owners.sysv.get(sel.saturating_sub(mounts.len())) {
        let page_kb = crate::ledger::tmpfs::page_size_kb();
        out.push(format!(
            "SysV #{} key={:#x} выделено {} · residency {} · swap {}",
            seg.shmid,
            seg.key,
            hum_u(seg.size_bytes / 1024),
            hum_u(seg.resident_bytes(page_kb * 1024) / 1024),
            hum_u(seg.swapped_bytes(page_kb * 1024) / 1024)
        ));
        out.push(format!(
            "  ↳ nattch={}, создал pid {}; shm_segsz ≠ занятая RAM (учтены только страницы)",
            seg.nattch, seg.creator_pid
        ));
        return out;
    }
    out.push("нет строки".into());
    out
}

pub fn balance_detail(s: &Snapshot, sel: usize) -> Vec<String> {
    let g = balance_grid(s);
    let Some(row) = g.rows.get(sel) else {
        return vec!["нет строки".into()];
    };
    let mut out = vec![format!("{} = {}", row[0], row[1])];
    out.push(if row[0].starts_with("-- ") {
        "срез: пересекается с другими строками, в «посчитано» не входит".to_string()
    } else {
        "слагаемое модели: входит в «посчитано»".to_string()
    });
    if row[0] == "НЕ УЧТЕНО" {
        out.push("  ↳ ядро не объясняет эти байты ни одним полем meminfo: сюда попадают резервы драйверов, gpu/mdev, неучтённый slab и дырки модели".into());
        if !s.balance.missing_fields.is_empty() {
            out.push(format!(
                "  ↳ частично это отсутствующие поля: {}",
                s.balance.missing_fields.join(" ")
            ));
        }
    }
    out
}

pub fn cap_detail(s: &Snapshot, sel: usize) -> Vec<String> {
    let g = cap_grid(s);
    let Some(row) = g.rows.get(sel) else {
        return vec!["нет строки".into()];
    };
    vec![
        format!("{}: {}", row[0], row[1]),
        if row[2].is_empty() {
            "ограничений нет".to_string()
        } else {
            row[2].clone()
        },
        "проверено фактической попыткой открытия, а не по euid".to_string(),
    ]
}

/// Процессы, отсортированные по PSS — общий порядок для сетки, drill-down и целей.
pub fn ranked_processes(s: &Snapshot) -> Vec<&crate::ledger::processes::ProcMem> {
    let mut v: Vec<_> = s.owners.processes.iter().filter(|p| p.pss_kb > 0).collect();
    v.sort_by_key(|p| std::cmp::Reverse(p.pss_kb));
    v
}

/// cgroup по убыванию `memory.current` — тот же порядок в сетке, drill-down и целях.
pub fn ranked_cgroups(s: &Snapshot) -> Vec<&crate::ledger::cgroup::CgroupMem> {
    let mut v: Vec<_> = s
        .owners
        .cgroups
        .iter()
        .filter(|c| c.current_kb > 0)
        .collect();
    v.sort_by_key(|c| std::cmp::Reverse(c.current_kb));
    v
}

/// tmpfs по убыванию занятого — порядок для сетки, drill-down и целей.
pub fn ranked_tmpfs(s: &Snapshot) -> Vec<&crate::ledger::tmpfs::TmpfsMount> {
    let mut v: Vec<_> = s.owners.tmpfs.iter().collect();
    v.sort_by_key(|m| std::cmp::Reverse(m.used_kb));
    v
}

/// Детерминированный снапшот для тестов: живая система не должна диктовать ожидания.
#[cfg(test)]
pub(crate) mod fixture {
    use crate::ledger::{
        cgroup, kernel, measure, meminfo, processes, risk, tmpfs, Availability, Owners, Snapshot,
    };

    pub const MIB: u64 = 1024;
    const GIB: u64 = 1024 * MIB;

    /// 8 GiB всего, 1 GiB свободно ⇒ used 7 GiB; посчитано 6 GiB ⇒ остаток ровно 1 GiB.
    pub fn snapshot() -> Snapshot {
        let mi = meminfo::parse(&format!(
            "MemTotal: {} kB\nMemFree: {} kB\nAnonPages: {} kB\nCached: {} kB\nSlab: {} kB\nShmem: {} kB\nMapped: {} kB\n",
            8 * GIB,
            GIB,
            2 * GIB,
            3 * GIB,
            GIB,
            700 * MIB,
            100 * MIB,
        ));
        Snapshot {
            balance: measure(&mi),
            slices: kernel::slices(&mi),
            owners: Owners {
                processes: (0..60u32)
                    .map(|i| processes::ProcMem {
                        pid: i + 1,
                        name: format!("p{i}"),
                        exe: "/bin/x".into(),
                        pss_kb: u64::from(i) * MIB,
                        uss_kb: 0,
                        rss_kb: 0,
                        swap_kb: 0,
                        cgroup: "/user.slice/container".into(),
                        shm_holders: (i == 9)
                            .then(|| "/dev/shm/blob".to_string())
                            .into_iter()
                            .collect(),
                        deleted_holders: (i == 9)
                            .then(|| "/dev/shm/ghost".to_string())
                            .into_iter()
                            .collect(),
                        unreadable_reason: (i == 7).then(|| "EACCES".to_string()),
                    })
                    .collect(),
                cgroups: vec![cgroup::CgroupMem {
                    path: "/sys/fs/cgroup/user.slice/container".into(),
                    current_kb: 512 * MIB,
                    anon_kb: 500 * MIB,
                    file_kb: 12 * MIB,
                    shmem_kb: 12 * MIB,
                    slab_kb: 0,
                }],
                tmpfs: vec![tmpfs::TmpfsMount {
                    mountpoint: "/dev/shm".into(),
                    used_kb: 4 * MIB,
                    total_kb: 64 * MIB,
                }],
                sysv: Vec::new(),
                sysv_unavailable: false,
            },
            blind_spots: vec![cgroup::BlindSpot {
                path: "/../ts-42-7 (deleted)".into(),
                deleted: true,
                processes: 3,
                pss_kb: 96 * MIB,
            }],
            // root с read-only cgroup — реальная конфигурация нашего хоста. Default
            // означал бы «мы не root», и guard молча проходил бы не ту ветку.
            availability: Availability::probe(true, false),
            memory_pressure: None,
            // Фикстура не знает `MemAvailable`, и строка «запас неизмерим» — как раз
            // про неё: отсутствие измерения не должно выглядеть покоем.
            risk: risk::assess(&mi, false, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fixture::snapshot as fx;

    #[test]
    fn test_hum_uses_binary_units() {
        assert_eq!(hum_u(1024 * 1024), "1.0 GiB");
        assert_eq!(hum_u(1024), "1.0 MiB");
        assert_eq!(hum_u(512), "512 KiB");
        assert_eq!(
            hum(None),
            "?",
            "недоступное измерение не должно выглядеть нулём"
        );
    }

    #[test]
    fn test_balance_grid_shows_unaccounted_as_own_row() {
        let g = balance_grid(&fx());
        let row = g
            .rows
            .iter()
            .find(|r| r[0] == "НЕ УЧТЕНО")
            .expect("остаток обязан быть отдельной строкой");
        // used 7 GiB − (anon 2 + cached 3 + slab 1) = 1 GiB
        assert_eq!(row[1], "1.0 GiB");
    }

    #[test]
    fn test_balance_grid_marks_missing_kernel_fields() {
        let g = balance_grid(&fx());
        let missing = g
            .rows
            .iter()
            .find(|r| r[0] == "-- нет в этом ядре")
            .expect("список отсутствует");
        assert!(
            missing[1].contains("Zswap"),
            "отсутствующее поле обязано быть названо: {missing:?}"
        );
    }

    #[test]
    fn test_balance_grid_keeps_shmem_as_slice_not_summand() {
        let g = balance_grid(&fx());
        assert!(g.rows.iter().any(|r| r[0].starts_with("-- Shmem")));
        assert!(
            !g.rows.iter().any(|r| r[0] == "Shmem"),
            "Shmem не имеет права быть слагаемым"
        );
    }

    #[test]
    fn test_process_grid_sorted_desc_and_reports_hidden_mass() {
        let g = process_grid(&fx(), 10);
        let mib = |s: &str| -> f64 {
            let n: f64 = s
                .trim_end_matches(" GiB")
                .trim_end_matches(" MiB")
                .trim_end_matches(" KiB")
                .parse()
                .unwrap();
            if s.contains("GiB") {
                n * 1024.0
            } else if s.contains("MiB") {
                n
            } else {
                n / 1024.0
            }
        };
        let pss: Vec<f64> = g.rows.iter().take(10).map(|r| mib(&r[2])).collect();
        assert!(
            pss.windows(2).all(|w| w[0] >= w[1]),
            "сортировка по PSS обязана быть по убыванию: {pss:?}"
        );
        assert!(
            g.rows.iter().any(|r| r[0].starts_with("…ещё")),
            "скрытая масса не должна исчезать"
        );
        assert!(
            g.rows.iter().any(|r| r[0].contains("не читаемо")),
            "rootless-деградация обязана быть видна"
        );
    }

    #[test]
    fn test_cgroup_grid_strips_prefix_and_shows_shmem() {
        let g = cgroup_grid(&fx(), 10);
        assert_eq!(g.rows[0][0], "/user.slice/container");
        assert_eq!(g.rows[0][4], "12.0 MiB", "shmem контейнера — часть current");
    }

    /// Главная задача: невидимый нашему namespace cgroup обязан быть назван,
    /// а его память — помечена как неизмеримая, а не как ноль.
    #[test]
    fn test_cgroup_grid_shows_blind_spot_as_unmeasurable() {
        let g = cgroup_grid(&fx(), 10);
        let row = g.rows.last().expect("итоговая строка слепых зон");
        assert!(row[0].contains("СЛЕПАЯ ЗОНА"), "{row:?}");
        assert!(
            row[0].contains("96.0 MiB"),
            "PSS обязан быть назван: {row:?}"
        );
        assert_eq!(row[1], "?", "current неизмерим — ноль был бы ложью");
    }

    #[test]
    fn test_cgroup_detail_on_blind_row_names_the_address() {
        let d = cgroup_detail(&fx(), 999);
        let text = d.join("\n");
        assert!(text.contains("/../ts-42-7"), "{text}");
        assert!(
            text.contains("удалён"),
            "судьба cgroup обязана быть сказана: {text}"
        );
        assert!(
            text.contains("cgroup.kill"),
            "нужно объяснить отсутствие действия: {text}"
        );
    }

    #[test]
    fn test_shmem_grid_distinguishes_empty_from_unavailable() {
        let mut s = fx();
        s.owners.sysv_unavailable = true;
        assert!(shmem_grid(&s).rows.iter().any(|r| r[1] == "нет данных"));
        s.owners.sysv_unavailable = false;
        assert!(shmem_grid(&s)
            .rows
            .iter()
            .any(|r| r[1] == "0" && r[3] == "сегментов нет"));
    }

    #[test]
    fn test_cap_grid_explains_readonly_cgroup() {
        let row = cap_grid(&fx())
            .rows
            .into_iter()
            .find(|r| r[0] == "cgroup rw")
            .unwrap();
        assert_eq!(row[1], "нет");
        assert!(row[2].contains("read-only"));
    }

    #[test]
    fn test_summary_lines_names_the_gap() {
        let l = summary_lines(&fx());
        assert!(
            l[0].contains("НЕ УЧТЕНО 1.0 GiB"),
            "итог обязан называть остаток: {}",
            l[0]
        );
        assert!(
            l[2].contains("PSI memory недоступен"),
            "отсутствие PSI ≠ нулевое давление: {}",
            l[2]
        );
    }

    #[test]
    fn test_grid_api() {
        let mut g = Grid::new(&["a", "b"]);
        assert!(g.is_empty());
        g.push(vec!["1".into(), "2".into()]);
        assert_eq!(g.len(), 1);
    }
}
