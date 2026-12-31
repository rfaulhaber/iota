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
//! and reprints the view. This is also the reference client for the P4-23
//! server-request handlers: an interactive `Prompt` and an in-memory fake
//! clipboard backing `"+`/`"*` (`:clip`).

use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use iota_client::{Client, ViewState, printable, printable_line};
use iota_protocol::{
    CursorShape, KeyCode, KeyEvent, LineHint, Modifiers, PanelAnchor, Style, StyledSpan,
    UnderlineKind, ViewHint, ViewId,
};

/// Run the REPL until the user quits, the input ends, or the server shuts down.
///
/// `input` and `output` are shared (`Rc<RefCell<_>>`) with the handlers
/// registered below (P4-23): an interactive `Prompt` reads its answer from the
/// same stream the REPL reads commands from, and prints through the same
/// stream the REPL renders through — one terminal, one conversation. The
/// `'static` bounds are what let those handler closures live inside `client`
/// past this call's own stack frame.
pub fn run<R: BufRead + 'static, W: Write + 'static>(
    client: &mut Client,
    input: R,
    output: W,
) -> io::Result<()> {
    let input = Rc::new(RefCell::new(input));
    let output = Rc::new(RefCell::new(output));
    let clipboard: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    install_prompt_handler(client, Rc::clone(&input), Rc::clone(&output));
    install_clipboard_handlers(client, Rc::clone(&clipboard));

    render(client, &mut *output.borrow_mut())?;

    let mut line = String::new();
    loop {
        write!(output.borrow_mut(), "\niota> ")?;
        output.borrow_mut().flush()?;

        line.clear();
        if input.borrow_mut().read_line(&mut line)? == 0 {
            let _ = client.goodbye();
            break;
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);

        match interpret(trimmed) {
            Action::Quit => {
                // Apply anything still queued and reprint before leaving, so a
                // scripted session's final logged state is the truth. The
                // lockstep tick can run one render behind whenever unsolicited
                // pushes interleave (AL-1); exiting without this drain froze
                // that stale frame into the log — the artifact behind GC-1's
                // misdiagnosed "TextInput dropped under multi-client" report.
                if client.drain().is_ok() {
                    render(client, &mut *output.borrow_mut())?;
                }
                let _ = client.goodbye();
                break;
            }
            Action::Help => {
                write_help(&mut *output.borrow_mut())?;
                continue;
            }
            Action::Refresh => {
                // The server pushes unsolicited state while the REPL idles at
                // its prompt (a demoted command resuming, a background parse
                // installing — docs/async-loop.org AL1-2): apply whatever has
                // arrived so the reprint shows the present, not the past. A
                // server that has left delivered its last words (a quit's
                // report, then `Shutdown`) before its transport closed; they
                // are applied by the time the drain errs, so print them too.
                let drained = client.drain();
                render(client, &mut *output.borrow_mut())?;
                if drained.is_err() || !client.is_running() {
                    if drained.is_ok() {
                        writeln!(output.borrow_mut(), "server shut down")?;
                    }
                    break;
                }
                continue;
            }
            Action::Clip => {
                match clipboard.borrow().as_deref() {
                    Some(text) => writeln!(output.borrow_mut(), "{}", printable(text))?,
                    None => writeln!(output.borrow_mut(), "(empty)")?,
                }
                continue;
            }
            Action::Unknown(command) => {
                let command = printable(&command);
                writeln!(output.borrow_mut(), "unknown command: :{command} (try :h)")?;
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
                // A key's segment can push more than one render (a state
                // hook's transition rides a later one) and `tick` returned on
                // the first: apply the rest, as the shared tick path does, so
                // the print is the present view and not one render behind.
                if client.drain().is_err() {
                    break;
                }
                if !client.is_running() {
                    writeln!(output.borrow_mut(), "server shut down")?;
                    break;
                }
                render(client, &mut *output.borrow_mut())?;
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
                    Ok(_) => render(client, &mut *output.borrow_mut())?,
                    Err(err) => {
                        let err = err.to_string();
                        writeln!(output.borrow_mut(), "mirror failed: {}", printable(&err))?
                    }
                }
                continue;
            }
            Action::Detach => {
                if client.detach().is_err() {
                    break;
                }
            }
            Action::Bench { n, key, label } => {
                // Each iteration's timer spans exactly the round trip G5-4
                // measures: dispatch + Lua command + edit + encode + render
                // message, over the real protocol (the same pair `:key`
                // uses), minus terminal paint.
                let mut durations = Vec::with_capacity(n);
                let mut failed = false;
                for _ in 0..n {
                    let start = Instant::now();
                    if client.send_key(key).is_err() || client.tick().is_err() {
                        failed = true;
                        break;
                    }
                    durations.push(start.elapsed());
                }
                if failed || client.drain().is_err() {
                    break;
                }
                if !client.is_running() {
                    writeln!(output.borrow_mut(), "server shut down")?;
                    break;
                }
                match bench_stats(&durations) {
                    Some(stats) => writeln!(
                        output.borrow_mut(),
                        "bench: n={n} key={label} min={} p50={} p90={} p99={} max={}",
                        format_duration(stats.min),
                        format_duration(stats.p50),
                        format_duration(stats.p90),
                        format_duration(stats.p99),
                        format_duration(stats.max),
                    )?,
                    None => writeln!(output.borrow_mut(), "bench: n=0 key={label} (no samples)")?,
                }
                continue;
            }
        }

        // Everything above this point that reached the server is answered with
        // at least a re-render; block for it so the screen reflects the result.
        // Then settle: background completions may have pushed renders while
        // the REPL idled (docs/async-loop.org AL1-2), and `tick` returns on the
        // *first* render in the queue — drain the rest so the print below is
        // the latest state, not a stale intermediate.
        let failed = client.tick().is_err() || client.drain().is_err();
        if failed || !client.is_running() {
            // As at a refresh: what arrived before the goodbye is applied.
            render(client, &mut *output.borrow_mut())?;
            if !failed {
                writeln!(output.borrow_mut(), "server shut down")?;
            }
            break;
        }
        render(client, &mut *output.borrow_mut())?;
    }

    writeln!(output.borrow_mut(), "bye")?;
    Ok(())
}

