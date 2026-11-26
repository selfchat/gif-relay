//! selfchat-gif-relay: GIF search for selfchat apps without a key of their own.
//!
//!   selfchat-gif-relay            runs it (the same as `run`)
//!   selfchat-gif-relay address    prints the address to give the app

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use selfchat_gif_relay::limits::Limits;
use selfchat_gif_relay::{address_of, Config, GifRelay};
use selfchat_gifs::GifService;

#[derive(Parser)]
#[command(name = "selfchat-gif-relay", version, about = "GIF search for selfchat apps without a key of their own")]
struct Cli {
    /// Where the GIF relay keeps its key, which its address comes from.
    #[arg(long, env = "SELFCHAT_DATA_DIR", default_value = "data", global = true)]
    data_dir: PathBuf,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Runs the GIF relay.
    Run(Box<Run>),
    /// Prints the GIF relay's address, to paste into the app (Settings ›
    /// Media › GIFs › Your own GIF relay). Makes the key if there isn't one.
    Address,
}

#[derive(Args)]
struct Run {
    /// A KLIPY app key.
    #[arg(long, env = "SELFCHAT_KLIPY_KEY", hide_env_values = true)]
    klipy_key: Option<String>,
    /// A file holding the KLIPY key, instead (a Docker secret, say).
    #[arg(long, env = "SELFCHAT_KLIPY_KEY_FILE")]
    klipy_key_file: Option<PathBuf>,
    /// A GIPHY API key. With a KLIPY key too, searches ask both and mix the
    /// answers.
    #[arg(long, env = "SELFCHAT_GIPHY_KEY", hide_env_values = true)]
    giphy_key: Option<String>,
    /// A file holding the GIPHY key, instead.
    #[arg(long, env = "SELFCHAT_GIPHY_KEY_FILE")]
    giphy_key_file: Option<PathBuf>,

    /// Searches each account may make in an hour (0: no limit).
    #[arg(long, env = "SELFCHAT_SEARCHES_PER_HOUR", default_value_t = Limits::default().searches_per_account)]
    searches_per_hour: u32,
    /// Searches from one address in an hour, whatever the account.
    #[arg(long, env = "SELFCHAT_SEARCHES_PER_HOUR_PER_ADDRESS", default_value_t = Limits::default().searches_per_address)]
    searches_per_hour_per_address: u32,
    /// GIFs each account may fetch in an hour (a page of results shows 24).
    #[arg(long, env = "SELFCHAT_GIFS_PER_HOUR", default_value_t = Limits::default().gifs_per_account)]
    gifs_per_hour: u32,
    /// GIFs fetched from one address in an hour.
    #[arg(long, env = "SELFCHAT_GIFS_PER_HOUR_PER_ADDRESS", default_value_t = Limits::default().gifs_per_address)]
    gifs_per_hour_per_address: u32,
    /// Searches in an hour from everyone together: set it under your GIF
    /// service key's own hourly limit (0: no limit).
    #[arg(long, env = "SELFCHAT_SEARCHES_PER_HOUR_TOTAL", default_value_t = 0)]
    searches_per_hour_total: u32,

    /// Memory for GIFs many people fetch, in megabytes.
    #[arg(long, env = "SELFCHAT_CACHE_MB", default_value_t = 256)]
    cache_mb: usize,

    /// The UDP port to listen on (0: any free port). Open it in your
    /// firewall so devices connect directly, which also lets the limit per
    /// address work: through a relay, a device's address is hidden.
    #[arg(long, env = "SELFCHAT_PORT", default_value_t = 0)]
    port: u16,

    /// Don't use iroh's public relays: only devices that can connect
    /// directly reach the GIF relay.
    #[arg(long, env = "SELFCHAT_NO_RELAYS")]
    no_relays: bool,
}

impl Default for Run {
    fn default() -> Self {
        Run::parse_from(["run"])
    }
}

#[derive(Parser)]
struct RunOnly {
    #[command(flatten)]
    run: Run,
}

