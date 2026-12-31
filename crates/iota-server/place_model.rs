//! Both halves of scrolling, run against each other (docs/display.org §9): the
//! places the server keeps ([`WindowPlace`]) and the rows each client lays out
//! ([`WindowLayout`]), with random events on both sides and the messages
//! between them delivered in random order.
//!
//! The messages are the model's own, which is where a [`Fault`] takes one rule
//! away to show that the rule is needed.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use iota_client::ViewState;
use iota_client::layout::{Geometry, Report, RowRef, WindowLayout, unwrapped_rows};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::edit::EditOp;
use iota_core::editor::Editor;
use iota_core::view::ViewId as CoreViewId;
use iota_protocol::{CursorMarker, Place, StyleId, StyledSpan};

use super::{Reported, ViewportMoved, WindowPlace};

/// The rule a run does without.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// The client takes every render for the answer to its last report.
    NoAck,
    /// A layout report counts whatever text it was laid out from.
    NoVersion,
    /// A layout report counts though the server has moved the window since.
    NoPlacement,
    /// An edit leaves the number of the first line, not the line.
    BareNumber,
    /// A wrapped view is sent the lines from its place down and none above.
    NoMargin,
    /// The client does not look for the caret.
    NoReveal,
    /// The server takes a layout report for a turn of the wheel.
    EveryReportIsAScroll,
    /// The client is not told that a render is of another text than the last, so
    /// it cannot tell that its report was ignored for that.
    NoRenderVersion,
}

/// When a client paints, which is when it lays out and reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    PaintEachMessage,
    /// Once it has taken in all that has arrived.
    PaintBatches,
}

type Check = Result<(), String>;

macro_rules! ensure {
    ($holds:expr, $($broken:tt)+) => {
        if !$holds {
            return Err(format!($($broken)+));
        }
    };
}

