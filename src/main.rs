use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::Parser;
use linux_ram_tool::control::{Action, Engine, Journal};
use linux_ram_tool::i18n;
use linux_ram_tool::ledger::du;
use linux_ram_tool::theme::{Theme, ThemeName};
use linux_ram_tool::tui::Cadence;

/// Формат `--act`: `вид:цель[:число]`.
const ACT_HELP: &str = "kill|term|stop|cont|chill|pageout:<pid> | reap:<pid> | shm:<shmid> | \
                        enter:<pid> | cgroup|freeze|thaw:<путь> | high:<путь>:<МиБ|max> | \
                        reclaim:<путь>:<МиБ>";

/// Текст помощи `--refresh` живёт константой, чтобы тест сверил обещанное в `--help`
/// с шагом, который действительно стоит в `tui`.
const REFRESH_HELP: &str =
    "Интервал live-обновления снапшота в TUI, сек, либо `manual` — обновлять \
                            только по `r` (по умолчанию 10; на тишине опрос растягивается вдвое \
                            за пропуск, но не дальше минуты)";

/// Тексты помощи бюджетов обхода живут константами по тому же правилу, что и
/// [`REFRESH_HELP`]: тест сверяет обещанное в `--help` с пределами, которые
/// действительно стоят по умолчанию в коде [`du::Budget`], а не с теми, что были
/// на момент правки строки помощи. Числа — без разделителей разрядов: именно так
/// они печатаются из кода.
const DU_BUDGET_HELP: &str = "Предел обхода деревьев tmpfs в TUI — всего узлов на весь \
                            обход, не на каталог (по умолчанию 200000; что сверх — срезается, \
                            и срез называется словами)";
const DU_DEPTH_HELP: &str = "Глубина вложенности обхода деревьев tmpfs в TUI, уровней \
                            (по умолчанию 12; глубже обход останавливается и говорит об этом)";
const DU_PER_DIR_HELP: &str = "Сколько записей показывать в одном каталоге при обходе \
                            деревьев tmpfs в TUI (по умолчанию 2000; остальное срезается)";

#[derive(Parser)]
#[command(about = "RAM monitoring and management — full accounting ledger")]
struct Cli {
    /// Только снимок, без TUI (JSON в stdout)
    #[arg(long)]
    json: bool,
    /// Одноразовое действие. Без --apply ничего не исполняется (dry-run).
    #[arg(long, value_name = "ДЕЙСТВИЕ", help = ACT_HELP)]
    act: Option<String>,
    /// Исполнить по-настоящему. Без этого флага — dry-run: показать и выйти.
    #[arg(long)]
    apply: bool,
    /// Не перехватывать мышь: колесо, клики и выделение текстом останутся у
    /// терминала. По умолчанию мышь ловится: листать список в четыреста cgroup
    /// стрелками — наказание.
    #[arg(long)]
    no_mouse: bool,
    /// Дописать журнал действий в JSONL
    #[arg(long, value_name = "ФАЙЛ")]
    journal: Option<PathBuf>,
    /// См. `REFRESH_HELP`. Принимается только для TUI: в `--json` и `--act` снимок
    /// снимается один раз, и интервала там нет.
    #[arg(
        long,
        value_name = "СЕК|manual",
        value_parser = parse_refresh,
        help = REFRESH_HELP
    )]
    refresh: Option<Cadence>,
    /// Пределы обхода деревьев tmpfs. Принимается только для TUI: дерево там
    /// открывается клавишей `Enter`, а в `--json`/`--act` его нет вовсе —
    /// флаг-призрак отказывается словами (см. [`du_budget_of`]).
    #[arg(long, value_name = "УЗЛЫ", value_parser = parse_du_count, help = DU_BUDGET_HELP)]
    du_budget: Option<usize>,
    #[arg(long, value_name = "ГЛУБИНА", value_parser = parse_du_depth, help = DU_DEPTH_HELP)]
    du_depth: Option<u8>,
    #[arg(
        long,
        value_name = "ЗАПИСИ",
        value_parser = parse_du_count,
        help = DU_PER_DIR_HELP
    )]
    du_per_dir: Option<usize>,
    /// Палитра TUI: edge | dark | light (переключается на `t`).
    #[arg(long, value_name = "ТЕМА", default_value = "edge", value_parser = parse_theme)]
    theme: ThemeName,
    /// Язык интерфейса: код из собранного списка или `auto` — взять его из
    /// окружения (переключается на `l`). Исходный язык — `ru`, и непереведённые
    /// фразы печатаются именно на нём.
    #[arg(long, value_name = "КОД", default_value = "auto", value_parser = parse_lang)]
    lang: String,
    /// Записывать отладочные сообщения в файл (дозапись). По умолчанию — ничего
    /// не писать.
    #[arg(long, value_name = "ПУТЬ")]
    log_file: Option<PathBuf>,
}

