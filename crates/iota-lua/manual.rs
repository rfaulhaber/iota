//! The manual's generated blocks (docs/documentation_and_polish.org DP-19,
//! DP-20): the keybinding tables of each shipped package, the settings table
//! and the hook table, rendered from the runtime's registries and pinned to
//! the files under `docs/manual/` by tests that fail with a diff when a block
//! is stale. `IOTA_UPDATE_MANUAL=1 cargo test -p iota-lua manual` rewrites
//! the stale blocks in place; everything outside the markers is prose the
//! generator never touches.
//!
//! A block sits between a `# begin generated: <name>` line and the next
//! `# end generated` line. Both are org comments, so a reader of the rendered
//! page never sees them. Each table is its own block, so the prose around it
//! decides where it goes and what introduces it. A new state or mode needs
//! its markers added by hand (the test names the missing block), and a
//! dropped one leaves a ghost block, which the test names too.
//!
//! The key tables are a static merge of the maps a key walks in that state
//! (its own keymap, then base; an exclusive state only its own), first
//! binding per key sequence winning exactly as `iota.keymap.walk` resolves.
//! The exception is a `when` predicate, which is not evaluated: it is taken
//! as holding and the row is flagged. The generator's scratch buffer is not a
//! real context, and a predicate that declined there would hide the binding
//! behind the one it falls through to. Mode keymaps come between the two when
//! a mode is active, so they are listed once, per mode, in the default
//! package's page.
//!
//! The API inventory (DP-21) is also here: a walk over `iota` in a runtime
//! with every layer the server installs, plus a scan of the crate's
//! `impl UserData` blocks, reconciled against the entries of
//! `docs/manual/lua_api.org` so the hand-written reference can neither miss
//! a public name nor keep one that was renamed.

use std::fmt::Write as _;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use tokio::runtime::Handle;

use crate::lsp::TransportFactory;
use crate::runtime::LuaRuntime;
use crate::scheduler::Scheduler;
use crate::test_support::{Package, TEST_CLIENT, set_state, setup_package};

/// Field separator inside the rows the probe hands back: a byte no key
/// token, description or literal contains.
const SEP: char = '\u{1f}';

/// The Lua side of the generator, loaded once per runtime: walks the
/// registries and returns flat `SEP`-joined rows, so no key or literal has
/// to survive a table conversion.
const PROBE: &str = r#"
MANUAL = {}
local SEP = "\31"
local function cell(v)
  if v == nil then return "" end
  return (tostring(v):gsub("\31", " "))
end

