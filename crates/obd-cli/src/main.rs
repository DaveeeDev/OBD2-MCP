//! Single unified `obd-mcp` binary (`serve`, `bench-check`, `setup`).

mod bench_check;
mod mcp_params;
mod mcp_server;
mod setup;
mod transport_factory;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use obd_types::{
    TransportBackendName, default_user_config_dir, default_user_data_dir, load_server_config,
};
use tracing_subscriber::EnvFilter;

use crate::transport_factory::build_cli_runtime;

#[derive(Debug, Parser)]
#[command(
    name = "obd-mcp",
    version,
    about = "Read-only-by-default OBD II & UDS Diagnostic MCP Server"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TransportMode {
    Stdio,
    Http,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BackendArg {
    Mock,
    J2534Native,
    Socketcan,
    J2534DllBridge,
}

impl From<BackendArg> for TransportBackendName {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Mock => Self::Mock,
            BackendArg::J2534Native => Self::J2534Native,
            BackendArg::Socketcan => Self::Socketcan,
            BackendArg::J2534DllBridge => Self::J2534DllBridge,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Start the MCP server (stdio by default, or Streamable HTTP with --transport http).
    Serve {
        /// Path to `config/server.yaml`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// MCP transport protocol.
        #[arg(long, value_enum, default_value_t = TransportMode::Stdio)]
        transport: TransportMode,
        /// Bind host for `--transport http` (loopback only by default).
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port for `--transport http`.
        #[arg(long, default_value_t = 8765)]
        port: u16,
        /// Optional transport backend override (`mock`, `j2534-native`, `socketcan`, `j2534-dll-bridge`).
        #[arg(long, value_enum)]
        backend: Option<BackendArg>,
    },
    /// Verify adapter connectivity, battery voltage, and optional ECU probes.
    BenchCheck {
        /// Path to `config/server.yaml`.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Optional transport backend override.
        #[arg(long, value_enum)]
        backend: Option<BackendArg>,
        /// Probe every ECU in the active profile for identification info.
        #[arg(long)]
        probe_ecus: bool,
        /// Compact human-readable terminal summary instead of verbose JSON.
        #[arg(long)]
        short: bool,
    },
    /// Interactive configuration wizard generating `config/server.yaml` and MCP client JSON.
    Setup {
        /// Project root directory (auto-detected if omitted).
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Accept defaults without interactive prompts.
        #[arg(long)]
        non_interactive: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    // Log strictly to stderr so stdout remains clean for MCP JSON-RPC frames.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .try_init();

    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Serve {
            config,
            transport,
            host,
            port,
            backend,
        } => match load_server_config(config.as_deref()) {
            Ok((mut cfg, root)) => {
                if let Some(b) = backend {
                    cfg.transport.backend = b.into();
                }
                match build_cli_runtime(cfg, &root) {
                    Ok(svc) => match transport {
                        TransportMode::Stdio => mcp_server::serve_stdio(svc).await,
                        TransportMode::Http => mcp_server::serve_http(svc, &host, port).await,
                    },
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        Commands::BenchCheck {
            config,
            backend,
            probe_ecus,
            short,
        } => load_server_config(config.as_deref()).and_then(|(cfg, root)| {
            bench_check::run_bench_check(cfg, &root, backend.map(Into::into), probe_ecus, short)
        }),
        Commands::Setup {
            project_root,
            non_interactive,
        } => {
            if let Some(root) = project_root {
                setup::run_setup(&root, &root, non_interactive)
            } else {
                let cfg_dir = default_user_config_dir();
                let data_dir = default_user_data_dir();
                setup::run_setup(&cfg_dir, &data_dir, non_interactive)
            }
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error [{}]: {err}", err.code());
            ExitCode::FAILURE
        }
    }
}