/// Wire the interactive prompt (P4-23): print the question — and the default,
/// if the server offered one — to the REPL's own output stream, then read the
/// answer from the REPL's own input stream (empty line, including EOF,
/// cancels). This is what makes the debug client the reference implementation
/// for `ServerRequest::Prompt`: every other client either declines (the
/// `Client` default) or, for the TUI, defers to Phase 5.
fn install_prompt_handler<R: BufRead + 'static, W: Write + 'static>(
    client: &mut Client,
    input: Rc<RefCell<R>>,
    output: Rc<RefCell<W>>,
) {
    client.on_prompt(move |message, default| {
        let prompt = match default {
            Some(default) => format!("{message} [{default}]"),
            None => message.to_owned(),
        };
        let _ = writeln!(output.borrow_mut(), "\n{}", printable(&prompt));
        let _ = write!(output.borrow_mut(), "> ");
        let _ = output.borrow_mut().flush();

        let mut line = String::new();
        match input.borrow_mut().read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    });
}

/// One in-memory slot backs both `"+` and `"*` (P4-23, P4-27): the debug
/// client doesn't distinguish clipboard registers by name, only whether one
/// was written — enough to smoke a full `"+yy` / `:clip` / `"+p` round trip in
/// one terminal.
fn install_clipboard_handlers(client: &mut Client, slot: Rc<RefCell<Option<String>>>) {
    let read_slot = Rc::clone(&slot);
    client.on_clipboard_read(move |_register| read_slot.borrow().clone());
    client.on_clipboard_write(move |_register, text| {
        *slot.borrow_mut() = Some(text.to_owned());
    });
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
    /// `:clip` — show the fake clipboard's current contents (P4-23).
    Clip,
    /// `:bench <n> [key]` — round-trip `n` `send_key`+`tick` pairs and report
    /// latency percentiles (G5-4). `key` is a chord token (`x`, `C-f`,
    /// `PageDown`); `label` is the token as typed (or the default `x`), kept
    /// for the summary line.
    Bench {
        n: usize,
        key: KeyEvent,
        label: String,
    },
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
        "tab" => key(KeyCode::Tab),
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
        "clip" => Action::Clip,
        "bench" => match parts.next() {
            None => Action::Unknown("bench (needs an iteration count)".to_owned()),
            Some(n_str) => match n_str.parse::<usize>() {
                Ok(0) | Err(_) => Action::Unknown(format!("bench (bad iteration count: {n_str})")),
                Ok(n) => {
                    let token = parts.next().unwrap_or("x");
                    match parse_key_token(token) {
                        Ok(key) => Action::Bench {
                            n,
                            key,
                            label: token.to_owned(),
                        },
                        Err(_) => Action::Unknown(format!("bench (bad key token: {token})")),
                    }
                }
            },
        },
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

/// Parse a single chord token the way `:bench` accepts them: a bare
/// printable char (`x`), a `C-<char>` / `M-<char>` modified char, or one of
/// the named keys below (`PageDown`, `Enter`, …). This mirrors the modifier
/// spelling the server's `key_token` uses (`iota-server`'s `char_mods`) so a
/// token typed here names the same chord a real keypress would — it does not
/// reuse that function, which is private to the server crate.
fn parse_key_token(token: &str) -> Result<KeyEvent, String> {
    let (modifiers, rest) = if let Some(rest) = token.strip_prefix("C-") {
        (
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
            rest,
        )
    } else if let Some(rest) = token.strip_prefix("M-") {
        (
            Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
            rest,
        )
    } else {
        (Modifiers::NONE, token)
    };

    if rest.is_empty() {
        return Err(format!("empty key after modifier in {token:?}"));
    }
    if let Some(code) = named_key(rest) {
        return Ok(KeyEvent::new(code, modifiers));
    }
    let mut chars = rest.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(KeyEvent::new(KeyCode::Char(c), modifiers)),
        _ => Err(format!("unrecognized key token {token:?}")),
    }
}

