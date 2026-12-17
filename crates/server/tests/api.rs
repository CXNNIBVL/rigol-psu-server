//! Tests for the HTTP surface: status codes, error bodies, and the gating of
//! the simulation routes.
//!
//! The error shape is load-bearing. The UI has to tell "you asked for more volts
//! than the operator permits" apart from "that supply is not answering" and say
//! something specific about each, so these assert on codes and fields rather
//! than on prose.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use dp832::{SimulatedDp832, Transport};
use http_body_util::BodyExt;
use psu_core::{Config, Supervisor};
use serde_json::Value;
use server::AppState;
use tower::ServiceExt;

const CONFIG: &str = r#"
bind = "127.0.0.1:0"

[poll]
measurement_hz = 50.0
setpoint_hz = 25.0

[[psu]]
slot = "psu1"
device = "/dev/rigol-psu1"
label = "Bench Left"
serial = "SIM-0001"

  [[psu.channel]]
  id = "CH1"
  max_volt = 5.5
  max_curr = 2.0

  [[psu.channel]]
  id = "CH2"
  max_volt = 15.0
  max_curr = 3.0

  [[psu.channel]]
  id = "CH3"
  max_volt = 5.0
  max_curr = 3.0
"#;

struct Harness {
    router: axum::Router,
    supervisor: Arc<Supervisor>,
}

