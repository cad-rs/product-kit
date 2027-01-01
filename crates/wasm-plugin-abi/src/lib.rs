//! Neutral host <-> WebAssembly plugin ABI: manifest, budget, commands,
//! ribbon/panel specs, invoke envelope and host bridge.
//!
//! Wire identifiers (`rcad-wasm-plugin`, `rcadHost`, `rcad_*`) are kept as
//! version-1 protocol names.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The host-call bridge.
pub mod host;

/// A plugin's requested execution budget. Every field is optional and the
/// host clamps the request to its own ceiling, so a plugin can never raise
/// its limits above the host policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBudget {
    /// Maximum WebAssembly fuel units per invocation (deterministic CPU cap).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuel: Option<u64>,
    /// Maximum linear memory in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    /// Maximum wall-clock time per invocation in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
}

/// A [`PluginBudget`] resolved against the host defaults and ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedBudget {
    pub fuel: u64,
    pub memory_mb: u32,
    pub timeout_ms: u32,
}

impl PluginBudget {
    pub const DEFAULT_FUEL: u64 = 100_000_000;
    pub const DEFAULT_MEMORY_MB: u32 = 64;
    pub const DEFAULT_TIMEOUT_MS: u32 = 10_000;
    pub const MAX_FUEL: u64 = 1_000_000_000;
    pub const MAX_MEMORY_MB: u32 = 512;
    pub const MAX_TIMEOUT_MS: u32 = 60_000;

    /// Whether the plugin asked for no custom budget (the host defaults apply).
    pub fn is_default(&self) -> bool {
        self.fuel.is_none() && self.memory_mb.is_none() && self.timeout_ms.is_none()
    }

    /// Apply host defaults for absent fields and clamp every request to the
    /// host ceiling.
    pub fn resolved(&self) -> ResolvedBudget {
        ResolvedBudget {
            fuel: self
                .fuel
                .unwrap_or(Self::DEFAULT_FUEL)
                .clamp(1, Self::MAX_FUEL),
            memory_mb: self
                .memory_mb
                .unwrap_or(Self::DEFAULT_MEMORY_MB)
                .clamp(1, Self::MAX_MEMORY_MB),
            timeout_ms: self
                .timeout_ms
                .unwrap_or(Self::DEFAULT_TIMEOUT_MS)
                .clamp(1, Self::MAX_TIMEOUT_MS),
        }
    }
}

/// Bumped whenever an envelope or manifest field changes incompatibly.
pub const ABI_VERSION: u32 = 1;
/// The manifest `schema` value; the host rejects anything else.
pub const MANIFEST_SCHEMA: &str = "rcad-wasm-plugin";

/// The manifest a plugin returns from `plugin_info`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    /// Always [`MANIFEST_SCHEMA`].
    pub schema: String,
    /// Always [`ABI_VERSION`].
    pub abi_version: u32,
    /// Stable plugin id (`com.rcad.<domain>`).
    pub id: String,
    pub plugin_version: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The wasm file name inside the plugin package.
    pub entry: String,
    /// Capabilities the plugin asks for; the host intersects with its policy.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// The execution budget the plugin requests; omitted = host defaults.
    #[serde(default, skip_serializing_if = "PluginBudget::is_default")]
    pub budget: PluginBudget,
    /// The commands the plugin exposes.
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    /// The ribbon groups the plugin contributes.
    #[serde(default)]
    pub ribbon: Vec<RibbonGroup>,
    /// Declarative dock panels the plugin contributes.
    #[serde(default)]
    pub panels: Vec<PanelSpec>,
}

/// A dock panel contributed by the plugin. The host renders the result of
/// `command` in a generic panel view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelSpec {
    /// Stable panel id (also the toggle command suffix `app.toggle_panel.<id>`).
    pub id: String,
    pub title: String,
    /// The command whose latest result the panel displays; the panel's run
    /// button executes this command.
    pub command: String,
    /// Dock area: `left`, `right`, `bottom`, or `top` (default `right`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Panel width/height in logical pixels (default 300).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f32>,
}

/// One command in the manifest. The host builds a `CommandDef` from it and
/// routes execution back to `plugin_invoke`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandSpec {
    /// Stable command id (`<namespace>.<domain>.<action>`).
    pub id: String,
    pub title: String,
    /// The command group used for enable/permission checks.
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema of the command arguments.
    #[serde(default)]
    pub input_schema: Value,
}

/// One ribbon group contributed by the plugin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RibbonGroup {
    pub id: String,
    pub label: String,
    /// Command ids, in display order.
    #[serde(default)]
    pub entries: Vec<String>,
    /// The ribbon tab to contribute the group to (its stable tab id, e.g.
    /// `"rcad.part"` or `"rcad.sheetmetal"`). When set and that tab exists
    /// the group joins it, so a plugin extends an existing product tab
    /// instead of creating its own; when set and the tab is unknown the host
    /// creates it with this group. `None` (the default) puts the group on the
    /// plugin's own tab (`plugin.<plugin id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
}

