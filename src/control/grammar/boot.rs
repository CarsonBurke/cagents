use super::Subcommand;

#[derive(Debug, Clone, Subcommand)]
#[command(defer = true)]
pub enum BootCommand {
    /// Install and enable the systemd user unit that starts the background service at boot.
    Enable {
        /// Also resume stopped chats and agents when this computer starts,
        /// without waiting for a window, by turning on this computer's
        /// `resume_sessions_after_reboot` setting.
        #[arg(long, conflicts_with = "no_resume_sessions")]
        resume_sessions: bool,
        /// Turn that setting off. Without either flag it stays as it is.
        #[arg(long)]
        no_resume_sessions: bool,
    },
    /// Disable and remove that unit; graphical-login autostart is unchanged.
    Disable,
    /// Report whether the background service starts at boot, and what keeps it from doing so.
    Status,
}
