//! Представление реестра в текстовую сетку.
//!
//! Специально отделено от ratatui: сетка — чистая функция от снапшота, поэтому
//! проверяется тестами без терминала. Цвета здесь нет: каждая строка и каждая
//! ячейка получает семантический [`Tone`], а какая ему соответствовать палитра —
//! решение [`crate::theme::Theme`]. View обязан назвать тон каждой строки: если
//! «НЕ УЧТЕНО» можно покрасить только найдя подстроку, смысл строки уже потерян.
//! Числа нигде не округляются «в пользу картины»: `unaccounted` — отдельная строка.

use crate::ledger::du;
use crate::ledger::inside::Inside;
use crate::ledger::{cgroup, namespaces, Snapshot};
use crate::t;
use crate::theme::Tone;
use crate::tn3;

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
    pub(crate) fn new(text: impl Into<String>, tone: Tone) -> Self {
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
        t!(
            "used {} = посчитано {} + НЕ УЧТЕНО {}",
            hum_u(b.used_kb),
            hum_u(b.modelled_kb),
            hum_u(b.unaccounted_kb.unsigned_abs())
        ),
        gap,
    )];
    out.push(Toned::new(
        t!(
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
            t!(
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
            t!(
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
            t!(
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
    let mut g = Grid::new(&[t!("компонент"), t!("память"), t!("доля used")]);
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
            t!("использовано").into(),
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
            t!("посчитано").into(),
            hum_u(b.modelled_kb),
            pct(b.modelled_kb as i64),
        ],
        Tone::Text,
    );
    g.push(
        vec![
            t!("НЕ УЧТЕНО").into(),
            hum_u(b.unaccounted_kb.unsigned_abs()),
            pct(b.unaccounted_kb),
        ],
        Tone::Unaccounted,
    );
    // Разрезы, которые нельзя складывать.
    g.push(vec!["".into(), "".into(), "".into()], Tone::Muted);
    g.push(
        vec![
            t!("-- Shmem внутри Cached (не складывать)").into(),
            hum(b.shmem_kb),
            String::new(),
        ],
        Tone::Muted,
    );
    g.push(
        vec![
            t!("-- файловый кэш (Cached − Shmem)").into(),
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
                t!("-- нет в этом ядре").into(),
                b.missing_fields.join(" "),
                String::new(),
            ],
            Tone::Blind,
        );
    }
    g
}

/// Процессы: ключ порядка — «держит», то есть PSS + swap: сколько процесс реально
/// удерживает и отдаст вместе с собой. Остальные метрики показаны рядом, чтобы было
/// видно, из чего сложна доля: RSS суммирует общие страницы и врёт.
pub fn process_grid(s: &Snapshot, limit: usize) -> Grid {
    let procs = ranked_processes(s);
    let mut g = Grid::new(&[
        "pid",
        t!("процесс"),
        t!("держит"),
        "PSS",
        "USS",
        "RSS",
        "swap",
    ]);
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
                hum_u(p.held_kb().unwrap_or(0)),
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
        let rest: u64 = procs
            .iter()
            .skip(limit)
            .map(|p| p.held_kb().unwrap_or(0))
            .sum();
        g.push(
            vec![
                format!("…ещё {hidden}"),
                String::new(),
                hum_u(rest),
                String::new(),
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
                String::new(),
            ],
            Tone::Blind,
        );
    }
    g
}

/// cgroup — плоскость **учёта** памяти и единственный объект управления. К
/// namespaces отношения не имеет: там нет ни одного счётчика байт (`ns_grid`).
///
/// `current` иерархичен (`memory.current` = поддерево), поэтому складывать его по
/// строкам разных уровней нельзя — для этого есть аддитивная колонка «своё».
///
/// Ни один cgroup и ни одна слепая зона не сворачиваются в «…ещё N»: `sel` обязан
/// указывать ровно на тот ряд, который подсвечен, иначе `i` и удар назовут объект,
/// которого на экране нет. Прокрутка для этого и существует.
pub fn cgroup_grid(s: &Snapshot, tree: &Tree) -> Grid {
    let cs = plane_cgroups(s, tree);
    // Колонки: «своё» — то, что cgroup держит сам, «поддерево» — memory.current.
    // Состояние рисуется знаками внутри метки, а не отдельной колонкой: восьмая
    // колонка съедает ширину у пути, а путь — единственное, что здесь нельзя обрезать.
    let mut g = Grid::new(&[
        "cgroup",
        "своё",
        "поддерево",
        "anon",
        "файлы",
        "shmem",
        "участники",
    ]);
    let empty = || vec![String::new(); 4];
    for c in cs.iter() {
        let procs = if c.procs.is_empty() {
            String::new()
        } else if c.hidden_procs > 0 {
            format!("{}+{} скрыто", c.procs.len(), c.hidden_procs)
        } else {
            c.procs.len().to_string()
        };
        let tone = if !c.has_current {
            Tone::Blind
        } else if c.hidden_procs > 0 {
            Tone::Unaccounted
        } else if c.own_mismatch {
            Tone::Warn
        } else {
            Tone::Text
        };
        let (own, current) = if c.has_current {
            (hum_u(c.own_kb), hum_u(c.current_kb))
        } else {
            ("?".into(), "?".into())
        };
        // Знаки, а не только тон: цвет — украшение, и в монохроме смысл обязан
        // оставаться прочитываемым.
        let mut marks = String::new();
        if c.frozen == Some(true) {
            marks.push_str(" ❄");
        }
        if c.own_mismatch {
            marks.push_str(" ≠");
        }
        if c.hidden_procs > 0 {
            marks.push_str(&format!(" …{}", c.hidden_procs));
        }
        let name = c.path.replace(cgroup::MOUNT, "");
        let label = if tree.flat {
            name
        } else {
            // Отступ = настоящий уровень из `depth`, а не догадка по количеству
            // слэшей: путь мог прийти из чужого cgroup namespace.
            format!(
                "{}{}{}",
                "·".repeat(c.depth.saturating_sub(1)),
                if tree.folded.contains(c.path.as_str()) {
                    "▸ "
                } else {
                    ""
                },
                name
            )
        };
        let label = format!("{label}{marks}");
        g.push(
            vec![
                label,
                own,
                current,
                hum_u(c.anon_kb),
                hum_u(c.file_kb),
                hum_u(c.shmem_kb),
                procs,
            ],
            tone,
        );
        // Свёрнутая ветка обязана остаться видимой суммой: иначе «свернул — и память
        // пропала», а это ровно тот грех, из-за которого free бесполезен.
        if !tree.flat && tree.folded.contains(c.path.as_str()) {
            let (n, away) = folded_away(s, &c.path);
            if n > 0 {
                g.push(
                    vec![
                        format!("⋮ свёрнуто {n} — их «своё» здесь, память не исчезла"),
                        hum_u(away),
                        t!("не видно").into(),
                        String::new(),
                        String::new(),
                        String::new(),
                        String::new(),
                    ],
                    Tone::Muted,
                );
            }
        }
    }
    // Суммируем только аддитивную колонку: «поддерево» через уровень посчитало бы
    // одну память столько раз, сколько предков у неё в пути. И по ВСЕМ рядам, а не
    // по видимым: свёрнутые ветки не имеют права исчезнуть из итога.
    let all: Vec<&cgroup::CgroupMem> = s.owners.cgroups.iter().filter(|c| c.depth > 0).collect();
    let own_total: u64 = all.iter().map(|c| c.own_kb).sum();
    let folded_rows = all.len() - cs.len();
    let mismatch = all.iter().filter(|c| c.own_mismatch).count();
    let hidden_procs: usize = all.iter().map(|c| c.hidden_procs).sum();
    let mut total = vec![
        t!("ИТОГО «своё» (аддитивно)").into(),
        hum_u(own_total),
        if folded_rows > 0 {
            format!("{} + {} свёрнуто", cs.len(), folded_rows)
        } else {
            format!("{} cgroup", cs.len())
        },
    ];
    total.extend(empty());
    g.push(total, Tone::Header);
    if hidden_procs > 0 || mismatch > 0 {
        let mut row = vec![
            format!(
                "! участников не видно в нашем pid namespace: {hidden_procs} · расход «своё» у {mismatch}"
            ),
            "?".into(),
        ];
        row.extend(empty());
        row.push(String::new());
        g.push(row, Tone::Blind);
    }
    // Каждая слепая зона — отдельной строкой и сразу за данными: у неё нет файла,
    // поэтому и действия нет, но адресат обязан быть назван.
    for b in s.blind_spots.iter() {
        let mut row = vec![
            t!(
                "! СЛЕПАЯ ЗОНА · {} · {}{}",
                b.reason.label(),
                b.processes,
                if b.unmeasured > 0 {
                    format!(" ({} не измерено)", b.unmeasured)
                } else {
                    String::new()
                }
            ),
            "?".into(),
            // Ноль здесь означал бы «бесплатно», а не «неизвестно».
            if b.pss_kb == 0 && b.unmeasured > 0 {
                t!("не измерено").into()
            } else {
                format!("PSS {}", hum_u(b.pss_kb))
            },
        ];
        row.extend(empty());
        g.push(row, Tone::Blind);
    }
    // «?» без причины глаз читает как ноль, поэтому каждую причину — своей строкой.
    let no_mem: Vec<&cgroup::CgroupMem> = all.iter().copied().filter(|c| !c.has_current).collect();
    if !no_mem.is_empty() {
        let mut reasons: Vec<(&'static str, usize)> = Vec::new();
        for c in &no_mem {
            let label = c
                .mem_missing
                .map(cgroup::MemMissing::label)
                .unwrap_or("причина не определена");
            match reasons.iter_mut().find(|(l, _)| *l == label) {
                Some((_, n)) => *n += 1,
                None => reasons.push((label, 1)),
            }
        }
        for (label, n) in reasons {
            let mut row = vec![
                format!("! нет memory.current у {n} cgroup: {label}"),
                "?".into(),
            ];
            row.extend(empty());
            row.push(String::new());
            g.push(row, Tone::Blind);
        }
    }
    let mut scope = vec![
        if tree.flat {
            t!("плоский список по «своему» (оно складывается), «поддерево» через уровень — нет; «?» в хвосте, а не как ноль").into()
        } else {
            t!("дерево: «·» — уровень, ▸ — свёрнуто; anon/файлы/shmem иерархически, «своё» — только узел").into()
        },
        String::new(),
        String::new(),
    ];
    scope.extend(empty());
    g.push(scope, Tone::Muted);
    g
}

/// Домены изоляции (nsfs) — **видимость**, а не память. PSS здесь разрез по мирам,
/// второе слагаемое баланса из него не получается.
pub fn ns_grid(s: &Snapshot, limit: usize) -> Grid {
    let mut g = Grid::new(&[
        t!("домен namespace"),
        t!("держит"),
        "PSS",
        "tmpfs",
        "proc",
        "uid",
        "cgroup",
    ]);
    let empty = || vec![String::new(); 6];
    // «минимум» обязан стоять и на tmpfs, и на «держит»: нижняя граница без слова
    // «минимум» выглядит точной цифрой. «⧉» — та же tmpfs торчит и из другого домена:
    // без него пять строк клянутся одними и теми же гигабайтами.
    let tmpfs_cell = |d: &namespaces::NsDomain| match &d.tmpfs_err {
        Some(e) => t!("tmpfs не прочитана ({})", e),
        None => {
            let kb = d.tmpfs_kb.unwrap_or(0);
            let shared = if d.tmpfs_shared_kb > 0 { " ⧉" } else { "" };
            if d.tmpfs_blind > 0 {
                format!("{}{} {}", hum_u(kb), shared, t!("минимум"))
            } else {
                format!("{}{}", hum_u(kb), shared)
            }
        }
    };
    for d in s.namespaces.domains.iter().take(limit) {
        let who = if d.ours {
            "◆ наш"
        } else if d.differs.is_empty() {
            "?"
        } else {
            "≠"
        };
        let mut row = vec![
            format!(
                "{who} {} · {} · inode {}",
                d.leader_name,
                if d.ours {
                    t!("совпадает с нашим").to_string()
                } else {
                    t!(
                        "отличается: {}",
                        if d.differs.is_empty() {
                            "—".into()
                        } else {
                            d.differs.join(",")
                        }
                    )
                },
                d.leader
            ),
            if d.held_is_floor() {
                format!("{} {}", hum_u(d.held_kb()), t!("минимум"))
            } else {
                hum_u(d.held_kb())
            },
            hum_u(d.pss_kb),
            tmpfs_cell(d),
            if d.unmeasured > 0 {
                format!("{}+{} не измерено", d.processes, d.unmeasured)
            } else {
                d.processes.to_string()
            },
            d.uid.to_string(),
        ];
        row.push(match &d.cgroup {
            Some(c) => c.replace(cgroup::MOUNT, ""),
            None => "? нет в cgroup.procs".into(),
        });
        let tone = if d.ours {
            Tone::Ok
        } else if d.cgroup.is_none() {
            Tone::Blind
        } else if d.unmeasured > 0 {
            Tone::Unaccounted
        } else {
            Tone::Text
        };
        g.push(row, tone);
    }
    let rest = s.namespaces.domains.len().saturating_sub(limit);
    if rest > 0 {
        let mut row = vec![
            format!("…ещё {rest} доменов"),
            hum_u(
                s.namespaces
                    .domains
                    .iter()
                    .skip(limit)
                    .map(|d| d.held_kb())
                    .sum(),
            ),
            hum_u(
                s.namespaces
                    .domains
                    .iter()
                    .skip(limit)
                    .map(|d| d.pss_kb)
                    .sum(),
            ),
            // tmpfs скрытого хвоста не суммируется: одна и та же tmpfs может быть
            // видна и из показанных доменов, и спрятать её «суммой» — значит сложить
            // одну память дважды.
            t!("не складывается").into(),
        ];
        row.extend(empty());
        g.push(row, Tone::Muted);
    }
    if s.namespaces.unreadable > 0 {
        // Причина важнее числа: «исчез» — норма неатомарного обхода /proc, а «нет
        // доступа» — настоящая дыра видимости, и путать их нельзя.
        let why: Vec<String> = s
            .namespaces
            .blind
            .iter()
            .map(|(k, n)| format!("{} {n}", k.label()))
            .collect();
        let un = s.namespaces.unreadable_unmeasured;
        let released = s.namespaces.unreadable_released;
        let pss = if un == 0 && released > 0 {
            // Нечитаемые мертвы: их `mm` освобождён ядром, и «не измерено» было бы
            // страшнее правды. Здесь нечего измерять — байты уже отданы системе.
            t!("освобождена").to_string()
        } else if un == s.namespaces.unreadable {
            t!("не измерено").to_string()
        } else if un > 0 {
            format!("{} минимум", hum_u(s.namespaces.unreadable_pss_kb))
        } else {
            hum_u(s.namespaces.unreadable_pss_kb)
        };
        let mut row = vec![format!(
            "! namespace не прочитан · {} proc{}",
            s.namespaces.unreadable,
            if why.is_empty() {
                String::new()
            } else {
                format!(" · {}", why.join(" · "))
            }
        )];
        let tone = if s
            .namespaces
            .blind
            .iter()
            .any(|(k, _)| k.hides_live_memory())
        {
            Tone::Blind
        } else {
            Tone::Muted
        };
        row.push(pss);
        row.extend(empty());
        g.push(row, tone);
    }
    let mut total = vec![
        t!(
            "PSS-разрез по доменам (не слагаемое баланса); «держит» = PSS + tmpfs домена, tmpfs по доменам не складываются; ⧉ — видна не из одного домена · {} доменов",
            s.namespaces.domains.len()
        ),
        hum_u(s.namespaces.domains.iter().map(|d| d.held_kb()).sum()),
        hum_u(s.namespaces.pss_grouped_kb),
        hum_u(s.namespaces.tmpfs_distinct_kb),
    ];
    total.extend(empty());
    g.push(total, Tone::Header);
    let dark: usize = s.namespaces.domains.iter().map(|d| d.unmeasured).sum();
    if dark > 0 {
        let mut row = vec![
            format!("! PSS доменов — нижняя граница: {dark} proc не отдали smaps_rollup"),
            "?".into(),
        ];
        row.extend(empty());
        g.push(row, Tone::Unaccounted);
    }
    if s.namespaces.tmpfs_blind_domains > 0 {
        // Причина важнее числа: за этой строкой — домены, сколько tmpfs держат которые,
        // неизвестно. Их «держит» поэтому нижняя граница, а не цифра.
        let mut row = vec![
            t!(
                "! tmpfs доменов не прочитана · {} доменов",
                s.namespaces.tmpfs_blind_domains
            ),
            "?".into(),
        ];
        row.extend(empty());
        g.push(row, Tone::Blind);
    }
    g
}

/// Ряд дерева tmpfs. Тип один на оба входа — плоскость `tmpfs+shm` и вкладку
/// «tmpfs» окна домена: в ряде живёт и путь, и способ к нему попасть (`at`), плюс
/// идентичность узла. Ряд и цель рождаются в одном проходе (`DuTable`), поэтому
/// курсор не может указывать на один файл, а `c` — удалить другой.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuRow {
    /// Верхний уровень: одна уникальная filesystem'а. Та же память в двух точках
    /// показана одной строкой — вторая посчитала бы её дважды.
    Fs {
        mountpoint: String,
    },
    Dir {
        inner: String,
        /// Сумма детей неполная: это «не меньше», а не «ровно».
        floor: bool,
        stable: du::Stable,
    },
    File {
        inner: String,
        stable: du::Stable,
    },
    /// Симлинк или особый файл: место занимает, но файлом не является.
    Leaf {
        inner: String,
        kind: &'static str,
        stable: du::Stable,
    },
    /// Строка `..`: подъём на уровень выше или к списку filesystem'ов.
    Up,
    /// Строка «где мы»: путь текущего каталога рядом с занятостью ФС — две
    /// независимые оценки одной памяти. Это место, а не узел: бьют по узлам
    /// под ним, ряд-заголовок не удаляется ничем.
    Here {
        path: String,
    },
    /// SysV сегмент — только в нашей плоскости: в чужом namespace свои ID.
    Shm {
        shmid: u64,
    },
    Note(String),
}

impl DuRow {
    pub fn path(&self) -> Option<&str> {
        match self {
            DuRow::Fs { mountpoint }
            | DuRow::Dir {
                inner: mountpoint, ..
            }
            | DuRow::File {
                inner: mountpoint, ..
            }
            | DuRow::Leaf {
                inner: mountpoint, ..
            }
            | DuRow::Here { path: mountpoint } => Some(mountpoint),
            DuRow::Up | DuRow::Shm { .. } | DuRow::Note(_) => None,
        }
    }

    pub fn stable(&self) -> Option<du::Stable> {
        match self {
            DuRow::Dir { stable, .. } | DuRow::File { stable, .. } | DuRow::Leaf { stable, .. } => {
                Some(*stable)
            }
            _ => None,
        }
    }
}

/// Сетка дерева вместе с её рядами: ровно одна конструкция на оба входа, и число
/// строк в ней — единственное, что знает про курсор (`selectable` в `tui`).
pub struct DuTable {
    pub grid: Grid,
    pub rows: Vec<DuRow>,
}

/// Подсказка клавиш браузера — одна на плоскость `tmpfs+shm` и на вкладку окна,
/// потому что клавиши там действительно те же.
pub fn du_steps() -> &'static str {
    t!("Enter войти · Backspace наверх · c удалить · e переснять")
}

