#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub enum DeviceCommand {
    /// List saved devices, which are linked, and which agents here may use.
    #[command(visible_alias = "ls")]
    List,
    /// Link a saved device to this computer.
    #[command(
        after_help = "An agent needs Full approvals to run it. Linking alone lets no agent use the device or see what runs there; add --allow-agents, or run `cagents device allow-agents NAME` later."
    )]
    Link {
        /// A device name from devices.json.
        name: String,
        /// Also let agents on this computer start and drive agents there, and
        /// list the chats and terminals running there, whose titles can quote
        /// a chat's first prompt.
        #[arg(long)]
        allow_agents: bool,
    },
    /// Let agents on this computer start and drive agents on a linked device,
    /// and list what runs there.
    #[command(
        after_help = "An agent needs Full approvals to run it. Agents here can then also list the chats and terminals running there, yours included, with their titles and projects, in `cagents ls --all`. A title can quote a chat's first prompt."
    )]
    AllowAgents {
        /// A linked device's name.
        name: String,
    },
    /// Stop agents on this computer from using a device.
    #[command(
        after_help = "Agents they started there keep running; a person on that device can still reach them."
    )]
    DenyAgents {
        /// A linked device's name.
        name: String,
    },
    /// List the linked computers whose bots answer the permission prompts here, or stop one.
    #[command(
        after_help = "Only a person can stop one. It works while that computer is off or can't be reached. A person lets it answer again on that computer, by choosing this device for the bot."
    )]
    Answering {
        /// Stop this computer, by its name or ID in the list.
        #[arg(long, value_name = "COMPUTER")]
        stop: Option<String>,
    },
    /// Forget a device's link on this computer and on the device.
    Unlink {
        /// A linked device's name.
        name: String,
    },
    /// Archive one retired device-window layout and its claim on detached offline storage.
    #[command(
        after_help = "See the offline device-window retirement procedure in docs/persistence.md before applying."
    )]
    RetireWindow {
        /// Exact, already-scoped slot.
        slot: String,
        /// The original data directory at its isolated maintenance path.
        #[arg(long, value_name = "DIRECTORY")]
        offline_data_dir: std::path::PathBuf,
        /// Apply after all clients have stopped and lost access to the data.
        #[arg(long)]
        apply_offline: bool,
        /// Confirm a legacy hashed slot is known to have been created as a fresh window.
        #[arg(long)]
        legacy_fresh: bool,
    },
    /// Bring a device to this computer's cagents build so it can connect.
    #[command(
        after_help = "Stages this computer's build on Linux or uses the matching signed release on Apple Silicon. The device reviews the handover so work can continue. Use --check to see whether the Mac needs the installer first."
    )]
    Update {
        /// A device name from devices.json.
        name: String,
        /// Accept the device's update review without a prompt: terminals
        /// continue, active turns are interrupted and resume after the
        /// update, and anything else that would stop blocks the update.
        #[arg(long)]
        yes: bool,
        /// Wait for active native turns on the device to finish instead of
        /// interrupting them.
        #[arg(long)]
        wait_for_idle: bool,
        /// Interrupt active native turns on the device; the turns resume
        /// after the update. This is the default.
        #[arg(long, hide = true, conflicts_with = "wait_for_idle")]
        interrupt: bool,
        /// Only report what an update would do, changing nothing.
        #[arg(long, conflicts_with_all = ["yes", "interrupt", "wait_for_idle"])]
        check: bool,
        /// Start nothing: find out how the update under way there ends.
        #[arg(long, hide = true, conflicts_with_all = ["yes", "interrupt", "wait_for_idle", "check"])]
        follow: bool,
        /// The update already on its record before the one to follow.
        #[arg(long, hide = true, value_name = "JOB", requires = "follow")]
        before: Option<String>,
        /// Take `cancel` on standard input, whose end means the same, and say
        /// on standard output when the update can no longer be cancelled.
        #[arg(long, hide = true, conflicts_with = "check")]
        controlled: bool,
    },
}

impl DeviceCommand {
    /// Whether the command changes a device, or which devices sessions can
    /// use. Who answers the prompts here is neither: the daemon keeps that to
    /// the person, whatever an agent's approvals.
    pub fn changes_access(&self) -> bool {
        !matches!(
            self,
            Self::List
                | Self::Answering { .. }
                | Self::RetireWindow { .. }
                | Self::Update { check: true, .. }
        )
    }
}
