#[derive(Debug, clap::Subcommand)]
pub enum DeviceCommand {
    /// List saved devices, which are linked, and which agents here may use.
    List,
    /// Link a saved device to this computer.
    #[command(
        after_help = "Run it in a system terminal outside cagents. Linking alone lets no agent use the device; add --allow-agents, or run `cagents device allow-agents NAME` later."
    )]
    Link {
        /// A device name from devices.json.
        name: String,
        /// Also let sessions on this computer start and drive agents there.
        #[arg(long)]
        allow_agents: bool,
    },
    /// Let sessions on this computer start and drive agents on a linked device.
    #[command(after_help = "Run it in a system terminal outside cagents.")]
    AllowAgents {
        /// A linked device's name.
        name: String,
    },
    /// Stop sessions on this computer from using a device.
    #[command(
        after_help = "Their agents there keep running; a person on that device can still reach them."
    )]
    DenyAgents {
        /// A linked device's name.
        name: String,
    },
    /// Forget a device's link on this computer and on the device.
    Unlink {
        /// A linked device's name.
        name: String,
    },
    /// Bring a device to this computer's cagents build so it can connect.
    #[command(
        after_help = "Stages this computer's build on Linux or uses the matching signed release on Apple Silicon. The device reviews the handover so work can continue. Use --check to see whether the Mac needs the installer first."
    )]
    Update {
        /// A device name from devices.json.
        name: String,
        /// Accept the device's update review without a prompt: terminals
        /// continue, other conversations wait until idle, and anything else
        /// that would stop blocks the update.
        #[arg(long)]
        yes: bool,
        /// Also permit active native turns on the device to stop.
        #[arg(long)]
        interrupt: bool,
        /// Only report what an update would do, changing nothing.
        #[arg(long, conflicts_with_all = ["yes", "interrupt"])]
        check: bool,
    },
}

impl DeviceCommand {
    /// Whether only a person may run it: it changes what sessions can do.
    pub fn changes_access(&self) -> bool {
        !matches!(self, Self::List)
    }
}