/// The reply envelope of `plugin_invoke`. A handler never panics across the
/// boundary: bad input is an envelope with `ok = false`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeEnvelope {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub metrics: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl InvokeEnvelope {
    pub fn ok(text: impl Into<String>, metrics: Value) -> Self {
        Self {
            ok: true,
            text: Some(text.into()),
            metrics,
            error: None,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: None,
            metrics: Value::Null,
            error: Some(error.into()),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("InvokeEnvelope is serializable")
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

impl PluginManifest {
    /// Check the manifest contract before the host trusts it: schema and ABI
    /// version, required identity fields, unique command ids, and ribbon /
    /// panel entries that point at declared commands.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != MANIFEST_SCHEMA {
            return Err(format!(
                "manifest schema '{}' is not '{MANIFEST_SCHEMA}'",
                self.schema
            ));
        }
        if self.abi_version != ABI_VERSION {
            return Err(format!(
                "manifest abi_version {} is not {ABI_VERSION}",
                self.abi_version
            ));
        }
        if self.id.trim().is_empty() {
            return Err("manifest id is empty".to_string());
        }
        if self.name.trim().is_empty() {
            return Err("manifest name is empty".to_string());
        }
        if self.entry.trim().is_empty() {
            return Err("manifest entry is empty".to_string());
        }
        let mut commands = std::collections::BTreeSet::new();
        for command in &self.commands {
            if command.id.trim().is_empty() {
                return Err("command id is empty".to_string());
            }
            if !commands.insert(command.id.as_str()) {
                return Err(format!("duplicate command id '{}'", command.id));
            }
        }
        for group in &self.ribbon {
            for entry in &group.entries {
                if !commands.contains(entry.as_str()) {
                    return Err(format!(
                        "ribbon group '{}' references unknown command '{entry}'",
                        group.id
                    ));
                }
            }
        }
        let mut panels = std::collections::BTreeSet::new();
        for panel in &self.panels {
            if panel.id.trim().is_empty() {
                return Err("panel id is empty".to_string());
            }
            if !panels.insert(panel.id.as_str()) {
                return Err(format!("duplicate panel id '{}'", panel.id));
            }
            if panel.title.trim().is_empty() {
                return Err(format!("panel '{}' has an empty title", panel.id));
            }
            if !commands.contains(panel.command.as_str()) {
                return Err(format!(
                    "panel '{}' references unknown command '{}'",
                    panel.id, panel.command
                ));
            }
        }
        Ok(())
    }
}

