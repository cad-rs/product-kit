//! Host-side policy helpers for WebAssembly plugins: catalog validation,
//! persisted setting keys, content-hash approval and schema-driven argument
//! prompts.
//!
//! Everything here is a pure function over the neutrally typed
//! `wasm-plugin-abi` contract and plain string argument maps, so the
//! workbench shell and the harness share the same policy without depending on
//! each other or on a workbench `CommandArgs` type.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use wasm_plugin_abi::{CommandSpec, PluginManifest};

/// Whether the manifest declares `permission`.
pub fn has_permission(manifest: &PluginManifest, permission: &str) -> bool {
    manifest
        .permissions
        .iter()
        .any(|declared| declared == permission)
}

/// The persisted setting key that enables a wasm plugin.
pub fn plugin_enabled_key(plugin_id: &str) -> String {
    format!("plugin.{plugin_id}.enabled")
}

/// The persisted setting key holding the user-approved content hash.
pub fn plugin_approved_hash_key(plugin_id: &str) -> String {
    format!("plugin.{plugin_id}.approved_sha256")
}

/// The prompt key used to confirm a plugin package's content hash.
pub const APPROVE_KEY: &str = "approve_sha256";

/// The approval state of one plugin command invocation.
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalStep {
    /// The stored approval matches the catalog hash, or the prompt was just
    /// confirmed with the matching hash.
    Approved,
    /// Ask the user to confirm the catalog hash (Enter approves, Esc cancels).
    Prompt { label: String },
}

/// Whether a prompt commit in `values` confirms `sha256`.
pub fn approval_confirmed(values: &BTreeMap<String, String>, sha256: &str) -> bool {
    values.get("key").map(String::as_str) == Some(APPROVE_KEY)
        && values.get("value").map(String::as_str) == Some(sha256)
}

/// Decide whether a plugin command may run under the content-hash approval
/// policy: an unapproved plugin (or one whose hash changed) prompts the user
/// with its permissions and hash; the prompt's commit carries
/// `key=approve_sha256` and `value=<hash>`.
pub fn approval_step(
    plugin_id: &str,
    plugin_name: &str,
    permissions: &[String],
    sha256: &str,
    values: &BTreeMap<String, String>,
    stored: &str,
) -> ApprovalStep {
    if stored == sha256 || approval_confirmed(values, sha256) {
        return ApprovalStep::Approved;
    }
    let permissions = if permissions.is_empty() {
        "无文档权限".to_string()
    } else {
        format!("权限 {}", permissions.join("、"))
    };
    ApprovalStep::Prompt {
        label: format!(
            "批准插件「{plugin_name}」（{plugin_id}）· {permissions} · sha256 {sha256}"
        ),
    }
}

/// Validate one catalog entry before the host trusts it: the manifest
/// contract, the catalog id matching the manifest id, and a well-formed wasm
/// content hash.
pub fn validate_catalog_entry(
    id: &str,
    manifest: &PluginManifest,
    sha256: &str,
) -> Result<(), String> {
    manifest.validate()?;
    if id != manifest.id {
        return Err(format!(
            "manifest id '{}' does not match the catalog id '{id}'",
            manifest.id
        ));
    }
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid wasm sha256".to_string());
    }
    Ok(())
}

/// One promptable property of a command's input schema.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptField {
    pub key: String,
    pub default: String,
    pub label: String,
}

/// The ordered properties to prompt for. `input_schema.properties` supplies
/// the fields; `input_schema["x-prompt-order"]` (array of names) fixes the
/// order, otherwise the schema map order applies. A schema without properties
/// runs without prompting.
pub fn prompt_fields(command: &CommandSpec) -> Vec<PromptField> {
    let Some(properties) = command
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let keys: Vec<String> = command
        .input_schema
        .get("x-prompt-order")
        .and_then(Value::as_array)
        .map(|order| {
            order
                .iter()
                .filter_map(Value::as_str)
                .filter(|key| properties.contains_key(*key))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| properties.keys().cloned().collect());
    let total = keys.len();
    keys.into_iter()
        .enumerate()
        .filter_map(|(index, key)| {
            let schema = properties.get(&key)?;
            let default = match schema.get("default") {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Number(number)) => number.to_string(),
                Some(Value::Bool(value)) => value.to_string(),
                _ => String::new(),
            };
            let description = schema
                .get("description")
                .and_then(Value::as_str)
                .or(command.description.as_deref())
                .unwrap_or(command.title.as_str());
            let label = if total > 1 {
                format!(
                    "{}（{}，{}/{}）",
                    command.title,
                    description,
                    index + 1,
                    total
                )
            } else {
                format!("{}（{}）", command.title, description)
            };
            Some(PromptField {
                key,
                default,
                label,
            })
        })
        .collect()
}

