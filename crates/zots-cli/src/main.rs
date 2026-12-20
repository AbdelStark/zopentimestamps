//! # zots - zOpenTimestamps CLI
//!
//! A Zcash blockchain timestamping tool with cypherpunk TUI.
//!
//! ## Commands
//!
//! - `stamp` - Timestamp a file or hash on the Zcash blockchain
//! - `verify` - Verify a timestamp proof against the blockchain
//! - `info` - Display proof information
//! - `encode` - Convert proof to compact embeddable format
//! - `decode` - Convert compact format back to JSON
//! - `wallet` - Wallet management (sync, balance, address)
//! - `nostr` - Publish/fetch proofs via Nostr protocol
//! - `tui` - Launch interactive terminal UI
//!
//! ## Usage
//!
//! ```bash
//! # Timestamp a file
//! zots stamp document.pdf
//!
//! # Verify a proof
//! zots verify document.pdf.zots
//!
//! # Publish proof to Nostr
//! zots nostr publish document.pdf.zots
//!
//! # Fetch proof from Nostr
//! zots nostr fetch note1...
//!
//! # Launch TUI
//! zots tui
//! ```
//!
//! ## Security Warning
//!
//! This is experimental software. Do not use on mainnet with real funds.

mod cli;
mod commands;
mod output;
mod tui;

use clap::Parser;
use cli::{Cli, Commands, LogLevelArg, NostrCommands, WalletCommands};
use tracing_subscriber::filter::LevelFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install rustls crypto provider before any TLS connections
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    dotenvy::dotenv().ok();

    let cli = Cli::parse();
    if !matches!(cli.command, Commands::Tui) {
        init_logging(cli.log_level);
    }

    match cli.command {
        Commands::Stamp {
            file,
            hash,
            output,
            hash_algorithm,
            qr,
            no_wait,
        } => commands::stamp::run(file, hash, output, hash_algorithm.into(), qr, no_wait).await,
        Commands::Verify { proof, file, ufvk } => commands::verify::run(proof, file, ufvk).await,
        Commands::Info { proof } => commands::info::run(proof),
        Commands::Encode { input, qr } => commands::encode::run(input, qr),
        Commands::Decode { compact, output } => commands::decode::run(compact, output),
        Commands::Wallet { command } => match command {
            WalletCommands::Sync => commands::wallet::sync().await,
            WalletCommands::Balance => commands::wallet::balance().await,
            WalletCommands::Address => commands::wallet::address().await,
            WalletCommands::Info => commands::wallet::info().await,
            WalletCommands::Ufvk => commands::wallet::ufvk().await,
        },
        Commands::Nostr { command } => match command {
            NostrCommands::Publish { proof } => commands::nostr::publish(proof).await,
            NostrCommands::Fetch { event_id, output } => {
                commands::nostr::fetch(event_id, output).await
            }
        },
        Commands::Tui => tui::run().await,
    }
}

/// Initialize global logging with the desired level.
fn init_logging(level: LogLevelArg) {
    let level_filter = match level {
        LogLevelArg::Error => LevelFilter::ERROR,
        LogLevelArg::Warn => LevelFilter::WARN,
        LogLevelArg::Info => LevelFilter::INFO,
        LogLevelArg::Debug => LevelFilter::DEBUG,
        LogLevelArg::Trace => LevelFilter::TRACE,
    };

    // Ignore errors if already initialized (e.g., in tests)
    let _ = tracing_subscriber::fmt()
        .with_max_level(level_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}
