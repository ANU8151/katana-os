use clap::Subcommand;
use clap_complete::{generate, Shell};

use crate::error::Result;

#[derive(Subcommand)]
pub enum CompletionCmd {
    /// Generate Bash completions
    Bash,
    /// Generate Zsh completions
    Zsh,
    /// Generate Fish completions
    Fish,
}

pub fn handle(cmd: CompletionCmd, cli_cmd: &mut clap::Command) -> Result<()> {
    let shell = match cmd {
        CompletionCmd::Bash => Shell::Bash,
        CompletionCmd::Zsh => Shell::Zsh,
        CompletionCmd::Fish => Shell::Fish,
    };

    generate(shell, cli_cmd, "katanactl", &mut std::io::stdout());
    Ok(())
}
