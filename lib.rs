use camino::Utf8PathBuf;
use clap::{Parser, ValueEnum};

/// The command line of the `iota` binary. The help text is user-facing (the
/// manual's configuration page lists the same flags), so it names no slice
/// and explains each flag in the editor's own words.
#[derive(Parser, Debug)]
#[command(
    version,
    about = "A text editor with a Rust core and a Lua runtime",
    long_about = None,
    after_help = "Configuration is $IOTA_CONFIG/init.lua, else $XDG_CONFIG_HOME/iota/init.lua, \
                  else ~/.config/iota/init.lua. Manual: \
                  https://github.com/rfaulhaber/iota/tree/main/docs/manual"
)]
pub struct Args {
    /// Run the line-oriented debug client instead of the terminal UI (a
    /// protocol REPL: `:cmd <name>` runs a command, `:key <chars>` sends keys)
    #[arg(short, long)]
    pub debug: bool,

    /// Run the experimental GUI client instead of the terminal UI
    #[arg(long, conflicts_with = "debug")]
    pub gui: bool,

    /// GUI font family (default: the system monospace font)
    #[arg(long, value_name = "FAMILY", requires = "gui")]
    pub font: Option<String>,

    /// GUI font size in logical pixels
    #[arg(long, value_name = "PX", requires = "gui")]
    pub font_size: Option<f32>,

    /// Disable the GUI's animation: scrolling snaps and the caret never blinks
    #[arg(long, requires = "gui")]
    pub no_animate: bool,

    /// Cells per tab stop in the terminal UI and the GUI, 1 to 16 (how a tab
    /// displays; the indentation settings live in Lua)
    #[arg(long, value_name = "N", default_value_t = 8)]
    pub tab_width: u16,

    /// Which halves of the editor this process runs
    #[arg(long, value_enum, default_value = "in-process")]
    pub mode: Mode,

    /// With --mode connect: attach to the daemon's shared view instead of
    /// opening a view of your own, so two terminals show the same thing
    #[arg(long)]
    pub mirror: bool,

    /// Load this Lua file as the configuration instead of the init.lua found
    /// through IOTA_CONFIG, XDG_CONFIG_HOME or HOME
    #[arg(short, long, value_name = "FILE")]
    pub config: Option<Utf8PathBuf>,

    /// Open this file
    #[arg(short, long, value_name = "FILE")]
    pub file: Option<Utf8PathBuf>,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum Mode {
    /// The server and a client in this one process (the default)
    InProcess,
    /// The server alone, serving its socket until `shutdown`
    Daemon,
    /// A client alone, attached to a running daemon over its socket
    Connect,
}