/// Таблица дерева tmpfs: список filesystem'ов наверху, содержимое каталога внутри.
/// `snap` нужен только для SysV-сегментов — они живут в нашем namespace и в чужое
/// окно не попадают.
pub fn du_table(b: &du::Browser, s: &Snapshot) -> DuTable {
    struct Sink {
        g: Grid,
        rows: Vec<DuRow>,
    }
    impl Sink {
        fn push(&mut self, cells: Vec<String>, tone: Tone, row: DuRow) {
            self.g.push(cells, tone);
            self.rows.push(row);
        }
    }
    let mut sink = Sink {
        g: Grid::new(&[t!("имя"), t!("занято"), t!("длина"), t!("примечание")]),
        rows: Vec::new(),
    };
    // Чужое дерево обязано быть названо сразу: ряды выглядят обычными путями, но
    // снаружи это `/proc/<pid>/root/...`, и удар идёт по ним, а не по тому, что
    // пользователь видит у себя.
    if let du::Place::Through(pid) = b.at {
        let why = format!("{} · /proc/{}/root", t!("tmpfs внутри домена"), pid);
        sink.push(
            vec![
                why.clone(),
                String::new(),
                String::new(),
                t!("ряды окна ведут в чужую mount namespace").to_string(),
            ],
            Tone::Blind,
            DuRow::Note(why),
        );
    }
    if let Some(err) = &b.roots_err {
        // «Не прочитали» обязано отличаться от «пусто»: пустой список без причины
        // читается как «в RAM ничего нет».
        sink.push(
            vec![
                "tmpfs".to_string(),
                t!("нет данных").to_string(),
                String::new(),
                format!("{}: {err}", t!("список не прочитан")),
            ],
            Tone::Blind,
            DuRow::Note(err.clone()),
        );
    }
    if b.on_fs_list() {
        if b.roots.is_empty() && b.roots_err.is_none() {
            sink.push(
                vec![
                    "tmpfs".to_string(),
                    String::new(),
                    String::new(),
                    t!("ни одной volatile-ФС: в RAM хранится только SysV shm").to_string(),
                ],
                Tone::Ok,
                DuRow::Note(t!("ни одной volatile-ФС: в RAM хранится только SysV shm").to_owned()),
            );
        }
        for r in &b.roots {
            let mut note = Vec::new();
            if let Some(total) = r.total_kb {
                note.push(format!("{} {}", t!("всего"), hum_u(total)));
            }
            note.push(format!("dev {}", r.dev));
            if !r.also.is_empty() {
                // Те же данные в другой точке — не ещё одна память, и обязаны быть
                // названы, а не плодить строки в сумме.
                note.push(format!("⧉ {}", r.also.join(", ")));
            }
            if let Some(why) = &r.unreadable {
                note.push(why.clone());
            }
            sink.push(
                vec![
                    format!("tmpfs {}", r.mountpoint),
                    hum(r.used_kb),
                    String::new(),
                    note.join(" · "),
                ],
                if r.unreadable.is_some() {
                    Tone::Blind
                } else {
                    Tone::Ok
                },
                DuRow::Fs {
                    mountpoint: r.mountpoint.clone(),
                },
            );
        }
        if b.at == du::Place::Ours {
            sysv_rows(&mut |cells, tone, row| sink.push(cells, tone, row), s);
        }
        return DuTable {
            grid: sink.g,
            rows: sink.rows,
        };
    }

    // Внутри дерева: сначала строка «где мы», чтобы занятость ФС была видна рядом
    // с суммой детей — это независимая проверка одной и той же величины.
    let current = b.current().unwrap_or("/").to_owned();
    let mut here = vec![current.clone()];
    if let Some(r) = b.root() {
        here.push(format!("{} {}", t!("занято"), hum(r.used_kb)));
        if let Some(total) = r.total_kb {
            here.push(format!("{} {}", t!("всего"), hum_u(total)));
        }
        here.push(format!("dev {}", r.dev));
    }
    here.push(t!("дерево переснимается по e").to_owned());
    sink.push(
        vec![
            here.join(" · "),
            String::new(),
            String::new(),
            String::new(),
        ],
        Tone::Muted,
        DuRow::Here {
            path: current.clone(),
        },
    );
    let Some(scan) = &b.scan else {
        sink.push(
            vec![
                t!("дерево не снято").to_string(),
                String::new(),
                String::new(),
                t!("e — переснять").to_string(),
            ],
            Tone::Blind,
            DuRow::Note(t!("дерево не снято").to_owned()),
        );
        return DuTable {
            grid: sink.g,
            rows: sink.rows,
        };
    };
    if let Some(err) = &scan.err {
        // Отказ словами и рядом с тем путём, на который нажали.
        sink.push(
            vec![
                t!("отказ").to_string(),
                String::new(),
                String::new(),
                err.clone(),
            ],
            Tone::Bad,
            DuRow::Note(format!("{current}: {err}")),
        );
        return DuTable {
            grid: sink.g,
            rows: sink.rows,
        };
    }
    sink.push(
        vec![
            "↑ ..".into(),
            String::new(),
            String::new(),
            if b.path.is_none() {
                t!("список filesystem'ов").to_string()
            } else {
                t!("наверх").to_string()
            },
        ],
        Tone::Muted,
        DuRow::Up,
    );
    let mut shown = 0u64;
    for e in &scan.entries {
        let mark = match e.kind {
            du::Kind::Dir => "/",
            du::Kind::Symlink => "@",
            du::Kind::Special => "!",
            du::Kind::File => "",
        };
        let held = if e.floor {
            format!("{} {}", t!("минимум"), hum_u(e.hold_kb))
        } else {
            hum_u(e.hold_kb)
        };
        let mut note = Vec::new();
        if let Some(n) = e.entries {
            note.push(tn3!("{} запись", "{} записи", "{} записей", n, n).to_owned());
        }
        if e.foreign {
            note.push(t!("чужая ФС — не наша RAM и не наша ответственность").to_owned());
        }
        if let Some(why) = &e.denied {
            note.push(why.clone());
        }
        let row = if e.dir() {
            DuRow::Dir {
                inner: e.inner.clone(),
                floor: e.floor,
                stable: e.stable,
            }
        } else if e.kind == du::Kind::File {
            DuRow::File {
                inner: e.inner.clone(),
                stable: e.stable,
            }
        } else {
            DuRow::Leaf {
                inner: e.inner.clone(),
                kind: match e.kind {
                    du::Kind::Symlink => "ссылка",
                    _ => "особый файл",
                },
                stable: e.stable,
            }
        };
        let tone = if e.denied.is_some() || e.foreign {
            Tone::Blind
        } else if e.floor {
            Tone::Warn
        } else {
            Tone::Text
        };
        shown = shown.saturating_add(e.hold_kb);
        sink.push(
            vec![
                format!("{}{}", e.name, mark),
                held,
                hum_u(e.apparent_kb),
                note.join(" · "),
            ],
            tone,
            row,
        );
    }
    if scan.entries.is_empty() {
        // Пустой каталог — измеренный ноль, и он обязан выглядеть иначе, чем
        // «не прочитали» выше.
        sink.push(
            vec![
                t!("пусто").to_string(),
                String::new(),
                String::new(),
                t!("в каталоге нет записей").to_string(),
            ],
            Tone::Ok,
            DuRow::Note(t!("в каталоге нет записей").to_owned()),
        );
    }
    if scan.truncated {
        sink.push(
            vec![
                t!("обход срезан").to_string(),
                String::new(),
                String::new(),
                t!(
                    "бюджет обхода {} узлов исчерпан — суммы ниже по дереву указаны как «не меньше» и список неполон",
                    scan.visited.max(1)
                )
                .to_owned(),
            ],
            Tone::Warn,
            DuRow::Note(t!("обход срезан").to_owned()),
        );
    }
    if scan.denied > 0 {
        sink.push(
            vec![
                t!("не прочитано").to_string(),
                String::new(),
                String::new(),
                tn3!(
                    "{} каталог недоступен — его содержимое в сумму не вошло",
                    "{} каталога недоступно — их содержимое в сумму не вошло",
                    "{} каталогов недоступно — их содержимое в сумму не вошло",
                    scan.denied,
                    scan.denied
                )
                .to_owned(),
            ],
            Tone::Blind,
            DuRow::Note(t!("не прочитано").to_owned()),
        );
    }
    if scan.foreign > 0 {
        sink.push(
            vec![
                t!("чужие ФС").to_string(),
                String::new(),
                String::new(),
                tn3!(
                    "{} вложенное монтирование другой filesystem'ы не считалось и не удаляется",
                    "{} вложенных монтирования другой filesystem'ы не считалось и не удаляется",
                    "{} вложенных монтирований другой filesystem'ы не считалось и не удаляется",
                    scan.foreign,
                    scan.foreign
                )
                .to_owned(),
            ],
            Tone::Muted,
            DuRow::Note(t!("чужие ФС").to_owned()),
        );
    }
    if let Some(used) = b.root().and_then(|r| r.used_kb) {
        if shown > used {
            sink.push(
                vec![
                    t!("сумма расходится с filesystem'ой").to_string(),
                    hum_u(shown),
                    hum_u(used),
                    t!("сумма верхнего уровня больше занятого сейчас: дерево старше измерения — e переснимет его").to_owned(),
                ],
                Tone::Warn,
                DuRow::Note(t!("сумма расходится с filesystem'ой").to_owned()),
            );
        }
    }
    DuTable {
        grid: sink.g,
        rows: sink.rows,
    }
}

