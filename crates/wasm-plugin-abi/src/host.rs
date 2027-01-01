//! The host-call half of the ABI.
//!
//! A plugin does not hold domain state: it asks the host for the slice it
//! needs through `HostBridge::call`, and the host decides what the call sees
//! (the active document, the selection, a scratch copy). The wire shape is a
//! JSON request and a `HostReply` envelope, so an error is data, not a trap.
//!
//! On wasm the bridge is the `rcadHost.call(service, method, payload)` JS
//! global installed by the host loader; the loader always installs a default
//! that answers `{ ok: false, error: "no host bridge" }`, so a plugin can
//! still be instantiated and report a structured failure.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The reply the JS bridge must return as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl HostReply {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(error.into()),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("HostReply is serializable")
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }
}

/// The host side a plugin can call. Implementations: [`WasmHost`] on wasm,
/// a test double natively.
pub trait HostBridge {
    fn call(&self, service: &str, method: &str, payload: &str) -> Result<HostReply, String>;
}

/// Serialize `payload`, call `method`, and parse `data` into `R`.
pub fn call<H, P, R>(host: &H, service: &str, method: &str, payload: &P) -> Result<R, String>
where
    H: HostBridge + ?Sized,
    P: Serialize,
    R: DeserializeOwned,
{
    let payload = serde_json::to_string(payload)
        .map_err(|error| format!("{service}.{method}: payload: {error}"))?;
    let reply = host.call(service, method, &payload)?;
    if !reply.ok {
        return Err(reply
            .error
            .unwrap_or_else(|| format!("{service}.{method}: host refused")));
    }
    let data = reply.data.unwrap_or(Value::Null);
    serde_json::from_value(data).map_err(|error| format!("{service}.{method}: reply: {error}"))
}

#[cfg(all(target_arch = "wasm32", feature = "bindgen-host"))]
mod wasm {
    use super::*;
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(js_namespace = rcadHost)]
    extern "C" {
        #[wasm_bindgen(js_name = call)]
        fn host_call(service: &str, method: &str, payload: &str) -> String;
    }

    /// The browser host: `rcadHost.call`, installed by the host loader.
    pub struct WasmHost;

    impl HostBridge for WasmHost {
        fn call(&self, service: &str, method: &str, payload: &str) -> Result<HostReply, String> {
            let raw = host_call(service, method, payload);
            HostReply::from_json(&raw).map_err(|error| {
                format!("{service}.{method}: host bridge returned non-JSON: {error}")
            })
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "bindgen-host"))]
pub use wasm::WasmHost;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeHost;

    impl HostBridge for FakeHost {
        fn call(&self, service: &str, method: &str, _payload: &str) -> Result<HostReply, String> {
            assert_eq!((service, method), ("demo", "demo.echo"));
            Ok(HostReply::ok(json!({ "faces": 6 })))
        }
    }

    #[test]
    fn a_typed_call_parses_the_host_data() {
        let data: Value = call(&FakeHost, "demo", "demo.echo", &json!({})).expect("call");
        assert_eq!(data["faces"], 6);
    }

    #[test]
    fn a_refused_call_is_an_error() {
        struct Refusing;
        impl HostBridge for Refusing {
            fn call(&self, _s: &str, _m: &str, _p: &str) -> Result<HostReply, String> {
                Ok(HostReply::err("denied"))
            }
        }
        let error = call::<_, _, Value>(&Refusing, "demo", "demo.echo", &json!({}))
            .expect_err("denied");
        assert_eq!(error, "denied");
    }
}
