//! Point PI's default model at a running profile.
//!
//! PI reads `<agent-dir>/models.json` for endpoints and `<agent-dir>/settings.json`
//! for its startup model. Only our own provider entry and the two default-model
//! settings are written; everything else in both files is kept as it is.

use crate::{Result, config::Profile, paths};
use serde_json::{Map, Value, json};

/// The provider ID under which s2 registers its endpoint in PI.
pub const PROVIDER: &str = "s2-engine";

/// The `models.json` with s2's provider set for `profile`.
pub fn models_json(text: Option<&str>, profile: &Profile) -> Result<String> {
    let mut root = read_object(text, "models.json")?;
    let providers = object_entry(&mut root, "providers");
    providers.insert(
        PROVIDER.to_string(),
        json!({
            "name": "s2-engine",
            "baseUrl": format!("http://127.0.0.1:{}/v1", profile.port),
            // Local server with no key: the value only has to be present.
            "apiKey": PROVIDER,
            "api": "openai-completions",
            "models": [{
                "id": profile.alias,
                "name": profile.description,
                "contextWindow": profile.context,
            }],
        }),
    );
    Ok(to_text(&root))
}

/// The `settings.json` with PI starting on s2's provider and model.
pub fn settings_json(text: Option<&str>, profile: &Profile) -> Result<String> {
    let mut root = read_object(text, "settings.json")?;
    root.insert("defaultProvider".into(), PROVIDER.into());
    root.insert("defaultModel".into(), profile.alias.clone().into());
    Ok(to_text(&root))
}

/// Write both PI files for `profile`, creating them if needed.
pub fn update(profile: &Profile) -> Result<()> {
    let dir = paths::pi_agent_dir();
    let models = dir.join("models.json");
    let settings = dir.join("settings.json");
    let old_models = read_optional(&models)?;
    let old_settings = read_optional(&settings)?;
    // Build both before writing either, so a bad file leaves both untouched.
    let new_models = models_json(old_models.as_deref(), profile)?;
    let new_settings = settings_json(old_settings.as_deref(), profile)?;
    paths::write_file(&models, &new_models)?;
    paths::write_file(&settings, &new_settings)
}

fn read_optional(path: &std::path::Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn read_object(text: Option<&str>, name: &str) -> Result<Map<String, Value>> {
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{name} is not a JSON object; not changed")),
        Err(e) => Err(format!("{name} is not valid JSON ({e}); not changed")),
    }
}

fn object_entry<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let entry = map
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("just made an object")
}

fn to_text(map: &Map<String, Value>) -> String {
    let mut text = serde_json::to_string_pretty(map).expect("JSON values always serialize");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        serde_json::from_value(json!({
            "name": "bonsai", "description": "Bonsai", "runtime": "system",
            "model": "/m.gguf", "alias": "bonsai-2.5", "context": 16384, "port": 8080,
        }))
        .unwrap()
    }

    #[test]
    fn models_keep_other_providers_and_replace_ours() {
        let old = r#"{"providers":{"ollama":{"baseUrl":"x"},"s2-engine":{"baseUrl":"old"}}}"#;
        let new: Value =
            serde_json::from_str(&models_json(Some(old), &profile()).unwrap()).unwrap();
        assert_eq!(new["providers"]["ollama"]["baseUrl"], "x");
        assert_eq!(
            new["providers"]["s2-engine"]["baseUrl"],
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            new["providers"]["s2-engine"]["models"][0]["id"],
            "bonsai-2.5"
        );
        assert_eq!(
            new["providers"]["s2-engine"]["models"][0]["contextWindow"],
            16384
        );
    }

    #[test]
    fn settings_keep_theme_and_set_default_model() {
        let new: Value = serde_json::from_str(
            &settings_json(Some(r#"{"theme":"omarchy-system"}"#), &profile()).unwrap(),
        )
        .unwrap();
        assert_eq!(new["theme"], "omarchy-system");
        assert_eq!(new["defaultProvider"], PROVIDER);
        assert_eq!(new["defaultModel"], "bonsai-2.5");
    }

    #[test]
    fn invalid_json_is_refused_not_overwritten() {
        assert!(models_json(Some("{oops"), &profile()).is_err());
        assert!(settings_json(Some("[1]"), &profile()).is_err());
    }

    #[test]
    fn missing_files_are_created() {
        let new: Value = serde_json::from_str(&settings_json(None, &profile()).unwrap()).unwrap();
        assert_eq!(new["defaultProvider"], PROVIDER);
    }
}
