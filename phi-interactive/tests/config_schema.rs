use std::process::Command;

use serde_json::Value;

#[test]
fn keybindings_schema_exports_without_loading_config() {
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("settings.json");
    std::fs::write(&settings, "not valid JSON").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_phi"))
        .current_dir(root.path())
        .env("PHI_CONFIG_DIR", root.path())
        .args(["config", "--keybindings-schema"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(output.stderr.is_empty(), "{:?}", output);
    assert_eq!(std::fs::read_to_string(settings).unwrap(), "not valid JSON");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);

    let schema: Value = serde_json::from_slice(&output.stdout).unwrap();
    let contexts = schema["properties"]["bindings"]["items"]["oneOf"]
        .as_array()
        .unwrap();
    let editor = contexts
        .iter()
        .find(|item| item["properties"]["context"]["const"] == "editor")
        .unwrap();
    let actions = editor["properties"]["bindings"]["additionalProperties"]["anyOf"]
        .as_array()
        .unwrap();
    assert!(actions.iter().any(|action| action["type"] == "null"));
    assert!(actions.iter().any(|action| {
        action["const"] == "chat:submit"
            && action["description"]
                .as_str()
                .unwrap()
                .ends_with("Default: Enter.")
    }));
    assert!(
        !String::from_utf8(output.stdout)
            .unwrap()
            .contains("permission:deny")
    );
}