/// Подробности ряда: чем отличается RAM от длины, почему сумма «не меньше», что
/// именно сделает удаление и чем отличается путь в чужом namespace.
pub fn du_detail(b: &du::Browser, row: &DuRow) -> Vec<Toned> {
    let mut out: Vec<Toned> = Vec::new();
    let at = b.at;
    match row {
        DuRow::Note(text) => {
            out.push(Toned::new(format!("· {text}"), Tone::Text));
            out.push(Toned::new(
                t!("служебная строка: удалять нечего").to_owned(),
                Tone::Text,
            ));
        }
        DuRow::Up => out.push(Toned::new(
            t!("Enter — наверх; там курсор встанет туда же, где стоял").to_owned(),
            Tone::Text,
        )),
        DuRow::Here { path } => {
            out.push(Toned::new(path.clone(), Tone::Text));
            out.push(Toned::new(
                t!("ряд называет место, где мы сейчас: удаляют узлы под ним, сама строка не удаляется").to_owned(),
                Tone::Text,
            ));
        }
        DuRow::Shm { shmid } => {
            out.push(Toned::new(format!("SysV #{shmid}"), Tone::Text));
        }
        DuRow::Fs { mountpoint } => {
            out.push(Toned::new(mountpoint.clone(), Tone::Text));
            out.push(Toned::new(
                t!("Enter — войти в дерево; удаляем файлы, а не filesystem целиком").to_owned(),
                Tone::Text,
            ));
            if let Some(r) = b.roots.iter().find(|r| &r.mountpoint == mountpoint) {
                if !r.also.is_empty() {
                    out.push(Toned::new(
                        format!(
                            "{}: {}",
                            t!("те же данные смонтированы здесь"),
                            r.also.join(", ")
                        ),
                        Tone::Text,
                    ));
                    out.push(Toned::new(t!(
                        "одна tmpfs в двух точках — одна память; строка одна, и сумма от этого не меняется"
                    ).to_owned(), Tone::Muted));
                }
                if let Some(why) = &r.unreadable {
                    out.push(Toned::new(
                        format!("{}: {why}", t!("не измерено")),
                        Tone::Text,
                    ));
                }
            }
        }
        DuRow::Dir {
            inner,
            floor,
            stable,
        } => {
            out.push(Toned::new(inner.clone(), Tone::Text));
            if *floor {
                out.push(Toned::new(
                    t!(
                    "сумма «не меньше»: обход был срезан бюджетом или внутрь чего-то не пустили"
                )
                    .to_owned(),
                    Tone::Text,
                ));
            }
            out.push(Toned::new(t!(
                "каталог: c удалит его целиком со содержимым — обход при удалении идёт заново, и если дерево не влезает в бюджет, удаление отказывается словами"
            ).to_owned(), Tone::Text));
            out.push(Toned::new(
                format!("dev {} · inode {}", stable.dev, stable.ino),
                Tone::Muted,
            ));
        }
        DuRow::File { inner, stable } => {
            out.push(Toned::new(inner.clone(), Tone::Text));
            out.push(Toned::new(t!(
                "в RAM — занятые блоки; длина — размер файла. Дырявый или выгруженный файл держит 0 при немалой длине"
            ).to_owned(), Tone::Text));
            out.push(Toned::new(
                format!("dev {} · inode {}", stable.dev, stable.ino),
                Tone::Muted,
            ));
        }
        DuRow::Leaf { inner, kind, .. } => {
            out.push(Toned::new(inner.clone(), Tone::Text));
            out.push(Toned::new(
                t!("особый файл: удаляется сам узел, куда он ведёт — не трогаем").to_owned(),
                Tone::Text,
            ));
            out.push(Toned::new((*kind).to_owned(), Tone::Muted));
        }
    }
    if let Some(path) = row.path() {
        // Метка обязана соответствовать удару: removal дают только узлы — файл,
        // каталог, особый файл. Ряд filesystem'ы и ряд «где мы» называют место, а
        // не цель, и подписать их «удаляем по пути» значит пообещать удар, которого
        // ни одна клавиша по этому ряду не отдаст никогда.
        let target = matches!(
            row,
            DuRow::Dir { .. } | DuRow::File { .. } | DuRow::Leaf { .. }
        );
        if at.carrier().is_some() {
            // Тот же путь, что показан во вкладке, и то, по чему пойдёт unlink:
            // наружу он собирается через `/proc/<pid>/root`.
            let label = if target {
                t!("удаляем по пути")
            } else {
                t!("путь наружу")
            };
            out.push(Toned::new(
                format!("{label}: {}", at.outer(path)),
                Tone::Muted,
            ));
            out.push(Toned::new(
                t!("то же дерево, та же RAM — путь просто виден через /proc/<pid>/root").to_owned(),
                Tone::Muted,
            ));
        } else if target {
            // Без носителя путь и есть то, что видно в ряду, — дублировать его
            // отдельной строкой незачем.
            out.push(Toned::new(path.to_owned(), Tone::Muted));
        }
    }
    out
}

/// Ряды SysV shm: только для нашей плоскости. Возвращает текст ячеек, тон и ряд —
/// снова одним проходом, чтобы курсор и цель не разъехались.
fn sysv_rows(push: &mut dyn FnMut(Vec<String>, Tone, DuRow), s: &Snapshot) {
    if s.owners.sysv_unavailable {
        push(
            vec![
                "SysV shm".into(),
                t!("нет данных").into(),
                String::new(),
                t!("/proc/sysvipc/shm недоступен").into(),
            ],
            Tone::Blind,
            DuRow::Note(t!("/proc/sysvipc/shm недоступен").to_owned()),
        );
    } else if s.owners.sysv.is_empty() {
        push(
            vec![
                "SysV shm".into(),
                "0".into(),
                String::new(),
                t!("сегментов нет").into(),
            ],
            Tone::Ok,
            DuRow::Note(t!("сегментов нет").to_owned()),
        );
    } else {
        let page_kb = crate::ledger::tmpfs::page_size_kb();
        for seg in &s.owners.sysv {
            push(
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
                DuRow::Shm { shmid: seg.shmid },
            );
        }
    }
}