/// The named keys `:bench` accepts, spelled as the protocol's `KeyCode`
/// variants (`Esc` for `KeyCode::Escape` is the one departure, matching the
/// short word players actually type).
fn named_key(word: &str) -> Option<KeyCode> {
    Some(match word {
        "Enter" => KeyCode::Enter,
        "Tab" => KeyCode::Tab,
        "Esc" => KeyCode::Escape,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "Backspace" => KeyCode::Backspace,
        "Delete" => KeyCode::Delete,
        _ => return None,
    })
}

/// Latency percentile summary over a batch of `:bench` round-trip durations
/// (G5-4).
struct BenchStats {
    min: Duration,
    p50: Duration,
    p90: Duration,
    p99: Duration,
    max: Duration,
}

/// Compute [`BenchStats`] over `durations`, or `None` for an empty batch
/// (never panics on empty input). Percentiles use the nearest-rank method:
/// `rank = ceil(p/100 * n)`, 1-based, clamped into range.
fn bench_stats(durations: &[Duration]) -> Option<BenchStats> {
    if durations.is_empty() {
        return None;
    }
    let mut sorted = durations.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let rank = |p: f64| {
        let r = ((p / 100.0) * n as f64).ceil() as usize;
        sorted[r.clamp(1, n) - 1]
    };
    Some(BenchStats {
        min: sorted[0],
        p50: rank(50.0),
        p90: rank(90.0),
        p99: rank(99.0),
        max: sorted[n - 1],
    })
}

/// Human-friendly duration formatting for the `:bench` summary line:
/// microseconds below 1ms (matches the keystroke-path budget's own units,
/// DESIGN §6.5), milliseconds with one decimal at and above it.
fn format_duration(d: Duration) -> String {
    let micros = d.as_micros();
    if micros < 1000 {
        format!("{micros}µs")
    } else {
        format!("{:.1}ms", d.as_secs_f64() * 1000.0)
    }
}

