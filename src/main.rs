use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::Parser;
use linux_ram_tool::control::{Action, Engine, Journal};

#[derive(Parser)]
#[command(about = "RAM monitoring and management — full accounting ledger")]
struct Cli {
    /// Только снимок, без TUI (JSON в stdout)
    #[arg(long)]
    json: bool,
    /// Одноразовое действие: kill:<pid> | cgroup:<путь> | reap:<pid> | shm:<shmid>
    #[arg(long, value_name = "ДЕЙСТВИЕ")]
    act: Option<String>,
    /// Исполнить по-настоящему. Без этого флага — dry-run: показать и выйти.
    #[arg(long)]
    apply: bool,
    /// Дописать журнал действий в JSONL
    #[arg(long, value_name = "ФАЙЛ")]
    journal: Option<PathBuf>,
}

/// Разбор `--act`. Формат намеренно плоский: действие должно читаться в истории shell.
fn parse_action(s: &str) -> Result<Action> {
    let (kind, arg) = s.split_once(':').ok_or_else(|| {
        anyhow::anyhow!("формат kill:<pid> | cgroup:<путь> | reap:<pid> | shm:<id>")
    })?;
    let bad = || anyhow::anyhow!("не удалось разобрать аргумент «{arg}»");
    Ok(match kind {
        "kill" => Action::Kill {
            pid: arg.parse().map_err(|_| bad())?,
        },
        "reap" => Action::ReapGhosts {
            pid: arg.parse().map_err(|_| bad())?,
        },
        "shm" => Action::RemoveShm {
            shmid: arg.parse().map_err(|_| bad())?,
        },
        "cgroup" => Action::KillCgroup {
            path: arg.to_string(),
        },
        other => bail!("неизвестное действие «{other}»"),
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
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
        let outcome = Engine::new(&snap).run(&action, !cli.apply);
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
    linux_ram_tool::tui::run()?;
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
    }
}