/// Матрица возможностей: что доступно данному запуску, а что нет и почему.
pub fn cap_grid(s: &Snapshot) -> Grid {
    let a = &s.availability;
    let yes = |b: bool| {
        if b {
            t!("да").to_string()
        } else {
            t!("нет").to_string()
        }
    };
    // «нет» — это отказ в праве, а не нейтральный факт: он должен быть красным,
    // кроме euid, где сам по себе он ничего не значит (см. комментарий в строке).
    let verdict = |b: bool| if b { Tone::Ok } else { Tone::Bad };
    let mut g = Grid::new(&[t!("возможность"), t!("есть"), t!("комментарий")]);
    g.push(
        vec![
            "euid==0".into(),
            yes(a.euid_root),
            t!("сам по себе ничего не гарантирует").into(),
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
                t!("read-only: kill/лимиты недоступны").into()
            },
        ],
        verdict(a.cgroup_fs_writable),
    );
    g.push(
        vec![
            "cgroup.kill".into(),
            yes(a.cgroup_kill),
            t!("убийство невидимых в /proc").into(),
        ],
        verdict(a.cgroup_kill),
    );
    g.push(
        vec![
            "memory.reclaim".into(),
            yes(a.memory_reclaim),
            t!("принудительный возврат памяти").into(),
        ],
        verdict(a.memory_reclaim),
    );
    g.push(
        vec![
            "pidfd_send_signal".into(),
            yes(a.pidfd_signal),
            t!("удар по задаче, а не по номеру pid").into(),
        ],
        verdict(a.pidfd_signal),
    );
    g.push(
        vec![
            t!("process_madvise (чужой mm)").into(),
            yes(a.madvise_remote),
            if a.madvise_remote {
                t!("мягкие ступени o/p открыты").into()
            } else {
                t!("нужен CAP_SYS_NICE в init user namespace").into()
            },
        ],
        verdict(a.madvise_remote),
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
            t!("без него slab_detail пуст").into(),
        ],
        verdict(a.slabinfo_readable),
    );
    g.push(
        vec![
            "/proc/vmallocinfo".into(),
            yes(a.vmallocinfo_readable),
            t!("кандидат в unaccounted").into(),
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
                "держит {} · PSS {} · USS {} · RSS {} · swap {}",
                hum_u(p.held_kb().unwrap_or(0)),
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
            t!(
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

pub fn cgroup_detail(s: &Snapshot, sel: usize, tree: &Tree) -> Vec<Toned> {
    let cs = plane_cgroups(s, tree);
    let Some(c) = cs.get(sel) else {
        // За рядами дерева — слепые зоны: ряд за рядом, чтобы адресат был назван.
        if s.blind_spots.is_empty() {
            return vec![Toned::new("нет строки", Tone::Muted)];
        }
        let Some(b) = s.blind_spots.get(sel - cs.len()) else {
            return vec![Toned::new("нет строки", Tone::Muted)];
        };
        return ns_blind_detail(b);
    };
    let mut out = vec![Toned::new(c.path.clone(), Tone::Header)];
    if !c.has_current {
        let reason = c
            .mem_missing
            .map(cgroup::MemMissing::label)
            .unwrap_or("причина не определена");
        out.push(Toned::new(
            format!("memory.current нет: {reason}"),
            Tone::Blind,
        ));
        if let Some(p) = cgroup::parent_path(&c.path) {
            out.push(Toned::new(format!("родитель: {p}"), Tone::Muted));
        }
        out.push(Toned::new(
            "это не ноль: если контроллер не делегирован, память участников считается родителем и в балансе уже учтена",
            Tone::Muted,
        ));
        return out;
    }
    {
        out.push(Toned::new(
            t!(
                "поддерево {} · своё {} · depth {}",
                hum_u(c.current_kb),
                hum_u(c.own_kb),
                c.depth
            ),
            Tone::Text,
        ));
        out.push(Toned::new(
            t!(
                "  ↳ anon {} + file {} (из них shmem {}) + slab {} — всё это уже включает детей",
                hum_u(c.anon_kb),
                hum_u(c.file_kb),
                hum_u(c.shmem_kb),
                hum_u(c.slab_kb)
            ),
            Tone::Muted,
        ));
        if c.own_mismatch {
            out.push(Toned::new(
                "  ↳ дети весят больше, чем `current`: дерево изменилось между чтениями — колонка «своё» на этом уровне врёт",
                Tone::Warn,
            ));
        }
    }
    let shown = c.procs.len();
    out.push(Toned::new(
        t!(
            "участники: {} видно из нашего pid namespace, {} нарисованы нулём",
            shown,
            c.hidden_procs
        ),
        if c.hidden_procs > 0 {
            Tone::Blind
        } else {
            Tone::Text
        },
    ));
    for pid in c.procs.iter().take(12) {
        let name = s
            .owners
            .processes
            .iter()
            .find(|p| p.pid == *pid)
            .map(|p| p.name.as_str())
            .unwrap_or("?");
        out.push(Toned::new(format!("  · pid {pid} {name}"), Tone::Text));
    }
    if shown > 12 {
        out.push(Toned::new(format!("  · …ещё {}", shown - 12), Tone::Muted));
    }
    if c.hidden_procs > 0 {
        out.push(Toned::new(
            t!(
                "  ↳ {} процессов не видно в нашем /proc: ядро рисует в cgroup.procs нуль. Память этого cgroup измерена и в балансе учтена — потеряны не байты, а имена",
                c.hidden_procs
            ),
            Tone::Blind,
        ));
    }
    if c.shmem_kb > 0 {
        out.push(Toned::new(
            t!(
                "  ↳ shmem {} — файлы tmpfs этого контейнера; в нашем /proc/mounts их нет",
                hum_u(c.shmem_kb)
            ),
            Tone::Warn,
        ));
    }
    // Дерево в деталях. Свёрнутые дети иначе перестали бы быть видимыми вообще, а
    // «родителя нет в прочитанном дереве» — отдельное утверждение про наш горизонт,
    // не «ноль» и не «сирота».
    if !tree.flat {
        match cgroup::parent_path(&c.path) {
            Some(p) if !c.parent_exists => out.push(Toned::new(
                t!(
                    "выше нашего горизонта: {} не прочитан — память над нами считает невидимый предок",
                    p.replace(cgroup::MOUNT, "")
                ),
                Tone::Muted,
            )),
            Some(p) => out.push(Toned::new(
                format!("родитель: {}", p.replace(cgroup::MOUNT, "")),
                Tone::Muted,
            )),
            None => {}
        }
        let pre = format!("{}/", c.path);
        let kids: Vec<&cgroup::CgroupMem> = s
            .owners
            .cgroups
            .iter()
            .filter(|k| k.depth == c.depth + 1 && k.path.starts_with(&pre))
            .collect();
        let folded = tree.folded.contains(c.path.as_str());
        if kids.is_empty() {
            out.push(Toned::new("детей нет — это лист".to_string(), Tone::Muted));
        } else {
            let (away_n, away_own) = folded_away(s, &c.path);
            let hidden = if folded {
                format!(
                    " · узел свёрнут: скрыто {away_n} рядов, их «своё» {}",
                    hum_u(away_own)
                )
            } else {
                String::new()
            };
            out.push(Toned::new(
                format!("детей {}{hidden}", kids.len()),
                if folded { Tone::Warn } else { Tone::Muted },
            ));
            for k in kids.iter().take(10) {
                let (own, cur) = if k.has_current {
                    (hum_u(k.own_kb), hum_u(k.current_kb))
                } else {
                    ("?".into(), "?".into())
                };
                let frost = if k.frozen == Some(true) {
                    " · ❄"
                } else {
                    ""
                };
                out.push(Toned::new(
                    format!(
                        "  · {} — своё {own} · поддерево {cur}{frost}",
                        k.path.replace(cgroup::MOUNT, "")
                    ),
                    if k.has_current {
                        Tone::Text
                    } else {
                        Tone::Blind
                    },
                ));
            }
            if kids.len() > 10 {
                out.push(Toned::new(
                    format!("  · …ещё {}", kids.len() - 10),
                    Tone::Muted,
                ));
            }
        }
    }
    out
}

/// Drill-down слепой зоны: почему именно мы не можем её измерить и назвать.
fn ns_blind_detail(b: &cgroup::BlindSpot) -> Vec<Toned> {
    let mut out = vec![
        Toned::new(format!("СЛЕПАЯ ЗОНА · {}", b.reason.label()), Tone::Blind),
        Toned::new(
            t!(
                "{} proc · {} — оценка по процессам, измерить такой cgroup нечем",
                b.processes,
                if b.pss_kb == 0 && b.unmeasured > 0 {
                    t!("PSS неизвестен").into()
                } else {
                    format!("PSS {} минимум", hum_u(b.pss_kb))
                }
            ),
            Tone::Blind,
        ),
        Toned::new(
            t!(
                "из `{} proc` не прочитан `smaps_rollup` у {} — PSS их неизвестен, а не равен нулю",
                b.processes,
                b.unmeasured
            ),
            Tone::Muted,
        ),
    ];
    if b.drawn != b.path {
        out.push(Toned::new(
            t!(
                "процессы рисуют себе `{}` — путь от корня их cgroup namespace",
                b.drawn
            ),
            Tone::Muted,
        ));
        out.push(Toned::new(
            format!("от нашего якоря это разворачивается в {}", b.path),
            Tone::Muted,
        ));
    } else {
        out.push(Toned::new(
            format!("путь как нарисован: {}", b.path),
            Tone::Muted,
        ));
    }
    if b.deleted {
        out.push(Toned::new(
            "cgroup удалён: dentry нет, память держат процессы. В `du` и в дереве их нет вовсе",
            Tone::Bad,
        ));
    }
    out.push(Toned::new(
        "действия на слепой зоне нет: ни файла `cgroup.kill`, ни `memory.reclaim`. Удар только по процессам (плоскость «процессы»)",
        Tone::Muted,
    ));
    out
}

/// Drill-down домена namespace: чем именно он отличается от нашего мира.
pub fn ns_detail(
    s: &Snapshot,
    sel: usize,
    inside: Option<&crate::ledger::inside::Inside>,
) -> Vec<Toned> {
    let Some(d) = s.namespaces.domains.get(sel) else {
        return vec![Toned::new(
            if s.namespaces.unreadable > 0 {
                "ряд за доменами — процессы с нечитаемым namespace: ни домена, ни удара"
            } else {
                "нет строки"
            },
            Tone::Muted,
        )];
    };
    let mut out = vec![
        Toned::new(
            t!(
                "{}домен {} процессов · лидер pid {} ({}) · uid {}",
                if d.ours { "НАШ " } else { "" },
                d.processes,
                d.leader,
                d.leader_name,
                d.uid
            ),
            if d.ours { Tone::Ok } else { Tone::Header },
        ),
        Toned::new(
            t!(
                "PSS {} — это разрез по видимости, второе слагаемое баланса из него не делается",
                hum_u(d.pss_kb)
            ),
            Tone::Muted,
        ),
        Toned::new(
            t!(
                "держит {} — PSS участников плюс RAM его tmpfs; shmem посчитан дважды, поэтому и это не слагаемое баланса",
                if d.held_is_floor() {
                    format!("{} {}", hum_u(d.held_kb()), t!("минимум"))
                } else {
                    hum_u(d.held_kb())
                }
            ),
            Tone::Text,
        ),
        Toned::new(
            match &d.tmpfs_err {
                Some(e) => t!("tmpfs не прочитана ({})", e),
                None => t!(
                    "tmpfs внутри: {} уникальных суперблоков, занято {}{}",
                    d.tmpfs_mounts,
                    hum_u(d.tmpfs_kb.unwrap_or(0)),
                    if d.tmpfs_blind > 0 {
                        // Часть суперблоков не отдала `statvfs`: цифра — нижняя граница.
                        format!(", {} не измерено", d.tmpfs_blind)
                    } else {
                        String::new()
                    }
                ),
            },
            if d.tmpfs_err.is_some() {
                Tone::Blind
            } else {
                Tone::Text
            },
        ),
        Toned::new(
            t!(
                "память charge'ится в {} — за изоляцию отвечает не cgroup",
                match &d.cgroup {
                    Some(c) => c.clone(),
                    None => "cgroup, которого мы не видим в cgroup.procs".into(),
                }
            ),
            Tone::Text,
        ),
    ];
    if d.differs.is_empty() {
        out.push(Toned::new(
            "namespace совпадает с нашим: изоляции нет, различаются только cgroup",
            Tone::Ok,
        ));
    } else {
        out.push(Toned::new(
            format!("отличается от нашего по: {}", d.differs.join(", ")),
            Tone::Warn,
        ));
        for &(kind, ino) in &d.handles {
            match namespaces::inode(&s.namespaces.ours, kind) {
                Some(our) if our != ino => out.push(Toned::new(
                    format!("  · {kind}: наш [{our}] ≠ [{ino}]"),
                    Tone::Warn,
                )),
                Some(_) => out.push(Toned::new(
                    format!("  · {kind}: [{ino}] общий"),
                    Tone::Muted,
                )),
                None => out.push(Toned::new(format!("  · {kind}: [{ino}]"), Tone::Muted)),
            }
        }
    }
    match inside.filter(|i| i.leader == d.leader) {
        Some(i) => out.extend(inside_lines(i)),
        None => {
            for pid in d.pids.iter().take(16) {
                let name = s
                    .owners
                    .processes
                    .iter()
                    .find(|p| p.pid == *pid)
                    .map(|p| p.name.as_str())
                    .unwrap_or("?");
                out.push(Toned::new(format!("  · pid {pid} {name}"), Tone::Text));
            }
            if d.pids.len() > 16 {
                out.push(Toned::new(
                    format!("  · …ещё {}", d.pids.len() - 16),
                    Tone::Muted,
                ));
            }
            out.push(Toned::new(
                "`e` — заглянуть внутрь: внутренние pid, монтирования и tmpfs этого домена",
                Tone::Muted,
            ));
        }
    }
    out.push(Toned::new(
        "удара по домену нет: namespace нельзя ни убить, ни почистить — только его процессы и cgroup",
        Tone::Muted,
    ));
    out
}

/// Что видно внутри домена, если заглянуть через `/proc` (клавиша `e`).
///
/// Отрисовка ровно того, что измерил `ledger::inside`: никакого «0» на месте отказа —
/// `mounts_err`, `pids_err` и `unreadable` выходят отдельными строками, потому что
/// пустой список маунтов при прочитанном с ошибкой `mountinfo` означал бы «внутри
/// чисто», чего мы не знаем.
pub fn inside_lines(i: &crate::ledger::inside::Inside) -> Vec<Toned> {
    let mut out = vec![Toned::new(
        format!("внутри домена (через /proc/{} , без setns)", i.leader),
        Tone::Header,
    )];
    out.push(Toned::new(
        "цифры сняты по нажатию `e`: live-обновление их не трогает, нажмите заново",
        Tone::Muted,
    ));
    // Участники: наш номер и тот, что процесс видит сам.
    if i.pids.is_empty() {
        out.push(Toned::new(
            t!(
                "участники: {} прочитано, {} — ни одного внутреннего номера не видно",
                i.pids.len(),
                i.probed
            ),
            Tone::Blind,
        ));
    } else {
        out.push(Toned::new(
            t!(
                "участники: {} прочитано из {} · {}",
                i.pids.len(),
                i.probed,
                if i.own_pid_ns {
                    "pid namespace наш — внутренние номера совпадают с нашими"
                } else {
                    "свой pid namespace: ниже «внутри» — как процесс называет сам себя"
                }
            ),
            Tone::Text,
        ));
        for p in i.pids.iter().take(16) {
            let inner = match p.inner {
                Some(_) if i.own_pid_ns || p.levels <= 1 => String::new(),
                Some(n) => format!(" → внутри {n}"),
                None => " → внутри ?".to_string(),
            };
            let levels = if p.levels > 2 {
                format!(" · вложенность pid ns {}", p.levels)
            } else {
                String::new()
            };
            let mem = match p.pss_kb {
                Some(kb) => hum_u(kb),
                None => "PSS не измерено".into(),
            };
            out.push(Toned::new(
                format!("  · pid {}{}{} {} · {mem}", p.outer, inner, levels, p.name),
                Tone::Text,
            ));
        }
        if i.pids.len() > 16 {
            out.push(Toned::new(
                format!("  · …ещё {}", i.pids.len() - 16),
                Tone::Muted,
            ));
        }
    }
    if let Some(e) = &i.pids_err {
        out.push(Toned::new(
            format!("  ! {e}: этих процессов внутри не видно, их память всё равно в итоге"),
            Tone::Warn,
        ));
    }
    // Монтирования.
    match &i.mounts_err {
        Some(e) => out.push(Toned::new(
            format!("монтирования: не прочитаны ({e}) — «внутри чисто» из этого не следует"),
            Tone::Bad,
        )),
        None => {
            let same = i.volatile_mounts.saturating_sub(i.tmpfs.len());
            out.push(Toned::new(
                t!(
                    "монтирования: {} · tmpfs/ramfs {} — только они держат RAM",
                    i.mounts.len(),
                    i.volatile_mounts
                ),
                Tone::Text,
            ));
            if same > 0 {
                // Отдельной строкой, а не хвостом: хвост съедает ширина панели, а это
                // ровно то, что не даёт перевести список маунтов в сумму.
                out.push(Toned::new(
                    t!(
                        "разных ФС {} · {} точек повторяют их — память учтена один раз",
                        i.tmpfs.len(),
                        same
                    ),
                    Tone::Muted,
                ));
            }
        }
    }
    if !i.tmpfs.is_empty() {
        // Точки монтирования перечисляем здесь: это объясняет, сколько RAM держит
        // домен и чего мы не прочитали. Плоский список *файлов* убран — его считает
        // обходчик на своей вкладке, а второй список рисовал бы вдвое меньше правды.
        out.push(Toned::new(
            t!("tmpfs внутри домена: {}", i.tmpfs.len()),
            Tone::Text,
        ));
        for t in &i.tmpfs {
            let used = match (t.used_kb, t.total_kb) {
                (Some(u), Some(total)) => {
                    format!("{} {} из {}", t!("занято"), hum_u(u), hum_u(total))
                }
                _ => t!("занято: statvfs не дал — это не ноль").to_owned(),
            };
            let mut line = format!(
                "  · {}{} [{}] — {used}",
                t.mountpoint,
                if t.also.is_empty() {
                    String::new()
                } else {
                    format!(" +{}", t.also.len())
                },
                t.dev,
            );
            if let Some(why) = &t.unreadable {
                line.push_str(&format!(" · {why}"));
            }
            out.push(Toned::new(
                line,
                if t.unreadable.is_some() {
                    Tone::Blind
                } else if t.used_kb.unwrap_or(0) > 0 {
                    Tone::Warn
                } else {
                    Tone::Text
                },
            ));
            if !t.also.is_empty() {
                let shown = t
                    .also
                    .iter()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                let rest = t.also.len().saturating_sub(4);
                let more = if rest > 0 {
                    format!(" +{rest}")
                } else {
                    String::new()
                };
                out.push(Toned::new(
                    format!("      {}: {shown}{more}", t!("та же ФС в других точках")),
                    Tone::Muted,
                ));
            }
        }
        out.push(Toned::new(
            t!("деревья этих tmpfs — на вкладке «tmpfs внутри домена» (`Tab`): занято по узлам, удаление с того же ряда"),
            Tone::Muted,
        ));
    }
    if let Some(e) = &i.root_err {
        out.push(Toned::new(
            format!(
                "  ! {} ({e})",
                t!("корень его mount namespace читается не целиком")
            ),
            Tone::Warn,
        ));
    }
    out.push(Toned::new(
        t!("удалять файлы tmpfs отсюда — путь через /proc/<pid>/root: то же самое дерево, тот же RAM"),
        Tone::Muted,
    ));
    out
}

/// Вкладка окна «внутри домена». Две, потому что содержимое чужого namespace живёт
/// ровно в двух местах: задачи и tmpfs. Всё остальное в нём — диска или ядра.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsideTab {
    Pids,
    Tmpfs,
}

impl InsideTab {
    pub const ALL: [InsideTab; 2] = [InsideTab::Pids, InsideTab::Tmpfs];

    pub fn title(self) -> &'static str {
        match self {
            InsideTab::Pids => "процессы домена",
            InsideTab::Tmpfs => "tmpfs внутри домена",
        }
    }

    /// Подсказка ступеней вкладки — те же клавиши, что на соответствующей плоскости,
    /// и только они: над файлом tmpfs нет ни стопа, ни заморозки.
    pub fn steps_hint(self) -> &'static str {
        match self {
            InsideTab::Pids => "s стоп · o остудить · p выгрузить · c убить",
            InsideTab::Tmpfs => du_steps(),
        }
    }

    pub fn shifted(self, delta: isize) -> InsideTab {
        let n = Self::ALL.len() as isize;
        let i = Self::ALL.iter().position(|t| *t == self).unwrap_or(0) as isize;
        Self::ALL[(((i + delta) % n) + n) as usize % Self::ALL.len()]
    }
}

