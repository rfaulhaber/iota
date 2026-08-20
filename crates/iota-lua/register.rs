//! Registers: the server-global yank/cut store (DESIGN §3.3).
//!
//! Registers are shared across views and clients, so the store lives in the Lua
//! VM's `app_data` (one VM per server), reached from Lua via `iota.register`. A
//! register holds **slots** — one per cursor at yank time
//! (`docs/multiple-cursor-semantics.org` MC-5) — plus a `linewise` flag so paste
//! can reconstruct whole lines. The store is a neutral core tool; *which* key
//! yanks into *which* register is package policy (vim's `"a`, etc.).

use std::collections::HashMap;

use mlua::{Lua, Table, Value};
use parking_lot::Mutex;

/// One register's contents: per-cursor slots and whether it was a line-wise grab.
#[derive(Debug, Clone, Default)]
struct Register {
    slots: Vec<String>,
    linewise: bool,
}

/// The server-global register store.
#[derive(Debug, Default)]
pub struct Registers {
    map: Mutex<HashMap<String, Register>>,
}

impl Registers {
    fn set(&self, name: String, slots: Vec<String>, linewise: bool) {
        self.map.lock().insert(name, Register { slots, linewise });
    }

    fn get(&self, name: &str) -> Option<Register> {
        self.map.lock().get(name).cloned()
    }
}

/// Install the [`Registers`] store and the `iota.register.set` / `get` surface.
/// The `iota` global must already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(Registers::default());

    let iota: Table = lua.globals().get("iota")?;
    let register = lua.create_table()?;

    register.set(
        "set",
        lua.create_function(
            |lua, (name, slots, linewise): (String, Table, Option<bool>)| {
                let slots = slots
                    .sequence_values::<String>()
                    .collect::<mlua::Result<Vec<_>>>()?;
                let registers = lua
                    .app_data_ref::<Registers>()
                    .ok_or_else(|| mlua::Error::external("register store not initialized"))?;
                registers.set(name, slots, linewise.unwrap_or(false));
                Ok(())
            },
        )?,
    )?;

    // Returns `slots_table, linewise` — or `nil, false` if the register is empty.
    register.set(
        "get",
        lua.create_function(|lua, name: String| {
            let registers = lua
                .app_data_ref::<Registers>()
                .ok_or_else(|| mlua::Error::external("register store not initialized"))?;
            match registers.get(&name) {
                Some(register) => {
                    let slots = lua.create_table()?;
                    for (i, slot) in register.slots.iter().enumerate() {
                        slots.set(i + 1, slot.as_str())?;
                    }
                    Ok((Value::Table(slots), register.linewise))
                }
                None => Ok((Value::Nil, false)),
            }
        })?,
    )?;

    iota.set("register", register)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn lua_with_iota() -> Lua {
        let lua = Lua::new();
        let iota = lua.create_table().unwrap();
        lua.globals().set("iota", iota).unwrap();
        install(&lua).unwrap();
        lua
    }

    #[test]
    fn set_get_round_trips_slots_and_linewise() {
        let lua = lua_with_iota();
        lua.load(
            r#"
            iota.register.set('"', { "a", "b" }, true)
            local slots, linewise = iota.register.get('"')
            assert(#slots == 2 and slots[1] == "a" and slots[2] == "b")
            assert(linewise == true)
            local none = iota.register.get("z")
            assert(none == nil)
        "#,
        )
        .exec()
        .unwrap();
    }
}
