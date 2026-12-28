use clap::Parser;

#[derive(Parser)]
#[command(about = "RAM monitoring and management — full accounting ledger")]
struct Cli {
    /// Только снимок, без TUI (JSON в stdout)
    #[arg(long)]
    json: bool,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&linux_ram_tool::ledger::snapshot()?)?
        );
        return Ok(());
    }
    linux_ram_tool::tui::run()?;
    Ok(())
}