fn render<W: Write>(client: &Client, output: &mut W) -> io::Result<()> {
    let version = client.protocol_version();
    let view_marks = client
        .primary_view()
        .map(|(_, view)| view_marks(view))
        .unwrap_or_default();
    writeln!(
        output,
        "── {} · protocol {}.{}{view_marks} ──",
        client.server_name(),
        version.major,
        version.minor
    )?;

    if let Some((view_id, view)) = client.primary_view() {
        let cursor = view.primary_cursor();
        if view.lines.is_empty() {
            writeln!(output, "(empty buffer)")?;
        }
        for (&line, spans) in view.lines.range(window_lines(client, view_id, view)) {
            let text = ansi_line(client, spans);
            let marker = if cursor.is_some_and(|c| c.line == line) {
                '>'
            } else {
                ' '
            };
            let hints = view.line_hints.get(&line).map_or(&[][..], Vec::as_slice);
            writeln!(output, "{marker}{line:>3} │ {text}{}", hint_marks(hints))?;
        }
        if let Some(c) = cursor {
            // Non-`None` only once a mode-hook has pushed a `CursorStyle`
            // (P4-25) for this view; cheap and test-visible in lieu of an
            // actual terminal cursor.
            let shape = client
                .cursor_style(view_id)
                .map(|style| format!(" [{}]", shape_name(style.shape)))
                .unwrap_or_default();
            writeln!(
                output,
                "    caret: line {}, col {}{shape}",
                c.line, c.column
            )?;
        }
        // The server-painted panel (CP-1), as plain rows — lossy rendering
        // is always acceptable, and this is what makes every panel
        // scriptable in tests.
        if let Some(panel) = client.panel(view_id) {
            let anchor = match panel.anchor {
                PanelAnchor::Text { line, col } => format!("{line}:{col}"),
                PanelAnchor::EchoArea => "echo".to_owned(),
            };
            writeln!(output, "panel ({anchor}):")?;
            for (index, row) in panel.rows.iter().enumerate() {
                let marker = if panel.selected == Some(index as u32) {
                    '*'
                } else {
                    ' '
                };
                let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
                writeln!(
                    output,
                    "  {marker} {}{}",
                    printable_line(&text),
                    hint_marks(&row.hints)
                )?;
            }
        }
    } else {
        writeln!(output, "(no view)")?;
    }

    if !client.status().is_empty() {
        writeln!(output, "status: {}", printable_line(client.status()))?;
    }
    if !client.message().is_empty() {
        writeln!(output, "message: {}", printable_line(client.message()))?;
    }
    Ok(())
}

/// The lines `view` shows, one a row. A view that wraps comes with more on
/// either side, for a client that lays out its rows.
fn window_lines(client: &Client, view_id: ViewId, view: &ViewState) -> Range<u64> {
    let windows = client.layout().map_or(&[][..], |layout| &layout.windows);
    // The windows of a split each have a status row.
    let status = u32::from(windows.len() >= 2);
    let named = windows.iter().filter(|window| window.view == view_id);
    let named = named.map(|window| window.height.saturating_sub(status).max(1));
    // A view the layout does not name has the whole area to itself.
    let area = windows.iter().map(|window| window.y + window.height).max();
    let rows = named.min().or(area).map_or(u64::MAX, u64::from);
    let top = view.place.top_line;
    top..top.saturating_add(rows)
}

/// A line's hints as plain markers for the end of its text, or nothing.
fn hint_marks(hints: &[LineHint]) -> String {
    hints
        .iter()
        .map(|hint| match hint {
            LineHint::Fill(style) => format!(" fill({})", style.0),
            LineHint::Sign(sign) => format!(" sign({})", printable_line(&sign.text)),
        })
        .collect()
}

/// A view's name and hints for the header line, or nothing.
fn view_marks(view: &ViewState) -> String {
    let name = view
        .name
        .iter()
        .map(|name| format!(" · {}", printable_line(name)));
    let hints = view.hints.iter().map(|hint| {
        let hint = match hint {
            ViewHint::NoLineNumbers => "no-line-numbers",
            ViewHint::Wrap => "wrap",
            ViewHint::CellGrid => "cell-grid",
        };
        format!(" · {hint}")
    });
    name.chain(hints).collect()
}

fn shape_name(shape: CursorShape) -> &'static str {
    match shape {
        CursorShape::Block => "block",
        CursorShape::Bar => "bar",
        CursorShape::Underline => "underline",
    }
}