/// Serialize a manifest for `plugin_info`.
pub fn manifest_json(manifest: &PluginManifest) -> String {
    serde_json::to_string(manifest).expect("PluginManifest is serializable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_envelope_round_trips() {
        let envelope = InvokeEnvelope::ok("面 6", json!({ "faces": 6 }));
        let parsed = InvokeEnvelope::from_json(&envelope.to_json()).expect("round trip");
        assert_eq!(parsed, envelope);
        assert!(parsed.ok);
    }

    #[test]
    fn the_manifest_carries_the_version_and_commands() {
        let manifest = PluginManifest {
            schema: MANIFEST_SCHEMA.to_string(),
            abi_version: ABI_VERSION,
            id: "com.example.inspect".to_string(),
            plugin_version: "0.1.0".to_string(),
            name: "Inspect".to_string(),
            description: None,
            entry: "example_plugin_bg.wasm".to_string(),
            permissions: vec!["doc:read".to_string()],
            budget: PluginBudget::default(),
            commands: vec![CommandSpec {
                id: "example.inspect.summary".to_string(),
                title: "Summary".to_string(),
                group: "inspect".to_string(),
                description: None,
                input_schema: json!({ "type": "object" }),
            }],
            ribbon: vec![RibbonGroup {
                id: "example.inspect".to_string(),
                label: "Inspect".to_string(),
                entries: vec!["example.inspect.summary".to_string()],
                tab: None,
            }],
            panels: Vec::new(),
        };
        let parsed: PluginManifest =
            serde_json::from_str(&manifest_json(&manifest)).expect("manifest");
        assert_eq!(parsed.abi_version, ABI_VERSION);
        assert_eq!(parsed.commands[0].id, "example.inspect.summary");
    }

    #[test]
    fn a_ribbon_group_can_target_an_existing_tab() {
        let manifest: PluginManifest = serde_json::from_value(json!({
            "schema": MANIFEST_SCHEMA,
            "abi_version": ABI_VERSION,
            "id": "com.example.advanced_sheetmetal",
            "plugin_version": "0.1.0",
            "name": "Advanced Sheetmetal",
            "entry": "advanced_bg.wasm",
            "commands": [{
                "id": "example.advanced.stamp",
                "title": "Stamp",
                "group": "sheetmetal",
                "input_schema": { "type": "object" }
            }],
            "ribbon": [{
                "id": "example.advanced",
                "label": "Advanced",
                "entries": ["example.advanced.stamp"],
                "tab": "rcad.sheetmetal"
            }]
        }))
        .expect("manifest with a tab target parses");
        assert_eq!(manifest.validate(), Ok(()));
        assert_eq!(manifest.ribbon[0].tab.as_deref(), Some("rcad.sheetmetal"));
        let round_trip: PluginManifest =
            serde_json::from_str(&manifest_json(&manifest)).expect("round trip");
        assert_eq!(round_trip, manifest);

        // A manifest without the field keeps working (default None).
        let mut plain = manifest_json(&manifest);
        plain = plain.replace(",\"tab\":\"rcad.sheetmetal\"", "");
        let parsed: PluginManifest = serde_json::from_str(&plain).expect("legacy manifest");
        assert_eq!(parsed.ribbon[0].tab, None);
    }

    #[test]
    fn the_budget_defaults_and_clamps_to_the_host_ceiling() {        let default = PluginBudget::default();
        assert!(default.is_default());
        let resolved = default.resolved();
        assert_eq!(resolved.fuel, PluginBudget::DEFAULT_FUEL);
        assert_eq!(resolved.memory_mb, PluginBudget::DEFAULT_MEMORY_MB);
        assert_eq!(resolved.timeout_ms, PluginBudget::DEFAULT_TIMEOUT_MS);

        let tiny = PluginBudget {
            fuel: Some(1_000),
            memory_mb: Some(8),
            timeout_ms: Some(250),
        };
        assert_eq!(
            tiny.resolved(),
            ResolvedBudget {
                fuel: 1_000,
                memory_mb: 8,
                timeout_ms: 250,
            }
        );

        let greedy = PluginBudget {
            fuel: Some(u64::MAX),
            memory_mb: Some(u32::MAX),
            timeout_ms: Some(u32::MAX),
        };
        let clamped = greedy.resolved();
        assert_eq!(clamped.fuel, PluginBudget::MAX_FUEL);
        assert_eq!(clamped.memory_mb, PluginBudget::MAX_MEMORY_MB);
        assert_eq!(clamped.timeout_ms, PluginBudget::MAX_TIMEOUT_MS);
    }

    #[test]
    fn an_absent_budget_defaults_and_a_declared_budget_round_trips() {
        let json = r#"{
            "schema": "rcad-wasm-plugin",
            "abi_version": 1,
            "id": "com.example.hello",
            "plugin_version": "0.1.0",
            "name": "Hello",
            "entry": "hello_bg.wasm"
        }"#;
        let manifest: PluginManifest = serde_json::from_str(json).expect("manifest");
        assert!(manifest.budget.is_default());

        let mut with_budget = manifest.clone();
        with_budget.budget = PluginBudget {
            fuel: Some(2_000_000),
            memory_mb: Some(16),
            timeout_ms: None,
        };
        let encoded = manifest_json(&with_budget);
        let decoded: PluginManifest = serde_json::from_str(&encoded).expect("manifest");
        assert_eq!(decoded.budget, with_budget.budget);
        assert_eq!(
            decoded.budget.resolved().timeout_ms,
            PluginBudget::DEFAULT_TIMEOUT_MS
        );
    }

    #[test]
    fn validate_rejects_a_bad_manifest() {
        let mut manifest = PluginManifest {
            schema: MANIFEST_SCHEMA.to_string(),
            abi_version: ABI_VERSION,
            id: "com.example.demo".to_string(),
            plugin_version: "0.1.0".to_string(),
            name: "Demo".to_string(),
            description: None,
            entry: "demo_bg.wasm".to_string(),
            permissions: Vec::new(),
            budget: PluginBudget::default(),
            commands: vec![CommandSpec {
                id: "example.demo.run".to_string(),
                title: "Run".to_string(),
                group: "run".to_string(),
                description: None,
                input_schema: json!({ "type": "object" }),
            }],
            ribbon: vec![RibbonGroup {
                id: "example.demo".to_string(),
                label: "Demo".to_string(),
                entries: vec!["example.demo.run".to_string()],
                tab: None,
            }],
            panels: Vec::new(),
        };
        assert_eq!(manifest.validate(), Ok(()));

        manifest.schema = "nope".to_string();
        assert!(manifest.validate().unwrap_err().contains("schema"));
        manifest.schema = MANIFEST_SCHEMA.to_string();
        manifest.abi_version = ABI_VERSION + 1;
        assert!(manifest.validate().unwrap_err().contains("abi_version"));
        manifest.abi_version = ABI_VERSION;
        manifest.commands.push(manifest.commands[0].clone());
        assert!(manifest.validate().unwrap_err().contains("duplicate"));
        manifest.commands.pop();
        manifest.ribbon[0].entries.pop();
        manifest.ribbon[0]
            .entries
            .push("example.demo.missing".to_string());
        assert!(manifest.validate().unwrap_err().contains("unknown command"));
        manifest.ribbon[0].entries.pop();
        manifest.panels.push(PanelSpec {
            id: "example.demo.panel".to_string(),
            title: "Result".to_string(),
            command: "example.demo.missing".to_string(),
            area: None,
            size: None,
        });
        assert!(manifest.validate().unwrap_err().contains("unknown command"));
    }
}
