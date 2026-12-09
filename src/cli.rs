use crate::init_logging;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
#[cfg(all(feature = "xdp", target_os = "linux"))]
use std::net::Ipv4Addr;
use std::path::PathBuf;

const DEFAULT_PORT: u16 = 3000;

#[derive(Parser)]
#[command(name = "nano-web")]
#[command(about = "Static file server built with Rust")]
#[command(
    long_about = "Static file server built with Rust\nRepository: https://github.com/radiosilence/nano-web"
)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    #[arg(long = "dir", default_value = "public")]
    #[arg(help = "Directory to serve")]
    pub dir: PathBuf,

    #[arg(short = 'p', long = "port", default_value_t = DEFAULT_PORT)]
    #[arg(help = "Port to listen on")]
    pub port: u16,

    #[arg(short = 'd', long = "dev")]
    #[arg(help = "Check/reload files if modified")]
    pub dev: bool,

    #[arg(long = "spa")]
    #[arg(help = "Enable SPA mode (serve index.html for all routes)")]
    pub spa: bool,

    #[arg(long = "config-prefix", default_value = "VITE_")]
    #[arg(help = "Environment variable prefix for config injection")]
    pub config_prefix: String,

    #[arg(long = "log-level", default_value = "info")]
    #[arg(help = "Log level (debug, info, warn, error)")]
    pub log_level: String,

    #[arg(long = "log-format", default_value = "console")]
    #[arg(help = "Log format (json, console)")]
    pub log_format: String,

    #[arg(long = "log-requests")]
    #[arg(help = "Log HTTP requests")]
    pub log_requests: bool,
}

#[derive(Subcommand)]
pub enum Commands {
    #[command(about = "Start the web server")]
    Serve {
        #[arg(help = "Directory to serve")]
        directory: Option<PathBuf>,

        #[arg(short = 'p', long = "port")]
        #[arg(help = "Port to listen on")]
        port: Option<u16>,

        #[arg(short = 'd', long = "dev")]
        #[arg(help = "Check/reload files if modified")]
        dev: bool,

        #[arg(long = "spa")]
        #[arg(help = "Enable SPA mode (serve index.html for all routes)")]
        spa: bool,

        #[arg(long = "config-prefix")]
        #[arg(help = "Environment variable prefix for config injection")]
        config_prefix: Option<String>,

        #[arg(long = "log-level")]
        #[arg(help = "Log level (debug, info, warn, error)")]
        log_level: Option<String>,

        #[arg(long = "log-format")]
        #[arg(help = "Log format (json, console)")]
        log_format: Option<String>,

        #[arg(long = "log-requests")]
        #[arg(help = "Log HTTP requests")]
        log_requests: bool,
    },
    #[cfg(all(feature = "xdp", target_os = "linux"))]
    #[command(
        about = "Serve through AF_XDP with nano-web's own TCP (experimental)",
        long_about = "Serve through AF_XDP with nano-web's own TCP (experimental)\n\nAn XDP program hands this port's IPv4 TCP to nano-web, past the kernel's TCP stack. Needs Linux 5.9, and root or CAP_BPF, CAP_NET_ADMIN, CAP_NET_RAW and CAP_IPC_LOCK; see docs/xdp.md."
    )]
    ServeXdp {
        #[arg(help = "Directory to serve")]
        directory: Option<PathBuf>,

        #[arg(long = "iface")]
        #[arg(help = "Interface to take the port's packets from")]
        iface: String,

        #[arg(short = 'p', long = "port")]
        #[arg(help = "Port to answer on")]
        port: Option<u16>,

        #[arg(long = "addr")]
        #[arg(help = "IPv4 address to answer on, repeated for more [default: the interface's]")]
        addrs: Vec<Ipv4Addr>,

        #[arg(long = "queue")]
        #[arg(help = "Serve only this receive queue [default: every queue]")]
        queue: Option<u32>,

        #[arg(long = "max-connections", default_value_t = 10_000)]
        #[arg(help = "Connections held at once; past this, new ones are refused")]
        max_connections: usize,

        #[arg(long = "spa")]
        #[arg(help = "Enable SPA mode (serve index.html for all routes)")]
        spa: bool,

        #[arg(long = "config-prefix")]
        #[arg(help = "Environment variable prefix for config injection")]
        config_prefix: Option<String>,
    },
    #[command(about = "Show version information")]
    Version,
    #[command(about = "Generate completion script")]
    Completion {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

impl Cli {
    pub async fn run(self) -> Result<()> {
        // Initialize logging with defaults for non-serve commands
        if self.command.is_none() || !matches!(self.command, Some(Commands::Serve { .. })) {
            init_logging(&self.log_level, &self.log_format);
        }

        match self.command {
            Some(Commands::Serve {
                ref directory,
                port,
                dev,
                spa,
                config_prefix,
                log_level,
                log_format,
                log_requests,
            }) => {
                let public_dir = self.dir.clone();
                let serve_dir = directory.clone().unwrap_or(public_dir);

                // Use subcommand values or fall back to global defaults
                let final_log_level = log_level.unwrap_or(self.log_level);
                let final_log_format = log_format.unwrap_or(self.log_format);

                // Initialize logging with final values
                init_logging(&final_log_level, &final_log_format);

                crate::server::start_server(crate::server::ServeConfig {
                    public_dir: serve_dir,
                    port: port.unwrap_or(self.port),
                    dev: dev || self.dev,
                    spa_mode: spa || self.spa,
                    config_prefix: config_prefix.unwrap_or(self.config_prefix),
                    log_requests: log_requests || self.log_requests,
                })
                .await
            }
            #[cfg(all(feature = "xdp", target_os = "linux"))]
            Some(Commands::ServeXdp {
                ref directory,
                ref iface,
                port,
                ref addrs,
                queue,
                max_connections,
                spa,
                ref config_prefix,
            }) => {
                if self.dev || self.log_requests {
                    tracing::warn!(
                        "serve-xdp neither reloads files nor logs requests: --dev and \
                         --log-requests do nothing here"
                    );
                }
                crate::xdp::serve(&crate::xdp::XdpConfig {
                    public_dir: directory.clone().unwrap_or_else(|| self.dir.clone()),
                    iface: iface.clone(),
                    port: port.unwrap_or(self.port),
                    addrs: addrs.clone(),
                    queue,
                    max_connections,
                    spa_mode: spa || self.spa,
                    config_prefix: config_prefix
                        .clone()
                        .unwrap_or_else(|| self.config_prefix.clone()),
                })
            }
            Some(Commands::Version) => {
                println!("{}", full_version());
                println!("Static file server built with Rust");
                println!("Repository: https://github.com/radiosilence/nano-web");
                Ok(())
            }
            Some(Commands::Completion { shell }) => {
                generate_completion(shell);
                Ok(())
            }
            None => {
                // Show help when no subcommand is provided
                let mut cmd = Self::command();
                cmd.print_help()?;
                Ok(())
            }
        }
    }
}

fn full_version() -> String {
    format!("nano-web v{}", env!("CARGO_PKG_VERSION"))
}

fn generate_completion(shell: clap_complete::Shell) {
    use clap_complete::generate;
    use std::io;

    let mut cmd = Cli::command();
    generate(shell, &mut cmd, "nano-web", &mut io::stdout());
}