/// A line's spans as text, wrapping styled runs in truecolor SGR sequences
/// (docs/treesitter.org §6, HL-7). The text itself is made [`printable`] and
/// default-styled spans stay bare, so unstyled buffers produce escape-free
/// output.
fn ansi_line(client: &Client, spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        let text = printable(&span.text);
        let style = client.style(span.style);
        match sgr(&style) {
            Some(codes) => {
                out.push_str(&format!("\x1b[{codes}m{text}\x1b[0m"));
            }
            None => out.push_str(&text),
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
    if style.dim() {
        codes.push("2".to_owned());
    }
    if style.italic {
        codes.push("3".to_owned());
    }
    if let Some(kind) = style.underline {
        // Kitty-style colon subparameters for the styled variants; terminals
        // without them show the run un-underlined, which is fine for a
        // debug dump.
        codes.push(
            match kind {
                UnderlineKind::Line => "4",
                UnderlineKind::Curl => "4:3",
                UnderlineKind::Dotted => "4:4",
                UnderlineKind::Dashed => "4:5",
                UnderlineKind::Double => "21",
            }
            .to_owned(),
        );
    }
    if style.reverse() {
        codes.push("7".to_owned());
    }
    if style.strikethrough {
        codes.push("9".to_owned());
    }
    if let Some(fg) = style.fg {
        codes.push(format!("38;2;{};{};{}", fg.r, fg.g, fg.b));
    }
    if let Some(bg) = style.bg {
        codes.push(format!("48;2;{};{};{}", bg.r, bg.g, bg.b));
    }
    if let Some(uc) = style.underline_color {
        codes.push(format!("58;2;{};{};{}", uc.r, uc.g, uc.b));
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
    writeln!(output, "  :bs :del :enter :tab   move/edit by key")?;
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
    writeln!(
        output,
        "  :clip           show the fake clipboard's contents"
    )?;
    writeln!(
        output,
        "  :bench <n> [key]  n round trips (send_key+tick); key defaults to x, \
         accepts C-<char>/M-<char> and named keys (e.g. PageDown)"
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
    fn dim_and_reverse_are_sgr_parameters() {
        let attrs = |attrs| Style {
            attrs,
            ..Style::default()
        };
        assert_eq!(sgr(&attrs(0)), None);
        assert_eq!(sgr(&attrs(Style::DIM)).as_deref(), Some("2"));
        assert_eq!(sgr(&attrs(Style::REVERSE)).as_deref(), Some("7"));
        let both = attrs(Style::DIM | Style::REVERSE);
        assert_eq!(sgr(&both).as_deref(), Some("2;7"));
    }

    #[test]
    fn mirror_and_detach_commands_parse() {
        assert!(matches!(interpret(":mirror"), Action::Mirror));
        assert!(matches!(interpret(":detach"), Action::Detach));
    }

    #[test]
    fn clip_command_parses() {
        assert!(matches!(interpret(":clip"), Action::Clip));
    }

    #[test]
    fn bench_command_defaults_to_key_x() {
        match interpret(":bench 3") {
            Action::Bench { n, key, label } => {
                assert_eq!(n, 3);
                assert_eq!(key, KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE));
                assert_eq!(label, "x");
            }
            other => panic!("expected Bench, got {other:?}"),
        }
    }

    #[test]
    fn bench_command_parses_an_explicit_chord_token() {
        match interpret(":bench 10 C-f") {
            Action::Bench { n, key, label } => {
                assert_eq!(n, 10);
                assert_eq!(
                    key,
                    KeyEvent::new(
                        KeyCode::Char('f'),
                        Modifiers {
                            ctrl: true,
                            ..Modifiers::NONE
                        }
                    )
                );
                assert_eq!(label, "C-f");
            }
            other => panic!("expected Bench, got {other:?}"),
        }
    }

    #[test]
    fn bench_command_rejects_bad_input() {
        assert!(matches!(interpret(":bench"), Action::Unknown(_)));
        assert!(matches!(interpret(":bench 0"), Action::Unknown(_)));
        assert!(matches!(interpret(":bench abc"), Action::Unknown(_)));
        assert!(matches!(interpret(":bench 3 Q-bogus"), Action::Unknown(_)));
    }

    #[test]
    fn parse_key_token_accepts_a_bare_char() {
        assert_eq!(
            parse_key_token("x"),
            Ok(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE))
        );
    }

    #[test]
    fn parse_key_token_accepts_a_ctrl_modifier() {
        assert_eq!(
            parse_key_token("C-f"),
            Ok(KeyEvent::new(
                KeyCode::Char('f'),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                }
            ))
        );
    }

    #[test]
    fn parse_key_token_accepts_a_named_key() {
        assert_eq!(
            parse_key_token("PageDown"),
            Ok(KeyEvent::new(KeyCode::PageDown, Modifiers::NONE))
        );
    }

    #[test]
    fn parse_key_token_rejects_garbage() {
        assert!(parse_key_token("NotAKey").is_err());
        assert!(parse_key_token("Q-x").is_err());
        assert!(parse_key_token("").is_err());
    }

    #[test]
    fn bench_stats_of_empty_input_is_none() {
        assert!(bench_stats(&[]).is_none());
    }

    #[test]
    fn bench_stats_computes_nearest_rank_percentiles() {
        let durations: Vec<Duration> = (1..=100u64).map(Duration::from_millis).collect();
        let Some(stats) = bench_stats(&durations) else {
            panic!("expected Some(stats) for non-empty input");
        };
        assert_eq!(stats.min, Duration::from_millis(1));
        assert_eq!(stats.p50, Duration::from_millis(50));
        assert_eq!(stats.p90, Duration::from_millis(90));
        assert_eq!(stats.p99, Duration::from_millis(99));
        assert_eq!(stats.max, Duration::from_millis(100));
    }

    #[test]
    fn format_duration_switches_units_at_one_millisecond() {
        assert_eq!(format_duration(Duration::from_micros(999)), "999µs");
        assert_eq!(format_duration(Duration::from_micros(1500)), "1.5ms");
    }

    /// A `Write` sink over a shared buffer so a test can read back what `run`
    /// printed after the fact.
    #[derive(Clone)]
    struct SharedBuf(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn interactive_prompt_reads_the_answer_from_the_repl_input_stream() {
        use iota_client::Client;
        use iota_protocol::{
            ClientNotification, ClientRequest, ClientResponse, FromClient, FromServer, HelloResult,
            PROTOCOL_VERSION, Place, RequestId, ServerNotification, ServerRequest, ServerResponse,
            ViewId, ViewSnapshot, in_process,
        };

        // The fake server drives just the wire-level shape of a prompt round
        // trip (P4-23); it is not `iota-server`, so nothing here depends on
        // the Lua-side command that would trigger a real prompt.
        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::ViewSnapshot(
                    ViewSnapshot {
                        view: ViewId(1),
                        version: 1,
                        place: Place::default(),
                        lines: vec![],
                        cursors: vec![],
                    },
                )))
                .unwrap();

            // The REPL's first scripted line ("hello") reaches the server as
            // plain inserted text before the prompt fires.
            let FromClient::Notification(ClientNotification::TextInput { text }) =
                server_t.recv().unwrap()
            else {
                unreachable!("expected TextInput");
            };
            assert_eq!(text, "hello");

            let req_id = RequestId(7);
            server_t
                .send(FromServer::Request {
                    id: req_id,
                    request: ServerRequest::Prompt {
                        message: "path?".to_owned(),
                        default: None,
                    },
                })
                .unwrap();
            let FromClient::Response { id, response } = server_t.recv().unwrap() else {
                unreachable!("expected a Response to the Prompt request");
            };
            assert_eq!(id, req_id);
            assert_eq!(
                response,
                ClientResponse::Prompt {
                    answer: Some("myanswer".to_owned())
                }
            );

            server_t
                .send(FromServer::Notification(ServerNotification::ViewSnapshot(
                    ViewSnapshot {
                        view: ViewId(1),
                        version: 2,
                        place: Place::default(),
                        lines: vec![],
                        cursors: vec![],
                    },
                )))
                .unwrap();

            let FromClient::Notification(ClientNotification::Goodbye) = server_t.recv().unwrap()
            else {
                unreachable!("expected Goodbye");
            };
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        // "hello" is inserted (triggering the tick that surfaces the prompt
        // mid-flight); "myanswer" is read by the prompt handler, not
        // `interpret`; ":q" ends the REPL.
        let input = io::Cursor::new(b"hello\nmyanswer\n:q\n".to_vec());
        let out_buf = Rc::new(RefCell::new(Vec::new()));
        let output = SharedBuf(Rc::clone(&out_buf));

        run(&mut client, input, output).unwrap();

        let printed = String::from_utf8(out_buf.borrow().clone()).unwrap();
        assert!(printed.contains("path?"));

        fake_server.join().unwrap();
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn hints_print_as_plain_markers() {
        use iota_client::Client;
        use iota_protocol::{
            FromServer, HelloResult, LineUpdate, PROTOCOL_VERSION, Panel, PanelRow, Place,
            RequestId, ServerNotification, ServerResponse, StyleId, ViewId, ViewInfo, ViewSnapshot,
            in_process,
        };

        let spans = |text: &str| {
            vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(0),
            }]
        };
        let (client_t, server_t) = in_process();
        server_t
            .send(FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })
            .unwrap();
        for notification in [
            ServerNotification::ViewInfo(ViewInfo {
                view: ViewId(1),
                path: None,
                name: Some("results\nof a".to_owned()),
                hints: vec![ViewHint::NoLineNumbers, ViewHint::Wrap, ViewHint::CellGrid],
            }),
            ServerNotification::StatusUpdate {
                text: "wrote\nit".to_owned(),
            },
            ServerNotification::MessageArea {
                text: "failed\ttwice".to_owned(),
            },
            ServerNotification::PanelUpdate(Panel {
                view: ViewId(1),
                serial: 1,
                anchor: PanelAnchor::EchoArea,
                rows: vec![PanelRow {
                    spans: spans("a\nrow"),
                    hints: vec![LineHint::Fill(StyleId(2))],
                }],
                selected: None,
            }),
            ServerNotification::ViewSnapshot(ViewSnapshot {
                view: ViewId(1),
                version: 1,
                place: Place {
                    lines: 2,
                    ..Place::default()
                },
                lines: vec![
                    LineUpdate {
                        line: 0,
                        spans: spans("added"),
                        hints: vec![
                            LineHint::Fill(StyleId(7)),
                            LineHint::Sign(spans("+\n-").remove(0)),
                        ],
                    },
                    LineUpdate {
                        line: 1,
                        spans: spans("plain"),
                        hints: vec![],
                    },
                ],
                cursors: vec![],
            }),
        ] {
            server_t
                .send(FromServer::Notification(notification))
                .unwrap();
        }

        let client = Client::connect(client_t, "test").unwrap();
        let mut out = Vec::new();
        render(&client, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(
            lines,
            [
                "── test · protocol 3.0 · results of a · no-line-numbers · wrap · cell-grid ──",
                "   0 │ added fill(7) sign(+ -)",
                "   1 │ plain",
                "panel (echo):",
                "    a row fill(2)",
                "status: wrote it",
                "message: failed twice",
            ]
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_wrapped_view_prints_the_lines_of_its_window() {
        use iota_client::Client;
        use iota_protocol::{
            CursorMarker, FromServer, HelloResult, Layout, LineUpdate, PROTOCOL_VERSION, Place,
            RequestId, ServerNotification, ServerResponse, StyleId, ViewSnapshot, Window, WindowId,
            in_process,
        };

        let window = |view, y, height| Window {
            id: WindowId(u64::from(y)),
            view: ViewId(view),
            x: 0,
            y,
            width: 80,
            height,
        };
        let layouts = [
            (vec![window(1, 0, 3)], 6..9),
            // Half of a split, of which one row is its status.
            (vec![window(2, 0, 3), window(1, 3, 3)], 6..8),
            // A view the client went back to since.
            (vec![window(2, 0, 3)], 6..9),
            (vec![], 6..12),
        ];
        for (windows, shown) in layouts {
            let (client_t, server_t) = in_process();
            server_t
                .send(FromServer::Response {
                    id: RequestId(0),
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            let line = |line| LineUpdate {
                line,
                spans: vec![StyledSpan {
                    text: format!("text {line}"),
                    style: StyleId(0),
                }],
                hints: vec![],
            };
            for notification in [
                ServerNotification::LayoutUpdate(Layout {
                    windows,
                    focused: ViewId(1),
                }),
                ServerNotification::ViewSnapshot(ViewSnapshot {
                    view: ViewId(1),
                    version: 1,
                    place: Place {
                        top_line: 6,
                        lines: 12,
                        ..Place::default()
                    },
                    lines: (3..12).map(line).collect(),
                    cursors: vec![CursorMarker {
                        line: 7,
                        column: 0,
                        primary: true,
                    }],
                }),
            ] {
                server_t
                    .send(FromServer::Notification(notification))
                    .unwrap();
            }

            let client = Client::connect(client_t, "test").unwrap();
            let mut out = Vec::new();
            render(&client, &mut out).unwrap();
            let printed = String::from_utf8(out).unwrap();
            let lines: Vec<&str> = printed.lines().filter(|line| line.contains('│')).collect();
            let expected = shown.map(|line| {
                let marker = if line == 7 { '>' } else { ' ' };
                format!("{marker}{line:>3} │ text {line}")
            });
            assert_eq!(lines, Vec::from_iter(expected));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn nothing_printed_from_the_server_carries_a_control_character() {
        use iota_client::Client;
        use iota_protocol::{
            FromServer, HelloResult, LineUpdate, PROTOCOL_VERSION, Panel, PanelRow, Place,
            RequestId, ServerNotification, ServerRequest, ServerResponse, StyleId, ViewId,
            ViewInfo, ViewSnapshot, in_process,
        };

        let hostile = |surface: &str| format!("{surface}\x1b]0;x\x07\u{9b}");
        let spans = |surface: &str| {
            vec![StyledSpan {
                text: hostile(surface),
                style: StyleId(0),
            }]
        };
        // Queued up front; `server_t` stays open so the drains succeed.
        let (client_t, server_t) = in_process();
        server_t
            .send(FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })
            .unwrap();
        for notification in [
            ServerNotification::ViewInfo(ViewInfo {
                view: ViewId(1),
                path: None,
                name: Some(hostile("name")),
                hints: vec![],
            }),
            ServerNotification::ViewSnapshot(ViewSnapshot {
                view: ViewId(1),
                version: 1,
                place: Place {
                    lines: 1,
                    ..Place::default()
                },
                lines: vec![LineUpdate {
                    line: 0,
                    spans: spans("text"),
                    hints: vec![LineHint::Sign(spans("sign").remove(0))],
                }],
                cursors: vec![],
            }),
            ServerNotification::StatusUpdate {
                text: hostile("status"),
            },
            ServerNotification::MessageArea {
                text: hostile("message"),
            },
            ServerNotification::PanelUpdate(Panel {
                view: ViewId(1),
                serial: 0,
                anchor: PanelAnchor::EchoArea,
                rows: vec![PanelRow {
                    spans: spans("panel"),
                    hints: vec![],
                }],
                selected: None,
            }),
        ] {
            server_t
                .send(FromServer::Notification(notification))
                .unwrap();
        }
        for (id, request) in [
            ServerRequest::ClipboardWrite {
                register: None,
                text: hostile("clip"),
            },
            ServerRequest::Prompt {
                message: hostile("ask"),
                default: Some(hostile("default")),
            },
        ]
        .into_iter()
        .enumerate()
        {
            server_t
                .send(FromServer::Request {
                    id: RequestId(id as u64),
                    request,
                })
                .unwrap();
        }

        let mut client = Client::connect(client_t, "test").unwrap();
        // Refresh (which applies the queue and asks the prompt), the prompt's
        // answer, the clipboard, quit.
        let input = io::Cursor::new(b"\nanswer\n:clip\n:q\n".to_vec());
        let out_buf = Rc::new(RefCell::new(Vec::new()));
        run(&mut client, input, SharedBuf(Rc::clone(&out_buf))).unwrap();

        let printed = String::from_utf8(out_buf.borrow().clone()).unwrap();
        assert!(
            !printed.chars().any(|c| c.is_control() && c != '\n'),
            "{printed:?}"
        );
        for surface in [
            "text", "sign", "name", "status", "message", "panel", "clip", "ask", "default",
        ] {
            assert!(
                printed.contains(&format!("{surface}^[]0;x^G<9b>")),
                "{surface}: {printed:?}"
            );
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn bench_command_prints_a_summary_line() {
        use iota_client::Client;
        use iota_protocol::{
            ClientNotification, ClientRequest, FromClient, FromServer, HelloResult,
            PROTOCOL_VERSION, Place, ServerNotification, ServerResponse, ViewDelta, ViewId,
            ViewSnapshot, in_process,
        };

        let (client_t, server_t) = in_process();
        let fake_server = std::thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            server_t
                .send(FromServer::Notification(ServerNotification::ViewSnapshot(
                    ViewSnapshot {
                        view: ViewId(1),
                        version: 1,
                        place: Place::default(),
                        lines: vec![],
                        cursors: vec![],
                    },
                )))
                .unwrap();

            // `:bench 3` sends three Key notifications, each answered by its
            // own terminal render so `tick()` completes each iteration.
            for i in 0..3u64 {
                let FromClient::Notification(ClientNotification::Key(k)) = server_t.recv().unwrap()
                else {
                    unreachable!("expected a Key notification from :bench");
                };
                assert_eq!(k, KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE));
                server_t
                    .send(FromServer::Notification(ServerNotification::ViewDelta(
                        ViewDelta {
                            view: ViewId(1),
                            version: 2 + i,
                            place: Place::default(),
                            truncate: None,
                            lines: vec![],
                            cursors: vec![],
                        },
                    )))
                    .unwrap();
            }

            let FromClient::Notification(ClientNotification::Goodbye) = server_t.recv().unwrap()
            else {
                unreachable!("expected Goodbye");
            };
        });

        let mut client = Client::connect(client_t, "test").unwrap();
        let input = io::Cursor::new(b":bench 3\n:q\n".to_vec());
        let out_buf = Rc::new(RefCell::new(Vec::new()));
        let output = SharedBuf(Rc::clone(&out_buf));

        run(&mut client, input, output).unwrap();

        let printed = String::from_utf8(out_buf.borrow().clone()).unwrap();
        assert!(printed.contains("bench: n=3 key=x"));
        assert!(printed.contains("min="));
        assert!(printed.contains("max="));

        fake_server.join().unwrap();
    }
}
