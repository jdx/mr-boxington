use super::with_toolchain;
use crate::config::{CliSettings, Config};
use jdx_err::Result;
use std::process::ExitCode;

#[derive(usage_rs::Args)]
#[usage(unknown_flags = "value")]
pub(super) struct ExplainArgs {
    /// Explain this workspace's most recent recorded build without running Cargo.
    ///
    /// mbx reads the newest build recorded for the Cargo workspace that contains
    /// the current directory and fails when there is none; it never picks a newer
    /// build from another checkout. It compares each miss with the most recent
    /// earlier recording of that compilation unit: from this workspace when it
    /// has one, otherwise from another checkout of the same project (one whose
    /// `Cargo.lock` is identical).
    #[usage(long)]
    last: bool,
    /// Compare with these recorded builds instead of this store's earlier ones.
    ///
    /// BUILD is a session ID, a session file, or a directory of session files,
    /// such as a copy of `$(mbx cache dir)/sessions/v1` saved by a CI job. Each
    /// miss is compared with the newest recording of the same compilation unit
    /// among them, whichever project or checkout recorded it. Implies `--last`.
    #[usage(long, value_name = "BUILD")]
    against: Option<std::path::PathBuf>,
    /// Explain this recorded build instead of this workspace's newest one.
    ///
    /// BUILD is a session ID or a session file. Without `--against`, misses
    /// are compared with this store's builds recorded before it. Implies
    /// `--last`.
    #[usage(long, value_name = "BUILD")]
    build: Option<std::path::PathBuf>,
    /// Cargo subcommand, such as `build`, to run and check for cache bypasses.
    #[usage(value_name = "CARGO_COMMAND")]
    cargo_command: Option<String>,
    /// Arguments to pass to the Cargo subcommand.
    #[usage(double_dash = "preserve", value_name = "CARGO_ARGS")]
    cargo_args: Vec<String>,
}

impl ExplainArgs {
    pub(super) fn is_last(&self) -> bool {
        self.last || self.against.is_some() || self.build.is_some()
    }

    pub(super) fn arguments(self) -> Result<Vec<String>> {
        let command = self
            .cargo_command
            .ok_or_else(|| jdx_err::err!("a Cargo command is required unless `--last` is used"))?;
        Ok(std::iter::once(command).chain(self.cargo_args).collect())
    }
}

pub(super) fn run(
    config: &Config,
    settings: &CliSettings,
    args: ExplainArgs,
    toolchain: Option<&str>,
) -> Result<ExitCode> {
    if args.is_last() {
        if args.cargo_command.is_some() || !args.cargo_args.is_empty() {
            jdx_err::bail!("`--last` replays a recorded build and does not accept a Cargo command");
        }
        if let Some(toolchain) = toolchain {
            jdx_err::bail!("+{toolchain} cannot select a toolchain for `mbx explain --last`");
        }
        return crate::explain::last(config, args.build.as_deref(), args.against.as_deref());
    }
    let arguments = args.arguments()?;
    crate::explain::run_with_settings(config, settings, &with_toolchain(toolchain, arguments))
}
