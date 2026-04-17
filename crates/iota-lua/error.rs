pub(crate) trait LuaResultExt<T> {
    fn to_lua(self) -> mlua::Result<T>;
}

impl<T> LuaResultExt<T> for Result<T, iota_core::error::Error> {
    fn to_lua(self) -> mlua::Result<T> {
        self.map_err(|e| mlua::Error::external(e))
    }
}
