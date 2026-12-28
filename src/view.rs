//! Представление реестра в текстовую сетку.
//!
//! Специально отделено от ratatui: сетка — чистая функция от снапшота, поэтому
//! проверяется тестами без терминала. Цвета здесь нет: каждая строка и каждая
//! ячейка получает семантический [`Tone`], а какая ему соответствовать палитра —
//! решение [`crate::theme::Theme`]. View обязан назвать тон каждой строки: если
//! «НЕ УЧТЕНО» можно покрасить только найдя подстроку, смысл строки уже потерян.
//! Числа нигде не округляются «в пользу картины»: `unaccounted` — отдельная строка.

use crate::ledger::Snapshot;
use crate::theme::Tone;

/// Строка данных и её смысл. Тон — не украшение: по нему TUI отличает
/// «измерено и хорошо» от «не измерено» и от «в учёте дырка».
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub cells: Vec<String>,
    pub tone: Tone,
}

impl Row {
    /// Доступ по индексу клетки — удобно тестам и drill-down.
    pub fn get(&self, i: usize) -> &str {
        self.cells.get(i).map(String::as_str).unwrap_or("")
    }
}

pub struct Grid {
    pub header: Vec<String>,
    pub rows: Vec<Row>,
}

impl Grid {
    pub fn new(header: &[&str]) -> Self {
        Grid {
            header: header.iter().map(|s| s.to_string()).collect(),
            rows: Vec::new(),
        }
    }
    pub fn push(&mut self, cells: Vec<String>, tone: Tone) {
        self.rows.push(Row { cells, tone });
    }
    /// Тоны всех строк — порядок обязана видеть отрисовка, чтобы не перепутать
    /// строку с её цветом (см. `row_tones` в `tui`).
    pub fn tones(&self) -> Vec<Tone> {
        self.rows.iter().map(|r| r.tone).collect()
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Строка текста (шапка, подробности) с её смыслом.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toned {
    pub text: String,
    pub tone: Tone,
}

impl Toned {
    fn new(text: impl Into<String>, tone: Tone) -> Self {
        Toned {
            text: text.into(),
            tone,
        }
    }
    /// Только тексты — для сравнений и отладочного вывода.
    pub fn texts(lines: &[Toned]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }
}

/// В подпись кадра и в отладочный вывод строка уходит текстом: тон меняется
/// вместе с текстом и отдельного знака в подписи не требует (кроме сетки, где
/// строка может остаться прежней — там тон перечислен отдельно).
impl std::fmt::Display for Toned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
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
pub fn summary_lines(s: &Snapshot) -> Vec<Toned> {
    let mut out = balance_lines(s);
    out.extend(risk_lines(&s.risk));
    out
}

/// Арифметика баланса — без строки риска: так проще проверять и порядок строк,
/// и то, что «НЕ УЧТЕНО» обязана называться всегда.
fn balance_lines(s: &Snapshot) -> Vec<Toned> {
    let b = &s.balance;
    // Расходящийся баланс — это дыра в учёте, а не «красная строка для красоты»:
    // тон Unaccounted здесь несёт тот же смысл, что и отдельная строка в сетке.
    let gap = if b.unaccounted_kb == 0 {
        Tone::Ok
    } else {
        Tone::Unaccounted
    };
    let mut out = vec![Toned::new(
        format!(
            "used {} = посчитано {} + НЕ УЧТЕНО {}",
            hum_u(b.used_kb),
            hum_u(b.modelled_kb),
            hum_u(b.unaccounted_kb.unsigned_abs())
        ),
        gap,
    )];
    out.push(Toned::new(
        format!(
            "MemAvailable {} (оценка ядра) | Shmem {} — несбрасываем, это не «buff/cache»",
            hum(b.mem_available_kb),
            hum(b.shmem_kb)
        ),
        Tone::Muted,
    ));
    match s.memory_pressure {
        Some(p) => out.push(Toned::new(
            format!(
                "PSI memory some {:.1}/{:.1}/{:.1} full {:.1}/{:.1}/{:.1} % (10/60/300 c)",
                p.some_avg10,
                p.some_avg60,
                p.some_avg300,
                p.full_avg10,
                p.full_avg60,
                p.full_avg300
            ),
            Tone::Text,
        )),
        None => out.push(Toned::new(
            "PSI memory недоступен (не «нулевое давление»)",
            Tone::Blind,
        )),
    }
    out
}

/// Итог баланса + все слагаемые + явно выраженный остаток.
/// Дистанция до OOM — то, по чему решают, что делать в ближайшие секунды.
///
/// Отдельная функция от `&Risk`, а не от `&Snapshot`: её обязан видеть тест на
/// синтетике (307 MiB при 126 GiB и PSI `some` 0.02), а не только на живой машине.
pub fn risk_lines(r: &crate::ledger::risk::Risk) -> Vec<Toned> {
    use crate::ledger::risk::Level;
    let level_tone = match r.level {
        Level::Calm => Tone::Ok,
        Level::Tight => Tone::Warn,
        Level::Critical => Tone::Bad,
    };
    let mut out = vec![match r.headroom_kb {
        Some(h) => Toned::new(
            format!(
                "запас до OOM {} (MemAvailable {} + свободный swap {}) — {}",
                hum_u(h),
                hum(r.mem_available_kb),
                hum_u(r.swap_free_kb.unwrap_or(0)),
                r.level.text()
            ),
            level_tone,
        ),
        // Неизмеримый запас — не «спокойно» и не «плохо», а «не знаем»:blind.
        None => Toned::new(
            format!(
                "запас до OOM неизмерим (MemAvailable {} · swap {}) — НЕ «покой»",
                hum(r.mem_available_kb),
                hum_u(r.swap_total_kb)
            ),
            Tone::Blind,
        ),
    }];
    if r.psi_blind {
        out.push(Toned::new(
            format!(
                "  ↳ PSI молчит (some {:.2}%) при запасе уровня «{}» — считать по памяти",
                r.psi_some_avg10.unwrap_or(0.0),
                r.level.text()
            ),
            Tone::Blind,
        ));
    }
    if r.strict_commit {
        out.push(Toned::new(
            format!(
                "  ↳ overcommit=2: потолок CommitLimit {} − Committed_AS {}",
                hum(r.commit_limit_kb),
                hum(r.committed_as_kb)
            ),
            Tone::Muted,
        ));
    }
    if r.level == Level::Calm {
        out.push(Toned::new(
            "  ↳ покой по запасу и давлению; действия не требуются",
            Tone::Muted,
        ));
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
    g.push(
        vec!["MemTotal".into(), hum_u(b.mem_total_kb), "100%".into()],
        Tone::Text,
    );
    g.push(
        vec![
            "MemFree".into(),
            hum_u(b.mem_free_kb),
            pct(b.mem_free_kb as i64),
        ],
        Tone::Text,
    );
    g.push(
        vec![
            "использовано".into(),
            hum_u(b.used_kb),
            pct(b.used_kb as i64),
        ],
        Tone::Text,
    );
    for c in &b.components {
        // Пропущенные нули только для отсутствующих полей — иначе «0» выглядит как факт.
        if c.kb == Some(0) {
            continue;
        }
        // Поле, которое ядро не отдало (`None` → «?»), — это слепая зона учёта,
        // а не нулевое слагаемое: цвет обязан кричать о другом.
        let tone = if c.kb.is_none() {
            Tone::Blind
        } else {
            Tone::Text
        };
        g.push(
            vec![c.name.into(), hum(c.kb), pct(c.kb.unwrap_or(0) as i64)],
            tone,
        );
    }
    g.push(
        vec![
            "посчитано".into(),
            hum_u(b.modelled_kb),
            pct(b.modelled_kb as i64),
        ],
        Tone::Text,
    );
    g.push(
        vec![
            "НЕ УЧТЕНО".into(),
            hum_u(b.unaccounted_kb.unsigned_abs()),
            pct(b.unaccounted_kb),
        ],
        Tone::Unaccounted,
    );
    // Разрезы, которые нельзя складывать.
    g.push(vec!["".into(), "".into(), "".into()], Tone::Muted);
    g.push(
        vec![
            "-- Shmem внутри Cached (не складывать)".into(),
            hum(b.shmem_kb),
            String::new(),
        ],
        Tone::Muted,
    );
    g.push(
        vec![
            "-- файловый кэш (Cached − Shmem)".into(),
            hum(b.file_only_kb),
            String::new(),
        ],
        Tone::Muted,
    );
    for c in &s.slices {
        g.push(
            vec![format!("-- {}", c.name), hum(c.kb), String::new()],
            Tone::Muted,
        );
    }
    if !b.missing_fields.is_empty() {
        g.push(
            vec![
                "-- нет в этом ядре".into(),
                b.missing_fields.join(" "),
                String::new(),
            ],
            Tone::Blind,
        );
    }
    g
}

/// Процессы: PSS как основная метрика (RSS суммирует общие страницы и врёт).
pub fn process_grid(s: &Snapshot, limit: usize) -> Grid {
    let procs = ranked_processes(s);
    let mut g = Grid::new(&["pid", "процесс", "PSS", "USS", "RSS", "swap"]);
    for p in procs.iter().take(limit) {
        let tone = if p.unreadable_reason.is_some() {
            Tone::Blind
        } else {
            Tone::Text
        };
        g.push(
            vec![
                p.pid.to_string(),
                p.name.clone(),
                hum_u(p.pss_kb),
                hum_u(p.uss_kb),
                hum_u(p.rss_kb),
                hum_u(p.swap_kb),
            ],
            tone,
        );
    }
    let hidden = procs.len().saturating_sub(limit);
    if hidden > 0 {
        let rest: u64 = procs.iter().skip(limit).map(|p| p.pss_kb).sum();
        g.push(
            vec![
                format!("…ещё {hidden}"),
                String::new(),
                hum_u(rest),
                String::new(),
                String::new(),
                String::new(),
            ],
            Tone::Muted,
        );
    }
    let unreadable = s
        .owners
        .processes
        .iter()
        .filter(|p| p.unreadable_reason.is_some())
        .count();
    if unreadable > 0 {
        g.push(
            vec![
                format!("не читаемо: {unreadable} (rootless?)"),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ],
            Tone::Blind,
        );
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
        g.push(
            vec![
                c.path.replace("/sys/fs/cgroup", ""),
                hum_u(c.current_kb),
                hum_u(c.anon_kb),
                hum_u(c.file_kb),
                hum_u(c.shmem_kb),
                hum_u(c.slab_kb),
            ],
            Tone::Text,
        );
    }
    let hidden = cs.len().saturating_sub(limit);
    if hidden > 0 {
        let rest: u64 = cs.iter().skip(limit).map(|c| c.current_kb).sum();
        g.push(
            vec![
                format!("…ещё {hidden}"),
                hum_u(rest),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ],
            Tone::Muted,
        );
    }
    // Отдельная итоговая строка: память этих cgroup в балансе есть, а измерить их
    // нашему namespace нечем. «? » под `current` — честное «неизмеримо», не ноль.
    if !s.blind_spots.is_empty() {
        let pss: u64 = s.blind_spots.iter().map(|b| b.pss_kb).sum();
        let procs: usize = s.blind_spots.iter().map(|b| b.processes).sum();
        g.push(
            vec![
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
            ],
            Tone::Blind,
        );
    }
    g
}

/// tmpfs + SysV shm: память без процесса-владельца.
pub fn shmem_grid(s: &Snapshot) -> Grid {
    let mut g = Grid::new(&["источник", "занято", "размер/ ceiling", "примечание"]);
    let mut t: Vec<_> = s.owners.tmpfs.iter().collect();
    t.sort_by_key(|m| std::cmp::Reverse(m.used_kb));
    for m in t {
        g.push(
            vec![
                format!("tmpfs {}", m.mountpoint),
                hum_u(m.used_kb),
                hum_u(m.total_kb),
                String::new(),
            ],
            Tone::Text,
        );
    }
    if s.owners.sysv_unavailable {
        g.push(
            vec![
                "SysV shm".into(),
                "нет данных".into(),
                String::new(),
                "/proc/sysvipc/shm недоступен".into(),
            ],
            Tone::Blind,
        );
    } else if s.owners.sysv.is_empty() {
        // Измеренный ноль: он обязан выглядеть иначе, чем «нет данных» выше.
        g.push(
            vec![
                "SysV shm".into(),
                "0".into(),
                String::new(),
                "сегментов нет".into(),
            ],
            Tone::Ok,
        );
    } else {
        let page_kb = crate::ledger::tmpfs::page_size_kb();
        for seg in &s.owners.sysv {
            g.push(
                vec![
                    format!("SysV #{} key={:#x}", seg.shmid, seg.key),
                    hum_u(seg.resident_bytes(page_kb * 1024) / 1024),
                    hum_u(seg.size_bytes / 1024),
                    format!(
                        "nattch={} swap={}",
                        seg.nattch,
                        hum_u(seg.swapped_bytes(page_kb * 1024) / 1024)
                    ),
                ],
                Tone::Text,
            );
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
    // «нет» — это отказ в праве, а не нейтральный факт: он должен быть красным,
    // кроме euid, где сам по себе он ничего не значит (см. комментарий в строке).
    let verdict = |b: bool| if b { Tone::Ok } else { Tone::Bad };
    let mut g = Grid::new(&["возможность", "есть", "комментарий"]);
    g.push(
        vec![
            "euid==0".into(),
            yes(a.euid_root),
            "сам по себе ничего не гарантирует".into(),
        ],
        Tone::Text,
    );
    g.push(
        vec![
            "cgroup rw".into(),
            yes(a.cgroup_fs_writable),
            if a.cgroup_fs_writable {
                String::new()
            } else {
                "read-only: kill/лимиты недоступны".into()
            },
        ],
        verdict(a.cgroup_fs_writable),
    );
    g.push(
        vec![
            "cgroup.kill".into(),
            yes(a.cgroup_kill),
            "убийство невидимых в /proc".into(),
        ],
        verdict(a.cgroup_kill),
    );
    g.push(
        vec![
            "memory.reclaim".into(),
            yes(a.memory_reclaim),
            "принудительный возврат памяти".into(),
        ],
        verdict(a.memory_reclaim),
    );
    g.push(
        vec![
            "/proc/sysvipc/shm".into(),
            yes(a.sysvipc_readable),
            String::new(),
        ],
        verdict(a.sysvipc_readable),
    );
    g.push(
        vec![
            "/proc/slabinfo".into(),
            yes(a.slabinfo_readable),
            "без него slab_detail пуст".into(),
        ],
        verdict(a.slabinfo_readable),
    );
    g.push(
        vec![
            "/proc/vmallocinfo".into(),
            yes(a.vmallocinfo_readable),
            "кандидат в unaccounted".into(),
        ],
        verdict(a.vmallocinfo_readable),
    );
    g
}

/// Drill-down: что известно про конкретную строку.
///
/// Это не «ещё одна таблица», а ответ на вопрос «почему столько и кто держит»:
/// для shmem-держателей важно, что RAM не освобождается смертью процесса, а для
/// `(deleted)` — что файла уже нет, а память есть.
pub fn process_detail(s: &Snapshot, sel: usize) -> Vec<Toned> {
    let ranked = ranked_processes(s);
    let Some(p) = ranked.get(sel) else {
        return vec![Toned::new(
            "служебная строка (итог скрытой массы или нечитаемые)",
            Tone::Muted,
        )];
    };
    let mut out = vec![
        Toned::new(
            format!("pid {} · {} · {}", p.pid, p.name, p.exe),
            Tone::Text,
        ),
        Toned::new(
            format!(
                "PSS {} · USS {} · RSS {} · swap {}",
                hum_u(p.pss_kb),
                hum_u(p.uss_kb),
                hum_u(p.rss_kb),
                hum_u(p.swap_kb)
            ),
            Tone::Text,
        ),
        Toned::new(
            format!(
                "cgroup {}",
                if p.cgroup.is_empty() { "?" } else { &p.cgroup }
            ),
            if p.cgroup.is_empty() {
                Tone::Blind
            } else {
                Tone::Muted
            },
        ),
    ];
    if !p.shm_holders.is_empty() {
        out.push(Toned::new(
            format!("держит shmem: {}", p.shm_holders.join(", ")),
            Tone::Warn,
        ));
        out.push(Toned::new(
            "  ↳ RAM переживёт этот процесс: держатель — файл в tmpfs",
            Tone::Muted,
        ));
    }
    if !p.deleted_holders.is_empty() {
        out.push(Toned::new(
            format!(
                "ПРИЗРАКИ: {} {}",
                p.deleted_holders.len(),
                p.deleted_holders.join(", ")
            ),
            Tone::Bad,
        ));
        out.push(Toned::new(
            "  ↳ файл уже удалён, память удерживает дескриптор; в `du` его нет",
            Tone::Muted,
        ));
    }
    if let Some(r) = &p.unreadable_reason {
        out.push(Toned::new(format!("не читаемо: {r}"), Tone::Blind));
    }
    out
}

pub fn cgroup_detail(s: &Snapshot, sel: usize) -> Vec<Toned> {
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
            return vec![Toned::new("нет строки", Tone::Muted)];
        }
        let total: u64 = s.blind_spots.iter().map(|b| b.pss_kb).sum();
        let mut out = vec![
            Toned::new(
                format!(
                    "СЛЕПАЯ ЗОНА namespaces: {} cgroup, суммарно PSS {}",
                    s.blind_spots.len(),
                    hum_u(total)
                ),
                Tone::Blind,
            ),
            Toned::new(
                "cgroup недоступен нашему cgroup namespace: ни memory.current, ни cgroup.kill",
                Tone::Blind,
            ),
        ];
        for b in s.blind_spots.iter().take(12) {
            out.push(Toned::new(
                format!(
                    "  ↳ {} — {} proc, PSS {}{}",
                    b.path,
                    b.processes,
                    hum_u(b.pss_kb),
                    if b.deleted {
                        " · cgroup уже удалён"
                    } else {
                        ""
                    }
                ),
                Tone::Blind,
            ));
        }
        if s.blind_spots.len() > 12 {
            out.push(Toned::new(
                format!("  ↳ …ещё {}", s.blind_spots.len() - 12),
                Tone::Muted,
            ));
        }
        return out;
    };
    let mut out = vec![
        Toned::new(c.path.clone(), Tone::Text),
        Toned::new(
            format!(
                "current {} = anon {} + file {} (из них shmem {}) + slab {}",
                hum_u(c.current_kb),
                hum_u(c.anon_kb),
                hum_u(c.file_kb),
                hum_u(c.shmem_kb),
                hum_u(c.slab_kb)
            ),
            Tone::Text,
        ),
    ];
    if c.shmem_kb > 0 {
        out.push(Toned::new(
            format!(
                "  ↳ shmem {} — файлы tmpfs этого контейнера; их не видно в нашем /proc/mounts",
                hum_u(c.shmem_kb)
            ),
            Tone::Warn,
        ));
    }
    // Процессы чужого pid namespace здесь не перечислимы — это и есть причина,
    // по которой существует cgroup-плоскость.
    out.push(Toned::new(
        "  ↳ процессы могут быть невидимы в /proc (чужой pid namespace)",
        Tone::Blind,
    ));
    out
}

pub fn shmem_detail(s: &Snapshot, sel: usize) -> Vec<Toned> {
    let mut out = Vec::new();
    let mut mounts: Vec<_> = s.owners.tmpfs.iter().collect();
    mounts.sort_by_key(|m| std::cmp::Reverse(m.used_kb));
    if let Some(m) = mounts.get(sel) {
        out.push(Toned::new(
            format!(
                "tmpfs {} — занято {} из {}",
                m.mountpoint,
                hum_u(m.used_kb),
                hum_u(m.total_kb)
            ),
            Tone::Text,
        ));
        out.push(Toned::new(
            "  ↳ это RAM: swap для tmpfs отдельный, сброс кэша его не касается",
            Tone::Muted,
        ));
        // Кто держит файлы этого маунта, включая удалённые.
        let mut holders: Vec<(String, Tone)> = Vec::new();
        for p in &s.owners.processes {
            for h in &p.shm_holders {
                if h.starts_with(&m.mountpoint) {
                    holders.push((format!("{} (pid {})", h, p.pid), Tone::Text));
                }
            }
            for h in &p.deleted_holders {
                if h.starts_with(&m.mountpoint) {
                    holders.push((format!("{} (deleted, pid {})", h, p.pid), Tone::Bad));
                }
            }
        }
        if holders.is_empty() {
            out.push(Toned::new(
                "  ↳ держатели не найдены в читаемом /proc (rootless?)",
                Tone::Blind,
            ));
        } else {
            for (h, tone) in holders.iter().take(12) {
                out.push(Toned::new(format!("  · {h}"), *tone));
            }
            if holders.len() > 12 {
                out.push(Toned::new(
                    format!("  · …ещё {}", holders.len() - 12),
                    Tone::Muted,
                ));
            }
        }
        return out;
    }
    if let Some(seg) = s.owners.sysv.get(sel.saturating_sub(mounts.len())) {
        let page_kb = crate::ledger::tmpfs::page_size_kb();
        out.push(Toned::new(
            format!(
                "SysV #{} key={:#x} выделено {} · residency {} · swap {}",
                seg.shmid,
                seg.key,
                hum_u(seg.size_bytes / 1024),
                hum_u(seg.resident_bytes(page_kb * 1024) / 1024),
                hum_u(seg.swapped_bytes(page_kb * 1024) / 1024)
            ),
            Tone::Text,
        ));
        out.push(Toned::new(
            format!(
                "  ↳ nattch={}, создал pid {}; shm_segsz ≠ занятая RAM (учтены только страницы)",
                seg.nattch, seg.creator_pid
            ),
            Tone::Muted,
        ));
        return out;
    }
    out.push(Toned::new("нет строки", Tone::Muted));
    out
}

pub fn balance_detail(s: &Snapshot, sel: usize) -> Vec<Toned> {
    let g = balance_grid(s);
    let Some(row) = g.rows.get(sel) else {
        return vec![Toned::new("нет строки", Tone::Muted)];
    };
    let gap = row.get(0) == "НЕ УЧТЕНО";
    let mut out = vec![Toned::new(
        format!("{} = {}", row.get(0), row.get(1)),
        row.tone,
    )];
    out.push(Toned::new(
        if row.get(0).starts_with("-- ") {
            "срез: пересекается с другими строками, в «посчитано» не входит".to_string()
        } else {
            "слагаемое модели: входит в «посчитано»".to_string()
        },
        Tone::Muted,
    ));
    if gap {
        out.push(Toned::new("  ↳ ядро не объясняет эти байты ни одним полем meminfo: сюда попадают резервы драйверов, gpu/mdev, неучтённый slab и дырки модели", Tone::Unaccounted));
        if !s.balance.missing_fields.is_empty() {
            out.push(Toned::new(
                format!(
                    "  ↳ частично это отсутствующие поля: {}",
                    s.balance.missing_fields.join(" ")
                ),
                Tone::Blind,
            ));
        }
    }
    out
}

pub fn cap_detail(s: &Snapshot, sel: usize) -> Vec<Toned> {
    let g = cap_grid(s);
    let Some(row) = g.rows.get(sel) else {
        return vec![Toned::new("нет строки", Tone::Muted)];
    };
    vec![
        Toned::new(format!("{}: {}", row.get(0), row.get(1)), row.tone),
        Toned::new(
            if row.get(2).is_empty() {
                "ограничений нет".to_string()
            } else {
                row.get(2).to_string()
            },
            Tone::Muted,
        ),
        Toned::new(
            "проверено фактической попыткой открытия, а не по euid",
            Tone::Muted,
        ),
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
            .find(|r| r.get(0) == "НЕ УЧТЕНО")
            .expect("остаток обязан быть отдельной строкой");
        // used 7 GiB − (anon 2 + cached 3 + slab 1) = 1 GiB
        assert_eq!(row.get(1), "1.0 GiB");
    }

    #[test]
    fn test_balance_grid_marks_missing_kernel_fields() {
        let g = balance_grid(&fx());
        let missing = g
            .rows
            .iter()
            .find(|r| r.get(0) == "-- нет в этом ядре")
            .expect("список отсутствует");
        assert!(
            missing.get(1).contains("Zswap"),
            "отсутствующее поле обязано быть названо: {missing:?}"
        );
    }

    #[test]
    fn test_balance_grid_keeps_shmem_as_slice_not_summand() {
        let g = balance_grid(&fx());
        assert!(g.rows.iter().any(|r| r.get(0).starts_with("-- Shmem")));
        assert!(
            !g.rows.iter().any(|r| r.get(0) == "Shmem"),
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
        let pss: Vec<f64> = g.rows.iter().take(10).map(|r| mib(r.get(2))).collect();
        assert!(
            pss.windows(2).all(|w| w[0] >= w[1]),
            "сортировка по PSS обязана быть по убыванию: {pss:?}"
        );
        assert!(
            g.rows.iter().any(|r| r.get(0).starts_with("…ещё")),
            "скрытая масса не должна исчезать"
        );
        assert!(
            g.rows.iter().any(|r| r.get(0).contains("не читаемо")),
            "rootless-деградация обязана быть видна"
        );
    }

    #[test]
    fn test_cgroup_grid_strips_prefix_and_shows_shmem() {
        let g = cgroup_grid(&fx(), 10);
        assert_eq!(g.rows[0].get(0), "/user.slice/container");
        assert_eq!(
            g.rows[0].get(4),
            "12.0 MiB",
            "shmem контейнера — часть current"
        );
    }

    /// Главная задача: невидимый нашему namespace cgroup обязан быть назван,
    /// а его память — помечена как неизмеримая, а не как ноль.
    #[test]
    fn test_cgroup_grid_shows_blind_spot_as_unmeasurable() {
        let g = cgroup_grid(&fx(), 10);
        let row = g.rows.last().expect("итоговая строка слепых зон");
        assert!(row.get(0).contains("СЛЕПАЯ ЗОНА"), "{row:?}");
        assert!(
            row.get(0).contains("96.0 MiB"),
            "PSS обязан быть назван: {row:?}"
        );
        assert_eq!(row.get(1), "?", "current неизмерим — ноль был бы ложью");
        assert_eq!(
            row.tone,
            Tone::Blind,
            "неизмеримое обязано выглядеть неизмеримым"
        );
    }

    /// Тон — часть честности показаний. «?» обычного цвета неотличим от факта на
    /// беглый взгляд, а дыра в балансе, которую не видно, — это та же потеря байтов.
    #[test]
    fn test_tones_separate_a_fact_from_a_missing_measurement() {
        let g = balance_grid(&fx());
        for row in &g.rows {
            if row.get(1) == "?" {
                assert_eq!(
                    row.tone,
                    Tone::Blind,
                    "неизмеримая строка {row:?} не имеет права выглядеть обычно"
                );
            }
        }
        let gap = g
            .rows
            .iter()
            .find(|r| r.get(0) == "НЕ УЧТЕНО")
            .expect("остаток");
        assert_eq!(gap.tone, Tone::Unaccounted, "дыра обязана быть видна");
        assert!(
            g.rows
                .iter()
                .filter(|r| r.get(0).starts_with("-- ") && r.get(0) != "-- нет в этом ядре")
                .all(|r| r.tone == Tone::Muted),
            "разрезы не имеют права конкурировать с слагаемыми"
        );
        // Строка про отсутствующие поля начинается как разрез, но это слепая зона:
        // тон обязан отделять её от спокойных разрезов.
        assert_eq!(
            g.rows
                .iter()
                .find(|r| r.get(0) == "-- нет в этом ядре")
                .map(|r| r.tone),
            Some(Tone::Blind),
            "«поля нет в ядре» — не заметка на полях, а незнание"
        );
        // Измеренный ноль и «нет данных» — разные утверждения, и тон это различает.
        let mut s = fx();
        s.owners.sysv_unavailable = true;
        let blind_g = shmem_grid(&s);
        let blind = blind_g
            .rows
            .iter()
            .find(|r| r.get(1) == "нет данных")
            .expect("нет данных");
        assert_eq!(blind.tone, Tone::Blind);
        s.owners.sysv_unavailable = false;
        let zero_g = shmem_grid(&s);
        let measured_zero = zero_g
            .rows
            .iter()
            .find(|r| r.get(1) == "0")
            .expect("сегментов нет");
        assert_eq!(
            measured_zero.tone,
            Tone::Ok,
            "измеренный ноль — не слепая зона"
        );
    }

    #[test]
    fn test_cap_grid_tones_name_the_missing_right() {
        let g = cap_grid(&fx());
        let rw = g
            .rows
            .iter()
            .find(|r| r.get(0) == "cgroup rw")
            .expect("cgroup rw");
        assert_eq!(rw.get(1), "нет");
        assert_eq!(
            rw.tone,
            Tone::Bad,
            "read-only cgroup на живой машине — отказ в праве, а не заметка на полях"
        );
    }

    #[test]
    fn test_cgroup_detail_on_blind_row_names_the_address() {
        let d = cgroup_detail(&fx(), 999);
        let text = Toned::texts(&d).join("\n");
        assert!(text.contains("/../ts-42-7"), "{text}");
        assert!(
            text.contains("удалён"),
            "судьба cgroup обязана быть сказана: {text}"
        );
        assert!(
            text.contains("cgroup.kill"),
            "нужно объяснить отсутствие действия: {text}"
        );
        assert!(
            d.iter().all(|l| l.tone != Tone::Text),
            "разбор слепой зоны не имеет права выглядеть обычным текстом"
        );
    }

    #[test]
    fn test_shmem_grid_distinguishes_empty_from_unavailable() {
        let mut s = fx();
        s.owners.sysv_unavailable = true;
        assert!(shmem_grid(&s).rows.iter().any(|r| r.get(1) == "нет данных"));
        s.owners.sysv_unavailable = false;
        assert!(shmem_grid(&s)
            .rows
            .iter()
            .any(|r| r.get(1) == "0" && r.get(3) == "сегментов нет"));
    }

    #[test]
    fn test_cap_grid_explains_readonly_cgroup() {
        let row = cap_grid(&fx())
            .rows
            .into_iter()
            .find(|r| r.get(0) == "cgroup rw")
            .unwrap();
        assert_eq!(row.get(1), "нет");
        assert!(row.get(2).contains("read-only"));
    }

    #[test]
    fn test_summary_lines_names_the_gap() {
        let l = summary_lines(&fx());
        assert!(
            l[0].text.contains("НЕ УЧТЕНО 1.0 GiB"),
            "итог обязан называть остаток: {}",
            l[0].text
        );
        assert_eq!(
            l[0].tone,
            Tone::Unaccounted,
            "расходящийся обязан быть подсвечен"
        );
        assert!(
            l[2].text.contains("PSI memory недоступен"),
            "отсутствие PSI ≠ нулевое давление: {}",
            l[2].text
        );
        assert_eq!(
            l[2].tone,
            Tone::Blind,
            "недоступный PSI обязан выглядеть недоступным"
        );
    }

    /// Цвет риска обязан следовать за уровнем, а не за формулировкой строки.
    #[test]
    fn test_risk_lines_are_painted_by_the_level_not_by_the_wording() {
        use crate::ledger::risk;
        let mib = 1024u64;
        let gib = 1024 * mib;
        let roomy = risk::assess(
            &crate::ledger::meminfo::parse(&format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                16 * gib,
                12 * gib
            )),
            false,
            None,
        );
        let lines = risk_lines(&roomy);
        assert_eq!(
            lines[0].tone,
            Tone::Ok,
            "запас есть — зелёный: {:?}",
            lines[0]
        );

        // 600 MiB из 16 GiB: ниже tight_floor (2 GiB), но выше critical_floor
        // (max(2%, 512 MiB) = 512 MiB) — значит «тесно», но ещё не катастрофа.
        let tight = risk::assess(
            &crate::ledger::meminfo::parse(&format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                16 * gib,
                600 * mib
            )),
            false,
            None,
        );
        assert_eq!(risk_lines(&tight)[0].tone, Tone::Warn, "600 MiB из 16 GiB");

        // 400 MiB — уже под порогом: уровень Critical обязан краситься в плохой цвет.
        let dying = risk::assess(
            &crate::ledger::meminfo::parse(&format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                16 * gib,
                400 * mib
            )),
            false,
            None,
        );
        assert_eq!(
            risk_lines(&dying)[0].tone,
            Tone::Bad,
            "400 MiB из 16 GiB: {:?}",
            risk_lines(&dying)[0]
        );

        // Фикстура без MemAvailable: не «плохо» и не «хорошо», а «не измерено».
        let unknown = risk_lines(&fx().risk);
        assert_eq!(
            unknown[0].tone,
            Tone::Blind,
            "неизмеримый запас не имеет права выглядеть спокойным: {:?}",
            unknown[0]
        );
    }

    /// Расходящийся баланс — красный комок нервов, сошедшийся — спокойный.
    #[test]
    fn test_a_balanced_ledger_is_not_painted_like_a_gap() {
        let s = fx();
        assert_eq!(
            balance_lines(&s)[0].tone,
            Tone::Unaccounted,
            "остаток 1 GiB"
        );
        let mut fixed = fx();
        fixed.balance.unaccounted_kb = 0;
        assert_eq!(
            balance_lines(&fixed)[0].tone,
            Tone::Ok,
            "сходившийся баланс не обязан кричать"
        );
    }

    #[test]
    fn test_grid_api() {
        let mut g = Grid::new(&["a", "b"]);
        assert!(g.is_empty());
        g.push(vec!["1".into(), "2".into()], Tone::Text);
        assert_eq!(g.len(), 1);
        assert_eq!(g.tones(), vec![Tone::Text]);
        assert_eq!(g.rows[0].get(1), "2");
    }
}
