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

    /// The file to open
    #[arg(value_name = "FILE")]
    pub file: Option<Utf8PathBuf>,

    /// The file to open, as the flag it was before the positional argument
    /// existed — kept, hidden, so scripts written against `-f` still run.
    #[arg(
        short = 'f',
        long = "file",
        value_name = "FILE",
        hide = true,
        conflicts_with = "file"
    )]
    pub file_flag: Option<Utf8PathBuf>,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use camino::Utf8Path;

    #[test]
    fn the_file_is_positional_and_the_old_flag_still_parses() {
        let args = Args::try_parse_from(["iota", "notes.txt"]).unwrap();
        assert_eq!(args.file.as_deref(), Some(Utf8Path::new("notes.txt")));
        assert!(args.file_flag.is_none());

        let args = Args::try_parse_from(["iota", "-f", "notes.txt"]).unwrap();
        assert_eq!(args.file_flag.as_deref(), Some(Utf8Path::new("notes.txt")));
        assert!(args.file.is_none());

        let args = Args::try_parse_from(["iota", "--debug", "--file", "a.rs"]).unwrap();
        assert!(args.debug);
        assert_eq!(args.file_flag.as_deref(), Some(Utf8Path::new("a.rs")));
    }

    #[test]
    fn two_files_are_refused() {
        assert!(Args::try_parse_from(["iota", "-f", "a", "b"]).is_err());
        assert!(Args::try_parse_from(["iota", "a", "b"]).is_err());
    }

    #[test]
    fn the_help_shows_the_positional_and_not_the_flag() {
        let help = <Args as clap::CommandFactory>::command()
            .render_long_help()
            .to_string();
        assert!(help.contains("[FILE]"), "{help}");
        assert!(!help.contains("--file"), "{help}");
    }

    /// A Linux desktop ties a window to its launcher entry by name alone: the
    /// window's app ID, the entry's file name and its `Icon` have to agree,
    /// and a mismatch fails silently as a missing icon.
    #[test]
    fn the_desktop_entry_names_the_gui_window_and_runs_the_gui() {
        let share = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/linux/share");
        let id = iota_gui::APP_ID;
        let entry =
            fs_err::read_to_string(share.join(format!("applications/{id}.desktop"))).unwrap();
        let icon = share.join(format!("icons/hicolor/scalable/apps/{id}.svg"));
        assert!(icon.is_file(), "{icon} is missing");

        let value = |key: &str| {
            entry
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .unwrap()
        };
        assert_eq!(value("Icon"), id);
        assert_eq!(value("StartupWMClass"), id);

        // `%f` is replaced by one path, or by nothing when no file was chosen.
        let exec: Vec<&str> = value("Exec").split_whitespace().collect();
        assert_eq!(exec.first(), Some(&"iota"));
        assert_eq!(exec.last(), Some(&"%f"));
        let bare = Args::try_parse_from(&exec[..exec.len() - 1]).unwrap();
        assert!(bare.gui && bare.file.is_none());
        let opened = Args::try_parse_from(
            exec.iter()
                .map(|arg| if *arg == "%f" { "/tmp/a b.txt" } else { arg }),
        )
        .unwrap();
        assert_eq!(opened.file.as_deref(), Some(Utf8Path::new("/tmp/a b.txt")));
    }
}
