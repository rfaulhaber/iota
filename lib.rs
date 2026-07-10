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

    #[arg(short, long)]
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
