use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use comfy_table::{Cell, Color, Table};
use thirai_backend_web::render_qr_terminal;
use thirai_client::Client;
use thirai_core::ipc::{
    CastStartParams, CastStopParams, DevicesAddParams, WebConfirmPinParams, WebShareParams,
};
use thirai_core::{
    AppPaths, BackendKind, CastError, CheckStatus, Config, ProfilePreset, SourceKind, exit_code,
};

#[derive(Parser)]
#[command(
    name = "thirai",
    version,
    about = "Cast your Linux desktop to TVs and web browsers"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Discover receivers on the local network
    Scan {
        /// Seconds to wait for discoveries
        #[arg(short, long, default_value_t = 4)]
        seconds: u64,
    },
    /// List known / discovered devices
    Devices {
        #[arg(long)]
        backend: Option<BackendKind>,
    },
    /// Mirror your screen or window to a receiver
    Start(StartArgs),
    /// Start a browser-based Web receiver session and print URL + QR
    Web(WebArgs),
    /// Confirm a Web receiver PIN from the host
    Pin { session_id: String, pin: String },
    /// Show active cast sessions and statistics
    Status {
        #[arg(long)]
        stats: bool,
    },
    /// Stop one or all active cast sessions
    Stop {
        session_id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Run environment diagnostics
    Doctor,
    /// Manually register a receiver by IP or UPnP description URL
    Add {
        #[arg(long)]
        backend: BackendKind,
        address: String,
    },
    /// Read or update configuration values
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Run thiraid daemon in the foreground
    Daemon,
}

#[derive(Args)]
struct StartArgs {
    /// Device name, IP, or device ID
    target: String,
    #[arg(long)]
    monitor: Option<u32>,
    #[arg(long)]
    window: bool,
    #[arg(long)]
    test: bool,
    #[arg(long)]
    profile: Option<ProfilePreset>,
    #[arg(long)]
    no_audio: bool,
}

#[derive(Args)]
struct WebArgs {
    #[arg(long)]
    monitor: Option<u32>,
    #[arg(long)]
    window: bool,
    #[arg(long)]
    test: bool,
    #[arg(long)]
    profile: Option<ProfilePreset>,
    #[arg(long)]
    no_audio: bool,
}

#[derive(Subcommand)]
enum ConfigAction {
    Get { key: String },
    Set { key: String, value: String },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::from(exit_code::OK as u8),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(e.to_exit_code() as u8)
        }
    }
}

fn run(cli: Cli) -> thirai_core::Result<()> {
    let paths = AppPaths::discover();
    let client = Client::new(paths.socket_path());

    match cli.command {
        Commands::Daemon => {
            let status = std::process::Command::new("thiraid")
                .status()
                .map_err(|e| {
                    CastError::DaemonUnreachable(format!("failed to exec thiraid: {e}"))
                })?;
            if !status.success() {
                return Err(CastError::DaemonUnreachable(
                    "thiraid exited with error".into(),
                ));
            }
            Ok(())
        }
        Commands::Config { action } => {
            let cfg_path = paths.config_file();
            match action {
                ConfigAction::Get { key } => {
                    println!("{}", Config::load_from(&cfg_path)?.get_key(&key)?);
                }
                ConfigAction::Set { key, value } if client.is_daemon_running() => {
                    let applied = client.set_config(&key, &value)?;
                    println!("updated {key} = {value}");
                    if applied.restart_required {
                        println!("Restart thiraid for this to take effect.");
                    }
                }
                ConfigAction::Set { key, value } => {
                    let mut cfg = Config::load_from(&cfg_path)?;
                    cfg.set_key(&key, &value)?;
                    cfg.save_to(&cfg_path)?;
                    println!("updated {key} = {value}");
                }
            }
            Ok(())
        }
        Commands::Scan { seconds } => {
            client.start_discovery()?;
            println!("Scanning LAN for receivers ({seconds}s)...");
            std::thread::sleep(Duration::from_secs(seconds));
            print_devices_table(&client.devices(None)?);
            Ok(())
        }
        Commands::Devices { backend } => {
            print_devices_table(&client.devices(backend)?);
            Ok(())
        }
        Commands::Add { backend, address } => {
            let dev = client.add_device(DevicesAddParams { backend, address })?;
            println!("Added {} [{}] ({})", dev.name, dev.backend, dev.id);
            Ok(())
        }
        Commands::Start(args) => {
            let session = client.start_cast(CastStartParams {
                target: args.target,
                source: build_source(args.monitor, args.window, args.test),
                profile: args.profile,
                audio: !args.no_audio,
            })?;
            println!(
                "Casting to {} [{}] — session {}",
                session.device_name, session.backend, session.session_id
            );
            Ok(())
        }
        Commands::Web(args) => {
            let res = client.share_to_browser(WebShareParams {
                source: build_source(args.monitor, args.window, args.test),
                profile: args.profile,
                audio: !args.no_audio,
            })?;
            println!("Open this URL in your TV browser:\n  {}\n", res.url);
            if let Ok(qr) = render_qr_terminal(&res.url) {
                println!("{qr}");
            }
            if let Some(pin) = res.pin {
                println!(
                    "PIN: {pin} (enter on the TV, or run `thirai pin {} {pin}`)",
                    res.session_id
                );
            }
            println!("Session ID: {}", res.session_id);
            Ok(())
        }
        Commands::Pin { session_id, pin } => {
            client.confirm_pin(WebConfirmPinParams { session_id, pin })?;
            println!("PIN confirmed.");
            Ok(())
        }
        Commands::Status { stats } => {
            print_sessions_table(&client.sessions()?, stats);
            Ok(())
        }
        Commands::Stop { session_id, all } => {
            let count = client.stop(CastStopParams { session_id, all })?;
            println!("Stopped {count} session(s).");
            Ok(())
        }
        Commands::Doctor => {
            print_doctor_table(&client.doctor()?);
            Ok(())
        }
    }
}

