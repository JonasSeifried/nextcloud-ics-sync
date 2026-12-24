use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use dotenv::dotenv;
use log::LevelFilter;
use nextcloud_ics_sync::config::{Account, Config};

/// Simple program to sync an ICS calendar to a Nextcloud calendar.
#[derive(Parser, Debug)]
#[command(version, about = "A calendar synchronization tool", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Synchronizes events with the calendar provider [DEFAULT]
    Sync,
    /// Fetch available calendar ids (alias `fetch`)
    #[clap(alias = "fetch")]
    FetchCalendars,
    /// Delete all synced events (alias `delete`)
    #[clap(alias = "delete")]
    DeleteSyncedEvents,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    load_dotenv()?;
    init_logging();

    match cli.command {
        Some(Commands::FetchCalendars) => print_available_calendar_ids().await,
        Some(Commands::DeleteSyncedEvents) => {
            nextcloud_ics_sync::delete_synced_events(&Config::from_env()?).await
        }
        None | Some(Commands::Sync) => {
            nextcloud_ics_sync::sync_calendar(&Config::from_env()?).await
        }
    }
}

/// A broken line hides all variables after it. Going on could, for example, sync without the FEED_ID.
fn load_dotenv() -> Result<()> {
    match dotenv() {
        // The error itself would show the line, which may hold a password.
        Err(dotenv::Error::LineParse(..)) => {
            bail!("The .env file has an invalid line (values with spaces need quotes)")
        }
        Err(error) if !error.not_found() => bail!("Failed to read the .env file"),
        _ => Ok(()),
    }
}

/// The HTTP libraries may log full URLs and headers, so they are limited to warnings.
fn init_logging() {
    let mut builder = env_logger::Builder::from_default_env();
    for module in ["reqwest", "hyper", "h2", "tower_http"] {
        builder.filter_module(module, LevelFilter::Warn);
    }
    builder.init();
}

async fn print_available_calendar_ids() -> Result<()> {
    let ids = nextcloud_ics_sync::fetch_calendar_ids(&Account::from_env()?).await?;
    println!("\nAvailable Calendars: [{}]\n", ids.join(", "));
    Ok(())
}
