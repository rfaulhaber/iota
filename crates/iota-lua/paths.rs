//! `iota.paths` — where the editor keeps its own files
//! (`docs/workspaces_sessions.org` WS-14).
//!
//! `config` and `state` are directories the binary resolves from the
//! environment and hands over after construction; a runtime that never gets
//! them (tests, bare embeddings) reads `nil` for both, and the policies that
//! write state — sessions, journals — stay off rather than guess a location.
//! `key(text)` is FNV-1a 64 as sixteen hex digits: a stable hash for file
//! names derived from a path, which `std::hash` cannot provide because its
//! `SipHash` keys are randomized per process.

use mlua::{Lua, Table};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a 64 over `bytes`.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Create `iota.paths` with `key` and both directories unset.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    let Ok(iota) = lua.globals().get::<Table>("iota") else {
        return Ok(());
    };
    let paths: Table = match iota.get::<Option<Table>>("paths")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("paths", &table)?;
            table
        }
    };
    paths.set(
        "key",
        lua.create_function(|_lua, text: mlua::String| {
            Ok(format!("{:016x}", fnv1a_64(&text.as_bytes())))
        })?,
    )?;
    Ok(())
}

/// Record the resolved directories; `None` leaves the field `nil`.
pub fn set(lua: &Lua, config: Option<&str>, state: Option<&str>) -> mlua::Result<()> {
    let iota: Table = lua.globals().get("iota")?;
    let paths: Table = match iota.get::<Option<Table>>("paths")? {
        Some(table) => table,
        None => {
            install(lua)?;
            iota.get("paths")?
        }
    };
    paths.set("config", config)?;
    paths.set("state", state)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_reference_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn key_is_sixteen_hex_digits_and_stable() {
        let lua = Lua::new();
        lua.globals()
            .set("iota", lua.create_table().unwrap())
            .unwrap();
        install(&lua).unwrap();
        let key: String = lua
            .load(r#"return iota.paths.key("/home/x/proj")"#)
            .eval()
            .unwrap();
        assert_eq!(key.len(), 16);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
        let again: String = lua
            .load(r#"return iota.paths.key("/home/x/proj")"#)
            .eval()
            .unwrap();
        assert_eq!(key, again);
        let other: String = lua
            .load(r#"return iota.paths.key("/home/x/proj2")"#)
            .eval()
            .unwrap();
        assert_ne!(key, other);
        assert_eq!(
            lua.load(r#"return iota.paths.key("foobar")"#)
                .eval::<String>()
                .unwrap(),
            "85944171f73967e8"
        );
    }

    #[test]
    fn directories_are_nil_until_set() {
        let lua = Lua::new();
        lua.globals()
            .set("iota", lua.create_table().unwrap())
            .unwrap();
        install(&lua).unwrap();
        assert!(
            lua.load("return iota.paths.config == nil and iota.paths.state == nil")
                .eval::<bool>()
                .unwrap()
        );
        set(&lua, Some("/cfg"), None).unwrap();
        assert_eq!(
            lua.load("return iota.paths.config")
                .eval::<String>()
                .unwrap(),
            "/cfg"
        );
        assert!(
            lua.load("return iota.paths.state == nil")
                .eval::<bool>()
                .unwrap()
        );
        set(&lua, Some("/cfg"), Some("/st")).unwrap();
        assert_eq!(
            lua.load("return iota.paths.state")
                .eval::<String>()
                .unwrap(),
            "/st"
        );
    }
}