fn build_source(monitor: Option<u32>, window: bool, test: bool) -> SourceKind {
    if test {
        SourceKind::Test
    } else if window {
        SourceKind::Window
    } else {
        SourceKind::Monitor { index: monitor }
    }
}

fn print_devices_table(devices: &[thirai_core::Device]) {
    if devices.is_empty() {
        println!("No devices discovered.");
        return;
    }
    let mut table = Table::new();
    table.set_header(vec!["Name", "Backend", "Address", "ID"]);
    for d in devices {
        table.add_row(vec![
            d.name.clone(),
            d.backend.to_string(),
            if d.addr.is_unspecified() {
                "Wi-Fi Direct".to_string()
            } else {
                d.addr.to_string()
            },
            d.id.to_string(),
        ]);
    }
    println!("{table}");
}

fn print_sessions_table(sessions: &[thirai_core::SessionInfo], show_stats: bool) {
    if sessions.is_empty() {
        println!("No active cast sessions.");
        return;
    }
    let mut table = Table::new();
    if show_stats {
        table.set_header(vec![
            "Session ID",
            "Device",
            "Backend",
            "State",
            "FPS",
            "Bitrate",
            "Clients",
            "Est. Latency",
        ]);
    } else {
        table.set_header(vec!["Session ID", "Device", "Backend", "State"]);
    }
    for s in sessions {
        if show_stats {
            table.add_row(vec![
                s.session_id.clone(),
                s.device_name.clone(),
                s.backend.to_string(),
                format!("{:?}", s.state),
                format!("{:.0}", s.stats.encode_fps),
                format!("{} kbps", s.stats.bitrate_kbps),
                s.stats.active_clients.to_string(),
                format!("{} ms", s.stats.estimated_latency_ms),
            ]);
        } else {
            table.add_row(vec![
                s.session_id.clone(),
                s.device_name.clone(),
                s.backend.to_string(),
                format!("{:?}", s.state),
            ]);
        }
    }
    println!("{table}");
}

fn print_doctor_table(checks: &[thirai_core::DoctorCheck]) {
    let mut table = Table::new();
    table.set_header(vec!["Check", "Status", "Detail", "Hint"]);
    for c in checks {
        let status_cell = match c.status {
            CheckStatus::Pass => Cell::new("PASS").fg(Color::Green),
            CheckStatus::Warn => Cell::new("WARN").fg(Color::Yellow),
            CheckStatus::Fail => Cell::new("FAIL").fg(Color::Red),
        };
        table.add_row(vec![
            Cell::new(&c.name),
            status_cell,
            Cell::new(&c.detail),
            Cell::new(c.hint.as_deref().unwrap_or("")),
        ]);
    }
    println!("{table}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_subcommands() {
        let p = Cli::try_parse_from([
            "thirai",
            "start",
            "Living Room TV",
            "--profile",
            "lowlat",
            "--no-audio",
        ])
        .unwrap();
        match p.command {
            Commands::Start(args) => {
                assert_eq!(args.target, "Living Room TV");
                assert_eq!(args.profile, Some(ProfilePreset::LowLat));
                assert!(args.no_audio);
            }
            _ => panic!("expected Start"),
        }
    }
}
