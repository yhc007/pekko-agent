//! `ToolRegistry::execute` (the orchestrator's call path) with the CorePulse tools.
//!
//! - Fake `corepulse` scripts check the subprocess protocol (always run).
//! - The real binary runs when `COREPULSE_BIN` is set
//!   (e.g. `COREPULSE_BIN=/path/to/corepulse cargo test -p pekko-agent-corepulse`); otherwise those tests skip.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use pekko_agent_core::{ToolContext, ToolError};
use pekko_agent_corepulse::{
    agent_profile, corepulse_tools, list_tool_specs, register_corepulse_tools, CorePulseConfig,
};
use pekko_agent_tools::ToolRegistry;
use serde_json::json;

/// Same context as the orchestrator's ReAct loop (fixed 10 s).
fn ctx() -> ToolContext {
    ToolContext {
        tenant_id: "test".into(),
        user_id: "test".into(),
        session_id: uuid::Uuid::new_v4(),
        credentials: HashMap::new(),
        timeout: Duration::from_secs(10),
    }
}

fn fake_corepulse(dir: &Path) -> PathBuf {
    let path = dir.join("corepulse");
    let marker = dir.join("slow-finished");
    let script = format!(
        r#"#!/bin/sh
# args: tool --list | tool <name> [--store DIR]
if [ "$2" = "--list" ]; then
  echo 'Loaded collection: noise on stderr' >&2
  echo '[{{"name":"fake_echo","description":"echo","input_schema":{{"type":"object"}},"timeout_ms":5000,"idempotent":true,"needs_store":false}},{{"name":"fake_store","description":"store","input_schema":{{"type":"object"}},"timeout_ms":5000,"idempotent":false,"needs_store":true}},{{"name":"fake_slow","description":"slow","input_schema":{{"type":"object"}},"timeout_ms":200,"idempotent":true,"needs_store":false}}]'
  exit 0
fi
input=$(cat)
case "$2" in
  fake_echo) printf '{{"ok":true,"content":%s,"metadata":{{"args":"%s"}},"is_error":false}}\n' "$input" "$*" ;;
  fake_store) printf '{{"ok":true,"content":{{"store":"%s"}},"metadata":{{}},"is_error":false}}\n' "$4" ;;
  fake_slow) sleep 2; touch '{marker}'; echo '{{"ok":true,"content":null,"metadata":{{}},"is_error":false}}' ;;
  *) echo "boom" >&2; exit 3 ;;
esac
"#,
        marker = marker.display()
    );
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Another test may fork while this file is still open for writing; until that child execs,
    // running the script fails with ETXTBSY ("Text file busy"). Wait until it runs.
    for _ in 0..200 {
        match std::process::Command::new(&path).arg("noop").output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    path
}

#[tokio::test]
async fn store_tools_need_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_corepulse(dir.path());
    let names = |tools: Vec<std::sync::Arc<dyn pekko_agent_core::Tool>>| {
        tools
            .iter()
            .map(|t| t.definition().name)
            .collect::<Vec<_>>()
    };
    let cfg = CorePulseConfig::new(&bin);
    assert_eq!(
        names(corepulse_tools(&cfg).await.unwrap()),
        ["fake_echo", "fake_slow"]
    );
    let cfg = cfg.with_store(dir.path().join("store"));
    assert_eq!(
        names(corepulse_tools(&cfg).await.unwrap()),
        ["fake_echo", "fake_store", "fake_slow"]
    );
    let specs = list_tool_specs(&cfg).await.unwrap();
    assert_eq!(specs[0].timeout_ms, 5000);
    assert!(specs[1].needs_store);
}

#[tokio::test]
async fn registry_round_trips_through_the_subprocess() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let cfg = CorePulseConfig::new(fake_corepulse(dir.path())).with_store(&store);
    let mut registry = ToolRegistry::new();
    let names = register_corepulse_tools(&mut registry, &cfg).await.unwrap();
    assert_eq!(names, ["fake_echo", "fake_store", "fake_slow"]);

    let out = registry
        .execute("fake_echo", json!({"abstract_repr": "{}", "n": 2}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content, json!({"abstract_repr": "{}", "n": 2}));
    assert_eq!(
        out.metadata["args"],
        "tool fake_echo --store ".to_string() + store.to_str().unwrap()
    );
    assert!(!out.is_error);
    let out = registry
        .execute("fake_store", json!({}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content["store"], store.to_str().unwrap());

    // validate_input: only JSON objects reach the subprocess
    let e = registry
        .execute("fake_echo", json!([1]), &ctx())
        .await
        .unwrap_err();
    assert!(matches!(e, ToolError::ValidationFailed(_)), "{e:?}");
}

#[tokio::test]
async fn timeout_returns_but_the_process_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CorePulseConfig::new(fake_corepulse(dir.path()));
    let tools = corepulse_tools(&cfg).await.unwrap();
    let slow = tools
        .iter()
        .find(|t| t.definition().name == "fake_slow")
        .unwrap();
    let mut short = ctx();
    short.timeout = Duration::from_millis(50); // below the tool's own 200 ms → 200 ms
    let started = Instant::now();
    let e = slow.execute(json!({}), &short).await.unwrap_err();
    let waited = started.elapsed();
    assert!(matches!(e, ToolError::Timeout), "{e:?}");
    assert!(
        waited >= Duration::from_millis(200) && waited < Duration::from_secs(2),
        "{waited:?}"
    );
    // not killed: the script still finishes and leaves its marker
    let marker = dir.path().join("slow-finished");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(marker.exists(), "the timed-out process was killed");
}

