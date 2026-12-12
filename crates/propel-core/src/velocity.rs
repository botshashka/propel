//! Velocity's `velocity.toml`: the document Velocity 4.3.1 generates on its first start, with
//! Propel's defaults for a proxy behind its forwarder applied and the recipe's
//! `[server.velocity]` merged over them.
//!
//! Propel's defaults:
//! - `online-mode = false`, as for a Minecraft server (the recipe turns it on);
//! - `player-info-forwarding-mode = "MODERN"`: a backend sees the client's own address;
//! - `[servers]` and `[forced-hosts]` emptied: the generated ones name servers that don't exist;
//! - `[advanced] login-ratelimit = 0`: every client reaches the guest from the forwarder's one
//!   address, so Velocity's per-IP limit (3 s) would refuse a second player's login.
//!
//! The result is part of the resolved recipe (`velocity`), so it is hashed: a different default
//! or override is a different image.

use serde_json::{Map, Value};

/// The `velocity.toml` Velocity 4.3.1 writes when it finds none (`config-version = "2.9"`).
pub const GENERATED: &str = include_str!("velocity/default.toml");

/// The whole configuration, as JSON. The secret's file is `forwarding.secret` either way: the
/// recipe's `forwarding_secret_file`, or one Velocity generates on its first start (the bake).
pub fn config(online_mode: bool, overrides: &toml::Table) -> Value {
    let base: toml::Table = toml::from_str(GENERATED).expect("the embedded velocity.toml parses");
    let mut v = serde_json::to_value(base).expect("TOML converts to JSON");
    let o = v.as_object_mut().expect("a table");
    o.insert("online-mode".into(), Value::Bool(online_mode));
    o.insert("player-info-forwarding-mode".into(), "MODERN".into());
    o.insert(
        "forwarding-secret-file".into(),
        crate::resolved::FORWARDING_SECRET.into(),
    );
    o.insert("servers".into(), serde_json::json!({ "try": [] }));
    o.insert("forced-hosts".into(), Value::Object(Map::new()));
    o.get_mut("advanced")
        .and_then(Value::as_object_mut)
        .expect("[advanced]")
        .insert("login-ratelimit".into(), 0.into());
    let over = serde_json::to_value(overrides).expect("TOML converts to JSON");
    merge(&mut v, over);
    v
}

/// Merges `over` into `base`: tables key by key, recursively; anything else replaces.
fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, x) in o {
                match b.get_mut(&k) {
                    Some(slot) => merge(slot, x),
                    None => {
                        b.insert(k, x);
                    }
                }
            }
        }
        (slot, x) => *slot = x,
    }
}

/// The file the image gets.
pub fn render(config: &Value) -> String {
    let t: toml::Table = serde_json::from_value(config.clone()).expect("a velocity config is a table");
    format!(
        "# Written by Propel: Velocity's defaults, Propel's ([server.velocity] in propel.toml\n\
         # overrides them). Edit the recipe, not this file.\n{}",
        toml::to_string(&t).expect("a table serialises")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(v: &'a Value, path: &str) -> &'a Value {
        path.split('.').fold(v, |v, k| &v[k])
    }

    #[test]
    fn propel_defaults_apply_over_the_generated_document() {
        let v = config(false, &toml::Table::new());
        assert_eq!(get(&v, "config-version"), "2.9");
        assert_eq!(get(&v, "bind"), "0.0.0.0:25565");
        assert_eq!(get(&v, "online-mode"), false);
        assert_eq!(get(&v, "player-info-forwarding-mode"), "MODERN");
        assert_eq!(get(&v, "forwarding-secret-file"), "forwarding.secret");
        assert_eq!(get(&v, "servers"), &serde_json::json!({ "try": [] }));
        assert_eq!(get(&v, "forced-hosts"), &serde_json::json!({}));
        assert_eq!(get(&v, "advanced.login-ratelimit"), 0);
        // Untouched defaults survive.
        assert_eq!(get(&v, "advanced.compression-threshold"), 256);
        assert_eq!(get(&v, "motd"), "<#09add3>A Velocity Server");
        assert_eq!(get(&config(true, &toml::Table::new()), "online-mode"), true);
    }

    #[test]
    fn the_recipe_merges_over_propels_defaults_table_by_table() {
        let over: toml::Table = toml::from_str(
            r#"
            motd = "hi"
            [servers]
            lobby = "172.16.1.1:25565"
            try = ["lobby"]
            [advanced]
            login-ratelimit = 500
            "#,
        )
        .unwrap();
        let v = config(false, &over);
        assert_eq!(get(&v, "motd"), "hi");
        assert_eq!(
            get(&v, "servers"),
            &serde_json::json!({ "lobby": "172.16.1.1:25565", "try": ["lobby"] })
        );
        assert_eq!(get(&v, "advanced.login-ratelimit"), 500);
        assert_eq!(get(&v, "advanced.compression-threshold"), 256);
    }

    #[test]
    fn render_writes_a_velocity_toml_that_reads_back_the_same() {
        let v = config(false, &toml::Table::new());
        let text = render(&v);
        assert!(text.starts_with("# Written by Propel"));
        let back: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(serde_json::to_value(back).unwrap(), v);
        assert!(text.contains("player-info-forwarding-mode = \"MODERN\""));
        assert!(text.contains("[advanced]"));
    }
}