#[derive(Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Neighboring seeds are to start far apart, and none at 0.
        Self((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn range(&mut self, from: usize, to: usize) -> usize {
        from + self.below(to - from + 1)
    }
}

/// What a client sends. A key, an edit and a page are drawn from their number
/// once they are handled, when it is known what text they meet.
#[derive(Debug, Clone, Copy)]
enum Input {
    Resize(u64),
    Key(u64),
    Edit(u64),
    /// A command that asks for a first line, and may move the caret as well.
    Page(u64),
    Report(ViewportMoved),
}

/// The server's side of one client.
struct Window {
    view: CoreViewId,
    rows: u64,
    place: WindowPlace,
    /// What the last render was made of; the same again is not sent unasked.
    sent: Option<(Place, u64, u64, usize)>,
}

struct Client {
    rows: u32,
    cols: u32,
    wraps: bool,
    /// Whether it looks for the caret.
    reveals: bool,
    layout: WindowLayout,
    view: ViewState,
    /// The serial of its last report.
    serial: u64,
    rendered: bool,
    unpainted: bool,
    to_server: VecDeque<Input>,
    from_server: VecDeque<ViewState>,
    hidden: HiddenRows,
}

/// Why a window that follows, and that no user ever scrolled, hides the first
/// rows of its first line.
#[derive(Default)]
struct HiddenRows {
    /// Whether a user scrolled: any number of rows can be hidden then.
    scrolled: bool,
    /// Whether an edit made another line of the first one. The rows hidden of
    /// the old one stay hidden of the new, for want of anything that says
    /// otherwise.
    replaced: bool,
    /// The first line of the last layout.
    first: String,
    /// Whether that layout hid no rows, or as many as show the caret.
    accounted_for: bool,
    /// How many rows it once took to show the caret, by the line they are of.
    needed: HashMap<String, u32>,
    unexplained: Option<String>,
}

impl HiddenRows {
    /// Every report is answered, so no line but the first one counts any more.
    fn rest(&mut self) {
        self.needed.retain(|line, _| *line == self.first);
        if self.accounted_for {
            self.replaced = false;
        }
    }
}

/// Rows and columns.
fn any_size(rng: &mut Rng) -> (u32, u32) {
    (rng.range(1, 30) as u32, rng.range(5, 90) as u32)
}

/// How many rows a line of `len` characters takes in a window `cols` wide.
fn height(len: usize, cols: u32) -> u32 {
    len.div_ceil(cols as usize).max(1) as u32
}

/// What names a line whatever is typed further on in it.
fn name(line: &str) -> &str {
    line.split_once(':').map_or(line, |(name, _)| name)
}

impl Client {
    fn new((rows, cols): (u32, u32), wraps: bool, reveals: bool) -> Self {
        let mut client = Self {
            rows: 0,
            cols: 0,
            wraps,
            reveals,
            layout: WindowLayout::default(),
            view: ViewState::default(),
            serial: 0,
            rendered: false,
            unpainted: false,
            to_server: VecDeque::new(),
            from_server: VecDeque::new(),
            hidden: HiddenRows::default(),
        };
        client.resize((rows, cols));
        client
    }

    fn resize(&mut self, (rows, cols): (u32, u32)) {
        self.rows = rows;
        self.cols = cols;
        self.unpainted = true;
        self.to_server.push_back(Input::Resize(self.rows.into()));
    }

    fn line(&self, line: u64) -> Option<&str> {
        self.view.lines.get(&line).map(|spans| &*spans[0].text)
    }

    /// The caret's line and its row within it.
    fn caret(&self) -> Option<(u64, u32)> {
        let caret = self.view.cursors.first()?;
        let row = if self.wraps {
            caret.column as u32 / self.cols
        } else {
            0
        };
        Some((caret.line, row))
    }

    /// Lay the window out, and let `change` at its position.
    fn lay_out<R>(&self, change: impl FnOnce(WindowLayout, &Geometry) -> R) -> R {
        let wrapped = |line| self.line(line).map(|text| height(text.len(), self.cols));
        let unwrapped = unwrapped_rows(&self.view, self.rows);
        let g = Geometry {
            rows: self.rows,
            row_count: if self.wraps { &wrapped } else { &unwrapped },
            caret: self.caret().filter(|_| self.reveals),
            reports: self.wraps,
        };
        change(self.layout, &g)
    }

    /// The caret's row, once it is known how many its line has.
    fn caret_row(&self) -> Option<RowRef> {
        let (line, row) = self.caret()?;
        let last = height(self.line(line)?.len(), self.cols) - 1;
        let row = if self.wraps { row.min(last) } else { 0 };
        Some(RowRef { line, row })
    }

    fn send(&mut self, report: Report) {
        self.serial = report.serial;
        self.to_server.push_back(Input::Report(ViewportMoved {
            serial: report.serial,
            version: self.view.version,
            placement: report.placement,
            first_line: report.first_line,
            line_count: report.line_count,
            by_user: report.by_user,
        }));
    }

    fn receive(&mut self, fault: Fault) {
        let Some(mut view) = self.from_server.pop_front() else {
            return;
        };
        if fault == Fault::NoAck {
            view.place.report = self.serial;
        }
        self.view = view;
        let version = if fault == Fault::NoRenderVersion {
            0
        } else {
            self.view.version
        };
        self.layout.on_render(version, &self.view.place);
        self.rendered = true;
        self.unpainted = true;
    }

    fn paint(&mut self) {
        self.unpainted = false;
        let answered = self.rendered && self.view.place.report == self.serial;
        let (layout, report) = self.lay_out(|mut layout, g| {
            let report = layout.settle(g);
            (layout, report)
        });
        self.layout = layout;
        if answered {
            self.explain_hidden_rows();
        }
        if let Some(report) = report {
            self.send(report);
        }
    }

    fn wheel(&mut self, rows: i64) {
        let (layout, report) = self.lay_out(|mut layout, g| {
            let report = layout.wheel(rows, g);
            (layout, report)
        });
        self.layout = layout;
        self.unpainted = true;
        self.send(report);
    }

    fn explain_hidden_rows(&mut self) {
        let first = self.layout.first();
        let Some(line) = self.line(first.line).map(|line| name(line).to_owned()) else {
            return;
        };
        let visible = self.lay_out(|layout, g| layout.visible(g));
        let caret = self.caret_row();
        let at_an_edge = caret == Some(first)
            || (visible.len() == self.rows as usize && caret == visible.last().copied());
        let hidden = &mut self.hidden;
        hidden.unexplained = None;
        hidden.first.clone_from(&line);
        hidden.accounted_for = first.row == 0 || at_an_edge;
        if hidden.accounted_for {
            hidden.needed.insert(line, first.row);
        } else if hidden.needed.get(&line).is_none_or(|&row| row < first.row) {
            hidden.unexplained = Some(format!("{first:?} on top, the caret at {caret:?}"));
        }
    }
}

struct Model {
    rng: Rng,
    fault: Fault,
    schedule: Schedule,
    editor: Editor,
    buffer: BufferId,
    windows: Vec<Window>,
    clients: Vec<Client>,
    /// One in this many events is a turn of the wheel; none is if it is `0`.
    wheel_every: usize,
    /// Numbers the lines, so that no two are alike.
    lines_made: usize,
    messages: usize,
    /// The first render that did not hold the caret it was to show.
    caret_not_sent: Option<String>,
}

/// How many messages one event is followed by at most: a render for every
/// window, and for each of them a report that comes too late, the next one, and
/// the answers.
fn bound(windows: usize) -> usize {
    1 + 5 * windows
}

impl Model {
    fn new(seed: u64, schedule: Schedule, fault: Fault) -> Self {
        let mut rng = Rng::new(seed);
        let wraps = rng.below(2) == 0;
        let wheel_every = [0, 3, 10][rng.below(3)];
        let mut model = Self::empty(rng, schedule, fault);
        model.wheel_every = wheel_every;
        let count = [0, 1, 20, 80][model.rng.below(4)];
        let text: String = (0..count).map(|_| model.new_line()).collect();
        model.buffer = model.editor.create_buffer_from_text(&text);
        let views = [(); 2].map(|()| model.editor.open_view(model.buffer).unwrap());
        for client in 0..model.rng.range(1, 3) {
            // Most clients mirror the first view.
            let view = views[usize::from(client > 0 && model.rng.below(3) == 0)];
            let size = any_size(&mut model.rng);
            model.connect(view, size, wraps);
        }
        model
    }

    /// One client of `size`, showing `text` wrapped, once all is quiet.
    fn scripted(text: &str, size: (u32, u32), fault: Fault) -> Self {
        let mut model = Self::empty(Rng::new(0), Schedule::PaintEachMessage, fault);
        model.buffer = model.editor.create_buffer_from_text(text);
        let view = model.editor.open_view(model.buffer).unwrap();
        model.connect(view, size, true);
        model.settle(1, 0).unwrap();
        model
    }

    fn empty(rng: Rng, schedule: Schedule, fault: Fault) -> Self {
        Self {
            rng,
            fault,
            schedule,
            editor: Editor::new(),
            buffer: BufferId::default(),
            windows: Vec::new(),
            clients: Vec::new(),
            wheel_every: 0,
            lines_made: 0,
            messages: 0,
            caret_not_sent: None,
        }
    }

    fn connect(&mut self, view: CoreViewId, size: (u32, u32), wraps: bool) {
        let buffer = self.editor.buffer_mut(self.buffer).unwrap();
        self.windows.push(Window {
            view,
            rows: 24,
            place: WindowPlace::new(view, self.buffer, buffer, 0, 0, 0).unwrap(),
            sent: None,
        });
        let reveals = self.fault != Fault::NoReveal;
        self.clients.push(Client::new(size, wraps, reveals));
    }

    fn text(&self) -> &Buffer {
        self.editor.buffer(self.buffer).unwrap()
    }

    fn line(&self, line: usize) -> String {
        let text = self.text().line(line).unwrap();
        text.trim_end_matches('\n').to_owned()
    }

    fn new_line(&mut self) -> String {
        self.lines_made += 1;
        let width = [0, 10, 200][self.rng.below(3)];
        let text = "x".repeat(self.rng.range(0, width));
        format!("{}:{text}\n", self.lines_made)
    }

    // ── The server ───────────────────────────────────────────────────

    fn handle(&mut self, client: usize) {
        let Some(input) = self.clients[client].to_server.pop_front() else {
            return;
        };
        self.messages += 1;
        let view = self.windows[client].view;
        match input {
            Input::Resize(rows) => self.windows[client].rows = rows,
            Input::Key(key) => self.move_caret(view, &mut Rng::new(key)),
            Input::Edit(edit) => self.edit(Some(view), &mut Rng::new(edit)),
            Input::Page(page) => self.page(view, &mut Rng::new(page)),
            Input::Report(report) => self.report(client, report),
        }
        self.render(client, true);
        self.render_the_others(client);
    }

    fn render_the_others(&mut self, client: usize) {
        for other in 0..self.windows.len() {
            if other != client {
                self.render(other, false);
            }
        }
    }

    fn report(&mut self, client: usize, mut report: ViewportMoved) {
        let buffer = self.editor.buffer_mut(self.buffer).unwrap();
        let place = &mut self.windows[client].place;
        match self.fault {
            Fault::NoVersion => report.version = buffer.version(),
            Fault::NoPlacement => report.placement = place.wire(buffer).placement,
            Fault::EveryReportIsAScroll => report.by_user = true,
            _ => {}
        }
        if let Reported::UserScroll(line) = place.reported(buffer, &report) {
            let view = self.windows[client].view;
            for (other, window) in self.windows.iter_mut().enumerate() {
                if other != client && window.view == view {
                    window.place.jump(buffer, line);
                }
            }
        }
    }

    fn move_caret(&mut self, view: CoreViewId, rng: &mut Rng) {
        let (view, buffer) = self.editor.view_and_buffer_mut(view).unwrap();
        let caret = view.primary().head_offset(buffer).unwrap();
        let (line, col) = buffer.byte_to_line_col(caret).unwrap();
        let far = rng.range(1, 40);
        let (line, col) = match rng.below(8) {
            0 | 1 => (line.saturating_sub(1), col),
            2 | 3 => (line + 1, col),
            4 => (line, col.saturating_sub(far)),
            5 => (line, col + far),
            6 => (line.saturating_sub(far), col),
            _ => (line + far, col),
        };
        let line = line.min(buffer.len_lines() - 1);
        let col = col.min(buffer.line_content_len_bytes(line).unwrap());
        let offset = buffer.line_col_to_byte(line, col).unwrap();
        view.primary().move_to(buffer, offset).unwrap();
    }

    fn page(&mut self, view: CoreViewId, rng: &mut Rng) {
        if rng.below(2) == 0 {
            self.move_caret(view, rng);
        }
        let (view, buffer) = self.editor.view_and_buffer_mut(view).unwrap();
        let caret = view.primary().head_offset(buffer).unwrap();
        let line = buffer.byte_to_line(caret).unwrap();
        let line = match rng.below(4) {
            0 => 0,
            1 => rng.below(buffer.len_lines()),
            _ => (line + rng.below(30)).saturating_sub(20),
        };
        view.show_from(buffer, line).unwrap();
    }

    /// A program puts the caret at the start of `line`.
    fn put_caret(&mut self, line: usize) {
        let view = self.windows[0].view;
        let (view, buffer) = self.editor.view_and_buffer_mut(view).unwrap();
        let offset = buffer.line_to_byte(line).unwrap();
        view.primary().move_to(buffer, offset).unwrap();
        self.render(0, false);
    }

    /// An edit through `view`, near its caret or not, or by a program.
    fn edit(&mut self, view: Option<CoreViewId>, rng: &mut Rng) {
        let len = self.text().len_bytes();
        let caret = view.map(|view| {
            let view = self.editor.view(view).unwrap();
            view.primary().head_offset(self.text()).unwrap()
        });
        let line = rng.below(self.text().len_lines());
        let at_line = self.text().line_to_byte(line).unwrap();
        let at = match (rng.below(4), caret) {
            (0 | 1, Some(caret)) => caret,
            (2, _) => rng.below(len + 1),
            _ => at_line,
        };
        let edit = if rng.below(2) == 0 {
            let lines = rng.range(1, 8);
            let text = match rng.below(4) {
                0 => "y".to_owned(),
                1 => "\n".to_owned(),
                2 => format!("\n{}", self.new_line()),
                _ => (0..lines).map(|_| self.new_line()).collect(),
            };
            EditOp::Insert { at, text }
        } else if rng.below(2) == 0 {
            let last = (line + rng.range(1, 6)).min(self.text().len_lines() - 1);
            let range = at_line..self.text().line_to_byte(last).unwrap();
            EditOp::Delete { range }
        } else {
            let range = at..(at + rng.range(1, 40)).min(len);
            EditOp::Delete { range }
        };
        self.apply(view, edit);
    }

    fn apply(&mut self, view: Option<CoreViewId>, edit: EditOp) {
        let before = self.first_lines();
        match view {
            Some(view) => self.editor.edit(view, &[edit]).unwrap(),
            None => {
                let buffer = self.editor.buffer_mut(self.buffer).unwrap();
                buffer.apply(&[edit]).unwrap();
            }
        }
        if self.fault == Fault::BareNumber {
            let buffer = self.editor.buffer_mut(self.buffer).unwrap();
            for (window, (line, _)) in self.windows.iter_mut().zip(&before) {
                window.place.go_to(buffer, *line);
            }
        }
        let after = self.first_lines();
        for (client, (before, after)) in before.iter().zip(&after).enumerate() {
            if name(&before.1) != name(&after.1) {
                self.clients[client].hidden.replaced = true;
            }
        }
    }

    /// The first line of every window, by number and text.
    fn first_lines(&self) -> Vec<(u64, String)> {
        let first = |window: &Window| window.place.wire(self.text()).top_line;
        let lines = self.windows.iter().map(first);
        lines.map(|line| (line, self.line(line as usize))).collect()
    }

    fn render(&mut self, client: usize, asked: bool) {
        let window = &mut self.windows[client];
        let (view, buffer) = self.editor.view_and_buffer_mut(window.view).unwrap();
        let caret = view.primary().head_offset(buffer).unwrap();
        window.place.caret(buffer, caret, view.own_edits());
        window.place.requested(buffer, view.scroll_request(buffer));
        view.take_scroll_request();
        window.place.follow(buffer, window.rows);
        let place = window.place.wire(buffer);
        let now = Some((place, buffer.version(), window.rows, caret));
        if !asked && window.sent == now {
            return;
        }
        window.sent = now;

        let (line, column) = buffer.byte_to_line_col(caret).unwrap();
        let (top, rows, caret_line) = (place.top_line, window.rows, line as u64);
        if place.following && !(top..top + rows).contains(&caret_line) {
            self.caret_not_sent = Some(format!(
                "client {client} is to show line {caret_line} in {rows} lines from {top}"
            ));
        }
        let (above, below) = match (self.clients[client].wraps, self.fault) {
            (true, Fault::NoMargin) | (false, _) => (0, rows),
            (true, _) => (rows, 2 * rows),
        };
        let end = (top + below).min(buffer.len_lines() as u64);
        let lines = (top.saturating_sub(above)..end)
            .map(|line| {
                let span = StyledSpan {
                    text: self.line(line as usize),
                    style: StyleId(0),
                };
                (line, vec![span])
            })
            .collect();
        self.messages += 1;
        let version = self.text().version();
        self.clients[client].from_server.push_back(ViewState {
            version,
            place,
            lines,
            cursors: vec![CursorMarker {
                line: caret_line,
                column: column as u64,
                primary: true,
            }],
            ..ViewState::default()
        });
    }

    // ── Events and deliveries ────────────────────────────────────────

    fn event(&mut self) {
        let client = self.rng.below(self.clients.len());
        let wheel = self.wheel_every > 0 && self.rng.below(self.wheel_every) == 0;
        if wheel {
            self.wheel(client);
            return;
        }
        let number = self.rng.next() >> 1;
        match self.rng.below(9) {
            0..3 => self.clients[client].to_server.push_back(Input::Key(number)),
            3..5 => {
                let input = Input::Edit(number);
                self.clients[client].to_server.push_back(input);
            }
            5 | 6 => {
                self.edit(None, &mut Rng::new(number));
                self.render(client, false);
                self.render_the_others(client);
            }
            7 => self.clients[client]
                .to_server
                .push_back(Input::Page(number)),
            _ => {
                self.resize(client);
            }
        }
    }

    fn resize(&mut self, client: usize) {
        self.clients[client].resize(any_size(&mut self.rng));
        self.arrived(client);
    }

    fn wheel(&mut self, client: usize) {
        // There is nothing to scroll before the first render.
        if !self.clients[client].rendered {
            return;
        }
        let rows = self.rng.range(0, 80) as i64 - 40;
        self.clients[client].wheel(rows);
        self.arrived(client);
        let view = self.windows[client].view;
        for (window, client) in self.windows.iter().zip(&mut self.clients) {
            client.hidden.scrolled |= window.view == view;
        }
    }

    /// Something for `client` to paint has arrived.
    fn arrived(&mut self, client: usize) {
        if self.schedule == Schedule::PaintEachMessage {
            self.clients[client].paint();
        }
    }

    /// Deliver one message, or paint one window, at random. False when there is
    /// nothing left to do.
    fn step(&mut self) -> bool {
        enum Step {
            Handle(usize),
            Receive(usize),
            Paint(usize),
        }
        let mut steps = Vec::new();
        for (i, client) in self.clients.iter().enumerate() {
            if !client.to_server.is_empty() {
                steps.push(Step::Handle(i));
            }
            if !client.from_server.is_empty() {
                steps.push(Step::Receive(i));
            } else if client.unpainted {
                steps.push(Step::Paint(i));
            }
        }
        if steps.is_empty() {
            return false;
        }
        match steps[self.rng.below(steps.len())] {
            Step::Handle(client) => self.handle(client),
            Step::Receive(client) => {
                self.clients[client].receive(self.fault);
                self.arrived(client);
            }
            Step::Paint(client) => self.clients[client].paint(),
        }
        true
    }

    /// Deliver everything that `events` events lead to, and check the state
    /// they leave. `before` is how many messages there were ahead of them.
    fn settle(&mut self, events: usize, before: usize) -> Check {
        let most = events * bound(self.clients.len());
        while self.step() {
            let sent = self.messages - before;
            ensure!(sent <= most, "{sent} messages after {events} events");
        }
        self.check()
    }

    // ── What has to hold at rest ─────────────────────────────────────

    fn check(&mut self) -> Check {
        if let Some(broken) = self.caret_not_sent.take() {
            return Err(broken);
        }
        for client in 0..self.clients.len() {
            self.check_window(client)
                .map_err(|broken| format!("client {client}: {broken}"))?;
        }
        for client in &mut self.clients {
            client.hidden.rest();
        }
        for a in &self.windows {
            for b in self.windows.iter().filter(|b| b.view == a.view) {
                let [a, b] = [a, b].map(|window| window.place.wire(self.text()));
                let together = a.following && b.following
                    || !a.following && !b.following && a.top_line == b.top_line;
                ensure!(together, "mirrors at {a:?} and {b:?}");
            }
        }
        Ok(())
    }

    fn check_window(&self, index: usize) -> Check {
        let place = self.windows[index].place.wire(self.text());
        let client = &self.clients[index];
        let first = client.layout.first();
        ensure!(
            first.line == place.top_line && client.view.version == self.text().version(),
            "shows {first:?} of version {}, the server has {place:?} of {}",
            client.view.version,
            self.text().version()
        );

        // Every row the window can reach by its own height, up or down.
        let window = client.rows as usize;
        let near = first.line as usize;
        let end = (near + 2 * window + 1).min(self.text().len_lines());
        let rows: Vec<RowRef> = (near.saturating_sub(window)..end)
            .flat_map(|line| {
                let len = self.text().line_content_len_bytes(line).unwrap();
                let rows = if client.wraps {
                    height(len, client.cols)
                } else {
                    1
                };
                (0..rows).map(move |row| RowRef {
                    line: line as u64,
                    row,
                })
            })
            .collect();
        let at = rows.binary_search(&first).map_err(|_| "no such row")?;
        let shown = client.lay_out(|layout, g| layout.visible(g));
        let held = shown.iter().filter(|row| client.line(row.line).is_some());
        let expected = &rows[at..(at + window).min(rows.len())];
        ensure!(
            held.eq(expected),
            "shows {shown:?} and holds {:?}, where {expected:?} belong",
            client.view.lines.keys()
        );
        let lines = expected.last().map_or(0, |last| last.line - first.line + 1);
        let known = self.windows[index].place.line_count();
        ensure!(
            !client.wraps || known == lines,
            "shows {lines} lines, the server has {known}"
        );
        let caret = client.caret_row();
        ensure!(
            !place.following || caret.is_some_and(|caret| expected.contains(&caret)),
            "the caret at {caret:?} is not among {expected:?}"
        );

        let turned = |rows: i64| {
            client.lay_out(|mut layout, g| {
                layout.wheel(rows, g);
                layout.first()
            })
        };
        let (up, down) = (turned(-(window as i64)), turned(window as i64));
        let (above, below) = (at.saturating_sub(window), (at + window).min(rows.len() - 1));
        ensure!(up == rows[above], "a window up from {first:?} is {up:?}");
        // An unwrapped window with no room to spare cannot tell that the text
        // ends with it, and goes on until it is answered.
        let past_the_end = !client.wraps && below == rows.len() - 1 && down > rows[below];
        ensure!(
            down == rows[below] || past_the_end,
            "a window down from {first:?} is {down:?}"
        );

        let hidden = &client.hidden;
        ensure!(
            place.following || hidden.scrolled,
            "stopped following though no user scrolled"
        );
        if place.following && !hidden.scrolled && !hidden.replaced {
            ensure!(
                hidden.unexplained.is_none(),
                "hides rows for no reason: {:?}",
                hidden.unexplained
            );
        }
        Ok(())
    }

    // ── One event, from rest ─────────────────────────────────────────

    /// An edit above a window leaves the same row at its top, unless it is the
    /// window's own. One window may be laying itself out again as it happens:
    /// what row that comes to is its own affair, and if it follows the line as
    /// well, but the edit is not to scroll it.
    fn edit_above(&mut self) -> Check {
        let by = self.rng.below(self.windows.len() + 1);
        let by = self.windows.get(by).map(|window| window.view);
        let starts: Vec<usize> = self
            .first_lines()
            .iter()
            .map(|(line, _)| self.text().line_to_byte(*line as usize).unwrap())
            .collect();
        // Short of the break before one of the first lines.
        let below = starts[self.rng.below(starts.len())];
        if below == 0 {
            return Ok(());
        }
        let end = self.rng.below(below);
        let edit = if self.rng.below(2) == 0 {
            let text: String = (0..self.rng.range(1, 60))
                .map(|_| self.new_line())
                .collect();
            EditOp::Insert { at: end, text }
        } else {
            let range = self.rng.below(end + 1)..end;
            EditOp::Delete { range }
        };
        let first_rows = |model: &Self| -> Vec<(String, u32)> {
            let texts = model.first_lines().into_iter().map(|(_, text)| text);
            let rows = model.clients.iter().map(|client| client.layout.first().row);
            texts.zip(rows).collect()
        };
        let before = first_rows(self);
        let messages = self.messages;
        let resized = self.rng.below(2 * self.clients.len());
        let mut events = 1;
        if resized < self.clients.len() {
            self.resize(resized);
            events += 1;
        }
        self.apply(by, edit);
        for client in 0..self.clients.len() {
            self.render(client, false);
        }
        self.settle(events, messages)?;
        let after = first_rows(self);
        for (client, window) in self.windows.iter().enumerate() {
            if Some(window.view) != by && end < starts[client] {
                let (before, after) = (&before[client], &after[client]);
                let kept = if client != resized {
                    before == after
                } else {
                    window.place.wire(self.text()).following || before.0 == after.0
                };
                ensure!(kept, "client {client}: {before:?} on top became {after:?}");
            }
        }
        Ok(())
    }

    /// A turn of the wheel takes the window that far, and its mirrors along.
    fn wheel_from_rest(&mut self) -> Check {
        let client = self.rng.below(self.clients.len());
        let messages = self.messages;
        self.wheel(client);
        let turned = self.clients[client].layout.first();
        self.settle(1, messages)?;
        let first = self.clients[client].layout.first();
        let last_line = self.text().len_lines() as u64 - 1;
        ensure!(
            first == turned || turned.line > last_line && first.line == last_line,
            "client {client}: a turn to {turned:?} ended at {first:?}"
        );
        for window in &self.windows {
            let place = window.place.wire(self.text());
            ensure!(
                window.view != self.windows[client].view || !place.following,
                "still follows after a turn: {place:?}"
            );
        }
        Ok(())
    }

    /// A page puts the line it asks for first in every window of the view. One
    /// that already begins with that line stays, and one that does not show the
    /// caret from there has the caret's row last or its line first.
    fn page_from_rest(&mut self) -> Check {
        let client = self.rng.below(self.clients.len());
        let messages = self.messages;
        let before: Vec<RowRef> = self.clients.iter().map(|c| c.layout.first()).collect();
        let page = Input::Page(self.rng.next() >> 1);
        self.clients[client].to_server.push_back(page);
        self.settle(1, messages)?;
        let view = self.windows[client].view;
        let asked = self.editor.view(view).unwrap().scroll_request(self.text());
        let line = self.text().byte_to_line(asked.unwrap().top).unwrap() as u64;
        for (i, client) in self.clients.iter().enumerate() {
            if self.windows[i].view != view {
                continue;
            }
            let (first, place) = (
                client.layout.first(),
                self.windows[i].place.wire(self.text()),
            );
            ensure!(place.following, "client {i} does not follow: {place:?}");
            let visible = client.lay_out(|layout, g| layout.visible(g));
            let caret = client.caret_row();
            let at_an_edge = caret.is_some_and(|caret| caret.line == first.line)
                || caret == visible.last().copied();
            let stays = before[i].line == line && first == before[i];
            ensure!(
                first == RowRef { line, row: 0 } || stays || at_an_edge,
                "client {i}: {first:?} on top instead of line {line}, the caret at {caret:?}"
            );
        }
        Ok(())
    }

    fn run(&mut self) -> Check {
        self.settle(self.clients.len(), 0)?;
        for _ in 0..8 {
            let (events, messages) = (self.rng.range(1, 8), self.messages);
            for _ in 0..events {
                self.event();
                for _ in 0..self.rng.below(5) {
                    self.step();
                }
            }
            self.settle(events, messages)?;
            self.edit_above()?;
            if self.wheel_every > 0 && self.rng.below(3) == 0 {
                self.wheel_from_rest()?;
            }
            if self.rng.below(3) == 0 {
                self.page_from_rest()?;
            }
        }
        Ok(())
    }
}

fn agree(seeds: Range<u64>, schedule: Schedule) {
    for seed in seeds {
        if let Err(broken) = Model::new(seed, schedule, Fault::None).run() {
            panic!("seed {seed}, {schedule:?}: {broken}");
        }
    }
}

#[test]
fn the_two_halves_agree_painting_each_message() {
    agree(0..500, Schedule::PaintEachMessage);
}

#[test]
fn the_two_halves_agree_painting_each_message_2() {
    agree(500..1000, Schedule::PaintEachMessage);
}

#[test]
fn the_two_halves_agree_painting_batches() {
    agree(0..500, Schedule::PaintBatches);
}

#[test]
fn the_two_halves_agree_painting_batches_2() {
    agree(500..1000, Schedule::PaintBatches);
}

/// The rule that a layout report and the render that answers it are of the same
/// text, on a client's side. Random events come upon it too rarely: the caret
/// has to leave the window and come back while the report that followed it is on
/// its way, and an edit has to make the server ignore that report.
#[test]
fn an_ignored_report_hides_no_rows() {
    let run = |fault| {
        // Five rows, one, six, and one.
        let text = [50, 10, 60, 10].map(|len| "x".repeat(len)).join("\n");
        let mut model = Model::scripted(&text, (4, 10), fault);
        let first = |model: &Model| model.clients[0].layout.first();
        assert_eq!(first(&model), RowRef { line: 0, row: 0 });
        let messages = model.messages;
        model.put_caret(3);
        model.clients[0].receive(fault);
        model.clients[0].paint();
        assert_eq!(first(&model), RowRef { line: 2, row: 3 });
        model.put_caret(1);
        let at = model.text().len_bytes();
        let text = "y".to_owned();
        model.apply(None, EditOp::Insert { at, text });
        model.render(0, false);
        model.settle(3, messages)
    };
    assert_eq!(run(Fault::None), Ok(()));
    let broken = run(Fault::NoRenderVersion).unwrap_err();
    assert!(broken.contains("hides rows for no reason"), "{broken}");
}

#[test]
fn every_rule_is_needed() {
    let faults = [
        Fault::NoAck,
        Fault::NoVersion,
        Fault::NoPlacement,
        Fault::BareNumber,
        Fault::NoMargin,
        Fault::NoReveal,
        Fault::EveryReportIsAScroll,
    ];
    for fault in faults {
        let missed = [Schedule::PaintEachMessage, Schedule::PaintBatches]
            .into_iter()
            .all(|schedule| (0..200).all(|seed| Model::new(seed, schedule, fault).run().is_ok()));
        assert!(!missed, "{fault:?} breaks nothing");
    }
}
