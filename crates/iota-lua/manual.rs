//! The manual's generated blocks (docs/documentation_and_polish.org DP-19,
//! DP-20): the keybinding tables of each shipped package, the settings table
//! and the hook table, rendered from the runtime's registries and pinned to
//! the files under `docs/manual/` by tests that fail with a diff when a block
//! is stale. `IOTA_UPDATE_MANUAL=1 cargo test -p iota-lua manual` rewrites
//! the stale blocks in place; everything outside the markers is prose the
//! generator never touches.
//!
//! A block sits between a `# begin generated: <name>` line and the next
//! `# end generated` line — org comments, so a reader of the rendered page
//! never sees them. Each table is its own block, so the prose around it
//! decides where it goes and what introduces it: a new state or mode needs
//! its markers added by hand (the test names the missing block), a dropped
//! one leaves a ghost the test names too.
//!
//! The key tables are a static merge of the maps a key walks in that state
//! (its own keymap, then base; an exclusive state only its own), first
//! binding per key sequence winning exactly as `iota.keymap.walk` resolves —
//! except that a `when` predicate is taken as holding and the row flagged,
//! rather than evaluated: the generator's scratch buffer is nobody's context,
//! and a predicate that declined there would hide the binding behind the one
//! it falls through to. Mode keymaps sit between the two when a mode is
//! active, so they are listed once, per mode, in the default package's page.
//!
//! The API inventory (DP-21) lives here too: a walk over `iota` in a runtime
//! with every layer the server installs, plus a scan of the crate's
//! `impl UserData` blocks, reconciled against the entries of
//! `docs/manual/lua_api.org` so the hand-written reference can neither miss
//! a public name nor keep one that was renamed.

use std::fmt::Write as _;
use std::sync::Arc;

use camino::Utf8PathBuf;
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
/// item, so an entry is recognised by its shape and nothing else in the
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

/// The static merge is `continuations`' view wherever nothing is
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

/// DP-21: the reference cannot lie about what exists — every public name
/// the runtime exposes under any shipped package, and every method a
/// userdata type registers, has an entry, and every entry names something
/// that exists.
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

/// The mutation check, kept: an unlisted function and a listed ghost are
/// both reported, by name.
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
