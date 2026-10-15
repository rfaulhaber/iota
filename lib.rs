use camino::Utf8PathBuf;
use clap::{Parser, ValueEnum};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[arg(short, long)]
    pub debug: bool,

    /// Run the GUI client instead of the TUI (GC-1)
    #[arg(long, conflicts_with = "debug")]
    pub gui: bool,

    /// GUI font family (GU-10; default: the system monospace font)
    #[arg(long, value_name = "FAMILY", requires = "gui")]
    pub font: Option<String>,

    /// GUI font size in logical pixels (GU-10)
    #[arg(long, value_name = "PX", requires = "gui")]
    pub font_size: Option<f32>,

    /// Disable GUI client-side animation (GU-11): scrolling snaps and the
    /// caret never blinks
    #[arg(long, requires = "gui")]
    pub no_animate: bool,

    /// Cells per tab stop in the TUI and the GUI, 1 to 16 (DP-15). The
    /// editor's own indentation settings live in Lua; this is how a tab
    /// displays
    #[arg(long, value_name = "N", default_value_t = 8)]
    pub tab_width: u16,

    #[arg(long, value_enum, default_value = "in-process")]
    pub mode: Mode,

    #[arg(long)]
    pub mirror: bool,

    /// Load this Lua file as the config, overriding IOTA_CONFIG/XDG
    /// directory resolution
    #[arg(short, long, value_name = "FILE")]
    pub config: Option<Utf8PathBuf>,

    #[arg(short, long)]
    pub file: Option<Utf8PathBuf>,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum Mode {
    InProcess,
    Daemon,
    Connect,
}
