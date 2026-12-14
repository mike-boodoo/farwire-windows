//! The public key this plugin trusts to sign modules (see `farwire::module`).
//!
//! Only modules signed with the matching secret key run. CI holds that key as the
//! `FARWIRE_MODULE_SIGNING_KEY` secret. To trust a different key, build with
//! `FARWIRE_MODULE_PUBLIC_KEY=<64 hex characters>` (from `feature-server keygen`).
//! There is deliberately no way to change it at run time: whoever could would
//! choose what code the plugin runs.

/// The project's module signing key.
const DEFAULT: &str = "c59bf101815e894b512fcde19721fa9add6bd564982289ba239ad7ab6c443700";

/// The trusted public key, or why it is unusable.
pub fn trusted() -> Result<[u8; 32], String> {
    let hex = option_env!("FARWIRE_MODULE_PUBLIC_KEY").filter(|k| !k.trim().is_empty()).unwrap_or(DEFAULT);
    farwire::module::key_from_hex(hex).map_err(|e| format!("FARWIRE_MODULE_PUBLIC_KEY: {e}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_built_in_key_parses() {
        super::trusted().unwrap();
    }
}