impl Run {
    fn parse_from<I: IntoIterator<Item = &'static str>>(args: I) -> Self {
        RunOnly::parse_from(args).run
    }
}

/// The GIF services from the keys given, KLIPY first. A key's file wins
/// over the key itself.
fn services(run: &Run) -> Result<Vec<GifService>> {
    let key = |key: &Option<String>, file: &Option<PathBuf>, name: &str| -> Result<Option<String>> {
        let key = match file {
            Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("couldn't read the {name} key file {}", path.display()))?),
            None => key.clone(),
        };
        Ok(key.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()))
    };
    let mut services = Vec::new();
    services.extend(key(&run.klipy_key, &run.klipy_key_file, "KLIPY")?.map(GifService::klipy));
    services.extend(key(&run.giphy_key, &run.giphy_key_file, "GIPHY")?.map(GifService::giphy));
    if services.is_empty() {
        bail!("no GIF service key: set SELFCHAT_KLIPY_KEY or SELFCHAT_GIPHY_KEY (in the .env file next to docker-compose.yml)");
    }
    Ok(services)
}

/// The GIF relay's key, made on first start and kept in the data folder.
fn secret(data_dir: &Path) -> Result<[u8; 32]> {
    let path = data_dir.join("gif-relay.key");
    match std::fs::read(&path) {
        Ok(bytes) => bytes.try_into().map_err(|_| anyhow::anyhow!("{} isn't a GIF relay key", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(data_dir).with_context(|| format!("couldn't make the data folder {}", data_dir.display()))?;
            let secret: [u8; 32] = rand::random();
            write_private(&path, &secret).with_context(|| format!("couldn't save the key in {}", path.display()))?;
            Ok(secret)
        }
        Err(e) => Err(e).with_context(|| format!("couldn't read {}", path.display())),
    }
}

/// Writes a file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

#[tokio::main]
async fn main() -> Result<()> {
    // iroh logs only warnings: its info and debug lines name the devices
    // that connect.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,iroh=warn,iroh_quinn=warn,iroh_relay=warn,mainline=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    let secret = secret(&cli.data_dir)?;
    let run = match cli.command {
        Some(Command::Address) => {
            println!("{}", address_of(&secret));
            return Ok(());
        }
        Some(Command::Run(run)) => *run,
        None => Run::default(),
    };
    let services = services(&run)?;
    let names: Vec<&str> = services.iter().map(|s| s.provider.name()).collect();
    let relay = GifRelay::start(Config {
        services,
        limits: Limits {
            searches_per_account: run.searches_per_hour,
            searches_per_address: run.searches_per_hour_per_address,
            gifs_per_account: run.gifs_per_hour,
            gifs_per_address: run.gifs_per_hour_per_address,
            searches_total: run.searches_per_hour_total,
        },
        cache_bytes: run.cache_mb.saturating_mul(1024 * 1024),
        secret,
        relays: !run.no_relays,
        dht: true,
        port: run.port,
        localhost_only: false,
    })
    .await
    .context("couldn't start the GIF relay")?;
    tracing::info!(address = %relay.address(), services = ?names, "GIF relay running");
    tokio::signal::ctrl_c().await.ok();
    relay.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_file_wins_and_spaces_are_trimmed() {
        let dir = std::env::temp_dir().join(format!("gif-relay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("klipy");
        std::fs::write(&file, "from-file\n").unwrap();
        let run = Run { klipy_key: Some("ignored".into()), klipy_key_file: Some(file), giphy_key: Some("  g  ".into()), ..Run::default() };
        let s = services(&run).unwrap();
        assert_eq!(s.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(), ["from-file", "g"]);
        let none = Run { klipy_key: Some(" ".into()), ..Run::default() };
        assert!(services(&none).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_key_is_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("gif-relay-key-{}", std::process::id()));
        let first = secret(&dir).unwrap();
        assert_eq!(secret(&dir).unwrap(), first);
        std::fs::remove_dir_all(dir).ok();
    }
}
