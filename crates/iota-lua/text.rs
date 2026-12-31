//! `iota.text`'s Rust half. It splits strings into graphemes, which prompt
//! lines, vim's insert record and replace-mode type-over step with
//! (docs/text-units.org TU-5). The unit is the one `buffer:next_boundary`
//! steps in the buffer, so a prompt's `<bs>` drops what the buffer's would.
//! It also provides the Unicode case mappings, which Lua's byte-wise
//! `string.upper`/`lower` lack. The scanner policy layered on top is in
//! `runtime/core/text.lua`.

use mlua::{Lua, Table};

pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let iota: Table = match lua.globals().get::<Option<Table>>("iota")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            lua.globals().set("iota", &table)?;
            table
        }
    };
    let text: Table = match iota.get::<Option<Table>>("text")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("text", &table)?;
            table
        }
    };
    text.set(
        "graphemes",
        lua.create_function(|_, s: String| {
            Ok(iota_core::unit::graphemes(&s)
                .map(str::to_owned)
                .collect::<Vec<String>>())
        })?,
    )?;
    text.set(
        "upper",
        lua.create_function(|_, s: String| Ok(s.to_uppercase()))?,
    )?;
    text.set(
        "lower",
        lua.create_function(|_, s: String| Ok(s.to_lowercase()))?,
    )?;
    text.set(
        "capitalize",
        lua.create_function(|_, s: String| Ok(capitalize(&s)))?,
    )?;
    Ok(())
}

/// `word` with its first letter or digit titlecased and the rest lowercased;
/// anything before it, such as a quote or a dash, stays.
fn capitalize(word: &str) -> String {
    // Lowercased whole, so that the one context-sensitive mapping (final
    // sigma) sees the word.
    let mut out = word.to_lowercase();
    let Some((at, first)) = word.char_indices().find(|(_, c)| c.is_alphanumeric()) else {
        return out;
    };
    // Nothing before `first` is cased, so it sits at `at` in `out` too.
    let end = at + first.to_lowercase().map(char::len_utf8).sum::<usize>();
    // An uppercase mapping of several characters (ß → SS) titlecases only the
    // first of them.
    let mut upper = first.to_uppercase();
    let mut title: String = upper.next().into_iter().collect();
    title.extend(upper.flat_map(char::to_lowercase));
    out.replace_range(at..end, &title);
    out
}
