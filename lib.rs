use camino::Utf8PathBuf;
use clap::{Parser, ValueEnum};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
pub struct Args {
    #[arg(short, long)]
    pub debug: bool,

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
