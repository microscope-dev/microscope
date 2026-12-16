use std::path::PathBuf;

/// Registers this host with a Microscope server and keeps it registered.
#[derive(clap::Args)]
#[command(after_help = "\
Examples:
  microscope agent run
  microscope agent run --config ./agent.toml
  microscope agent status --json")]
pub struct AgentArgs {
    #[command(subcommand)]
    pub command: AgentCommand,
}

#[derive(clap::Subcommand)]
pub enum AgentCommand {
    /// Enroll this host, then refresh until SIGTERM or SIGINT. SIGHUP
    /// rereads the config.
    Run {
        /// Read FILE instead of /etc/microscope/agent.toml. MICROSCOPE_*
        /// environment variables override it.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,

        /// Run in cluster-agent mode: enroll with kind="cluster", watch cluster-wide
        /// Kubernetes events and nodes, and send /api/agent/v1/goodbye on SIGTERM.
        #[arg(long)]
        cluster: bool,
    },

    /// Print the server, agent id, key fingerprint, state, last refresh,
    /// and last error, from what the agent last wrote. Makes no network
    /// request. Exits 3 when no agent is running.
    Status {
        /// Read FILE instead of /etc/microscope/agent.toml.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,

        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}