fn harness() -> Harness {
    let config = Config::parse(CONFIG, "test.toml").unwrap();
    let mut sims = BTreeMap::new();
    sims.insert("psu1".to_string(), SimulatedDp832::new("SIM-0001"));

    let supervisor = Arc::new(Supervisor::start(&config, |supply| {
        sims.get(&supply.slot)
            .cloned()
            .map(|s| Box::new(s) as Box<dyn Transport>)
            .ok_or_else(|| format!("no simulator for {}", supply.slot))
    }));

    // Deliberately no simulation registry: this is what a production build
    // looks like at runtime, and the fault routes must refuse to work.
    let state = AppState {
        supervisor: Arc::clone(&supervisor),
        store: Arc::new(psu_core::Store::in_memory().unwrap()),
        log: Arc::new(psu_core::LogControl::new(
            "/nonexistent/log",
            config.poll.measurement_interval(),
            std::time::Duration::from_secs(1),
        )),
        #[cfg(feature = "simulation")]
        simulation: None,
    };
    Harness {
        router: server::router(state),
        supervisor,
    }
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn put(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn post(uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn state_lists_every_configured_channel() {
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let json = body_json(response).await;
    assert_eq!(json["devices"].as_array().unwrap().len(), 1);
    assert_eq!(json["devices"][0]["channels"].as_array().unwrap().len(), 3);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn a_clamp_breach_returns_422_with_both_numbers() {
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(put(
            "/api/devices/psu1/channels/CH1/setpoint",
            serde_json::json!({ "volt": 12.0, "curr_limit": 1.0 }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let json = body_json(response).await;
    assert_eq!(json["code"], "CLAMP_EXCEEDED");
    assert_eq!(json["slot"], "psu1");
    assert_eq!(json["channel"], "CH1");
    // The UI renders both without parsing the message.
    assert_eq!(json["violation"]["requested"], 12.0);
    assert_eq!(json["violation"]["limit"], 5.5);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn an_unknown_channel_is_a_404_not_a_500() {
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(post(
            "/api/devices/psu1/channels/CH9/output",
            serde_json::json!({ "on": true }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn an_unknown_slot_is_a_404() {
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(post(
            "/api/devices/nope/channels/CH1/output",
            serde_json::json!({ "on": true }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let json = body_json(response).await;
    assert_eq!(json["code"], "UNKNOWN_SLOT");

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn rejects_a_non_finite_setpoint() {
    // NaN compares false against every limit, so it would sail past the clamp.
    let h = harness();
    let request = Request::builder()
        .method("PUT")
        .uri("/api/devices/psu1/channels/CH1/setpoint")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"volt": 1e999, "curr_limit": 1.0}"#))
        .unwrap();

    let response = h.router.clone().oneshot(request).await.unwrap();
    assert!(
        response.status() == StatusCode::BAD_REQUEST
            || response.status() == StatusCode::UNPROCESSABLE_ENTITY,
        "got {}",
        response.status()
    );

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn a_valid_setpoint_is_accepted() {
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(put(
            "/api/devices/psu1/channels/CH1/setpoint",
            serde_json::json!({ "volt": 3.3, "curr_limit": 1.0 }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    h.supervisor.shutdown().await;
}

#[cfg(feature = "simulation")]
#[tokio::test]
async fn fault_injection_is_refused_without_a_simulation_registry() {
    // The second of the two locks: even in a simulation build, the route does
    // nothing unless this process is actually driving simulated supplies.
    let h = harness();
    let response = h
        .router
        .clone()
        .oneshot(post(
            "/api/sim/psu1/fault",
            serde_json::json!({ "kind": "disconnected" }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    h.supervisor.shutdown().await;
}

mod openapi {
    use super::*;

    /// Paths the document must describe. Listed explicitly rather than derived
    /// from the router, so adding an endpoint and forgetting to document it
    /// fails here instead of quietly shipping an incomplete spec.
    const DOCUMENTED: &[&str] = &[
        "/api/state",
        "/api/devices",
        "/api/devices/{slot}/channels/{channel}/setpoint",
        "/api/devices/{slot}/channels/{channel}/protection",
        "/api/devices/{slot}/channels/{channel}/output",
        "/api/presets",
        "/api/presets/{id}",
        "/api/profiles",
        "/api/profiles/{id}",
        "/api/profiles/{id}/apply",
        "/api/profiles/{id}/power-on",
        "/api/profiles/{id}/power-off",
    ];

    async fn spec(h: &Harness) -> Value {
        let response = h
            .router
            .clone()
            .oneshot(
                Request::get("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await
    }

    #[tokio::test]
    async fn describes_every_endpoint() {
        let h = harness();
        let doc = spec(&h).await;
        let paths = doc["paths"].as_object().expect("paths object");

        let missing: Vec<&str> = DOCUMENTED
            .iter()
            .copied()
            .filter(|p| !paths.contains_key(*p))
            .collect();
        assert!(missing.is_empty(), "undocumented endpoints: {missing:?}");

        h.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn the_simulation_route_is_never_documented() {
        // It does not exist in a release build, and advertising it in the
        // published contract would be worse than useless.
        let h = harness();
        let doc = spec(&h).await;
        let paths = doc["paths"].as_object().unwrap();
        assert!(paths.keys().all(|p| !p.contains("/sim/")));
        h.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn schemas_come_from_the_domain_types() {
        // These are derived in psu-core and dp832 behind the `openapi` feature
        // rather than restated here, so the document cannot drift from what the
        // handlers actually return.
        let h = harness();
        let doc = spec(&h).await;
        let schemas = doc["components"]["schemas"].as_object().expect("schemas");

        for name in [
            "SystemState",
            "DeviceView",
            "ChannelView",
            "ChannelPreset",
            "DeviceProfile",
            "ProfileBinding",
            "ApiError",
        ] {
            assert!(schemas.contains_key(name), "missing schema {name}");
        }

        h.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn a_channel_reading_is_documented_as_nullable() {
        // The single most important thing a client can get wrong. If the schema
        // says a measurement is always present, a generated client will happily
        // default it to zero — which is the exact lie the whole system exists to
        // avoid.
        let h = harness();
        let doc = spec(&h).await;
        let channel = &doc["components"]["schemas"]["ChannelView"];
        let required = channel["required"].as_array().cloned().unwrap_or_default();

        for field in ["measurement", "setpoint", "output_on"] {
            assert!(
                !required.iter().any(|r| r == field),
                "{field} must not be documented as always present"
            );
        }

        h.supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn the_force_parameter_is_documented_with_its_limits() {
        let h = harness();
        let doc = spec(&h).await;
        let params = doc["paths"]["/api/profiles/{id}/apply"]["post"]["parameters"]
            .as_array()
            .expect("apply takes parameters");
        let force = params
            .iter()
            .find(|p| p["name"] == "force")
            .expect("force parameter");
        let description = force["description"].as_str().unwrap_or_default();

        // A reader must not be able to conclude that force relaxes a limit.
        assert!(description.contains("nothing else"), "got: {description}");

        h.supervisor.shutdown().await;
    }
}

#[tokio::test]
async fn logging_is_switched_per_channel_and_published() {
    let h = harness();
    let logging = |state: &psu_core::SystemState, ch: dp832::ChannelId| {
        state.device("psu1").unwrap().channel(ch).unwrap().logging
    };
    assert!(!logging(&h.supervisor.snapshot(), dp832::ChannelId::Ch1));

    let response = h
        .router
        .clone()
        .oneshot(put(
            "/api/devices/psu1/channels/CH1/log",
            serde_json::json!({ "enabled": true }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let state = h.supervisor.snapshot();
    assert!(logging(&state, dp832::ChannelId::Ch1));
    assert!(!logging(&state, dp832::ChannelId::Ch2));

    let response = h
        .router
        .clone()
        .oneshot(put(
            "/api/devices/psu1/channels/CH1/log",
            serde_json::json!({ "enabled": false }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!logging(&h.supervisor.snapshot(), dp832::ChannelId::Ch1));

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn logging_an_unknown_slot_or_channel_is_a_404() {
    let h = harness();
    for uri in [
        "/api/devices/nope/channels/CH1/log",
        "/api/devices/psu1/channels/CH9/log",
    ] {
        let response = h
            .router
            .clone()
            .oneshot(put(uri, serde_json::json!({ "enabled": true })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn the_log_interval_is_set_within_the_poll_rate_and_an_hour() {
    let h = harness();
    let get = || {
        Request::builder()
            .uri("/api/log")
            .body(Body::empty())
            .unwrap()
    };

    let json = body_json(h.router.clone().oneshot(get()).await.unwrap()).await;
    assert_eq!(json["interval_secs"], 1.0);
    // the test config polls at 50 Hz
    assert_eq!(json["min_interval_secs"], 0.02);
    assert_eq!(json["max_interval_secs"], 3600.0);
    assert_eq!(json["dir"], "/nonexistent/log");

    let response = h
        .router
        .clone()
        .oneshot(put("/api/log", serde_json::json!({ "interval_secs": 5.0 })))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["interval_secs"], 5.0);

    for bad in [0.0, 0.01, -1.0, 3601.0] {
        let response = h
            .router
            .clone()
            .oneshot(put("/api/log", serde_json::json!({ "interval_secs": bad })))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let json = body_json(h.router.clone().oneshot(get()).await.unwrap()).await;
    assert_eq!(
        json["interval_secs"], 5.0,
        "a refused value changes nothing"
    );

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn history_of_a_channel_that_never_logged_is_empty_not_an_error() {
    let h = harness();
    let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();

    let response = h
        .router
        .clone()
        .oneshot(get("/api/devices/psu1/channels/CH1/history?since=0"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["t"], serde_json::json!([]));

    let response = h
        .router
        .clone()
        .oneshot(get("/api/devices/nope/channels/CH1/history?since=0"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn log_files_are_listed_and_only_log_files_can_be_downloaded() {
    let h = harness();
    let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();

    // the harness logs to a directory that does not exist: nothing logged yet
    let response = h
        .router
        .clone()
        .oneshot(get("/api/log/files"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, serde_json::json!([]));

    for uri in [
        "/api/log/files/psu1_CH1_2026-12-17.csv",
        "/api/log/files/..%2Fdata.db",
        "/api/log/files/data.db",
    ] {
        let response = h.router.clone().oneshot(get(uri)).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn a_new_log_file_switches_logging_on_and_refuses_odd_names() {
    let h = harness();
    let new_file = |label: Value| {
        Request::builder()
            .method("POST")
            .uri("/api/devices/psu1/channels/CH2/log/new-file")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "label": label }).to_string(),
            ))
            .unwrap()
    };

    let response = h
        .router
        .clone()
        .oneshot(new_file("ttc-test".into()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let file = body_json(response).await["file"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        file.starts_with("psu1_CH2_") && file.ends_with("_ttc-test.csv"),
        "{file}"
    );
    assert!(
        psu_core::parse_file_name(&file).is_some(),
        "the name it hands out is valid"
    );

    let state = h.supervisor.snapshot();
    let ch = state
        .device("psu1")
        .unwrap()
        .channel(dp832::ChannelId::Ch2)
        .unwrap();
    assert!(ch.logging);
    assert!(ch.log_suffix.as_deref().unwrap().ends_with("_ttc-test"));

    let response = h
        .router
        .clone()
        .oneshot(new_file("a/b".into()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = h
        .router
        .clone()
        .oneshot(new_file(Value::Null))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    h.supervisor.shutdown().await;
}