local function sorted(t)
  local keys = {}
  for k in pairs(t) do keys[#keys + 1] = k end
  table.sort(keys)
  return keys
end

-- Every binding under `map`, depth first in token order, added to `rows`
-- (keyed by the token path) unless a higher map already bound that exact
-- sequence — first wins, the walk's rule with every predicate taken as
-- holding. A description comes from the node, else its command (K-3).
local function collect(map, origin, rows, order)
  local function walk(node, path)
    local run, desc, when, capture, unknown
    if type(node) == "function" then
      run = "<function>"
    elseif type(node) == "table" and node.run ~= nil then
      if type(node.run) == "string" then
        run = node.run
        unknown = iota.command.__defs[run] == nil
        if node.desc == nil then
          local meta = iota.command.describe(run)
          desc = meta and meta.desc or nil
        end
      else
        run = "<function>"
      end
      desc = node.desc or desc
      when = node.when ~= nil
      capture = node.capture ~= nil and node.capture ~= false
    end
    if run ~= nil then
      local key = table.concat(path, "\0")
      if rows[key] == nil then
        rows[key] = { tokens = path, run = run, desc = desc, when = when,
                      capture = capture, unknown = unknown, origin = origin }
        order[#order + 1] = key
      end
    end
    if type(node) == "table" then
      local keys = {}
      for k in pairs(node) do
        if not iota.keymap.is_metadata(k) then keys[#keys + 1] = k end
      end
      table.sort(keys)
      for _, k in ipairs(keys) do
        local child = {}
        for i, t in ipairs(path) do child[i] = t end
        child[#child + 1] = k
        walk(node[k], child)
      end
    end
  end
  walk(map, {})
end

-- A key token as the manual prints it: the one invisible key named.
local function shown(tok)
  if tok == " " then return "<space>" end
  return tok
end

local function flatten(rows, order)
  table.sort(order)
  local out = {}
  for i, key in ipairs(order) do
    local r = rows[key]
    local tokens = {}
    for j, t in ipairs(r.tokens) do tokens[j] = shown(t) end
    local flags = {}
    if r.when then flags[#flags + 1] = "when" end
    if r.capture then flags[#flags + 1] = "capture" end
    if r.unknown then flags[#flags + 1] = "unknown" end
    out[i] = table.concat({
      cell(r.origin), cell(table.concat(tokens, " ")), cell(r.run),
      cell(r.desc), table.concat(flags, ","),
    }, SEP)
  end
  return out
end

function MANUAL.states()
  return sorted(iota.state.__defs)
end

function MANUAL.modes()
  local out = {}
  for _, name in ipairs(sorted(iota.mode.__defs)) do
    if type(iota.mode.__defs[name].keybindings) == "table" then out[#out + 1] = name end
  end
  return out
end

-- The keys that do something in `name`: its own map merged over base.
function MANUAL.state_rows(name)
  local def = iota.state.__defs[name]
  local rows, order = {}, {}
  if type(def.keymaps) == "table" then collect(def.keymaps, "state:" .. name, rows, order) end
  if not def.exclusive then collect(iota.keymap.base, "base", rows, order) end
  return flatten(rows, order)
end

function MANUAL.mode_rows(name)
  local rows, order = {}, {}
  collect(iota.mode.__defs[name].keybindings, "mode:" .. name, rows, order)
  return flatten(rows, order)
end

-- Every shipped binding with no description to show, or a command name
-- nothing owns: each map on its own, nothing merged, so a shadowed binding
-- is held to the same bar.
function MANUAL.undescribed()
  local out = {}
  local function check(map, origin)
    local rows, order = {}, {}
    collect(map, origin, rows, order)
    for _, line in ipairs(flatten(rows, order)) do
      local fields = {}
      for f in (line .. SEP):gmatch("(.-)\31") do fields[#fields + 1] = f end
      if fields[4] == "" or fields[5]:find("unknown", 1, true) then out[#out + 1] = line end
    end
  end
  for _, name in ipairs(MANUAL.states()) do
    local def = iota.state.__defs[name]
    if type(def.keymaps) == "table" then check(def.keymaps, "state:" .. name) end
  end
  for _, name in ipairs(MANUAL.modes()) do
    check(iota.mode.__defs[name].keybindings, "mode:" .. name)
  end
  check(iota.keymap.base, "base")
  return out
end

function MANUAL.settings()
  local out = {}
  for i, name in ipairs(iota.settings.definitions()) do
    local def = iota.settings.describe(name)
    -- A setting declared without a type takes any value; the default's own
    -- type is the best one-word description of what is expected.
    local kind = def.type or (def.default ~= nil and type(def.default)) or "any"
    out[i] = table.concat({
      cell(name), cell(kind), cell(iota.settings.literal(def.default)),
      cell(def.scope), cell(def.doc),
    }, SEP)
  end
  return out
end

function MANUAL.hooks()
  local out = {}
  for i, event in ipairs(iota.hook.events()) do
    out[i] = table.concat({
      cell(event.name), cell(table.concat(event.payload, ", ")), cell(event.desc),
    }, SEP)
  end
  return out
end
"#;

// ── Rows ───────────────────────────────────────────────────────────────

/// One binding as the probe reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyRow {
    origin: String,
    tokens: String,
    run: String,
    desc: String,
    when: bool,
    capture: bool,
    unknown: bool,
}

impl KeyRow {
    fn parse(line: &str) -> Self {
        let mut fields = line.split(SEP);
        let mut next = || fields.next().unwrap_or("").to_owned();
        let (origin, tokens, run, desc, flags) = (next(), next(), next(), next(), next());
        KeyRow {
            origin,
            tokens,
            run,
            desc,
            when: flags.contains("when"),
            capture: flags.contains("capture"),
            unknown: flags.contains("unknown"),
        }
    }
}

/// A runtime with the probe loaded, in the package's resting state.
fn probe(package: Package) -> LuaRuntime {
    let (rt, _dispatcher, _router, view) = setup_package(package, None);
    if package == Package::Vim {
        set_state(&rt, view, "normal");
    }
    rt.exec(PROBE).unwrap();
    rt
}

fn strings(rt: &LuaRuntime, code: &str) -> Vec<String> {
    rt.eval::<Vec<String>>(code).unwrap()
}

fn key_rows(rt: &LuaRuntime, call: &str) -> Vec<KeyRow> {
    strings(rt, &format!("return MANUAL.{call}"))
        .iter()
        .map(|line| KeyRow::parse(line))
        .collect()
}

// ── Org rendering ──────────────────────────────────────────────────────

/// A cell's text with the one character an org table cannot hold inside a
/// cell replaced.
fn cell(text: &str) -> String {
    text.replace('|', "\\vert")
}

/// `text` as org inline code: `=…=` unless it contains `=`, then `~…~`,
/// else bare (the markers cannot be escaped inside themselves).
fn code(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else if !text.contains('=') {
        format!("={text}=")
    } else if !text.contains('~') {
        format!("~{text}~")
    } else {
        text.to_owned()
    }
}

/// An aligned org table with a rule under the header.
fn org_table(header: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = (0..header.len())
        .map(|col| {
            rows.iter()
                .map(|r| r[col].chars().count())
                .chain(std::iter::once(header[col].chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: &[String]| -> String {
        let mut out = String::from("|");
        for (text, width) in cells.iter().zip(&widths) {
            let pad = width - text.chars().count();
            let _ = write!(out, " {text}{} |", " ".repeat(pad));
        }
        out
    };
    let mut out = String::new();
    let header: Vec<String> = header.iter().map(|h| (*h).to_owned()).collect();
    out.push_str(&line(&header));
    out.push('\n');
    out.push('|');
    for (i, width) in widths.iter().enumerate() {
        if i > 0 {
            out.push('+');
        }
        out.push_str(&"-".repeat(width + 2));
    }
    out.push_str("|\n");
    for row in rows {
        out.push_str(&line(row));
        out.push('\n');
    }
    out
}

/// The `Keys` and `Does` cells of a binding row.
fn keys_and_does(row: &KeyRow) -> (String, String) {
    let mut keys = row.tokens.clone();
    if row.capture {
        keys.push_str(" {char}");
    }
    let mut does = row.desc.clone();
    if row.when {
        does.push_str(" (conditional)");
    }
    (cell(&keys), cell(&does))
}

fn command_cell(row: &KeyRow) -> String {
    if row.run == "<function>" {
        String::new()
    } else {
        code(&row.run)
    }
}

/// The table for one state: `| Keys | Does | Command | Where |`, or a line
/// saying the state binds nothing when it has no keys of its own and
/// consults no other map.
fn render_state_table(rows: &[KeyRow]) -> String {
    if rows.is_empty() {
        return "No key bindings: every key reaches the state's own handler.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let (keys, does) = keys_and_does(row);
            vec![keys, does, command_cell(row), cell(&row.origin)]
        })
        .collect();
    org_table(&["Keys", "Does", "Command", "Where"], &rows)
}

/// The table for one mode: `| Keys | Does | Command |` — every row's origin
/// is the mode.
fn render_mode_table(rows: &[KeyRow]) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let (keys, does) = keys_and_does(row);
            vec![keys, does, command_cell(row)]
        })
        .collect();
    org_table(&["Keys", "Does", "Command"], &rows)
}

fn render_settings_table(lines: &[String]) -> String {
    let rows: Vec<Vec<String>> = lines
        .iter()
        .map(|line| {
            let f: Vec<&str> = line.split(SEP).collect();
            vec![
                code(f[0]),
                f[1].replace('|', " or "),
                code(f[2]),
                f[3].to_owned(),
                cell(f[4]),
            ]
        })
        .collect();
    org_table(&["Setting", "Type", "Default", "Scope", "Doc"], &rows)
}

fn render_hooks_table(lines: &[String]) -> String {
    let rows: Vec<Vec<String>> = lines
        .iter()
        .map(|line| {
            let f: Vec<&str> = line.split(SEP).collect();
            vec![code(f[0]), code(f[1]), cell(f[2])]
        })
        .collect();
    org_table(&["Event", "Payload", "Doc"], &rows)
}

// ── Blocks ─────────────────────────────────────────────────────────────

/// A named block: the name its markers carry and the body between them.
type Block = (String, String);

/// Every block of one package's key page: one per state, in the order the
/// registry sorts them (the page's prose decides the reading order).
fn keys_blocks(package: Package) -> Vec<Block> {
    let rt = probe(package);
    strings(&rt, "return MANUAL.states()")
        .into_iter()
        .map(|state| {
            let rows = key_rows(&rt, &format!("state_rows({state:?})"));
            (
                format!("keys:{}:state:{state}", package.name()),
                render_state_table(&rows),
            )
        })
        .collect()
}

/// The mode tables, shared by every package.
fn mode_blocks(rt: &LuaRuntime) -> Vec<Block> {
    strings(rt, "return MANUAL.modes()")
        .into_iter()
        .map(|mode| {
            let rows = key_rows(rt, &format!("mode_rows({mode:?})"));
            (format!("keys:mode:{mode}"), render_mode_table(&rows))
        })
        .collect()
}

fn configuration_blocks() -> Vec<Block> {
    let rt = probe(Package::Cua);
    vec![
        (
            "settings".to_owned(),
            render_settings_table(&strings(&rt, "return MANUAL.settings()")),
        ),
        (
            "hooks".to_owned(),
            render_hooks_table(&strings(&rt, "return MANUAL.hooks()")),
        ),
    ]
}

// ── Splicing ───────────────────────────────────────────────────────────

const BEGIN: &str = "# begin generated: ";
const END: &str = "# end generated";

/// The names of the blocks `document` holds, in order; an unterminated
/// block, or an end with no begin, is an error naming the line.
fn block_names(document: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut open: Option<(usize, &str)> = None;
    for (n, line) in document.lines().enumerate() {
        if let Some(name) = line.strip_prefix(BEGIN) {
            if let Some((at, inner)) = open {
                return Err(format!(
                    "line {}: block {inner:?} is still open at the begin of {name:?}",
                    at + 1
                ));
            }
            open = Some((n, name.trim()));
        } else if line.trim_end() == END {
            match open.take() {
                Some((_, name)) => names.push(name.to_owned()),
                None => return Err(format!("line {}: end marker with no block open", n + 1)),
            }
        }
    }
    if let Some((at, name)) = open {
        return Err(format!("line {}: block {name:?} never ends", at + 1));
    }
    Ok(names)
}

/// `document` with the body of block `name` replaced by `body`: `Ok(None)`
/// when it already matches, `Ok(Some(rewritten))` when it did not, an error
/// when the block is not there. Nothing outside the two marker lines moves.
fn splice(document: &str, name: &str, body: &str) -> Result<Option<String>, String> {
    let begin_line = format!("{BEGIN}{name}");
    let lines: Vec<&str> = document.split_inclusive('\n').collect();
    let begin = lines
        .iter()
        .position(|l| l.trim_end() == begin_line)
        .ok_or_else(|| format!("no `{begin_line}` marker"))?;
    let end = lines[begin + 1..]
        .iter()
        .position(|l| l.trim_end() == END)
        .map(|i| begin + 1 + i)
        .ok_or_else(|| format!("block {name:?} never ends"))?;
    let current: String = lines[begin + 1..end].concat();
    if current == body {
        return Ok(None);
    }
    let mut out = String::new();
    out.push_str(&lines[..=begin].concat());
    out.push_str(body);
    out.push_str(&lines[end..].concat());
    Ok(Some(out))
}

/// The current body of block `name` in `document`, for the diff.
fn body_of(document: &str, name: &str) -> String {
    let begin_line = format!("{BEGIN}{name}");
    let mut out = String::new();
    let mut inside = false;
    for line in document.split_inclusive('\n') {
        if inside {
            if line.trim_end() == END {
                break;
            }
            out.push_str(line);
        } else if line.trim_end() == begin_line {
            inside = true;
        }
    }
    out
}

/// A line diff from `have` to `want`: `-` lines only the file has, `+`
/// lines only the generator produces, unchanged lines indented. A plain
/// longest-common-subsequence over lines; the tables are small.
fn diff(have: &str, want: &str) -> String {
    let a: Vec<&str> = have.lines().collect();
    let b: Vec<&str> = want.lines().collect();
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut out = String::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            let _ = writeln!(out, "  {}", a[i]);
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            let _ = writeln!(out, "- {}", a[i]);
            i += 1;
        } else {
            let _ = writeln!(out, "+ {}", b[j]);
            j += 1;
        }
    }
    for line in &a[i..] {
        let _ = writeln!(out, "- {line}");
    }
    for line in &b[j..] {
        let _ = writeln!(out, "+ {line}");
    }
    out
}

pub(crate) fn manual_dir() -> Utf8PathBuf {
    Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/manual")
}

fn update_requested() -> bool {
    std::env::var_os("IOTA_UPDATE_MANUAL").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Hold `file` to `blocks`: every block present once (no ghosts, none
/// missing), each current — or rewritten in place under
/// `IOTA_UPDATE_MANUAL`. One read-modify-write per file, so the tests of
/// different files may run at once.
fn check_file(file: &str, blocks: &[Block]) {
    let path = manual_dir().join(file);
    let original = fs_err::read_to_string(&path).unwrap();
    let present = block_names(&original).unwrap_or_else(|err| panic!("{file}: {err}"));
    let wanted: Vec<&str> = blocks.iter().map(|(name, _)| name.as_str()).collect();
    let ghosts: Vec<&String> = present
        .iter()
        .filter(|n| !wanted.contains(&n.as_str()))
        .collect();
    let missing: Vec<&&str> = wanted
        .iter()
        .filter(|n| !present.iter().any(|p| p == **n))
        .collect();
    assert!(
        ghosts.is_empty() && missing.is_empty(),
        "{file}: the generator produces no block for {ghosts:?}; \
         the file has no markers for {missing:?} — add\n{}",
        missing
            .iter()
            .map(|n| format!("{BEGIN}{n}\n{END}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mut document = original.clone();
    let mut stale = String::new();
    for (name, body) in blocks {
        if let Some(rewritten) = splice(&document, name, body).unwrap() {
            let _ = writeln!(
                stale,
                "--- {name}\n{}",
                diff(&body_of(&original, name), body)
            );
            document = rewritten;
        }
    }
    if stale.is_empty() {
        return;
    }
    if update_requested() {
        fs_err::write(&path, document).unwrap();
        return;
    }
    panic!(
        "docs/manual/{file} has stale generated blocks (- has, + wants):\n{stale}\n\
         Rewrite them with: IOTA_UPDATE_MANUAL=1 cargo test -p iota-lua manual"
    );
}

/// The manual's files, each stating the version it describes.
const FILES: &[&str] = &[
    "README.org",
    "getting_started.org",
    "configuration.org",
    "extending.org",
    "keys_default.org",
    "keys_vim.org",
    "keys_emacs.org",
    "lua_api.org",
];

// ── The API inventory ──────────────────────────────────────────────────

/// The Lua side of the inventory (DP-21): every function reachable from
/// `iota` through plain tables keyed by identifiers, as its dotted path,
/// plus the methods of the Lua-defined types reached through their
/// constructors. A `__` name and everything under it is internal and
/// skipped; a keymap's keys are not identifiers, so no binding's closure
/// is mistaken for API.
const INVENTORY_PROBE: &str = r#"
INVENTORY = {}

function INVENTORY.functions()
  local out, seen = {}, {}
  local function walk(t, path)
    if seen[t] then return end
    seen[t] = true
    for k, v in pairs(t) do
      if type(k) == "string" and k:match("^[%a_][%w_]*$") and not k:match("^__") then
        local full = path .. "." .. k
        if type(v) == "function" then
          out[#out + 1] = full
        elseif type(v) == "table" and getmetatable(v) == nil then
          walk(v, full)
        end
      end
    end
  end
  walk(iota, "iota")
  table.sort(out)
  return out
end

function INVENTORY.methods()
  local out = {}
  local types = {
    Query = getmetatable(iota.query()).__index,
    Ring = getmetatable(iota.history.ring("inventory-probe")).__index,
  }
  for name, methods in pairs(types) do
    for k, v in pairs(methods) do
      if type(v) == "function" and not k:match("^__") then
        out[#out + 1] = name .. ":" .. k
      end
    end
  end
  table.sort(out)
  return out
end
"#;

/// A runtime with every layer the server installs, so a function a
/// scheduler-backed layer adds is inventoried too. The LSP layer gets a
/// transport factory nothing calls. The surround package is loaded as well:
/// it is `require`d rather than installed, but its functions are API.
fn inventory_runtime(package: Package) -> LuaRuntime {
    let factory: TransportFactory = Box::new(|_, _, _| {
        Err(std::io::Error::other(
            "the inventory runtime has no transport",
        ))
    });
    let (rt, _dispatcher, _router, _view) = setup_package(package, Some(factory));
    let scheduler = Arc::new(Scheduler::new(Handle::current()));
    crate::search_jobs::install(rt.lua(), Arc::clone(&scheduler)).unwrap();
    crate::project_search::install(rt.lua(), Arc::clone(&scheduler));
    crate::journal::install(rt.lua(), Arc::clone(&scheduler)).unwrap();
    crate::syntax_jobs::install(rt.lua(), scheduler);
    crate::watch::install(rt.lua());
    crate::keymap::install_surround(rt.lua()).unwrap();
    rt.exec(INVENTORY_PROBE).unwrap();
    rt
}

/// The name each userdata type goes by in the reference, keyed by its Rust
/// type: what a reader sees is `buf:insert(...)`, so the entry is
/// `Buffer:insert`. A new `impl UserData` fails the scan until it is named
/// here.
const USERDATA_TYPES: &[(&str, &str)] = &[
    ("BufferHandle", "Buffer"),
    ("MarkHandle", "Mark"),
    ("ViewHandle", "View"),
    ("WorkspaceHandle", "Workspace"),
    ("SyntaxNode", "Node"),
    ("ProjectSearchHandle", "ProjectSearch"),
];

/// The registration calls that name a method; meta methods take an enum,
/// not a name, and are not API.
const REGISTRATIONS: &[&str] = &[
    "add_method",
    "add_method_mut",
    "add_async_method",
    "add_async_method_mut",
    "add_function",
    "add_async_function",
    "add_field_method_get",
];

/// The brace-delimited block starting at the `{` that opens `text`.
fn brace_block(text: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &text[..=i];
                }
            }
            _ => {}
        }
    }
    text
}

/// Every name registered inside one `impl UserData` body.
fn registered_names(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find(".add_") {
        let call = &rest[at + 1..];
        let ident: String = call
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let after = &call[ident.len()..];
        // rustfmt may break the call after the parenthesis.
        if REGISTRATIONS.contains(&ident.as_str())
            && let Some(args) = after.strip_prefix('(')
            && let Some(quoted) = args.trim_start().strip_prefix('"')
            && let Some(end) = quoted.find('"')
        {
            out.push(quoted[..end].to_string());
        }
        rest = after;
    }
    out
}

/// `Type:method` for every method an `impl UserData` in this crate
/// registers, read from the sources at test time (the PS-7 source-scan
/// precedent) so a new impl in any file is scanned without being listed.
fn userdata_methods() -> Vec<String> {
    let dir = Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<String> = fs_err::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".rs"))
        .collect();
    files.sort();
    let mut out = Vec::new();
    for file in files {
        let source = fs_err::read_to_string(dir.join(&file)).unwrap();
        let mut rest = source.as_str();
        while let Some(at) = rest.find("\nimpl UserData for ") {
            let after = &rest[at + "\nimpl UserData for ".len()..];
            let rust_name: String = after
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let open = after.find('{').unwrap();
            let body = brace_block(&after[open..]);
            let (_, lua_name) = USERDATA_TYPES
                .iter()
                .find(|(rust, _)| *rust == rust_name)
                .unwrap_or_else(|| {
                    panic!("{file}: `impl UserData for {rust_name}` has no name in USERDATA_TYPES")
                });
            for name in registered_names(body) {
                out.push(format!("{lua_name}:{name}"));
            }
            rest = &after[open + body.len()..];
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The names the reference lists: the subject of every `- ~name(...)~ ::`
/// item, so an entry is recognized by its shape and nothing else in the
/// file may use that shape.
pub(crate) fn listed_entries(document: &str) -> Vec<String> {
    document
        .lines()
        .filter_map(|line| {
            let item = line.trim_start().strip_prefix("- ~")?;
            let end = item.find(|c: char| c == '(' || c == '~' || c.is_whitespace())?;
            Some(item[..end].to_string())
        })
        .collect()
}

/// What the reference gets wrong about `inventory`: the names it lacks,
/// the names it lists that do not exist, and the names it lists twice.
fn reconcile(inventory: &[String], listed: &[String]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let missing: Vec<String> = inventory
        .iter()
        .filter(|n| !listed.contains(n))
        .cloned()
        .collect();
    let mut ghosts: Vec<String> = listed
        .iter()
        .filter(|n| !inventory.contains(n))
        .cloned()
        .collect();
    ghosts.sort();
    ghosts.dedup();
    let mut twice: Vec<String> = listed
        .iter()
        .filter(|n| listed.iter().filter(|m| m == n).count() > 1)
        .cloned()
        .collect();
    twice.sort();
    twice.dedup();
    (missing, ghosts, twice)
}

// ── The generators ─────────────────────────────────────────────────────

/// DP-20: a binding renders to the row the reader expects — base's `C-s`
/// in the default package's insert state, carrying its command's
/// description (K-3) and where it comes from.
#[tokio::test]
async fn a_known_binding_renders_to_a_known_row() {
    let rt = probe(Package::Cua);
    let rows = key_rows(&rt, "state_rows(\"insert\")");
    let save = rows.iter().find(|r| r.tokens == "C-s").unwrap();
    assert_eq!(save.run, "save");
    assert_eq!(save.origin, "base");
    assert_eq!(
        save.desc,
        "Save the buffer, asking for a path if it has none"
    );
    let table = render_state_table(&rows);
    let row = table.lines().find(|l| l.starts_with("| C-s ")).unwrap();
    assert_eq!(
        row.split('|').map(str::trim).collect::<Vec<_>>(),
        [
            "",
            "C-s",
            "Save the buffer, asking for a path if it has none",
            "=save=",
            "base",
            ""
        ]
    );
    assert!(table.starts_with("| Keys"), "{table}");
    assert!(table.lines().nth(1).unwrap().starts_with("|---"), "{table}");
}

/// The state's own binding shadows base's for the same keys, a predicate
/// flags its row rather than deciding it, a capture binding shows the key
/// it takes, and the space key has a name.
#[tokio::test]
async fn the_merge_prefers_the_state_and_flags_what_it_cannot_decide() {
    let rt = probe(Package::Vim);
    let rows = key_rows(&rt, "state_rows(\"normal\")");
    let cr = rows.iter().find(|r| r.tokens == "<cr>").unwrap();
    assert_eq!(cr.origin, "state:normal");
    assert!(cr.when, "{cr:?}");
    let table = render_state_table(&rows);
    let cr_row = table.lines().find(|l| l.starts_with("| <cr> ")).unwrap();
    assert!(cr_row.contains("(conditional)"), "{cr_row}");
    assert!(
        table.lines().any(|l| l.starts_with("| m {char} ")),
        "{table}"
    );
    assert!(
        table.lines().any(|l| l.starts_with("| <space> ")),
        "{table}"
    );
    // base's C-s still shows through where normal does not bind it.
    assert!(rows.iter().any(|r| r.tokens == "C-s" && r.origin == "base"));
    // An exclusive state consults no other map.
    let pick = key_rows(&rt, "state_rows(\"pick\")");
    assert!(!pick.is_empty());
    assert!(pick.iter().all(|r| r.origin == "state:pick"), "{pick:?}");
}

/// The static merge matches what `continuations` reports wherever nothing is
/// conditional: every root entry the live walk reports for the package's
/// resting state is a row of the same state's table, with the same
/// command and origin.
#[tokio::test]
async fn the_merge_agrees_with_continuations_at_the_root() {
    for package in [Package::Cua, Package::Vim, Package::Emacs] {
        let (rt, mut dispatcher, mut router, view) = setup_package(package, None);
        let state = if package == Package::Vim {
            "normal"
        } else {
            "insert"
        };
        set_state(&rt, view, state);
        rt.exec(PROBE).unwrap();
        rt.exec(
            r#"iota.command.define("manual_probe", function(ctx)
                 LIVE = {}
                 for _, e in ipairs(iota.keymap.continuations(ctx, {})) do
                   if e.run ~= nil and e.when == true and e.origin:sub(1, 5) ~= "mode:" then
                     local token = e.token == " " and "<space>" or e.token
                     LIVE[#LIVE + 1] = token .. "\31" .. e.run .. "\31" .. e.origin
                   end
                 end
               end)"#,
        )
        .unwrap();
        assert!(
            router
                .feed_command(
                    rt.lua(),
                    &mut dispatcher,
                    TEST_CLIENT,
                    view,
                    "manual_probe",
                    &[]
                )
                .unwrap()
        );
        let live = strings(&rt, "return LIVE");
        assert!(!live.is_empty());
        let table = key_rows(&rt, &format!("state_rows({state:?})"));
        for entry in live {
            let f: Vec<&str> = entry.split(SEP).collect();
            let found = table
                .iter()
                .any(|r| r.tokens == f[0] && r.run == f[1] && r.origin == f[2]);
            assert!(
                found,
                "{}: {entry:?} is not in the {state} table",
                package.name()
            );
        }
    }
}

/// The settings table carries each definition's type, default as a Lua
/// literal, scope and doc; a union type reads as prose, not a pipe.
#[tokio::test]
async fn the_settings_and_hook_tables_render_the_registries() {
    let blocks = configuration_blocks();
    let settings = &blocks[0].1;
    let row = settings
        .lines()
        .find(|l| l.starts_with("| =tab_width="))
        .unwrap();
    assert_eq!(
        row.split('|').map(str::trim).collect::<Vec<_>>()[1..5],
        ["=tab_width=", "integer", "=8=", "buffer"]
    );
    let delay = settings
        .lines()
        .find(|l| l.starts_with("| =which_key.delay="))
        .unwrap();
    assert!(delay.contains("integer or boolean"), "{delay}");
    let markers = settings
        .lines()
        .find(|l| l.starts_with("| =workspace.markers="))
        .unwrap();
    assert!(markers.contains("={ \".git\""), "{markers}");
    let hooks = &blocks[1].1;
    let open = hooks
        .lines()
        .find(|l| l.starts_with("| =buffer-open="))
        .unwrap();
    assert!(open.contains("=view, buffer, path="), "{open}");
}

// ── Splicing ───────────────────────────────────────────────────────────

const DOC: &str = "#+TITLE: T\n\nProse before.\n\n# begin generated: one\n| a |\n# end generated\n\nProse between.\n\n# begin generated: two\n| b |\n# end generated\n\nProse after.\n";

#[test]
fn a_stale_block_fails_with_a_diff() {
    let want = "| a |\n| c |\n";
    let rewritten = splice(DOC, "one", want).unwrap().unwrap();
    assert_eq!(diff(&body_of(DOC, "one"), want), "  | a |\n+ | c |\n");
    assert!(rewritten.contains("# begin generated: one\n| a |\n| c |\n# end generated\n"));
    // Current already: nothing to rewrite.
    assert_eq!(splice(DOC, "one", "| a |\n").unwrap(), None);
    // The markers it cannot find.
    assert!(splice(DOC, "three", "x\n").unwrap_err().contains("three"));
    assert!(diff("x\ny\n", "y\nz\n").contains("- x\n  y\n+ z\n"));
}

#[test]
fn the_update_path_rewrites_exactly_the_block() {
    let rewritten = splice(DOC, "two", "| B |\n| B2 |\n").unwrap().unwrap();
    let expected = DOC.replace("| b |\n", "| B |\n| B2 |\n");
    assert_eq!(rewritten, expected);
    // Emptying a block keeps both markers.
    let emptied = splice(DOC, "one", "").unwrap().unwrap();
    assert!(emptied.contains("# begin generated: one\n# end generated\n"));
    assert_eq!(block_names(&emptied).unwrap(), ["one", "two"]);
}

#[test]
fn block_markers_must_pair_up() {
    assert_eq!(block_names(DOC).unwrap(), ["one", "two"]);
    assert!(
        block_names("# begin generated: a\nx\n")
            .unwrap_err()
            .contains("never ends")
    );
    assert!(
        block_names("x\n# end generated\n")
            .unwrap_err()
            .contains("no block open")
    );
    assert!(
        block_names("# begin generated: a\n# begin generated: b\n# end generated\n")
            .unwrap_err()
            .contains("still open")
    );
}

// ── The files ──────────────────────────────────────────────────────────

#[tokio::test]
async fn keys_default_blocks_are_current() {
    let mut blocks = keys_blocks(Package::Cua);
    blocks.extend(mode_blocks(&probe(Package::Cua)));
    check_file("keys_default.org", &blocks);
}

#[tokio::test]
async fn keys_vim_blocks_are_current() {
    check_file("keys_vim.org", &keys_blocks(Package::Vim));
}

#[tokio::test]
async fn keys_emacs_blocks_are_current() {
    check_file("keys_emacs.org", &keys_blocks(Package::Emacs));
}

#[tokio::test]
async fn configuration_blocks_are_current() {
    check_file("configuration.org", &configuration_blocks());
}

/// DP-20's coverage gate: every binding a shipped package carries has a
/// description to show — its own or its command's — and names a command
/// that exists, so no table row and no which-key entry is blank.
#[tokio::test]
async fn every_shipped_binding_has_a_description() {
    let mut blank = Vec::new();
    for package in [Package::Cua, Package::Vim, Package::Emacs] {
        let rt = probe(package);
        for row in key_rows(&rt, "undescribed()") {
            let why = if row.unknown {
                "unknown command"
            } else {
                "no desc"
            };
            blank.push(format!(
                "{:<5} {:<22} {:<16} {} ({why})",
                package.name(),
                row.origin,
                row.tokens,
                row.run
            ));
        }
    }
    blank.sort();
    blank.dedup();
    assert!(
        blank.is_empty(),
        "{} shipped bindings have nothing to show:\n{}",
        blank.len(),
        blank.join("\n")
    );
}

/// DP-19: every page states the version it describes, and it is this one.
#[test]
fn every_page_names_the_version_it_describes() {
    let version = env!("CARGO_PKG_VERSION");
    for file in FILES {
        let text = fs_err::read_to_string(manual_dir().join(file)).unwrap();
        let subtitle = text.lines().find(|l| l.starts_with("#+SUBTITLE:"));
        assert!(
            subtitle.is_some_and(|l| l.contains(version)),
            "docs/manual/{file}: expected a `#+SUBTITLE:` line naming {version}, found {subtitle:?}"
        );
    }
}

// ── The inventory ──────────────────────────────────────────────────────

/// DP-21: the reference matches what exists. Every public name the runtime
/// exposes under any shipped package, and every method a userdata type
/// registers, has an entry, and every entry names something that exists.
#[tokio::test]
async fn api_inventory_matches_reference() {
    let mut inventory = userdata_methods();
    for package in [Package::Cua, Package::Vim, Package::Emacs] {
        let rt = inventory_runtime(package);
        inventory.extend(strings(&rt, "return INVENTORY.functions()"));
        inventory.extend(strings(&rt, "return INVENTORY.methods()"));
    }
    inventory.sort();
    inventory.dedup();
    let document = fs_err::read_to_string(manual_dir().join("lua_api.org")).unwrap();
    let (missing, ghosts, twice) = reconcile(&inventory, &listed_entries(&document));
    assert!(
        missing.is_empty() && ghosts.is_empty() && twice.is_empty(),
        "docs/manual/lua_api.org disagrees with the runtime ({} entries).\n\
         Missing ({}):\n{}\n\nGhosts ({}):\n{}\n\nListed twice ({}):\n{}",
        inventory.len(),
        missing.len(),
        missing.join("\n"),
        ghosts.len(),
        ghosts.join("\n"),
        twice.len(),
        twice.join("\n")
    );
}

/// Mutation check: an unlisted function and a listed ghost are both
/// reported, by name.
#[test]
fn an_unlisted_function_and_a_ghost_both_fail_the_inventory() {
    let inventory = vec![
        "Buffer:insert".to_string(),
        "iota.text.graphemes".to_string(),
        "iota.text.drop_last".to_string(),
    ];
    let document = "- ~iota.text.graphemes(s)~ :: Split.\n\
                    - ~iota.text.gone~ :: A ghost.\n\
                    - ~Buffer:insert(pos, text)~ :: Insert.\n\
                    - ~Buffer:insert(pos, text)~ :: Again.\n\
                    - =not an entry= :: prose.\n";
    let (missing, ghosts, twice) = reconcile(&inventory, &listed_entries(document));
    assert_eq!(missing, vec!["iota.text.drop_last"]);
    assert_eq!(ghosts, vec!["iota.text.gone"]);
    assert_eq!(twice, vec!["Buffer:insert"]);
}

/// The source scan reads the real impls: a buffer method everyone uses is
/// found, a meta method is not, and the Lua-side types are walked.
#[tokio::test]
async fn the_scan_and_the_walk_find_the_known_names() {
    let methods = userdata_methods();
    assert!(methods.contains(&"Buffer:insert".to_string()));
    assert!(methods.contains(&"View:cursors".to_string()));
    assert!(methods.contains(&"Workspace:root".to_string()));
    assert!(!methods.iter().any(|m| m.contains("Eq")));
    let rt = inventory_runtime(Package::Cua);
    let functions = strings(&rt, "return INVENTORY.functions()");
    assert!(functions.contains(&"iota.command.define".to_string()));
    assert!(functions.contains(&"iota.text.graphemes".to_string()));
    assert!(!functions.iter().any(|f| f.contains("__")));
    let lua_methods = strings(&rt, "return INVENTORY.methods()");
    assert!(lua_methods.contains(&"Query:regex".to_string()));
    assert!(lua_methods.contains(&"Ring:push".to_string()));
}

// ── The guides and the root documents (DP-23, DP-24) ───────────────────

/// The repository root: the manual links out to it and the root documents
/// live there.
fn repo_root() -> Utf8PathBuf {
    Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The root documents a reader is sent to besides the manual.
const ROOT_DOCUMENTS: &[&str] = &[
    "README.org",
    "ARCHITECTURE.org",
    "CONTRIBUTING.org",
    "KNOWN-ISSUES.org",
    "CHANGELOG.org",
    "CODE_OF_CONDUCT.org",
];

/// Every public document, as a path from the repository root.
fn public_documents() -> Vec<Utf8PathBuf> {
    let mut docs: Vec<Utf8PathBuf> = FILES
        .iter()
        .map(|f| Utf8PathBuf::from("docs/manual").join(f))
        .collect();
    docs.extend(ROOT_DOCUMENTS.iter().map(Utf8PathBuf::from));
    docs
}

/// The public documents that describe the tree as it is now. The changelog
/// is history and may name what no longer exists; the code of conduct
/// names nothing in the tree.
fn current_documents() -> Vec<Utf8PathBuf> {
    public_documents()
        .into_iter()
        .filter(|p| !matches!(p.file_name(), Some("CHANGELOG.org" | "CODE_OF_CONDUCT.org")))
        .collect()
}

fn read_document(rel: &Utf8Path) -> String {
    fs_err::read_to_string(repo_root().join(rel)).unwrap()
}

/// The lines of `text` outside `#+begin_src` / `#+begin_example` blocks:
/// org's inline markup does not apply inside them.
fn prose_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let lower = line.trim_start().to_ascii_lowercase();
        if lower.starts_with("#+begin_") {
            in_block = true;
        } else if lower.starts_with("#+end_") {
            in_block = false;
        } else if !in_block {
            out.push(line);
        }
    }
    out
}

/// The lines inside `#+begin_src` / `#+begin_example` blocks of `text`.
fn block_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let lower = line.trim_start().to_ascii_lowercase();
        if lower.starts_with("#+begin_") {
            in_block = true;
        } else if lower.starts_with("#+end_") {
            in_block = false;
        } else if in_block {
            out.push(line);
        }
    }
    out
}

/// Every `=code=` and `~code~` span in the prose of `text`, without its
/// markers: a marker not preceded by a letter or digit, a body that neither
/// starts nor ends with a space and holds no marker of its own, and a
/// closing marker not followed by a letter or digit — org's rule, near
/// enough that no span of the manual is missed and no `a = b` is taken for
/// one.
fn code_spans(text: &str) -> Vec<String> {
    let mut spans = Vec::new();
    for line in prose_lines(text) {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let marker = chars[i];
            let opens =
                (marker == '=' || marker == '~') && (i == 0 || !chars[i - 1].is_alphanumeric());
            if opens && let Some(len) = chars[i + 1..].iter().position(|&c| c == marker) {
                let body: String = chars[i + 1..i + 1 + len].iter().collect();
                let after = chars.get(i + 2 + len);
                if !body.is_empty()
                    && !body.starts_with(' ')
                    && !body.ends_with(' ')
                    && after.is_none_or(|c| !c.is_alphanumeric())
                {
                    spans.push(body);
                    i += len + 2;
                    continue;
                }
            }
            i += 1;
        }
    }
    spans
}

/// Every `[[file:…]` link target of `text`, with any `::search` suffix cut.
fn file_links(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("[[file:") {
        rest = &rest[at + "[[file:".len()..];
        let Some(end) = rest.find(']') else { break };
        let target = &rest[..end];
        out.push(target.split("::").next().unwrap_or(target).to_string());
    }
    out
}

/// Whether `path`, resolved against the document's directory and then the
/// repository root, names a file or directory of the tree.
fn resolves(document: &Utf8Path, path: &str) -> bool {
    let root = repo_root();
    let dir = root.join(document.parent().unwrap_or(Utf8Path::new("")));
    dir.join(path).exists() || root.join(path).exists()
}

/// Whether a code span is a repository path the text is pointing at, as
/// opposed to a key, a setting or a filename used as an example: it sits
/// under one of the tree's top-level directories, or is a root file.
fn looks_like_repository_path(span: &str) -> bool {
    const DIRS: &[&str] = &["docs/", "crates/", "runtime/", "tests/", ".github/"];
    const ROOT_FILES: &[&str] = &["org", "toml", "nix", "lock"];
    if span.contains(' ') || span.contains("...") || span.contains('…') {
        return false;
    }
    if DIRS.iter().any(|d| span.starts_with(d)) {
        return true;
    }
    if span.contains('/') {
        return false;
    }
    span == "LICENSE"
        || ROOT_FILES.iter().any(|ext| {
            span.rsplit_once('.')
                .is_some_and(|(stem, e)| e == *ext && !stem.is_empty() && !stem.contains('.'))
        })
}

/// DP-24: every link and every repository path the public documents set in
/// code resolves, so a moved or renamed file cannot leave a reader at a
/// dead end. A path may carry a `:line` or `:line-line` suffix.
#[test]
fn every_link_and_path_in_the_public_documents_resolves() {
    let mut dead = Vec::new();
    for document in public_documents() {
        let text = read_document(&document);
        for target in file_links(&text) {
            if !resolves(&document, &target) {
                dead.push(format!("{document}: [[file:{target}]]"));
            }
        }
        if matches!(document.file_name(), Some("CHANGELOG.org")) {
            continue;
        }
        for span in code_spans(&text) {
            let path = span
                .rsplit_once(':')
                .filter(|(_, tail)| tail.chars().all(|c| c.is_ascii_digit() || c == '-'))
                .map_or(span.as_str(), |(head, _)| head);
            if looks_like_repository_path(path) && !resolves(&document, path) {
                dead.push(format!("{document}: ={span}="));
            }
        }
    }
    assert!(
        dead.is_empty(),
        "{} links or paths in the public documents resolve to nothing:\n{}",
        dead.len(),
        dead.join("\n")
    );
}

/// The command line as the root crate declares it: the long flags, the
/// short flags and the values of `--mode`, read from the `Args` and `Mode`
/// definitions so the guide cannot name a flag the binary lost.
fn command_line() -> (Vec<String>, Vec<String>, Vec<String>) {
    let source = fs_err::read_to_string(repo_root().join("lib.rs")).unwrap();
    let mut long = vec!["--help".to_string(), "--version".to_string()];
    let mut short = vec!["-h".to_string(), "-V".to_string()];
    let mut modes = Vec::new();
    let mut in_args = false;
    let mut in_mode = false;
    let mut in_attr = false;
    let mut last_arg_attr = String::new();
    // `long = "name"` / `short = 'c'` inside an `#[arg(...)]`, when given.
    fn attr_value(attr: &str, key: &str, close: char) -> Option<String> {
        let rest = &attr[attr.find(key)? + key.len()..];
        Some(rest[..rest.find(close)?].to_string())
    }
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("pub struct Args") {
            in_args = true;
        } else if t.starts_with("pub enum Mode") {
            in_mode = true;
        } else if t == "}" {
            in_args = false;
            in_mode = false;
        } else if in_args && (t.starts_with("#[arg(") || in_attr) {
            // An attribute rustfmt split over several lines reads as one.
            if t.starts_with("#[arg(") {
                last_arg_attr.clear();
            }
            last_arg_attr.push_str(t);
            last_arg_attr.push(' ');
            in_attr = !t.ends_with(")]");
        } else if in_args && t.starts_with("pub ") {
            let name = t["pub ".len()..].split(':').next().unwrap().trim();
            let long_name = attr_value(&last_arg_attr, "long = \"", '"')
                .unwrap_or_else(|| name.replace('_', "-"));
            long.push(format!("--{long_name}"));
            if last_arg_attr.contains("short") {
                let short_name = attr_value(&last_arg_attr, "short = '", '\'')
                    .unwrap_or_else(|| name[..1].to_string());
                short.push(format!("-{short_name}"));
            }
            last_arg_attr.clear();
        } else if in_mode && t.ends_with(',') && !t.starts_with("///") && !t.starts_with('#') {
            let variant = t.trim_end_matches(',');
            let mut kebab = String::new();
            for (i, c) in variant.chars().enumerate() {
                if c.is_uppercase() && i > 0 {
                    kebab.push('-');
                }
                kebab.push(c.to_ascii_lowercase());
            }
            modes.push(kebab);
        }
    }
    (long, short, modes)
}

/// Every `IOTA_*` name a string literal of the Rust sources reads.
fn environment_variables_in_the_sources() -> Vec<String> {
    fn walk(dir: &Utf8Path, out: &mut Vec<Utf8PathBuf>) {
        for entry in fs_err::read_dir(dir).unwrap() {
            let path = Utf8PathBuf::try_from(entry.unwrap().path()).unwrap();
            if path.is_dir() {
                if path.file_name() != Some("target") {
                    walk(&path, out);
                }
            } else if path.extension() == Some("rs") {
                out.push(path);
            }
        }
    }
    let root = repo_root();
    let mut files = vec![root.join("main.rs"), root.join("lib.rs")];
    walk(&root.join("crates"), &mut files);
    let mut names = Vec::new();
    for file in files {
        let text = fs_err::read_to_string(&file).unwrap();
        for literal in text.split('"').skip(1).step_by(2) {
            if literal.starts_with("IOTA_")
                && literal[5..]
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c == '_')
            {
                names.push(literal.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

/// The `IOTA_*` names and the command-line tokens a document mentions:
/// variables anywhere in its prose; flags in a code span that starts with a
/// dash or with `iota `, and on an example line that starts with `iota`.
fn names_in_document(text: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let mut vars = Vec::new();
    for line in prose_lines(text) {
        for word in line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if word.starts_with("IOTA_") {
                vars.push(word.to_string());
            }
        }
    }
    let mut invocations: Vec<Vec<String>> = Vec::new();
    for span in code_spans(text) {
        if span.starts_with('-') || span.starts_with("iota ") {
            invocations.push(span.split_whitespace().map(str::to_string).collect());
        }
    }
    for line in block_lines(text) {
        let t = line.trim().trim_start_matches("$ ");
        if t.starts_with("iota ") || t == "iota" {
            let words = t.split_whitespace().take_while(|w| !w.starts_with('#'));
            invocations.push(words.map(str::to_string).collect());
        }
    }
    (vars, invocations)
}

/// DP-23: every environment variable and every command-line flag the public
/// documents name exists in the binary, and every `--mode` value is one the
/// binary accepts.
#[test]
fn every_variable_and_flag_the_documents_name_exists() {
    let known_vars = environment_variables_in_the_sources();
    assert!(
        known_vars.contains(&"IOTA_CONFIG".to_string()),
        "{known_vars:?}"
    );
    let (long, short, modes) = command_line();
    assert!(long.contains(&"--tab-width".to_string()), "{long:?}");
    assert!(short.contains(&"-c".to_string()), "{short:?}");
    // The hidden alias: its `long`/`short` are given in a multi-line
    // attribute, not derived from the field name.
    assert!(long.contains(&"--file".to_string()), "{long:?}");
    assert!(!long.contains(&"--file-flag".to_string()), "{long:?}");
    assert!(short.contains(&"-f".to_string()), "{short:?}");
    assert_eq!(modes, ["in-process", "daemon", "connect"]);
    let mut unknown = Vec::new();
    for document in current_documents() {
        let text = read_document(&document);
        let (vars, invocations) = names_in_document(&text);
        for var in vars {
            if !known_vars.contains(&var) {
                unknown.push(format!("{document}: {var}"));
            }
        }
        for words in invocations {
            let mut expect_mode = false;
            for word in &words {
                let flag = word.split('=').next().unwrap_or(word);
                if expect_mode {
                    if !modes.contains(&flag.to_string()) {
                        unknown.push(format!("{document}: --mode {flag}"));
                    }
                    expect_mode = false;
                } else if flag.starts_with("--") {
                    if !long.contains(&flag.to_string()) {
                        unknown.push(format!("{document}: {flag}"));
                    }
                    expect_mode = flag == "--mode";
                } else if flag.len() == 2
                    && flag.starts_with('-')
                    && !short.contains(&flag.to_string())
                {
                    unknown.push(format!("{document}: {flag}"));
                }
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "{} names in the public documents are not in the binary:\n{}",
        unknown.len(),
        unknown.join("\n")
    );
}

/// Hyphenated names a document may set in code that are not registry
/// entries: programs and projects the guides mention by name. A name added
/// here is one a reader could type into a shell, not into the editor.
const NAMED_OUTSIDE_THE_EDITOR: &[&str] = &[
    "rust-analyzer",
    "lua-language-server",
    "tree-sitter",
    "fs-err",
    "parking-lot",
];

/// Every hyphenated name the runtime registers under `package`, with the
/// surround package loaded: commands (aliases included), states, modes,
/// settings and hook events.
fn registry_names(package: Package) -> Vec<String> {
    let rt = inventory_runtime(package);
    strings(
        &rt,
        r#"local out = {}
           for _, n in ipairs(iota.command.definitions()) do out[#out + 1] = n end
           for n in pairs(iota.state.__defs) do out[#out + 1] = n end
           for n in pairs(iota.mode.__defs) do out[#out + 1] = n end
           for _, n in ipairs(iota.settings.definitions()) do out[#out + 1] = n end
           for _, e in ipairs(iota.hook.events()) do out[#out + 1] = e.name end
           return out"#,
    )
}

/// The names a page's own Lua blocks define, declare or alias: a guide's
/// examples may use names of their own.
fn names_defined_in_page(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in block_lines(text) {
        for call in ["define(\"", "declare(\"", "alias(\""] {
            let mut rest = line;
            while let Some(at) = rest.find(call) {
                rest = &rest[at + call.len()..];
                if let Some(end) = rest.find('"') {
                    out.push(rest[..end].to_string());
                }
            }
        }
    }
    out
}

/// Whether a code span is spelled like a command, state, mode or hook
/// name: lowercase words joined by hyphens, an optional `!` at the end.
fn looks_like_a_registered_name(span: &str) -> bool {
    let body = span.strip_suffix('!').unwrap_or(span);
    body.contains('-')
        && body.starts_with(|c: char| c.is_ascii_lowercase())
        && body
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !body.ends_with('-')
        && !body.contains("--")
}

/// DP-23: every hyphenated name the public documents set in code is a
/// command, state, mode, setting or hook event the runtime registers under
/// some shipped package, a crate, a name the page's own examples define, or
/// a program named outside the editor — so a renamed command cannot leave a
/// guide pointing at nothing.
#[tokio::test]
async fn every_hyphenated_name_the_documents_set_in_code_is_registered() {
    let mut known: Vec<String> = NAMED_OUTSIDE_THE_EDITOR
        .iter()
        .map(|s| s.to_string())
        .collect();
    for entry in fs_err::read_dir(repo_root().join("crates")).unwrap() {
        known.push(entry.unwrap().file_name().to_string_lossy().into_owned());
    }
    for package in [Package::Cua, Package::Vim, Package::Emacs] {
        known.extend(registry_names(package));
    }
    known.sort();
    known.dedup();
    assert!(known.contains(&"describe-key".to_string()));
    assert!(known.contains(&"surround-pair".to_string()));
    let mut unknown = Vec::new();
    for document in current_documents() {
        let text = read_document(&document);
        let local = names_defined_in_page(&text);
        for span in code_spans(&text) {
            if looks_like_a_registered_name(&span)
                && !known.contains(&span)
                && !local.contains(&span)
            {
                unknown.push(format!("{document}: ={span}="));
            }
        }
    }
    unknown.sort();
    unknown.dedup();
    assert!(
        unknown.is_empty(),
        "{} hyphenated names set in code are registered nowhere (rename them, \
         or add a program name to NAMED_OUTSIDE_THE_EDITOR):\n{}",
        unknown.len(),
        unknown.join("\n")
    );
}

/// DP-24: the public-pointer rule. The agent-facing orientation file is not
/// where a person is sent, so no public document names it.
#[test]
fn no_public_document_points_at_the_agent_file() {
    let offenders: Vec<String> = public_documents()
        .into_iter()
        .filter(|d| read_document(d).contains("CLAUDE.md"))
        .map(|d| d.to_string())
        .collect();
    assert!(
        offenders.is_empty(),
        "{offenders:?} point at the agent file"
    );
}

/// The scanners on known text: spans, links, invocations and the shape of
/// a registered name.
#[test]
fn the_document_scanners_read_org_as_written() {
    let text = "Set =tab_width= or ~iota.settings.set~; run =iota -c init.lua= or =--mode daemon=.\n\
                a = b and (=auto=) and =search-toggle-regex=\n\
                #+begin_example\n  iota --gui -f x   # comment --not-a-flag\n#+end_example\n\
                See [[file:keys_vim.org][vim]] and [[file:../../README.org::*Install][install]].\n";
    let spans = code_spans(text);
    assert_eq!(
        spans,
        [
            "tab_width",
            "iota.settings.set",
            "iota -c init.lua",
            "--mode daemon",
            "auto",
            "search-toggle-regex"
        ]
    );
    assert_eq!(file_links(text), ["keys_vim.org", "../../README.org"]);
    let (_, invocations) = names_in_document(text);
    assert_eq!(
        invocations,
        [
            vec!["iota", "-c", "init.lua"],
            vec!["--mode", "daemon"],
            vec!["iota", "--gui", "-f", "x"]
        ]
    );
    assert!(looks_like_a_registered_name("describe-key"));
    assert!(looks_like_a_registered_name("workspace-close!"));
    assert!(!looks_like_a_registered_name("C-x"));
    assert!(!looks_like_a_registered_name("--mode"));
    assert!(!looks_like_a_registered_name("init.lua"));
    assert!(looks_like_repository_path("docs/manual/"));
    assert!(looks_like_repository_path("KNOWN-ISSUES.org"));
    assert!(!looks_like_repository_path("init.lua"));
    assert!(!looks_like_repository_path("~/.config/iota"));
}
