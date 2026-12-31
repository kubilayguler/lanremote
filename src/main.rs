// GUI app: no console window.
#![windows_subsystem = "windows"]

mod audio;
mod cable;
mod client;
mod config;
mod desktop;
mod discovery;
mod h264;
mod host;
mod launcher;
mod net;
mod netopt;
mod pano;
mod proto;
mod updater;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "lanremote", about = "LAN remote control: mouse/keyboard + optional screen mirroring")]
struct Cli {
    /// Started by Windows at logon.
    #[arg(long)]
    startup: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Remote view window (started by the main menu).
    Client {
        host: String,
        #[arg(long, default_value_t = proto::DEFAULT_PORT)]
        port: u16,
        #[arg(long, default_value = "")]
        host_name: String,
        #[arg(long)]
        device_id: u64,
        #[arg(long)]
        device_name: String,
        #[arg(long)]
        token: Option<String>,
        #[arg(long, value_enum, default_value_t = proto::Mode::Video)]
        mode: proto::Mode,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 0)]
        bitrate: u32,
        #[arg(long, default_value_t = 100)]
        volume: u32,
        #[arg(long)]
        pinned: bool,
    },
    /// Keyboard hook helper of a viewer window (started by the viewer).
    #[command(hide = true)]
    Keyhook { viewer_pid: u32 },
    /// Installs / removes the UAC helper service (elevated, started by the settings page).
    #[command(hide = true)]
    SecureInstall,
    #[command(hide = true)]
    SecureUninstall,
    #[command(hide = true)]
    SecureService,
    #[command(hide = true)]
    SecureHelper,
    #[command(hide = true)]
    BenchEnc { fps: u32, frames: u32, report: String },
    #[command(hide = true)]
    AudioTest { report: String },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        None => {
            let Some(instance) = desktop::Instance::acquire(cli.startup) else { return Ok(()) };
            updater::run_if_needed();
            launcher::run(instance, cli.startup)
        }
        Some(Cmd::SecureInstall) => host::secure::install(),
        Some(Cmd::SecureUninstall) => host::secure::uninstall(),
        Some(Cmd::SecureService) => host::secure::run_service(),
        Some(Cmd::SecureHelper) => host::secure::run_helper(),
        Some(Cmd::BenchEnc { fps, frames, report }) => host::bench(fps, frames, &report),
        Some(Cmd::AudioTest { report }) => audio::selftest(&report),
        Some(Cmd::Keyhook { viewer_pid }) => client::hook::run_helper(viewer_pid),
        Some(Cmd::Client { host, port, host_name, device_id, device_name, token, mode, fps, bitrate, volume, pinned }) => {
            let host_name = if host_name.is_empty() { host.clone() } else { host_name };
            client::run(client::Config {
                host,
                port,
                host_name,
                device_id,
                device_name,
                token,
                mode,
                fps,
                prefs: client::Prefs { bitrate, volume, pinned },
            })
        }
    }
}