/// One step of schema-driven input collection.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptStep {
    /// Ask the user for this field; previously collected values stay stashed.
    Prompt(PromptField),
    /// All explicit arguments are ready (None = command takes no arguments).
    Ready(Option<Value>),
}

/// Advance a command's input collection across prompt commits.
///
/// A fresh invocation (no `key`/`value` pair) restarts collection: a command
/// with explicit schema-named arguments runs immediately, otherwise the first
/// field is prompted. A prompt commit adds its `key`/`value` to `pending` and
/// either prompts the next missing field or returns the complete argument
/// object.
pub fn advance_prompt(
    command: &CommandSpec,
    values: &BTreeMap<String, String>,
    pending: &mut Map<String, Value>,
) -> Result<PromptStep, String> {
    let fields = prompt_fields(command);
    let is_prompt_commit = values.contains_key("key") && values.contains_key("value");
    let explicit = explicit_arguments(command, values)?;
    if fields.is_empty() {
        return Ok(PromptStep::Ready(explicit));
    }
    if !is_prompt_commit {
        pending.clear();
        if let Some(explicit) = explicit {
            return Ok(PromptStep::Ready(Some(explicit)));
        }
        return Ok(PromptStep::Prompt(fields[0].clone()));
    }
    if let Some(Value::Object(map)) = explicit {
        for (key, value) in map {
            pending.insert(key, value);
        }
    }
    if let Some(next) = fields
        .iter()
        .find(|field| !pending.contains_key(&field.key))
    {
        return Ok(PromptStep::Prompt(next.clone()));
    }
    Ok(PromptStep::Ready(Some(Value::Object(std::mem::take(
        pending,
    )))))
}

/// Per-command stash of partial prompt inputs.
pub type PendingArguments = Arc<Mutex<HashMap<String, Map<String, Value>>>>;

/// Remove and return a command's stashed inputs.
pub fn take_pending(store: &PendingArguments, command_id: &str) -> Map<String, Value> {
    let mut guard = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.remove(command_id).unwrap_or_default()
}

/// Save a command's partial inputs for the next prompt commit.
pub fn stash_pending(
    store: &PendingArguments,
    command_id: String,
    pending: Map<String, Value>,
) {
    let mut guard = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(command_id, pending);
}

/// Read explicit command arguments from string values: either the prompt
/// commit (`key`/`value`) or schema-named values. `Ok(None)` means nothing
/// was supplied and the caller may open the prompt.
pub fn explicit_arguments(
    command: &CommandSpec,
    values: &BTreeMap<String, String>,
) -> Result<Option<Value>, String> {
    let Some(properties) = command
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let mut parsed = Map::new();
    if let (Some(key), Some(text)) = (values.get("key"), values.get("value")) {
        if let Some(schema) = properties.get(key) {
            parsed.insert(key.to_string(), parse_schema_value(key, schema, text)?);
        }
    }
    for (key, schema) in properties {
        if parsed.contains_key(key) {
            continue;
        }
        if let Some(text) = values.get(key) {
            parsed.insert(key.clone(), parse_schema_value(key, schema, text)?);
        }
    }
    if parsed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::Object(parsed)))
    }
}

/// Parse one prompt text value against its JSON-schema property type.
pub fn parse_schema_value(key: &str, schema: &Value, text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    match schema.get("type").and_then(Value::as_str) {
        Some("integer") => trimmed
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| format!("{key} 需要整数：{text}")),
        Some("number") => trimmed
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(Value::from)
            .ok_or_else(|| format!("{key} 需要数字：{text}")),
        Some("boolean") => match trimmed {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!("{key} 需要 true/false：{text}")),
        },
        _ => Ok(Value::String(text.to_string())),
    }
}

