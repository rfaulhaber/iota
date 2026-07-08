//! `iota-debug-client`: a deliberately crude, line-oriented client.
//!
//! Its purpose (Protocol Discipline Rule 4) is to force the protocol to exist
//! and make the editor *visibly usable* from Phase 1 — not to be pretty. It is
//! throwaway code, exempt from rendering polish, but it still goes through the
//! real [`Client`] and protocol: it depends only on `iota-protocol` and
//! `iota-client`, never on the server or core.
//!
//! Each input line is either editor text (inserted at the caret) or a `:`
//! command. After anything that reaches the server it blocks for the re-render
//! and reprints the view.

use std::io::{self, BufRead, Write};

use iota_client::Client;
use iota_protocol::{KeyCode, KeyEvent, Modifiers, Style, StyledSpan};

/// Run the REPL until the user quits, the input ends, or the server shuts down.
pub fn run<R: BufRead, W: Write>(
    client: &mut Client,
    mut input: R,
    mut output: W,
) -> io::Result<()> {
    render(client, &mut output)?;

    let mut line = String::new();
    loop {
        write!(output, "\niota> ")?;
        output.flush()?;

        line.clear();
        if input.read_line(&mut line)? == 0 {
            let _ = client.goodbye();
            break;
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);

        match interpret(trimmed) {
            Action::Quit => {
                let _ = client.goodbye();
                break;
            }
            Action::Help => {
                write_help(&mut output)?;
                continue;
            }
            Action::Refresh => {
                render(client, &mut output)?;
                continue;
            }
            Action::Unknown(command) => {
                writeln!(output, "unknown command: :{command} (try :h)")?;
                continue;
            }
            Action::Insert(text) => {
                if client.send_text(text).is_err() {
                    break;
                }
            }
            Action::Key(key) => {
                if client.send_key(key).is_err() {
                    break;
                }
            }
            Action::Keys(keys) => {
                // Each key produces its own re-render; tick after every one so
                // the cache tracks each step (e.g. the prefix then the
                // completion of `dd`), then reprint and skip the shared tick.
                let mut failed = false;
                for key in keys {
                    if client.send_key(key).is_err() || client.tick().is_err() {
                        failed = true;
                        break;
                    }
                }
                if failed {
                    break;
                }
                if !client.is_running() {
                    writeln!(output, "server shut down")?;
                    break;
                }
                render(client, &mut output)?;
                continue;
            }
            Action::Save(path) => {
                let args: Vec<String> = path.into_iter().collect();
                if client.execute_command("save", args).is_err() {
                    break;
                }
            }
            Action::Execute { command, args } => {
                if client.execute_command(&command, args).is_err() {
                    break;
                }
            }
            Action::Mirror => {
                // `mirror` blocks for its own render, so handle it like
                // `Keys`: print here and skip the shared tick+render below.
                match client.mirror() {
                    Ok(_) => render(client, &mut output)?,
                    Err(err) => writeln!(output, "mirror failed: {err}")?,
                }
                continue;
            }
            Action::Detach => {
                // Fire-and-forget (P4-17): no reply to tick for, so drain
                // whatever the server already pushed and reprint directly.
                if client.detach().is_err() {
                    break;
                }
                if client.drain().is_err() {
                    break;
                }
                render(client, &mut output)?;
                continue;
            }
        }

        // Everything above this point that reached the server is answered with
        // at least a re-render; block for it so the screen reflects the result.
        if client.tick().is_err() {
            break;
        }
        if !client.is_running() {
            writeln!(output, "server shut down")?;
            break;
        }
        render(client, &mut output)?;
    }

    writeln!(output, "bye")?;
    Ok(())
}

