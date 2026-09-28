//! `iota.text`'s Rust half (docs/text-units.org TU-5): the string-side
//! grapheme split that prompt lines, vim's insert record and replace-mode
//! type-over step with — the same unit `buffer:next_boundary` steps in the
//! buffer, so what a prompt's `<bs>` drops is what the buffer's would. The
//! scanner policy layered on top lives in `runtime/core/text.lua`.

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
    Ok(())
}