/// Ряд окна домена: **и** клетки сетки, **и** то, что этот ряд адресует.
///
/// Смысл в одном проходе: курсор итерирован по позициям в сетке, поэтому список
/// адресатов обязан идти ряд в ряд с рядами. Раздельные конструкторы рано или поздно
/// разъехались бы — и подсветка показала бы не тот объект, по которому прилетело.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsideRow {
    /// Задача: управляем **нашим** номером (внутренний чужому сигналу не годится).
    Pid(u32),
    /// Ряд есть, действия нет: заголовок раздела, «показаны не все», не-файл,
    /// недоступный каталог. Отдельный вариант, а не `None`: ряд обязан остаться в
    /// общем списке, иначе следующие за ним съедут.
    Note,
}

/// Сетка окна и её адресаты.
pub struct InsideTable {
    pub grid: Grid,
    pub rows: Vec<InsideRow>,
}

impl InsideTable {
    fn push(&mut self, cells: Vec<String>, tone: Tone, row: InsideRow) {
        self.grid.push(cells, tone);
        self.rows.push(row);
    }
}

/// Порядок участников домена: по памяти, неизмеренное — вниз (его нельзя ставить
/// выше измеренного: «не знаю» не бывает больше, чем «знаю»).
fn inner_pids_sorted(i: &Inside) -> Vec<&crate::ledger::inside::InnerPid> {
    let mut v: Vec<_> = i.pids.iter().collect();
    v.sort_by(|a, b| {
        b.pss_kb
            .unwrap_or(0)
            .cmp(&a.pss_kb.unwrap_or(0))
            .then_with(|| a.outer.cmp(&b.outer))
    });
    v
}

/// Таблица вкладки «процессы домена». Вкладку tmpfs рисует `du_table` — та же
/// функция, что рисует плоскость `tmpfs+shm`; различается только `Place`.
pub fn inside_table(i: &Inside) -> InsideTable {
    let mut t = InsideTable {
        grid: Grid::new(&[t!("pid наш"), t!("внутри"), "pid ns", "PSS", t!("имя")]),
        rows: Vec::new(),
    };
    {
        let pids = inner_pids_sorted(i);
        if pids.is_empty() {
            t.push(
                vec![
                    match &i.pids_err {
                        Some(e) => format!("ни одного участника не прочитано ({e})"),
                        None => {
                            format!("ни одного участника не прочитано: пробовали {}", i.probed)
                        }
                    },
                    String::new(),
                    String::new(),
                    String::new(),
                ],
                Tone::Blind,
                InsideRow::Note,
            );
            return t;
        }
        for p in pids {
            // Внутренний номер показываем только там, где он отличается: своя
            // pid namespace (один уровень в цепочке) даёт две одинаковые колонки,
            // и глаз ищет разницу, которой нет. Мерить уровнем, а не совпадением
            // чисел: вложенный namespace может случайно дать тот же номер, и тогда
            // «тот же» стало бы утверждением про namespace, а не про число.
            let inner = match p.inner {
                Some(_) if p.levels <= 1 => "тот же".into(),
                Some(n) => n.to_string(),
                None => "?".into(),
            };
            let levels = if p.levels == 0 {
                "?".into()
            } else if p.levels == 1 {
                "—".into()
            } else {
                format!("{}", p.levels - 1)
            };
            let tone = match p.pss_kb {
                Some(kb) if kb > 0 => Tone::Text,
                Some(_) => Tone::Muted,
                None => Tone::Unaccounted,
            };
            t.push(
                vec![
                    p.outer.to_string(),
                    inner,
                    levels,
                    hum(p.pss_kb),
                    p.name.clone(),
                ],
                tone,
                InsideRow::Pid(p.outer),
            );
        }
        if let Some(e) = &i.pids_err {
            t.push(
                vec![
                    format!("прочитано {} из {} · {e}", i.pids.len(), i.probed),
                    String::new(),
                    String::new(),
                    String::new(),
                ],
                Tone::Warn,
                InsideRow::Note,
            );
        }
    }
    t
}