/// What an input line means.
#[derive(Debug)]
enum Action {
    Quit,
    Help,
    /// Reprint the cached view without contacting the server.
    Refresh,
    Insert(String),
    Key(KeyEvent),
    /// `:key <chars>` — send each character as a separate key event (so normal
    /// mode and multi-key sequences like `dd` / `3l` are reachable).
    Keys(Vec<KeyEvent>),
    /// `:w [path]` — save, optionally setting the path first.
    Save(Option<String>),
    /// `:cmd <name> [args…]` — any server-side command, verbatim.
    Execute {
        command: String,
        args: Vec<String>,
    },
    /// `:mirror` — attach to the session's shared primary view (F-3).
    Mirror,
    /// `:detach` — release a mirror and return to this client's own view (F-4, P4-17).
    Detach,
    Unknown(String),
}

fn interpret(line: &str) -> Action {
    if line.is_empty() {
        return Action::Refresh;
    }
    let Some(rest) = line.strip_prefix(':') else {
        return Action::Insert(line.to_owned());
    };

    let mut parts = rest.split_whitespace();
    let command = parts.next().unwrap_or("");
    match command {
        "q" | "quit" => Action::Quit,
        "h" | "help" => Action::Help,
        "w" | "write" | "save" => Action::Save(parts.next().map(str::to_owned)),
        "left" => key(KeyCode::Left),
        "right" => key(KeyCode::Right),
        "up" => key(KeyCode::Up),
        "down" => key(KeyCode::Down),
        "home" => key(KeyCode::Home),
        "end" => key(KeyCode::End),
        "bs" | "backspace" => key(KeyCode::Backspace),
        "del" | "delete" => key(KeyCode::Delete),
        "enter" | "nl" => key(KeyCode::Enter),
        "esc" => key(KeyCode::Escape),
        "key" => match parts.next() {
            Some(chars) => Action::Keys(
                chars
                    .chars()
                    .map(|c| KeyEvent::new(KeyCode::Char(c), Modifiers::NONE))
                    .collect(),
            ),
            None => Action::Unknown("key (needs an argument)".to_owned()),
        },
        "cmd" => match parts.next() {
            Some(name) => Action::Execute {
                command: name.to_owned(),
                args: parts.map(str::to_owned).collect(),
            },
            None => Action::Unknown("cmd (needs a command name)".to_owned()),
        },
        "mirror" => Action::Mirror,
        "detach" => Action::Detach,
        // `:ctrl v` — a ctrl-modified character (the server tokenizes it as
        // `C-v`), since `:key` has no modifier syntax.
        "ctrl" => match parts.next().and_then(|arg| {
            let mut chars = arg.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        }) {
            Some(c) => Action::Key(KeyEvent::new(
                KeyCode::Char(c),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                },
            )),
            None => Action::Unknown("ctrl (needs one character)".to_owned()),
        },
        other => Action::Unknown(other.to_owned()),
    }
}

fn key(code: KeyCode) -> Action {
    Action::Key(KeyEvent::new(code, Modifiers::NONE))
}

fn render<W: Write>(client: &Client, output: &mut W) -> io::Result<()> {
    let version = client.protocol_version();
    writeln!(
        output,
        "── {} · protocol {}.{} ──",
        client.server_name(),
        version.major,
        version.minor
    )?;

    if let Some((_, view)) = client.primary_view() {
        let cursor = view.primary_cursor();
        if view.lines.is_empty() {
            writeln!(output, "(empty buffer)")?;
        }
        for (&line, spans) in &view.lines {
            let text = ansi_line(client, spans);
            let marker = if cursor.is_some_and(|c| c.line == line) {
                '>'
            } else {
                ' '
            };
            writeln!(output, "{marker}{line:>3} │ {text}")?;
        }
        if let Some(c) = cursor {
            writeln!(output, "    caret: line {}, col {}", c.line, c.column)?;
        }
    } else {
        writeln!(output, "(no view)")?;
    }

    if !client.status().is_empty() {
        writeln!(output, "status: {}", client.status())?;
    }
    if !client.message().is_empty() {
        writeln!(output, "message: {}", client.message())?;
    }
    Ok(())
}