/// Неизвестный код языка — ошибка запуска, а не тихий `ru`: при исходном языке
/// вывод совпадает с переводом байт в байт, и молчаливый фолбэк выглядел бы как
/// «перевода нет, но всё в порядке». Сообщение перечисляет собранное.
fn parse_lang(s: &str) -> Result<String, String> {
    let value = s.trim();
    if value.eq_ignore_ascii_case("auto") {
        return Ok("auto".to_owned());
    }
    let code = value.to_ascii_lowercase();
    if i18n::available().iter().any(|l| l.code == code) {
        return Ok(code);
    }
    let mut codes: Vec<&str> = i18n::available().iter().map(|l| l.code).collect();
    codes.push("auto");
    Err(format!("ждём одно из: {}", codes.join(", ")))
}

/// Неизвестное имя темы — ошибка запуска, а не «возьмём edge молча»: пользователь,
/// опечатавшийся в флаге, обязан увидеть, что получил не то, что просил.
fn parse_theme(s: &str) -> Result<ThemeName, String> {
    s.parse::<ThemeName>()
        .map_err(|_| format!("ждём одно из: {}", ThemeName::list()))
}

/// `manual` — обновление только по `r`; число — шаг опроса в секундах. Ноль не
/// принимается: «0 секунд» — это не «максимально живо», а обход `/proc` без паузы,
/// и увидеть это пользователь обязан в отказе словами, а не в висящем интерфейсе.
/// Для «не обновлять самому» есть `manual`, а не магический ноль: у нуля уже есть
/// прочтение «без паузы», и владеть двумя смыслами одному символу — способ соврать.
/// Дробных секунд нет: обход `/proc` на сотнях процессов всё равно дольше десятой
/// доли, а мнимая точность была бы обещанием, которое мы не держим.
fn parse_refresh(s: &str) -> Result<Cadence, String> {
    let value = s.trim();
    if value.eq_ignore_ascii_case("manual") {
        return Ok(Cadence::Manual);
    }
    let secs = value
        .parse::<u64>()
        .map_err(|_| format!("ждём «manual» или целое число секунд больше нуля, а не «{value}»"))?;
    if secs == 0 {
        return Err(
            "0 секунд — это не интервал: обход /proc без паузы съест процессор, а свежее данные \
             от этого не станут; чтобы не обновлялось само — --refresh manual"
                .to_owned(),
        );
    }
    Ok(Cadence::Timed(Duration::from_secs(secs)))
}

/// Число для бюджетов обхода (`--du-budget`, `--du-per-dir`): целое больше нуля.
/// Магического нуля здесь нет по тому же правилу, что и у [`parse_refresh`]: ноль
/// означает «не смотреть вовсе» — весь обход съедается срезом, а не экономится.
fn parse_du_count(s: &str) -> Result<usize, String> {
    let value = s.trim();
    let n = value
        .parse::<usize>()
        .map_err(|_| format!("ждём целое число больше нуля, а не «{value}»"))?;
    if n == 0 {
        return Err(
            "ноль узлов — это не бюджет, а запрет смотреть: весь обход съест срез".to_owned(),
        );
    }
    Ok(n)
}