#[tokio::test]
async fn missing_binary_and_bad_exit_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CorePulseConfig::new(dir.path().join("no-such-corepulse"));
    let Err(e) = corepulse_tools(&cfg).await else {
        panic!("a missing binary must be an error")
    };
    assert!(e.to_string().contains("cannot run"), "{e}");

    // a tool name the fake does not know → exit 3 → ExecutionFailed with stderr
    let bin = fake_corepulse(dir.path());
    let spec = pekko_agent_corepulse::CliToolSpec {
        name: "unknown".into(),
        description: String::new(),
        input_schema: json!({"type": "object"}),
        timeout_ms: 1000,
        idempotent: true,
        needs_store: false,
    };
    let tool = pekko_agent_corepulse::CorePulseTool::new(
        std::sync::Arc::new(CorePulseConfig::new(bin)),
        spec,
    );
    let e = pekko_agent_core::Tool::execute(&tool, json!({}), &ctx())
        .await
        .unwrap_err();
    assert!(
        matches!(&e, ToolError::ExecutionFailed(m) if m.contains("boom")),
        "{e:?}"
    );
}

// ── real CorePulse ────────────────────────────────────────────────────────

fn real_bin() -> Option<PathBuf> {
    let bin = std::env::var_os("COREPULSE_BIN").filter(|v| !v.is_empty());
    if bin.is_none() {
        eprintln!("COREPULSE_BIN not set: skipping the real CorePulse test");
    }
    bin.map(PathBuf::from)
}

/// Golden-equivalent example sequence from the binary itself (`export --example mis-line`).
fn example(bin: &Path) -> String {
    let out = std::process::Command::new(bin)
        .args(["export", "--example", "mis-line"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test]
async fn real_corepulse_through_the_registry() {
    let Some(bin) = real_bin() else { return };
    let dir = tempfile::tempdir().unwrap();
    let cfg = CorePulseConfig::new(&bin).with_store(dir.path().join("store"));
    let mut registry = ToolRegistry::new();
    let names = register_corepulse_tools(&mut registry, &cfg).await.unwrap();
    assert_eq!(
        names,
        [
            "corepulse_validate",
            "corepulse_emulate",
            "corepulse_search_similar"
        ]
    );

    // the orchestrator's filter with the agent profile's whitelist
    let profile = agent_profile(&names);
    let wl = profile.tool_whitelist.clone().unwrap();
    let visible: Vec<String> = registry
        .list_tools()
        .into_iter()
        .filter(|t| wl.contains(&t.name))
        .map(|t| t.name)
        .collect();
    assert_eq!(visible.len(), 3);
    let emulate_def = registry.get_tool_definition("corepulse_emulate").unwrap();
    assert_eq!(emulate_def.timeout_ms, 120_000);
    assert!(!emulate_def.idempotent);

    let repr = example(&bin);
    let out = registry
        .execute("corepulse_validate", json!({"abstract_repr": repr}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content["ok"], true);
    assert_eq!(out.content["built"], true);
    assert_eq!(out.content["duration_ns"], 3000);
    let sequence_id = out.content["sequence_id"].as_str().unwrap().to_string();

    let out = registry
        .execute(
            "corepulse_emulate",
            json!({"abstract_repr": repr, "shots": 100, "seed": 1, "top": 2}),
            &ctx(),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["status"], "done");
    assert_eq!(out.content["sequence_id"], sequence_id.as_str());
    assert_eq!(
        out.metadata["job_id"],
        out.content["job_id"].as_str().unwrap()
    );
    let top = out.content["top_bitstrings"].as_array().unwrap();
    assert_eq!(top.len(), 2);
    assert_eq!(top[0]["bitstring"], "10101");
    let counts: u64 = out.content["counts"]
        .as_object()
        .unwrap()
        .values()
        .map(|v| v.as_u64().unwrap())
        .sum();
    assert_eq!(counts, 100);

    let out = registry
        .execute(
            "corepulse_search_similar",
            json!({"sequence_id": sequence_id, "k": 3}),
            &ctx(),
        )
        .await
        .unwrap();
    let hits = out.content["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["sequence_id"], sequence_id.as_str());
    assert_eq!(hits[0]["device"], "AnalogDevice");

    // CorePulse's input checks come back as ValidationFailed (the LLM can fix and retry)
    let e = registry
        .execute(
            "corepulse_emulate",
            json!({"abstract_repr": repr, "shots": -1}),
            &ctx(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&e, ToolError::ValidationFailed(m) if m.contains("shots")),
        "{e:?}"
    );
    // a sequence problem is a result, not a tool error
    let out = registry
        .execute("corepulse_validate", json!({"abstract_repr": "{}"}), &ctx())
        .await
        .unwrap();
    assert_eq!(out.content["ok"], false);
}

#[tokio::test]
async fn real_corepulse_without_store_registers_validate_only() {
    let Some(bin) = real_bin() else { return };
    let mut registry = ToolRegistry::new();
    let names = register_corepulse_tools(&mut registry, &CorePulseConfig::new(&bin))
        .await
        .unwrap();
    assert_eq!(names, ["corepulse_validate"]);
}