/// Merge a snapshot (if any) with explicit schema arguments. Schema
/// arguments overwrite same-named snapshot fields; a command without a
/// snapshot receives just its arguments.
pub fn plugin_arguments(snapshot: Option<Value>, explicit: Option<Value>) -> Value {
    match (snapshot, explicit) {
        (Some(Value::Object(mut base)), Some(Value::Object(extra))) => {
            for (key, value) in extra {
                base.insert(key, value);
            }
            Value::Object(base)
        }
        (Some(snapshot), None) => snapshot,
        (None, Some(explicit)) => explicit,
        _ => serde_json::json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn manifest() -> PluginManifest {
        serde_json::from_value(json!({
            "schema": "rcad-wasm-plugin",
            "abi_version": 1,
            "id": "com.example.demo",
            "plugin_version": "0.1.0",
            "name": "Demo",
            "entry": "demo_bg.wasm",
            "permissions": ["doc:read"]
        }))
        .expect("manifest")
    }

    fn command_with_schema(input_schema: Value) -> CommandSpec {
        CommandSpec {
            id: "example.demo.add_box".to_string(),
            title: "添加长方体".to_string(),
            group: "edit".to_string(),
            description: Some("返回一个添加长方体的操作".to_string()),
            input_schema,
        }
    }

    #[test]
    fn permissions_and_setting_keys_are_policy() {
        let manifest = manifest();
        assert!(has_permission(&manifest, "doc:read"));
        assert!(!has_permission(&manifest, "doc:write"));
        assert_eq!(
            plugin_enabled_key("com.rcad.hello"),
            "plugin.com.rcad.hello.enabled"
        );
        assert_eq!(
            plugin_approved_hash_key("com.rcad.hello"),
            "plugin.com.rcad.hello.approved_sha256"
        );
    }

    #[test]
    fn catalog_entries_are_validated_before_loading() {
        let manifest = manifest();
        let hash = "a".repeat(64);
        assert!(validate_catalog_entry("com.example.demo", &manifest, &hash).is_ok());

        let mismatch = validate_catalog_entry("com.example.other", &manifest, &hash)
            .expect_err("id mismatch");
        assert!(mismatch.contains("does not match"), "{mismatch}");

        let bad_hash = validate_catalog_entry("com.example.demo", &manifest, "nope")
            .expect_err("bad hash");
        assert!(bad_hash.contains("sha256"), "{bad_hash}");

        let mut invalid = manifest;
        invalid.schema = "wrong".to_string();
        let error = validate_catalog_entry("com.example.demo", &invalid, &hash)
            .expect_err("invalid manifest");
        assert!(error.contains("schema"), "{error}");
    }

    #[test]
    fn approval_requires_the_matching_content_hash() {
        let permissions = vec!["doc:read".to_string(), "doc:write".to_string()];
        assert_eq!(
            approval_step(
                "com.rcad.inspect",
                "检查",
                &permissions,
                "abc",
                &args(&[]),
                "abc"
            ),
            ApprovalStep::Approved
        );
        let confirmed = args(&[("key", APPROVE_KEY), ("value", "abc")]);
        assert!(approval_confirmed(&confirmed, "abc"));
        assert!(!approval_confirmed(&confirmed, "other"));
        assert_eq!(
            approval_step(
                "com.rcad.inspect",
                "检查",
                &permissions,
                "abc",
                &confirmed,
                ""
            ),
            ApprovalStep::Approved
        );
        let wrong = args(&[("key", APPROVE_KEY), ("value", "zzz")]);
        match approval_step("com.rcad.inspect", "检查", &permissions, "abc", &wrong, "") {
            ApprovalStep::Prompt { label } => {
                assert!(label.contains("检查"), "{label}");
                assert!(label.contains("com.rcad.inspect"), "{label}");
                assert!(label.contains("doc:read"), "{label}");
                assert!(label.contains("sha256 abc"), "{label}");
            }
            other => panic!("expected prompt, got {other:?}"),
        }
        match approval_step(
            "com.rcad.hello",
            "示例",
            &[],
            "new",
            &args(&[]),
            "old",
        ) {
            ApprovalStep::Prompt { label } => assert!(label.contains("无文档权限"), "{label}"),
            other => panic!("expected prompt for a changed hash, got {other:?}"),
        }
    }

    #[test]
    fn prompt_fields_follow_the_schema_and_prompt_order() {
        let single = command_with_schema(json!({
            "type": "object",
            "properties": {
                "size": {
                    "type": "number",
                    "default": 20.0,
                    "description": "边长 (mm)"
                }
            }
        }));
        let fields = prompt_fields(&single);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].key, "size");
        assert_eq!(fields[0].default, "20.0");
        assert!(fields[0].label.contains("添加长方体"), "{}", fields[0].label);
        assert!(fields[0].label.contains("边长"), "{}", fields[0].label);

        let ordered = command_with_schema(json!({
            "type": "object",
            "x-prompt-order": ["radius", "height"],
            "properties": {
                "height": { "type": "number", "default": 20.0, "description": "高度 (mm)" },
                "radius": { "type": "number", "default": 10.0, "description": "半径 (mm)" }
            }
        }));
        let fields = prompt_fields(&ordered);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].key, "radius");
        assert_eq!(fields[1].key, "height");
        assert!(fields[0].label.contains("1/2"), "{}", fields[0].label);
        assert!(fields[1].label.contains("2/2"), "{}", fields[1].label);

        let none = command_with_schema(json!({ "type": "object" }));
        assert!(prompt_fields(&none).is_empty());
    }

    #[test]
    fn multi_field_prompts_chain_in_schema_order() {
        let command = command_with_schema(json!({
            "type": "object",
            "x-prompt-order": ["radius", "height"],
            "properties": {
                "radius": { "type": "number", "default": 10.0, "description": "半径 (mm)" },
                "height": { "type": "number", "default": 20.0, "description": "高度 (mm)" }
            }
        }));
        let mut pending = Map::new();
        match advance_prompt(&command, &args(&[]), &mut pending).expect("step") {
            PromptStep::Prompt(field) => {
                assert_eq!(field.key, "radius");
                assert_eq!(field.default, "10.0");
                assert!(field.label.contains("1/2"), "{}", field.label);
            }
            other => panic!("expected first prompt, got {other:?}"),
        }
        let first = args(&[("key", "radius"), ("value", "12")]);
        match advance_prompt(&command, &first, &mut pending).expect("step") {
            PromptStep::Prompt(field) => assert_eq!(field.key, "height"),
            other => panic!("expected second prompt, got {other:?}"),
        }
        let second = args(&[("key", "height"), ("value", "30")]);
        match advance_prompt(&command, &second, &mut pending).expect("step") {
            PromptStep::Ready(Some(Value::Object(map))) => {
                assert_eq!(map["radius"], 12.0);
                assert_eq!(map["height"], 30.0);
            }
            other => panic!("expected ready args, got {other:?}"),
        }
        let direct = args(&[("radius", "6"), ("height", "8")]);
        let mut fresh = Map::new();
        assert_eq!(
            advance_prompt(&command, &direct, &mut fresh).expect("step"),
            PromptStep::Ready(Some(json!({ "radius": 6.0, "height": 8.0 })))
        );
    }

    #[test]
    fn explicit_arguments_parse_prompt_commits_and_schema_values() {
        let command = command_with_schema(json!({
            "type": "object",
            "properties": {
                "size": { "type": "number", "description": "边长" }
            }
        }));
        let commit = args(&[("key", "size"), ("value", "30")]);
        assert_eq!(
            explicit_arguments(&command, &commit).expect("parse"),
            Some(json!({ "size": 30.0 }))
        );
        let direct = args(&[("size", "12.5")]);
        assert_eq!(
            explicit_arguments(&command, &direct).expect("parse"),
            Some(json!({ "size": 12.5 }))
        );
        assert_eq!(
            explicit_arguments(&command, &args(&[])).expect("none"),
            None
        );
        let bad = args(&[("key", "size"), ("value", "abc")]);
        let error = explicit_arguments(&command, &bad).expect_err("reject");
        assert!(error.contains("需要数字"), "{error}");
    }

    #[test]
    fn schema_values_parse_integers_booleans_and_strings() {
        assert_eq!(
            parse_schema_value("count", &json!({ "type": "integer" }), " 6 ").expect("int"),
            json!(6)
        );
        assert_eq!(
            parse_schema_value("flag", &json!({ "type": "boolean" }), "true").expect("bool"),
            json!(true)
        );
        assert_eq!(
            parse_schema_value("name", &json!({ "type": "string" }), "abc").expect("string"),
            json!("abc")
        );
        assert!(parse_schema_value("flag", &json!({ "type": "boolean" }), "yes").is_err());
    }

    #[test]
    fn plugin_arguments_merge_over_the_snapshot() {
        let merged = plugin_arguments(
            Some(json!({ "solids": 1, "faces": 6 })),
            Some(json!({ "size": 30.0 })),
        );
        assert_eq!(merged["solids"], 1);
        assert_eq!(merged["faces"], 6);
        assert_eq!(merged["size"], 30.0);
        assert_eq!(
            plugin_arguments(Some(json!({ "solids": 1 })), None),
            json!({ "solids": 1 })
        );
        assert_eq!(plugin_arguments(None, None), json!({}));
    }

    #[test]
    fn pending_arguments_are_stashed_per_command() {
        let store: PendingArguments = Arc::new(Mutex::new(HashMap::new()));
        let mut pending = Map::new();
        pending.insert("radius".to_string(), json!(12.0));
        stash_pending(&store, "example.demo.run".to_string(), pending.clone());
        assert_eq!(
            take_pending(&store, "example.demo.run"),
            pending
        );
        assert!(take_pending(&store, "example.demo.run").is_empty());
    }
}