/// Глубина вложенности (`--du-depth`): от 1 до [`u8::MAX`] — уровень хранится в
/// `u8`, и молчаливое усечение «300 → 44» было бы той самой подменой числа,
/// против которой в этом проекте всё. Границы названы отказом словами.
fn parse_du_depth(s: &str) -> Result<u8, String> {
    let value = s.trim();
    let n = value.parse::<i64>().map_err(|_| {
        format!(
            "ждём целое число глубины от 1 до {}, а не «{value}»",
            u8::MAX
        )
    })?;
    if !(1..=u8::MAX as i64).contains(&n) {
        return Err(format!(
            "глубина обязана быть от 1 до {}: ноль — это «не входить никуда», а за {} уровня не хранится",
            u8::MAX,
            u8::MAX
        ));
    }
    Ok(n as u8)
}

/// Расхождение имеет смысл только там, где есть цикл: в `--json` и `--act` снимок
/// снимается один раз. Молча проигнорированный флаг врёт в ту же сторону, что и
/// молчаливый ноль, поэтому отказ называется словами.
fn cadence(refresh: Option<Cadence>, interactive: bool) -> Result<Cadence> {
    match (refresh, interactive) {
        (Some(_), false) => bail!(
            "--refresh работает только в TUI: в --json и --act снимок снимается один раз, \
             интервала нет"
        ),
        (Some(c), true) => Ok(c),
        (None, _) => Ok(Cadence::default()),
    }
}

/// Бюджет обхода собирается из трёх независимых флагов поверх дефолтов кода и
/// живёт только там, где есть дерево tmpfs: `--json` печатает снимок один раз, а
/// грамматика [`ACT_HELP`] удаления деревьев не знает вовсе. Флаг-призрак
/// отказывается словами по образцу [`cadence`], а не кивает молча.
fn du_budget_of(
    nodes: Option<usize>,
    depth: Option<u8>,
    per_dir: Option<usize>,
    interactive: bool,
) -> Result<du::Budget> {
    if !interactive && (nodes.is_some() || depth.is_some() || per_dir.is_some()) {
        bail!(
            "--du-budget, --du-depth и --du-per-dir работают только в TUI: \
             в --json и --act дерево tmpfs не открывается"
        );
    }
    let base = du::Budget::default();
    Ok(du::Budget {
        nodes: nodes.unwrap_or(base.nodes),
        depth: depth.unwrap_or(base.depth),
        per_dir: per_dir.unwrap_or(base.per_dir),
    })
}

