mod args;
mod commands;
mod help;
mod server;
#[cfg(test)]
mod tests;

use clap::FromArgMatches;
use pico_connect_linux::i18n::Locale;

use self::args::Args;
use self::commands::handle_oneshot_command;
use self::help::build_command;
use self::server::run_server;

pub(crate) async fn run() -> anyhow::Result<()> {
    let locale = Locale::detect();
    Locale::set_current(locale);
    let matches = build_command(locale).get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());

    if handle_oneshot_command(&args, locale).await? {
        return Ok(());
    }

    run_server(args, locale).await
}