/// Подробности ряда окна. Отвечает на то, что ряд **не** показал: почему номер
/// внутренний, почему размер «?», что именно unlink сделает с файлом.
///
/// `through` — pid, через который пойдёт удар (участник домена, не обязательно лидер):
/// показываем ровно тот путь, по которому пойдёт запись, а не «примерно такой».
pub fn inside_row_detail(i: &Inside, row: &InsideRow) -> Vec<Toned> {
    let mut out = Vec::new();
    match row {
        InsideRow::Note => {
            out.push(Toned::new(
                "служебный ряд: удар по нему не направлен ни на что",
                Tone::Muted,
            ));
            if let Some(e) = &i.pids_err {
                out.push(Toned::new(format!("не прочитано: {e}"), Tone::Warn));
            }
        }
        InsideRow::Pid(pid) => {
            let Some(p) = i.pids.iter().find(|p| p.outer == *pid) else {
                return vec![Toned::new("ряд исчез из замера", Tone::Warn)];
            };
            out.push(Toned::new(
                format!(
                    "pid {pid} · {}",
                    if p.name.is_empty() { "?" } else { &p.name }
                ),
                Tone::Header,
            ));
            out.push(Toned::new(
                format!(
                    "наш номер {pid}{}",
                    match (p.inner, p.levels) {
                        // Уровень цепочки, а не совпадение чисел: тот же номер в
                        // вложенном namespace — совпадение, а не «своего нет».
                        (Some(_), 0..=1) => " — своего pid namespace нет, номер наш".into(),
                        (Some(n), _) => format!(" · сам он себя видит как {n}"),
                        (None, _) => " · внутренний номер не прочитан".into(),
                    }
                ),
                Tone::Text,
            ));
            out.push(Toned::new(
                "сигнал идёт **нашим** номером: внутренний pid цели ничего не значит \
                 для kill — он имеет смысл только внутри её namespace",
                Tone::Muted,
            ));
            out.push(Toned::new(
                match p.pss_kb {
                    Some(kb) => format!(
                        "PSS {} — из нашего снимка, тот же источник, что и всюду",
                        hum_u(kb)
                    ),
                    None => "PSS не измерен: smaps_rollup не отдан. Это не ноль".into(),
                },
                if p.pss_kb.is_some() {
                    Tone::Text
                } else {
                    Tone::Unaccounted
                },
            ));
            if p.levels > 2 {
                out.push(Toned::new(
                    t!(
                        "вложенность pid namespace {}: задача сидит глубже одного уровня",
                        p.levels - 1
                    ),
                    Tone::Muted,
                ));
            }
            out.push(Toned::new(
                "ступени: s стоп · o остудить · p выгрузить · c убить. Всё через dry-run, \
                 если он включён",
                Tone::Muted,
            ));
        }
    }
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
            t!("срез: пересекается с другими строками, в «посчитано» не входит").to_string()
        } else {
            t!("слагаемое модели: входит в «посчитано»").to_string()
        },
        Tone::Muted,
    ));
    if gap {
        out.push(Toned::new("  ↳ ядро не объясняет эти байты ни одним полем meminfo: сюда попадают резервы драйверов, gpu/mdev, неучтённый slab и дырки модели", Tone::Unaccounted));
        if !s.balance.missing_fields.is_empty() {
            out.push(Toned::new(
                t!(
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
                t!("ограничений нет").to_string()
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

/// Процессы по убыванию реально удерживаемого (PSS + swap, см. `ProcMem::held_kb`) —
/// общий порядок для сетки, drill-down и целей; расходиться они не имеют права, иначе
/// `i` и удар назовут не тот pid. Ничего не держит — в список не попадает; нечем
/// измерить — уходит в названный хвост. Оба исхода видно на экране.
pub fn ranked_processes(s: &Snapshot) -> Vec<&crate::ledger::processes::ProcMem> {
    let mut v: Vec<_> = s
        .owners
        .processes
        .iter()
        .filter(|p| p.held_kb().unwrap_or(0) > 0)
        .collect();
    v.sort_by(|a, b| {
        a.held_kb()
            .unwrap_or(0)
            .cmp(&b.held_kb().unwrap_or(0))
            .reverse()
            .then_with(|| b.pss_kb.cmp(&a.pss_kb))
            .then_with(|| a.pid.cmp(&b.pid))
    });
    v
}

/// Как показывать cgroup-плоскость. Живёт в `App` и передаётся всем, кто переводит
/// номер ряда в адресат: разойдутся порядок грида и порядок целей — «c» ударит не по
/// тому cgroup, и молча.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    /// `true` — плоский список по убыванию «своего» (по умолчанию). `false` — дерево:
    /// отступ по глубине, родитель раньше ребёнка, свёрнутые ветки скрыты.
    pub flat: bool,
    /// Полные пути свёрнутых узлов (как в `CgroupMem.path`).
    pub folded: std::collections::BTreeSet<String>,
}

impl Default for Tree {
    /// Плоский список: на живом хосте дерево — это прокрутка, а вопрос всегда один —
    /// «кто держит память». Форма иерархии никуда не делась, она под `v`.
    fn default() -> Self {
        Self {
            flat: true,
            folded: std::collections::BTreeSet::new(),
        }
    }
}

impl Tree {
    /// Свернуть/развернуть узел. Возвращает `true`, если состояние изменилось.
    /// Сворачивать нечего, когда родителя нет в прочитанном дереве: выше нашего
    /// cgroup namespace, и `memory.current` невидимого предка содержит нас целиком.
    pub fn toggle(&mut self, path: &str, foldable: bool) -> bool {
        if !foldable {
            return false;
        }
        if !self.folded.remove(path) {
            self.folded.insert(path.to_string());
        }
        true
    }
}

/// Ряды плоскости cgroup: без корня — его память равна сумме детей и второе
/// «максимум» только маскировало бы настоящего владельца.
///
/// По умолчанию — плоский список по убыванию «своего»: `own_kb` отвечает на вопрос
/// «сколько узел держит сам» и только она складывается (колонка «своё» и итог считают
/// её). `current` для порядка не годится: он иерархичен, и первыми строками списка
/// оказались бы родители, чья цифра уже содержит детей, показанных ниже.
///
/// В дереве порядок — обход (родитель раньше детей), а отступ рисует `depth`.
pub fn plane_cgroups<'a>(s: &'a Snapshot, tree: &Tree) -> Vec<&'a cgroup::CgroupMem> {
    let mut rows: Vec<&'a cgroup::CgroupMem> =
        s.owners.cgroups.iter().filter(|c| c.depth > 0).collect();
    if tree.flat {
        rows.sort_by(|a, b| match (held_kb(a), held_kb(b)) {
            (Some(x), Some(y)) => y.cmp(&x).then_with(|| a.path.cmp(&b.path)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => tail_rank(a)
                .cmp(&tail_rank(b))
                .then_with(|| a.path.cmp(&b.path)),
        });
        return rows;
    }
    if !tree.folded.is_empty() {
        rows.retain(|c| !hidden_by(&tree.folded, &c.path));
    }
    rows
}

/// Чем измерить «реально занятое». `own_mismatch` — это `own_kb`, срезанное до нуля,
/// потому что дети перевесили `current` предка; рядить такой узел по нулю — значит
/// выдать расход за пустоту. У `has_current == false` та же природа: причина живёт в
/// [`cgroup::MemMissing`] и обязана остаться причиной, а не 0 байтами.
fn held_kb(c: &cgroup::CgroupMem) -> Option<u64> {
    (c.has_current && !c.own_mismatch).then_some(c.own_kb)
}

/// Порядок хвоста — среди рядов, которыми нечем измерить: сначала настоящие дыры
/// (нечитаемое и причина, не названная никем), затем то, что не измерено по устройству
/// cgroup v2 (неделегированный `memory`, корень без `memory.current`).
fn tail_rank(c: &cgroup::CgroupMem) -> u8 {
    if c.own_mismatch {
        1
    } else {
        match &c.mem_missing {
            Some(cgroup::MemMissing::NotDelegated) => 2,
            Some(cgroup::MemMissing::Root) => 3,
            _ => 0,
        }
    }
}

/// Скрыт ли узел за свёрнутой веткой. Совпадение обязательно по границе имени:
/// свёрнутый `/a/b` прячет `/a/b/c`, но не `/a/bc`.
fn hidden_by(folded: &std::collections::BTreeSet<String>, path: &str) -> bool {
    folded.iter().any(|f| {
        path.strip_prefix(f.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Что проглотило сворачивание: сколько рядов и сколько «своего». `own_kb` аддитивен
/// (в отличие от `current`), поэтому сумма честная — и показать её обязаны, иначе
/// свёрнутая ветка выглядит исчезнувшей.
fn folded_away(s: &Snapshot, path: &str) -> (usize, u64) {
    let pre = format!("{path}/");
    let mut n = 0usize;
    let mut own = 0u64;
    for c in s.owners.cgroups.iter() {
        if c.depth > 0 && c.path.starts_with(&pre) {
            n += 1;
            own = own.saturating_add(c.own_kb);
        }
    }
    (n, own)
}

/// Есть ли у узла дети в прочитанном дереве — единственный честный гейт для
/// сворачивания. `parent_exists` для этого не годится: он про предка, а сворачивать
/// лист — значит выдать «свёрнуто» там, где с глаз не ушло ничего.
pub fn has_children(s: &Snapshot, path: &str) -> bool {
    let pre = format!("{path}/");
    s.owners
        .cgroups
        .iter()
        .any(|c| c.depth > 0 && c.path.starts_with(&pre))
}

/// Пункт контекстного меню — ровно то же разрешение ряда, что и клавиша: меню
/// ничего не исполняет само, оно ведёт той же дорогой, что ведёт клавиша.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// Клавиша, которой это же действие делается с клавиатуры. Пусто — у действия
    /// клавиши нет (например «подробности» уже на экране).
    pub key: char,
    /// Что пункт обещает сделать.
    pub what: String,
    /// Ложь в тоне стоит дороже лжи в тексте: отказ тонирован иначе, чем удар.
    pub tone: Tone,
    /// Пункт отказывает: он показан и назван отказом, а не спрятан — иначе
    /// исчезнувшая ступень читалась бы как «такой ступени не бывает».
    pub dead: bool,
}

/// Контекстное меню ряда: заголовок обязан назвать ряд, иначе меню из одного
/// списка наложится на другой и удар уйдёт по не тому объекту.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    pub title: String,
    pub items: Vec<MenuItem>,
    pub sel: usize,
}

impl Menu {
    /// Наведение цикличное: меню может быть короче, чем один экран стрелок.
    pub fn shift(&mut self, delta: i32) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as i32;
        let cur = self.sel as i32;
        self.sel = (cur + delta).rem_euclid(n) as usize;
    }
}

/// Имя ступени по клавише — один источник и для меню, и для подсказки, и для
/// отказа «эта клавиша здесь ни при чём». Держим его здесь, а не в `Plane`:
/// подсказка, меню и отказ обязаны называть ряд одним словом.
pub fn step_name(key: char) -> Option<&'static str> {
    Some(match key {
        'c' => t!("разрушающая ступень"),
        's' => t!("стоп / продолжить"),
        'm' => t!("остудить (madvise)"),
        'p' => t!("выгрузить страницы"),
        'f' => t!("заморозить cgroup"),
        'h' => t!("потолок memory.high / удалить tmpfs"),
        'x' => t!("сжать (memory.reclaim)"),
        'o' => t!("свернуть поддерево"),
        'e' => t!("войти в namespace"),
        'v' => t!("вид cgroup"),
        _ => return None,
    })
}

/// Как напечатать клавишу пункта меню: управляющие клавиши называются словами,
/// а не печатаются в строку — возврат каретки в середине пункта это дырка в
/// экране, а не подсказка.
fn key_hint(key: char) -> String {
    match key {
        '\r' => "Enter".to_owned(),
        '\u{8}' => "Backspace".to_owned(),
        '\0' => String::new(),
        c => c.to_string(),
    }
}

/// Что здесь кликают мышью. Ряд и страница — чтобы удар не выбирал «индекс
/// строки кадра», который к адресуемому объекту отношения не имеет.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// Цифра плоскости в нижней строке.
    Plane(usize),
    /// Цифра вкладки открытого окна.
    Tab(usize),
    /// Ряд данных — адресный объект, тот же индекс, что у `sel`.
    Row(usize),
    /// Пустая полоса над/под данными: ±1 страница.
    Page(i8),
}

/// Содержимое окна подтверждения. Раньше всё это лезло в одну строку состояния и
/// обрезалось по ширине терминала: человек подтверждал то, чего не дочитал.
pub fn confirm_lines(p: &crate::control::Pending, dry_run: bool) -> Vec<Toned> {
    let a = p.action();
    let mut out = Vec::new();
    out.push(Toned::new(
        if dry_run {
            t!("режим dry-run: показываем удар, ядро не трогаем").to_owned()
        } else {
            t!("режим БОЕВОЙ: удар уйдёт в ядро").to_owned()
        },
        if dry_run { Tone::Warn } else { Tone::Danger },
    ));
    out.push(Toned::new(a.describe(), Tone::Text));
    out.push(Toned::new(a.effect(), Tone::Muted));
    out.push(match a.revert() {
        Some(r) => Toned::new(
            format!("{}: z — {}", t!("обратимо"), r.describe()),
            Tone::Ok,
        ),
        None => Toned::new(
            t!("обратного шага нет: z это не вернёт").to_owned(),
            Tone::Warn,
        ),
    });
    out.push(Toned::new(String::new(), Tone::Text));
    out.push(match p {
        crate::control::Pending::Staged(_) => Toned::new(
            t!("y — исполнить · c нельзя · u / Esc / любая другая клавиша — снять").to_owned(),
            Tone::Header,
        ),
        crate::control::Pending::Armed(_) => {
            Toned::new(t!("исполняется…").to_owned(), Tone::Danger)
        }
    });
    out
}

/// Отказ целиком. Строка состояния его обрезала — здесь он печатается весь, и
/// окно открывается ровно тогда, когда футер его не вмещает.
pub fn refusal_lines(why: &str) -> Vec<Toned> {
    vec![
        Toned::new(t!("отказ").to_owned(), Tone::Bad),
        Toned::new(why.to_owned(), Tone::Text),
        Toned::new(String::new(), Tone::Text),
        Toned::new(t!("любая клавиша закроет окно").to_owned(), Tone::Muted),
    ]
}

/// Окно выхода: сказать, что теряется, прежде чем терминал вернётся оболочке.
pub fn quit_lines(
    pending: Option<&crate::control::Action>,
    steps: usize,
    undoable: usize,
) -> Vec<Toned> {
    let mut out = Vec::new();
    match pending {
        Some(a) => out.push(Toned::new(
            format!("{}: {}", t!("взведено и не исполнено"), a.describe()),
            Tone::Danger,
        )),
        None => out.push(Toned::new(
            t!("взведённого действия нет").to_owned(),
            Tone::Muted,
        )),
    }
    out.push(Toned::new(
        format!(
            "{}: {} · {}",
            t!("шагов в журнале"),
            steps,
            if undoable > 0 {
                format!("{} {undoable}", t!("откатываются по z"))
            } else {
                t!("откатывать нечего").to_owned()
            }
        ),
        Tone::Muted,
    ));
    out.push(Toned::new(String::new(), Tone::Text));
    out.push(Toned::new(
        t!("y — выйти · любая другая клавиша — остаться").to_owned(),
        Tone::Header,
    ));
    out
}

/// Ширина надписи в колонках терминала. Символ иероглифа стоит двух колонок, и
/// окно, отмеренное в символах, выходит вдвое уже своего же текста; ratatui тогда
/// молча режет хвост — а в хвосте у нас причина отказа. Мера та же, что у
/// ratatui (`unicode-width`), чтобы свёртка не расходилась с отсечкой.
pub fn cols(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

/// Префикс не шире `cells` колонок; режется по символам, а не по байтам.
fn take_cols(text: &str, cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > cells {
            break;
        }
        used += w;
        out.push(ch);
    }
    out
}

/// Хвост не шире `cells` колонок.
fn tail_cols(text: &str, cells: usize) -> String {
    let mut out: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in text.chars().rev() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > cells {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.into_iter().rev().collect()
}

/// Свернуть строку в ширину, не перенеся. Меню кликабельно, а значит его пункты
/// обязаны лежать ровно на своей строке: перенос сдвинул бы нижние пункты, и удар
/// пришёлся бы не по тому пункту, на который смотрел человек. Поэтому окно меню не
/// переносит, а сворачивает — и оставляет хвост, потому что в хвосте причина отказа.
/// Окна, по которым не бьют (подтверждение, справка), переносятся свободно.
pub fn elide(text: &str, width: usize) -> String {
    let all = cols(text);
    if all <= width {
        return text.to_owned();
    }
    if width < 4 {
        return take_cols(text, width);
    }
    let tail = (width / 3).clamp(1, all - 1);
    let head = width - tail - 1; // колонка под `…`
    let mut out = take_cols(text, head);
    out.push('…');
    out.push_str(&tail_cols(text, tail));
    out
}

/// Пункты меню рядом с их клавишами; отказный пункт показывает причину, а не
/// молчит — иначе «ступени нет» выглядело бы как свойство ряда, а не как ответ.
pub fn menu_lines(m: &Menu) -> Vec<Toned> {
    let mut out = Vec::new();
    out.push(Toned::new(m.title.clone(), Tone::Header));
    for (i, it) in m.items.iter().enumerate() {
        let mark = if i == m.sel { "› " } else { "  " };
        let keys = key_hint(it.key);
        let keys = if keys.is_empty() {
            String::new()
        } else {
            format!("{keys} ")
        };
        out.push(Toned::new(
            format!("{mark}{keys}{}", it.what),
            if it.dead { Tone::Blind } else { it.tone },
        ));
    }
    out.push(Toned::new(String::new(), Tone::Text));
    out.push(Toned::new(
        t!("стрелки — выбор · Enter — то же, что клавиша · Esc — закрыть").to_owned(),
        Tone::Muted,
    ));
    out
}

/// Детерминированный снапшот для тестов: живая система не должна диктовать ожидания.
#[cfg(test)]
pub(crate) mod fixture {
    use crate::ledger::{
        cgroup, kernel, measure, meminfo, namespaces, processes, risk, tmpfs, Availability, Owners,
        Snapshot,
    };

    pub const MIB: u64 = 1024;
    const GIB: u64 = 1024 * MIB;

    fn proc(i: u32) -> processes::ProcMem {
        // pid 8 — чужой uid: ни namespace, ни `smaps_rollup`. pid 11 — в нашем мире,
        // но `smaps_rollup` не отдан: ровно та ситуация, где «0» был бы ложью, и
        // потому у нечитаемого процесса PSS обязан быть нулём в исходных данных.
        let dark = i == 7 || i == 10;
        processes::ProcMem {
            pid: i + 1,
            name: format!("p{i}"),
            exe: "/bin/x".into(),
            pss_kb: if dark { 0 } else { u64::from(i) * MIB },
            uss_kb: 0,
            rss_kb: 0,
            swap_kb: 0,
            starttime_ticks: Some(u64::from(i) * 1000 + 7),
            // pid 3 запущен от nobody — как bwrap c --disable-userns.
            uid: if i == 3 { 65534 } else { 1000 },
            cgroup: "/user.slice/container".into(),
            shm_holders: (i == 9)
                .then(|| "/dev/shm/blob".to_string())
                .into_iter()
                .collect(),
            deleted_holders: (i == 9)
                .then(|| "/dev/shm/ghost".to_string())
                .into_iter()
                .collect(),
            unreadable_reason: dark.then(|| "EACCES".to_string()),
        }
    }

    /// (pids, PSS) по предикату — домены фикстуры обязаны складываться в те же
    /// байты, что и список процессов, иначе сама фикстура нарушала бы инвариант.
    fn part(
        procs: &[processes::ProcMem],
        want: impl Fn(&processes::ProcMem) -> bool,
    ) -> (Vec<u32>, u64) {
        let hit: Vec<&processes::ProcMem> = procs.iter().filter(|p| want(p)).collect();
        (
            hit.iter().map(|p| p.pid).collect(),
            hit.iter().map(|p| p.pss_kb).sum(),
        )
    }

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
        let procs: Vec<processes::ProcMem> = (0..60u32).map(proc).collect();
        // Три мира: наш, чужой (pid 3) и нечитаемый (pid 7 — ни namespace, ни smaps).
        // pid 11 живёт в нашем мире, но smaps не отдал: он домен, а не слепая зона.
        let dark = 11u32;
        let (foreign_pids, foreign_pss) = part(&procs, |p| p.pid == 3);
        let (blind_pids, blind_pss) =
            part(&procs, |p| p.unreadable_reason.is_some() && p.pid != dark);
        let (our_pids, our_pss) = part(&procs, |p| {
            p.pid != 3 && (p.unreadable_reason.is_none() || p.pid == dark)
        });
        let our_unmeasured = procs
            .iter()
            .filter(|p| p.pid != 3 && p.unreadable_reason.is_some() && p.pid == dark)
            .count();
        let container = "/sys/fs/cgroup/user.slice/container".to_string();
        let unpriv = format!("{container}/unpriv");
        let hidden = 5usize;
        let (n_our, n_foreign) = (our_pids.len(), foreign_pids.len());
        let our_domain = namespaces::NsDomain {
            ids: vec![11, 12, 13],
            handles: vec![("mnt", 11), ("pid", 12), ("user", 13)],
            pids: our_pids,
            processes: n_our,
            pss_kb: our_pss,
            unmeasured: our_unmeasured,
            leader: 1,
            leader_name: "p0".into(),
            uid: 1000,
            ours: true,
            differs: vec![],
            cgroup: Some(container.clone()),
            // Наш домен держит tmpfs: по одному только PSS он стоит ниже чужого, а по
            // тому, что реально занято, — выше. Порядок обязан это отразить.
            tmpfs_kb: Some(500 * 1024),
            tmpfs_mounts: 2,
            tmpfs_blind: 0,
            tmpfs_shared_kb: 500 * 1024,
            tmpfs_err: None,
        };
        let foreign_domain = namespaces::NsDomain {
            ids: vec![21, 22, 23],
            handles: vec![("mnt", 21), ("pid", 22), ("user", 23)],
            pids: foreign_pids,
            processes: n_foreign,
            pss_kb: foreign_pss,
            unmeasured: 0,
            leader: 3,
            leader_name: "p2".into(),
            uid: 65534,
            ours: false,
            differs: vec!["mnt", "pid", "user"],
            cgroup: Some(container.clone()),
            // Чужой домен не отдал `mountinfo`: у него нет «нуля tmpfs», у него нет
            // измерения, и ряд обязан это произнести словами.
            tmpfs_kb: None,
            tmpfs_mounts: 0,
            tmpfs_blind: 0,
            tmpfs_shared_kb: 0,
            tmpfs_err: Some("нет доступа (EPERM)".into()),
        };
        let ns = namespaces::Report {
            ours: vec![("mnt", 11), ("pid", 12), ("user", 13)],
            init: vec![("mnt", 11), ("pid", 12), ("user", 13)],
            we_are_contained: false,
            domains: vec![our_domain, foreign_domain],
            unreadable: blind_pids.len(),
            unreadable_pss_kb: blind_pss,
            // Все нечитаемые в фикстуре не отдали и `smaps_rollup`, поэтому их PSS
            // не «0», а «неизвестно» — ровно то, что обязан показать грид.
            unreadable_unmeasured: blind_pids.len(),
            unreadable_released: 0,
            blind: vec![(namespaces::NsBlind::Denied, blind_pids.len())],
            pss_total_kb: procs.iter().map(|p| p.pss_kb).sum(),
            pss_grouped_kb: our_pss + foreign_pss,
            distinct: vec![("mnt", 2), ("pid", 2), ("user", 2)],
            invisible_in_cgroups: hidden,
            tmpfs_distinct_kb: 500 * 1024,
            tmpfs_blind_domains: 1,
        };
        Snapshot {
            balance: measure(&mi),
            slices: kernel::slices(&mi),
            owners: Owners {
                processes: procs,
                cgroups: vec![
                    // Корень иерархии: memory.current у него не бывает — ряд обязан
                    // показать «?», а не 0, и не попасть в аддитивный итог.
                    cgroup::CgroupMem {
                        path: cgroup::MOUNT.into(),
                        depth: 0,
                        has_current: false,
                        mem_missing: Some(cgroup::MemMissing::Root),
                        current_kb: 0,
                        anon_kb: 0,
                        file_kb: 0,
                        shmem_kb: 0,
                        slab_kb: 0,
                        own_kb: 0,
                        own_mismatch: false,
                        frozen: None,
                        parent_exists: false,
                        procs: vec![1],
                        hidden_procs: 0,
                    },
                    cgroup::CgroupMem {
                        path: "/sys/fs/cgroup/user.slice".into(),
                        depth: 1,
                        has_current: true,
                        mem_missing: None,
                        current_kb: 600 * MIB,
                        anon_kb: 530 * MIB,
                        file_kb: 70 * MIB,
                        shmem_kb: 12 * MIB,
                        slab_kb: 0,
                        own_kb: 88 * MIB,
                        own_mismatch: false,
                        frozen: Some(true),
                        parent_exists: true,
                        procs: Vec::new(),
                        hidden_procs: 0,
                    },
                    cgroup::CgroupMem {
                        path: container,
                        depth: 2,
                        has_current: true,
                        mem_missing: None,
                        current_kb: 512 * MIB,
                        anon_kb: 500 * MIB,
                        file_kb: 12 * MIB,
                        shmem_kb: 12 * MIB,
                        slab_kb: 0,
                        own_kb: 512 * MIB,
                        own_mismatch: false,
                        frozen: Some(false),
                        parent_exists: true,
                        procs: vec![1, 2, 3],
                        hidden_procs: hidden,
                    },
                    // Родитель не внес `memory` в `cgroup.subtree_control`: у узла нет
                    // ни `memory.current`, ни `memory.stat`, а его память посчитана
                    // родителю. Ряд обязан объяснить это, а не выглядеть нулём.
                    cgroup::CgroupMem {
                        path: unpriv,
                        depth: 3,
                        has_current: false,
                        mem_missing: Some(cgroup::MemMissing::NotDelegated),
                        current_kb: 0,
                        anon_kb: 0,
                        file_kb: 0,
                        shmem_kb: 0,
                        slab_kb: 0,
                        own_kb: 0,
                        own_mismatch: false,
                        frozen: None,
                        parent_exists: true,
                        procs: vec![4],
                        hidden_procs: 0,
                    },
                ],
                tmpfs: vec![tmpfs::TmpfsMount {
                    mountpoint: "/dev/shm".into(),
                    used_kb: 4 * MIB,
                    total_kb: 64 * MIB,
                }],
                sysv: Vec::new(),
                sysv_unavailable: false,
            },
            namespaces: ns,
            blind_spots: vec![cgroup::BlindSpot {
                path: "/sys/fs/cgroup/user.slice/tool-sandbox/ts-42-7".into(),
                drawn: "/../ts-42-7 (deleted)".into(),
                deleted: true,
                reason: cgroup::BlindReason::Deleted,
                processes: 3,
                pss_kb: 96 * MIB,
                unmeasured: 2,
            }],
            our_cgroup: Some("/sys/fs/cgroup/user.slice/tool-sandbox/pool/ours".into()),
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

    /// Дерево просят явно: вид по умолчанию теперь плоский, а тестам про отступы и
    /// свёртки нужен именно тот вид, где они есть.
    fn tree_view() -> Tree {
        Tree {
            flat: false,
            folded: Default::default(),
        }
    }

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
        let held: Vec<f64> = g.rows.iter().take(10).map(|r| mib(r.get(2))).collect();
        assert!(
            held.windows(2).all(|w| w[0] >= w[1]),
            "сортировка по «держит» обязана быть по убыванию: {held:?}"
        );
        for r in g.rows.iter().take(10) {
            assert!(
                mib(r.get(2)) >= mib(r.get(3)),
                "«держит» обязана покрывать PSS той же строки: {r:?}"
            );
        }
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
    fn test_processes_ranked_by_real_footprint_not_pss_alone() {
        const MIB: u64 = 1024;
        // Подкачанное процесс держит не хуже лежащего в RAM: 1 MiB в RAM плюс
        // 400 MiB в swap обязаны поставить процесс выше того, у кого 59 MiB в RAM
        // и ничего в swap. По одному PSS он был бы в середине списка.
        let mut s = fx();
        let light = s
            .owners
            .processes
            .iter()
            .position(|p| p.pss_kb == MIB && p.unreadable_reason.is_none())
            .expect("в фикстуре есть процесс с 1 MiB");
        s.owners.processes[light].swap_kb = 400 * MIB;
        let want = s.owners.processes[light].pid;
        let ranked = ranked_processes(&s);
        assert_eq!(
            ranked[0].pid,
            want,
            "swap обязан влиять на порядок: {:?}",
            ranked
                .iter()
                .take(3)
                .map(|p| (p.pid, p.pss_kb, p.swap_kb))
                .collect::<Vec<_>>()
        );
        assert!(
            ranked
                .windows(2)
                .all(|w| w[0].held_kb().unwrap_or(0) >= w[1].held_kb().unwrap_or(0)),
            "порядок обязан быть по убыванию удерживаемого"
        );

        // Нечитаемому нечем измерить: встать на ноль он не имеет права — иначе
        // чужой гигабайт выглядел бы самым лёгким рядом. Такой процесс не участвует
        // в порядке, а назван отдельным рядом с причиной.
        let dark = s
            .owners
            .processes
            .iter()
            .position(|p| p.unreadable_reason.is_some())
            .expect("в фикстуре есть нечитаемый процесс");
        let blind = s.owners.processes[dark].pid;
        s.owners.processes[dark].swap_kb = 9 * 1024 * MIB;
        assert_eq!(
            s.owners.processes[dark].held_kb(),
            None,
            "нет измерения — нет числа"
        );
        let ranked = ranked_processes(&s);
        assert!(
            ranked.iter().all(|p| p.pid != blind),
            "нечитаемый процесс нельзя сортировать как ноль"
        );
        let g = process_grid(&s, 10);
        assert!(
            g.rows.iter().any(|r| r.get(0).contains("не читаемо:")),
            "нечитаемые обязаны быть названы словами, а не рядом нулей"
        );
    }

    #[test]
    fn test_cgroup_grid_strips_prefix_and_shows_shmem() {
        let g = cgroup_grid(&fx(), &tree_view());
        let row = g
            .rows
            .iter()
            // Глубина 2 → ровно один уровень отступа: дерево рисуется по `depth`,
            // а не по количеству слэшей в пути из чужого cgroup namespace.
            .find(|r| r.get(0).starts_with("·/user.slice/container"))
            .expect("ряд контейнера");
        assert_eq!(row.get(5), "12.0 MiB", "shmem контейнера — часть current");
        // Корень иерархии без memory.current — не ряд: его память равна сумме детей
        // и удвоила бы любой итог.
        assert!(
            !g.rows.iter().any(|r| r.get(0).is_empty()),
            "корень нельзя показывать рядом"
        );
        let total = g
            .rows
            .iter()
            .find(|r| r.get(0).starts_with("ИТОГО"))
            .expect("аддитивный итог");
        assert_eq!(
            total.get(1),
            "600.0 MiB",
            "складывать можно только «своё»: 88 + 512, а не 600 + 512"
        );
    }

    /// «?» без причины глаз читает как ноль, поэтому у каждой строки без
    /// `memory.current` обязана быть строка с причиной.
    #[test]
    fn test_cgroup_grid_explains_missing_memory_interface() {
        let g = cgroup_grid(&fx(), &tree_view());
        let row = g
            .rows
            .iter()
            .find(|r| r.get(0).contains("нет memory.current"))
            .expect("причина отсутствия memory.current обязана быть в гриде");
        assert!(
            row.get(0).contains("не делегирован"),
            "делегирование обязано быть названо: {row:?}"
        );
        assert_eq!(row.tone, Tone::Blind, "это дыра в учёте, а не примечание");
        let note = g.rows.last().expect("подпись скопки колонок");
        assert!(
            note.get(0).contains("иерархически"),
            "иерархические колонки обязаны быть подписаны: {note:?}"
        );
        let d = cgroup_detail(&fx(), 2, &tree_view());
        let text: String = d
            .iter()
            .map(|t| t.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("не делегирован"), "{text}");
        assert!(
            text.contains("user.slice/container"),
            "родитель, который считает эту память, обязан быть назван: {text}"
        );
    }

    /// Ряд «namespace не прочитан» обязан назвать причину: «исчез» и «нет доступа»
    /// — это про доверие к итогу, а `PSS 0 KiB` значил бы «бесплатно», а не «неизвестно».
    #[test]
    fn test_ns_unreadable_row_names_a_reason_and_never_a_bare_zero() {
        let g = ns_grid(&fx(), 20);
        let row = g
            .rows
            .iter()
            .find(|r| r.get(0).contains("namespace не прочитан"))
            .expect("нечитаемые обязано быть видно");
        assert!(row.get(0).contains("нет доступа"), "{row:?}");
        assert!(
            row.get(1).contains("не измерено"),
            "PSS неизвестен — ноль тут был бы ложью: {row:?}"
        );
        assert_eq!(row.tone, Tone::Blind, "{row:?}");
    }

    /// Умирающий процесс — не дыра видимости: его `mm` уже освобождён, и ряд обязан
    /// сказать «освобождена» серым, а не кричать «не измерено» цветом дыры. Иначе
    /// 30 зомби выглядели бы как сломанные права, что и было прошлым дефектом.
    #[test]
    fn test_ns_row_calls_a_dead_process_dead_not_unmeasurable() {
        let mut s = fx();
        let n = s.namespaces.unreadable;
        assert!(n > 0, "фикстура обязана содержать нечитаемых");
        s.namespaces.blind = vec![(namespaces::NsBlind::Exiting, n)];
        s.namespaces.unreadable_unmeasured = 0;
        s.namespaces.unreadable_released = n;
        let g = ns_grid(&s, 20);
        let row = g
            .rows
            .iter()
            .find(|r| r.get(0).contains("namespace не прочитан"))
            .expect("ряд нечитаемых");
        assert!(row.get(0).contains("умирает"), "{row:?}");
        assert!(
            row.get(1).contains("освобождена"),
            "память уже отдана ядром — «не измерено» было бы страшенее правды: {row:?}"
        );
        assert_eq!(row.tone, Tone::Muted, "{row:?}");
    }

    /// Порядок задаёт `collect()`, а не вид: фикстура обязана выглядеть как её вывод
    /// (по убыванию удерживаемого). И клетка «держит» обязана складываться из видимых
    /// колонок — цифру на экране должно быть чем проверить, не выходя из сетки.
    #[test]
    fn test_ns_fixture_is_ranked_and_held_cell_sums_visible_columns() {
        let s = fx();
        assert!(
            s.namespaces
                .domains
                .windows(2)
                .all(|w| w[0].held_kb() >= w[1].held_kb()),
            "домены обязаны быть отсортированы по удерживаемому: {:?}",
            s.namespaces
                .domains
                .iter()
                .map(|d| (d.leader, d.pss_kb, d.tmpfs_kb))
                .collect::<Vec<_>>()
        );
        let g = ns_grid(&s, 20);
        for d in &s.namespaces.domains {
            let sum = d.pss_kb.saturating_add(d.tmpfs_kb.unwrap_or(0));
            let plain = hum_u(sum);
            let floor = format!("{} {}", hum_u(sum), t!("минимум"));
            let tag = format!("inode {}", d.leader);
            let row = g
                .rows
                .iter()
                .find(|r| r.get(0).contains(tag.as_str()))
                .unwrap_or_else(|| panic!("нет ряда домена {}: {:?}", d.leader, g.rows));
            assert!(
                row.get(1) == plain.as_str() || row.get(1) == floor.as_str(),
                "держит обязано быть суммой PSS и tmpfs: {row:?}"
            );
            if d.held_is_floor() {
                assert!(
                    row.get(1).ends_with("минимум"),
                    "нижняя граница обязана быть названа словом: {row:?}"
                );
            }
        }
    }

    /// tmpfs — колонка, а не молчание: измеренная показана байтами, непрочитанная —
    /// причиной. «0 KiB» вместо «mountinfo не отдан» значил бы «домен бесплатный».
    #[test]
    fn test_ns_grid_shows_tmpfs_and_names_the_one_it_could_not_read() {
        let g = ns_grid(&fx(), 20);
        let row = |needle: &str| {
            g.rows
                .iter()
                .find(|r| r.get(0).starts_with(needle))
                .unwrap_or_else(|| panic!("нет ряда {needle}: {:?}", g.rows))
                .clone()
        };
        let ours = row("◆ наш");
        let foreign = row("≠ ");
        assert_eq!(ours.get(3), "500.0 MiB ⧉", "tmpfs нашего домена: {ours:?}");
        assert_ne!(
            ours.get(1),
            ours.get(2),
            "держит обязано отличаться от PSS: {ours:?}"
        );
        // Участники нашего домена не всё отдали по `smaps_rollup` → нижняя граница.
        assert!(ours.get(1).contains("минимум"), "{ours:?}");
        assert!(
            foreign.get(3).contains("tmpfs не прочитана") && foreign.get(3).contains("EPERM"),
            "неизмеренная tmpfs обязана быть названа причиной: {foreign:?}"
        );
        assert!(
            !foreign.get(3).contains("0 KiB"),
            "ноль вместо причины — ложь: {foreign:?}"
        );
        let blind = g
            .rows
            .iter()
            .find(|r| r.get(0).contains("tmpfs доменов не прочитана"))
            .expect("ряд неизмеренных tmpfs");
        assert_eq!(blind.tone, Tone::Blind, "{blind:?}");
        // `statvfs` отказал на части суперблоков — та же нижняя граница обязана
        // появиться и в самой колонке tmpfs.
        let mut s = fx();
        s.namespaces.domains[0].tmpfs_blind = 1;
        let g = ns_grid(&s, 20);
        let ours = g
            .rows
            .iter()
            .find(|r| r.get(0).starts_with("◆ наш"))
            .expect("ряд нашего домена");
        assert!(ours.get(3).ends_with("минимум"), "{ours:?}");
        assert!(ours.get(3).contains('⧉'), "общая часть: {ours:?}");
        // Своя tmpfs не имеет права прятаться под значком общего: один и тот же
        // суперблок из двух доменов — одна память, а свои байты чужими не бывают.
        let mut s = fx();
        s.namespaces.domains[0].tmpfs_shared_kb = 0;
        let g = ns_grid(&s, 20);
        let ours = g
            .rows
            .iter()
            .find(|r| r.get(0).starts_with("◆ наш"))
            .expect("ряд нашего домена");
        assert_eq!(ours.get(3), "500.0 MiB", "не общая tmpfs: {ours:?}");
    }

    /// Главная задача: невидимый нашему namespace cgroup обязан быть назван,
    /// а его память — помечена как неизмеримая, а не как ноль.
    #[test]
    fn test_cgroup_grid_shows_blind_spot_as_unmeasurable() {
        let g = cgroup_grid(&fx(), &Tree::default());
        let row = g
            .rows
            .iter()
            .find(|r| r.get(0).contains("СЛЕПАЯ ЗОНА"))
            .expect("ряд слепой зоны");
        assert!(row.get(0).contains("cgroup удалён"), "{row:?}");
        assert!(
            row.get(2).contains("96.0 MiB"),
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
        // Ряды SysV — часть той же таблицы tmpfs, поэтому проверяются на ней; свои
        // mount'ы убраны, чтобы ни одна живая filesystem'а не сыграла за сегмент.
        let mut b = du::Browser::new(du::Place::Ours);
        b.roots.clear();
        let mut s = fx();
        s.owners.sysv_unavailable = true;
        let blind_g = du_table(&b, &s).grid;
        let blind = blind_g
            .rows
            .iter()
            .find(|r| r.get(1) == "нет данных")
            .expect("нет данных");
        assert_eq!(blind.tone, Tone::Blind);
        s.owners.sysv_unavailable = false;
        let zero_g = du_table(&b, &s).grid;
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
        // Ряды слепых зон идут сразу за деревом: первый из них — `cs.len()`.
        let d = cgroup_detail(
            &fx(),
            plane_cgroups(&fx(), &Tree::default()).len(),
            &Tree::default(),
        );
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

    /// SysV-сегменты живут в той же таблице, что и деревья, и пустой список обязан
    /// отличаться от «shmctl не отдан»: первое — ноль, второе — незнание.
    #[test]
    fn test_du_table_separates_empty_sysv_from_unreadable_sysv() {
        let mut b = du::Browser::new(du::Place::Ours);
        b.roots.clear();
        let mut s = fx();
        s.owners.sysv_unavailable = true;
        assert!(du_table(&b, &s)
            .grid
            .rows
            .iter()
            .any(|r| r.get(1) == "нет данных"));
        s.owners.sysv_unavailable = false;
        assert!(du_table(&b, &s)
            .grid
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

    /// Мягкие ступени могут быть закрыты и под «root» — матрица обязана назвать
    /// настоящую причину (namespace, в котором не считается способность).
    #[test]
    fn test_cap_grid_explains_a_locked_soft_step() {
        let mut s = fx();
        s.availability.madvise_remote = false;
        let row = cap_grid(&s)
            .rows
            .into_iter()
            .find(|r| r.get(0).starts_with("process_madvise"))
            .unwrap();
        assert_eq!(row.get(1), "нет");
        assert!(
            row.get(2).contains("init user namespace"),
            "причина обязана быть настоящей: {}",
            row.get(2)
        );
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

    /// Порядок рядов — единый источник истины для сетки, drill-down и целей. По
    /// умолчанию — плоский список по «своему»: оно аддитивно и именно оно стоит в
    /// колонке и в итоге. В дереве предок обязан идти раньше потомка.
    #[test]
    fn test_cgroup_order_is_flat_by_default_and_by_parent_when_tree() {
        let s = fx();
        let rows = plane_cgroups(&s, &Tree::default());
        let paths: Vec<&str> = rows.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths.first(),
            Some(&"/sys/fs/cgroup/user.slice/container"),
            "первым — тот, кто держит память сам: {paths:?}"
        );
        assert_eq!(
            rows[0].own_kb,
            512 * 1024,
            "ряд обязан идти за своим числом"
        );
        // Сортировка по иерархичному `current` поставила бы выше `user.slice`
        // (600 MiB), который сам держит 88 MiB, — то есть пустоту с чужими деньгами.
        assert_eq!(
            paths.get(1),
            Some(&"/sys/fs/cgroup/user.slice"),
            "по убыванию «своего»: {paths:?}"
        );
        assert!(
            !rows.iter().any(|c| c.depth == 0),
            "корень не становится рядом ни в одном режиме"
        );
        let own: Vec<u64> = rows.iter().copied().filter_map(held_kb).collect();
        assert!(own.windows(2).all(|w| w[0] >= w[1]), "{own:?}");
        // Ряд, которому нечем измерить, не имеет права встать туда, где его «?»
        // читается как ноль: он уходит в хвост, а не «на дно по памяти».
        assert_eq!(
            paths.last(),
            Some(&"/sys/fs/cgroup/user.slice/container/unpriv"),
            "без memory.current — в хвосте: {paths:?}"
        );
        assert!(
            !rows.last().unwrap().has_current,
            "хвост — ровно про такие ряды"
        );
        // Дерево остаётся деревом: обход, родитель раньше детей.
        let tpaths: Vec<&str> = plane_cgroups(&s, &tree_view())
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        let pos = |p: &str| {
            tpaths
                .iter()
                .position(|x| *x == p)
                .expect("ряд должен быть")
        };
        assert!(
            pos("/sys/fs/cgroup/user.slice") < pos("/sys/fs/cgroup/user.slice/container"),
            "родитель раньше ребёнка: {tpaths:?}"
        );
        assert!(
            pos("/sys/fs/cgroup/user.slice/container")
                < pos("/sys/fs/cgroup/user.slice/container/unpriv"),
            "дерево обходится сверху вниз: {tpaths:?}"
        );
    }

    /// Подпись под плоским списком обязана называть ключ сортировки: без двух колонок
    /// «своё» и «поддерево» выглядят как одна и та же память дважды, а хвост из «?» —
    /// как пустые cgroup.
    #[test]
    fn test_flat_caption_names_the_sort_key_and_the_tail() {
        let note = cgroup_grid(&fx(), &Tree::default())
            .rows
            .last()
            .expect("подпись скопки колонок")
            .get(0)
            .to_string();
        assert!(
            note.contains("по «своему»"),
            "ключ сортировки обязан быть назван: {note}"
        );
        assert!(
            note.contains("в хвосте"),
            "хвост обязан быть подписан: {note}"
        );
    }

    /// Сворачивание убирает ряды с экрана и не имеет права убрать ни байта из учёта:
    /// спрятанное «своё» показывается отдельной строкой, а аддитивный итог не
    /// меняется. Граница имени тоже обязательна: `/a/b` не прячет `/a/bc`.
    #[test]
    fn test_folding_hides_rows_but_never_memory() {
        let s = fx();
        let total_of = |g: &Grid| {
            g.rows
                .iter()
                .find(|r| r.get(0).starts_with("ИТОГО"))
                .map(|r| r.get(1).to_string())
        };
        let before = total_of(&cgroup_grid(&s, &tree_view())).expect("итог");
        let mut tree = tree_view();
        let parent = "/sys/fs/cgroup/user.slice";
        assert!(
            tree.toggle(parent, true),
            "у узла есть родитель — сворачиваем"
        );
        let visible: Vec<&str> = plane_cgroups(&s, &tree)
            .iter()
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(visible, vec![parent], "всё поддерево скрыто: {visible:?}");
        let g = cgroup_grid(&s, &tree);
        assert_eq!(
            total_of(&g).as_deref(),
            Some(before.as_str()),
            "итог не зависит от того, что свёрнуто"
        );
        let note = g
            .rows
            .iter()
            .find(|r| r.get(0).starts_with("⋮"))
            .expect("строка спрятанного");
        assert_eq!(
            note.get(1),
            "512.0 MiB",
            "сколько «своего» ушло с глаз: {}",
            note.get(1)
        );
        let mut edge = std::collections::BTreeSet::new();
        edge.insert("/a/b".to_string());
        assert!(hidden_by(&edge, "/a/b/c"), "ребёнок спрятан");
        assert!(
            !hidden_by(&edge, "/a/bc"),
            "сосед с таким же префиксом имени — нет"
        );
        assert!(!hidden_by(&edge, "/a/b"), "сам узел остаётся видимым");
        // Сворачивать нечего, когда родителя нет в прочитанном дереве: выше наш
        // горизонт, и память считает невидимый предок.
        let mut top = Tree::default();
        assert!(
            !top.toggle("/a", false),
            "нет родителя — нет и сворачивания"
        );
        assert!(top.folded.is_empty());
    }

    /// «Внутри недоступно» обязано доехать до экрана отказом, а не пустотой: пустой
    /// drill-down читается как «в домене чисто», что ровно то же враньё, что и `0`
    /// вместо «недоступно» в любом другом месте.
    #[test]
    fn test_inside_detail_renders_refusal_not_emptiness() {
        use crate::ledger::inside::{InnerTmpfs, Inside};
        let i = Inside {
            leader: 4242,
            own_pid_ns: false,
            pids: Vec::new(),
            pids_err: Some("не прочитано 2 (EACCES)".into()),
            mounts: Vec::new(),
            mounts_err: Some("EACCES (permission denied)".into()),
            tmpfs: vec![InnerTmpfs {
                mountpoint: "/dev/shm".into(),
                dev: "0:37".into(),
                also: vec!["/tmp/x".into()],
                via: "/proc/4242/root/dev/shm".into(),
                used_kb: None,
                total_kb: None,
                unreadable: Some("EACCES (permission denied)".into()),
            }],
            volatile_mounts: 2,
            root_err: Some("EACCES (permission denied)".into()),
            probed: 2,
        };
        let v = inside_lines(&i);
        assert!(!v.is_empty(), "отказ — не повод рисовать пусто");
        let text: String = v
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("+1 [0:37]"),
            "повторная точка помечена при своей ФС, а не отдельной строкой:\n{text}"
        );
        assert!(
            text.contains("та же ФС в других точках: /tmp/x"),
            "повторная точка обязана быть названа:\n{text}"
        );
        assert!(
            text.contains("EACCES"),
            "причина обязана быть названа:\n{text}"
        );
        assert!(
            text.contains("не прочитано 2"),
            "пропущенные участники:\n{text}"
        );
        assert!(
            text.contains("statvfs не дал"),
            "неизмеренный tmpfs — вопрос, не ноль:\n{text}"
        );
        assert!(
            v.iter().any(|l| l.tone == Tone::Bad),
            "отказ обязан выглядеть отказом:\n{text}"
        );
    }

    /// Свёрнутая строка не имеет права стать длиннее отведённого, потерять начало
    /// (имя ступени) или конец (причину отказа): меню по этим строкам кликает, и
    /// перенос сдвинул бы пункты относительно ударов мыши.
    #[test]
    fn test_elide_keeps_head_and_tail_and_never_grows() {
        let long =
            "остановить (SIGSTOP) — процесс 12345 «python»: сигнал уже послан кому-то другому";
        for w in [0usize, 1, 3, 4, 8, 12, 20, 40, 80, 200] {
            let e = elide(long, w);
            assert!(cols(&e) <= w, "свёрнутая строка шире окна при w={w}: {e:?}");
            if w >= 8 {
                assert!(
                    long.starts_with(&e.chars().take(w / 2).collect::<String>()),
                    "начало потеряно при w={w}: {e:?}"
                );
                assert!(
                    long.ends_with(
                        &e.chars()
                            .skip(e.chars().count() - (w / 3))
                            .collect::<String>()
                    ),
                    "хвост (причина) потерян при w={w}: {e:?}"
                );
            }
        }
        assert_eq!(elide("коротко", 40), "коротко", "короткое не сворачивается");
        assert!(
            elide(long, 20).contains('…'),
            "свёрнутая строка обязана признаться, что свёрнута"
        );
    }

    /// Иероглиф стоит двух колонок: свёртка, отмеренная в символах, печатает
    /// строку вдвое шире окна, а ratatui молча режет ей хвост — то есть причину.
    #[test]
    fn test_elide_measures_the_glyphs_a_terminal_widens() {
        let wide = "冻结 cgroup：本行不适用按键 f；？会显示按键表，此处是拒绝的原因";
        assert!(
            cols(wide) > wide.chars().count(),
            "фикстура обязана быть шире в колонках, чем в символах"
        );
        for w in [8usize, 12, 20, 40, 60, 120] {
            let e = elide(wide, w);
            assert!(
                cols(&e) <= w,
                "свёрнутая строка шире окна при w={w}: {} колонок в {e:?}",
                cols(&e)
            );
            if w >= 12 {
                assert!(
                    wide.starts_with(&take_cols(&e, w / 3)),
                    "начало потеряно при w={w}: {e:?}"
                );
                // Хвост — всё после `…`; сам значок свёртки в фикстуре не встречается.
                let tail = e.split('…').next_back().unwrap_or_default().to_owned();
                assert!(
                    !tail.is_empty() && wide.ends_with(&tail),
                    "хвост (причина) потерян при w={w}: {e:?}"
                );
            }
        }
        assert_eq!(elide(wide, 200), wide, "короткое не сворачивается");
    }
}