/// A line's spans as text, wrapping styled runs in truecolor SGR sequences
/// (docs/treesitter.md §6, HL-7). Default-styled spans stay bare, so
/// unstyled buffers produce escape-free output.
fn ansi_line(client: &Client, spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        let style = client.style(span.style);
        match sgr(&style) {
            Some(codes) => {
                out.push_str(&format!("\x1b[{codes}m{}\x1b[0m", span.text));
            }
            None => out.push_str(&span.text),
        }
    }
    out
}

/// The SGR parameter list for a style, or `None` for the default style.
fn sgr(style: &Style) -> Option<String> {
    let mut codes: Vec<String> = Vec::new();
    if style.bold {
        codes.push("1".to_owned());
    }
    if style.italic {
        codes.push("3".to_owned());
    }
    if style.underline {
        codes.push("4".to_owned());
    }
    if let Some(fg) = style.fg {
        codes.push(format!("38;2;{};{};{}", fg.r, fg.g, fg.b));
    }
    if let Some(bg) = style.bg {
        codes.push(format!("48;2;{};{};{}", bg.r, bg.g, bg.b));
    }
    if codes.is_empty() {
        None
    } else {
        Some(codes.join(";"))
    }
}

fn write_help<W: Write>(output: &mut W) -> io::Result<()> {
    writeln!(output, "commands:")?;
    writeln!(output, "  <text>          insert text at the caret")?;
    writeln!(output, "  (empty line)    reprint the view")?;
    writeln!(output, "  :w [path]       save (optionally set the path)")?;
    writeln!(output, "  :q              quit")?;
    writeln!(output, "  :h              this help")?;
    writeln!(
        output,
        "  :left :right :up :down :home :end   move the caret"
    )?;
    writeln!(output, "  :bs :del :enter move/edit by key")?;
    writeln!(
        output,
        "  :esc            send Escape (e.g. to enter normal mode)"
    )?;
    writeln!(
        output,
        "  :key <chars>    send each char as a key (e.g. :key dd, :key 3l)"
    )?;
    writeln!(
        output,
        "  :ctrl <char>    send a ctrl-modified key (e.g. :ctrl v)"
    )?;
    writeln!(
        output,
        "  :cmd <name> [args…]  run a server command (e.g. :cmd describe-node)"
    )?;
    writeln!(
        output,
        "  :mirror         attach to the session's shared view"
    )?;
    writeln!(
        output,
        "  :detach         release a mirror, return to your own view"
    )?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn plain_line_inserts() {
        assert!(matches!(interpret("hello"), Action::Insert(t) if t == "hello"));
    }

    #[test]
    fn colon_commands_parse() {
        assert!(matches!(interpret(":q"), Action::Quit));
        assert!(matches!(interpret(""), Action::Refresh));
        assert!(matches!(interpret(":w out.txt"), Action::Save(Some(p)) if p == "out.txt"));
        assert!(matches!(interpret(":w"), Action::Save(None)));
        assert!(matches!(
            interpret(":left"),
            Action::Key(KeyEvent {
                code: KeyCode::Left,
                ..
            })
        ));
        assert!(matches!(interpret(":bogus"), Action::Unknown(c) if c == "bogus"));
        assert!(matches!(
            interpret(":esc"),
            Action::Key(KeyEvent {
                code: KeyCode::Escape,
                ..
            })
        ));
    }

    #[test]
    fn key_command_sends_each_char() {
        match interpret(":key dd") {
            Action::Keys(keys) => {
                assert_eq!(keys.len(), 2);
                assert!(keys.iter().all(|k| k.code == KeyCode::Char('d')));
            }
            other => panic!("expected Keys, got {other:?}"),
        }
    }

    #[test]
    fn mirror_and_detach_commands_parse() {
        assert!(matches!(interpret(":mirror"), Action::Mirror));
        assert!(matches!(interpret(":detach"), Action::Detach));
    }
}