/// Разбор `--act`. Формат намеренно плоский: действие должно читаться в истории shell.
fn parse_action(s: &str) -> Result<Action> {
    let (kind, arg) = s
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("формат {ACT_HELP}"))?;
    let bad = || anyhow::anyhow!("не удалось разобрать аргумент «{arg}»");
    let pid = || arg.parse().map_err(|_| bad());
    Ok(match kind {
        "kill" => Action::Kill { pid: pid()? },
        "term" => Action::Terminate { pid: pid()? },
        "stop" => Action::Stop { pid: pid()? },
        "cont" => Action::Resume { pid: pid()? },
        "chill" => Action::Chill { pid: pid()? },
        "pageout" => Action::Pageout { pid: pid()? },
        "reap" => Action::ReapGhosts { pid: pid()? },
        // Не меняет ничего: входим в namespace'ы цели потомком и докладываем, что
        // видно изнутри. Требует --apply наравне с остальными — правило одно.
        "enter" => Action::Enter { pid: pid()? },
        "shm" => Action::RemoveShm {
            shmid: arg.parse().map_err(|_| bad())?,
        },
        "cgroup" => Action::KillCgroup {
            path: arg.to_string(),
        },
        "freeze" => Action::FreezeCgroup {
            path: arg.to_string(),
        },
        "thaw" => Action::ThawCgroup {
            path: arg.to_string(),
        },
        // Число — в МиБ: байты в командной строке никто не считает, а гигабайты
        // целыми числами не задают. Путь может содержать всё что угодно, поэтому
        // значение отделяем от последнего двоеточия.
        "reclaim" => {
            let (path, mib) = arg.rsplit_once(':').ok_or_else(bad)?;
            Action::Reclaim {
                path: path.to_string(),
                kb: mib.parse::<u64>().map_err(|_| bad())?.saturating_mul(1024),
            }
        }
        "high" => {
            let (path, val) = arg.rsplit_once(':').ok_or_else(bad)?;
            let kb = match val {
                "max" => None,
                mib => Some(mib.parse::<u64>().map_err(|_| bad())?.saturating_mul(1024)),
            };
            Action::CapMemoryHigh {
                path: path.to_string(),
                kb,
            }
        }
        other => bail!("неизвестное действие «{other}», ждём: {ACT_HELP}"),
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Язык выбирается до первого вывода: `--json` печатает машиночитаемый снимок,
    // которого локализация не касается, а всё человеческое — включая текст
    // ошибки — обязано выйти на выбранном языке.
    i18n::configure(&cli.lang);
    // Файловый лог, если просили — до всех развилок, чтобы ловить всё.
    if let Some(path) = &cli.log_file {
        if let Err(e) = linux_ram_tool::trace::init(&path.to_string_lossy()) {
            eprintln!("{e}");
        }
    }
    log::debug!("запуск; log_file={:?}", cli.log_file);
    // Флаги-призраки не имеют права притворяться исполненными, поэтому настройки
    // спрашиваются до развилки, где они уже ничего не значат.
    let interactive = !cli.json && cli.act.is_none();
    let cadence = cadence(cli.refresh, interactive)?;
    let du_budget = du_budget_of(cli.du_budget, cli.du_depth, cli.du_per_dir, interactive)?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&linux_ram_tool::ledger::snapshot()?)?
        );
        return Ok(());
    }
    if let Some(spec) = &cli.act {
        let snap = linux_ram_tool::ledger::snapshot()?;
        let action = parse_action(spec)?;
        // Права берутся из пробы этого запуска, а не из «мы же root».
        let mut engine = Engine::new(&snap);
        let outcome = engine.run(&action, !cli.apply);
        println!("{outcome}");
        if !cli.apply && !outcome.detail.starts_with("отказ") {
            println!("dry-run: ничего не изменено; повторите с --apply");
        }
        if let Some(path) = &cli.journal {
            let mut j = Journal::default();
            j.push(outcome.clone());
            j.append_jsonl(path)?;
        }
        if outcome.detail.starts_with("отказ") {
            std::process::exit(1);
        }
        return Ok(());
    }
    linux_ram_tool::tui::run(Theme::of(cli.theme), cadence, !cli.no_mouse, du_budget)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_action_forms() {
        assert_eq!(
            parse_action("kill:4242").unwrap(),
            Action::Kill { pid: 4242 }
        );
        assert_eq!(
            parse_action("reap:7").unwrap(),
            Action::ReapGhosts { pid: 7 }
        );
        assert_eq!(
            parse_action("shm:3").unwrap(),
            Action::RemoveShm { shmid: 3 }
        );
        assert_eq!(
            parse_action("cgroup:/sys/fs/cgroup/user.slice/x").unwrap(),
            Action::KillCgroup {
                path: "/sys/fs/cgroup/user.slice/x".into()
            }
        );
    }

    /// Мягкие ступени обязаны быть доступны из CLI так же, как из TUI: скрипт
    /// троттлинга не должен требовать интерактива.
    #[test]
    fn test_parse_action_soft_steps() {
        assert_eq!(parse_action("stop:42").unwrap(), Action::Stop { pid: 42 });
        assert_eq!(parse_action("cont:42").unwrap(), Action::Resume { pid: 42 });
        assert_eq!(
            parse_action("term:42").unwrap(),
            Action::Terminate { pid: 42 }
        );
        assert_eq!(
            parse_action("pageout:42").unwrap(),
            Action::Pageout { pid: 42 }
        );
        assert_eq!(
            parse_action("freeze:/sys/fs/cgroup/user.slice/x").unwrap(),
            Action::FreezeCgroup {
                path: "/sys/fs/cgroup/user.slice/x".into()
            }
        );
        assert_eq!(
            parse_action("thaw:/sys/fs/cgroup/x").unwrap(),
            Action::ThawCgroup {
                path: "/sys/fs/cgroup/x".into()
            }
        );
    }

    /// Наблюдение изнутри — действие, а не отдельный режим: обязано читаться из
    /// истории shell так же, как остальная лестница.
    #[test]
    fn test_parse_action_enter() {
        assert_eq!(
            parse_action("enter:4242").unwrap(),
            Action::Enter { pid: 4242 }
        );
        assert!(parse_action("enter:").is_err());
    }

    /// Число в МиБ, путь — до последнего двоеточия; `max` снимает лимит.
    #[test]
    fn test_parse_action_sizes_are_mib() {
        assert_eq!(
            parse_action("high:/sys/fs/cgroup/x:512").unwrap(),
            Action::CapMemoryHigh {
                path: "/sys/fs/cgroup/x".into(),
                kb: Some(512 * 1024),
            }
        );
        assert_eq!(
            parse_action("high:/sys/fs/cgroup/x:max").unwrap(),
            Action::CapMemoryHigh {
                path: "/sys/fs/cgroup/x".into(),
                kb: None,
            }
        );
        assert_eq!(
            parse_action("reclaim:/sys/fs/cgroup/x:64").unwrap(),
            Action::Reclaim {
                path: "/sys/fs/cgroup/x".into(),
                kb: 64 * 1024,
            }
        );
    }

    #[test]
    fn test_parse_action_rejects_garbage() {
        assert!(
            parse_action("kill").is_err(),
            "без цели действие не имеет смысла"
        );
        assert!(parse_action("kill:abc").is_err());
        assert!(parse_action("poison:1").is_err());
        assert!(
            parse_action("kill:-1").is_err(),
            "отрицательный pid — это процессная группа"
        );
        assert!(
            parse_action("high:/sys/fs/cgroup/x").is_err(),
            "лимит без числа — не лимит"
        );
        assert!(parse_action("high:/x:notanumber").is_err());
        assert!(parse_action("reclaim:/x").is_err());
    }

    /// Неизвестная тема — ошибка запуска, а не молчаливое «возьмём edge»: иначе
    /// опечатка в флаге выглядит как то, что пользователь просил.
    #[test]
    fn test_theme_flag_is_case_forgiving_but_not_made_up() {
        assert_eq!(parse_theme("edge").unwrap(), ThemeName::Edge);
        assert_eq!(parse_theme("LIGHT").unwrap(), ThemeName::Light);
        assert_eq!(parse_theme(" dark ").unwrap(), ThemeName::Dark);
        let err = parse_theme("monokai").unwrap_err();
        assert!(
            err.contains("edge") && err.contains("dark") && err.contains("light"),
            "сообщение обязано перечислять существующие темы: {err}"
        );
    }

    /// `--lang` принимает только `auto` и коды, действительно собранные в
    /// бинарник: список замкнут вместе с каталогами, поэтому проверка идёт по
    /// `i18n::available()`, а не по тексту сообщения об ошибке.
    #[test]
    fn test_lang_flag_accepts_collected_codes_only() {
        assert_eq!(parse_lang("auto").unwrap(), "auto");
        assert_eq!(parse_lang(" AUTO ").unwrap(), "auto");
        assert_eq!(parse_lang("RU").unwrap(), "ru", "регистр — дело флага");
        for language in i18n::available() {
            assert_eq!(parse_lang(language.code).unwrap(), language.code);
        }
        let err = parse_lang("klingon").unwrap_err();
        assert!(
            err.contains("auto"),
            "автоопределение обязано быть в списке: {err}"
        );
        for language in i18n::available() {
            assert!(
                err.contains(language.code),
                "сообщение обязано перечислять собранный язык {}: {err}",
                language.code
            );
        }
    }

    /// `--refresh` — настоящий флаг, а не украшение: принимает положительное число
    /// секунд или `manual`, живёт только в TUI и обещает в `--help` ровно тот шаг,
    /// который стоит в коде, а не тот, что был на момент правки строки помощи.
    #[test]
    fn test_refresh_flag_is_positive_tui_only_and_agrees_with_help() {
        assert_eq!(
            parse_refresh("10").unwrap(),
            Cadence::Timed(Duration::from_secs(10))
        );
        assert_eq!(
            parse_refresh(" 5 ").unwrap(),
            Cadence::Timed(Duration::from_secs(5)),
            "пробел — не опечатка"
        );
        assert_eq!(
            parse_refresh("MANUAL").unwrap(),
            Cadence::Manual,
            "регистр — дело флага, как у темы и языка"
        );
        assert!(
            parse_refresh("0").is_err(),
            "ноль секунд — это гонка по /proc, а не интервал"
        );
        let err = parse_refresh("0").unwrap_err();
        assert!(
            err.contains("manual"),
            "отказ обязан подсказать честный способ не обновлять самому: {err}"
        );
        assert!(parse_refresh("полсекунды").is_err());
        assert!(parse_refresh("-1").is_err());
        assert!(
            parse_refresh("автоматом").is_err(),
            "выдуманных режимов нет"
        );

        let secs = linux_ram_tool::tui::REFRESH.as_secs().to_string();
        assert!(
            REFRESH_HELP.contains(&secs),
            "--help обещает не тот шаг, что в коде: {REFRESH_HELP} против {secs} с"
        );

        assert_eq!(
            cadence(Some(Cadence::Manual), true).unwrap(),
            Cadence::Manual
        );
        assert_eq!(
            cadence(None, true).unwrap(),
            Cadence::default(),
            "без флага — шаг из кода, а не догадка"
        );
        let err = cadence(Some(Cadence::Manual), false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--json") && err.contains("--act"),
            "отказ обязан назвать режимы, где интервала нет: {err}"
        );
    }

    /// Бюджеты обхода — настоящие настройки запуска, а не украшение: каждое число
    /// больше нуля, глубина в пределах `u8`, живут только в TUI и обещают в
    /// `--help` ровно те пределы, что стоят по умолчанию в коде [`du::Budget`] —
    /// образцом служит проверка у `--refresh`.
    #[test]
    fn test_du_flags_are_positive_tui_only_and_agree_with_help() {
        assert_eq!(parse_du_count("123").unwrap(), 123);
        assert_eq!(parse_du_count(" 7 ").unwrap(), 7, "пробел — не опечатка");
        assert!(
            parse_du_count("0").is_err(),
            "ноль узлов — запрет смотреть, а не бюджет"
        );
        assert!(parse_du_count("-5").is_err());
        assert!(parse_du_count("дерево").is_err());

        assert_eq!(parse_du_depth("12").unwrap(), 12);
        assert_eq!(parse_du_depth(" 3 ").unwrap(), 3, "пробел — не опечатка");
        for bad in ["0", "-1", "256", "глубина"] {
            assert!(
                parse_du_depth(bad).is_err(),
                "{bad} — не глубина: ноль и «не входить никуда» одно и то же"
            );
        }

        let base = du::Budget::default();
        assert!(
            DU_BUDGET_HELP.contains(&base.nodes.to_string()),
            "--help обещает не тот предел узлов, что в коде: {DU_BUDGET_HELP}"
        );
        assert!(
            DU_DEPTH_HELP.contains(&base.depth.to_string()),
            "--help обещает не ту глубину, что в коде: {DU_DEPTH_HELP}"
        );
        assert!(
            DU_PER_DIR_HELP.contains(&base.per_dir.to_string()),
            "--help обещает не тот предел записей, что в коде: {DU_PER_DIR_HELP}"
        );

        // Без флагов — дефолты кода; заданный флаг меняет только своё поле.
        let b = du_budget_of(None, None, None, true).unwrap();
        assert_eq!(
            (b.nodes, b.depth, b.per_dir),
            (base.nodes, base.depth, base.per_dir)
        );
        let b = du_budget_of(Some(50_000), None, Some(10), true).unwrap();
        assert_eq!(b.nodes, 50_000);
        assert_eq!(b.depth, base.depth, "чужой предел не имеет права уехать");
        assert_eq!(b.per_dir, 10);

        let err = du_budget_of(Some(1), None, None, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("--json") && err.contains("--act"),
            "отказ обязан назвать режимы, где дерева нет: {err}"
        );
    }
}
