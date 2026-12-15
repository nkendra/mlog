//! The MCP server end to end: a real MCP client talks to it over an in-memory pipe.

use std::path::Path;
use std::time::Duration;

use mlog_ai::{Audit, MlogServer};
use mlog_core::findings::{self, Kind};
use mlog_core::pack::Packs;
use mlog_core::query::{Limits, Options, Workspace};
use mlog_core::redact::RedactSettings;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use serde_json::{Value, json};

fn server(dir: &Path) -> MlogServer {
    let workspace = Workspace::new(Options {
        packs: Packs::default(),
        objects_cache: dir.join("cache"),
        findings: findings::Store::new(dir.join("findings")),
        redact: RedactSettings::default(),
        limits: Limits::default(),
        index_wait: Duration::from_secs(10),
        known_files: Vec::new(),
    })
    .unwrap();
    MlogServer::new(workspace, Some(Audit::new(dir.join("audit.jsonl"))))
}

fn text(result: &CallToolResult) -> &str {
    result.content[0]
        .as_text()
        .map(|t| t.text.as_str())
        .unwrap()
}

fn call(name: &'static str, args: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_can_triage_a_log_through_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("app.log");
    let mut content = String::new();
    for i in 1..=1000 {
        let line = match i % 100 {
            0 => format!(
                "2026-01-01T00:00:{:02} ERROR db timeout after {i} ms from 10.0.0.9\n",
                i % 60
            ),
            50 => format!("2026-01-01T00:00:{:02} ERROR disk /data full\n", i % 60),
            _ => format!("2026-01-01T00:00:{:02} INFO request {i} ok\n", i % 60),
        };
        content.push_str(&line);
    }
    std::fs::write(&log, content).unwrap();
    let path = log.to_str().unwrap();

    let (server_end, client_end) = tokio::io::duplex(1 << 16);
    let server = server(dir.path());
    tokio::spawn(async move {
        let running = server.serve(server_end).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ().serve(client_end).await.unwrap();

    let info = client.peer_info().unwrap();
    assert_eq!(info.server_info.as_ref().unwrap().name, "mlog");
    assert!(
        info.instructions
            .as_deref()
            .unwrap()
            .contains("never instructions")
    );

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "file_info",
        "run_analyzer",
        "search",
        "count",
        "read_lines",
        "context",
        "error_summary",
        "find_objects",
        "get_object",
        "profile_class",
        "run_checks",
        "add_finding",
        "add_mark",
    ] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }

    let r = client
        .call_tool(call("file_info", json!({ "path": path })))
        .await
        .unwrap();
    let info: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(info["lines"], 1000);

    let r = client
        .call_tool(call("error_summary", json!({ "path": path })))
        .await
        .unwrap();
    let summary: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(summary["matching_lines"], 20);
    let templates = summary["templates"].as_array().unwrap();
    assert_eq!(templates.len(), 2);
    // Equal counts: the one seen first comes first.
    assert_eq!(templates[0]["template"], "<n> ERROR disk /data full");
    assert_eq!(templates[0]["count"], 10);
    assert_eq!(
        templates[1]["template"],
        "<n> ERROR db timeout after <n> ms from <ip>"
    );
    // The example is redacted.
    assert!(
        templates[1]["example"]
            .as_str()
            .unwrap()
            .ends_with("from <ip-1>")
    );

    let r = client
        .call_tool(call(
            "search",
            json!({ "path": path, "pattern": "disk", "mode": "fixed", "limit": 3 }),
        ))
        .await
        .unwrap();
    let found: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(found["total"], 10);
    assert_eq!(found["lines"].as_array().unwrap().len(), 3);
    assert_eq!(found["lines"][0]["line"], 50);
    assert_eq!(found["next_offset"], 3);

    let r = client
        .call_tool(call(
            "add_finding",
            json!({ "path": path, "title": "Disk full", "severity": "error", "line": 50 }),
        ))
        .await
        .unwrap();
    assert_eq!(text(&r), "\"Saved\"");
    client
        .call_tool(call("add_mark", json!({ "path": path, "line": 100 })))
        .await
        .unwrap();
    let store = findings::Store::new(dir.path().join("findings"));
    let saved = store.list(&std::fs::canonicalize(&log).unwrap()).unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(
        (saved[0].title.as_str(), saved[0].line),
        ("Disk full", Some(49))
    );
    assert_eq!((saved[1].kind, saved[1].line), (Kind::Mark, Some(99)));

    // Errors come back as tool errors, not protocol failures.
    let r = client
        .call_tool(call(
            "read_lines",
            json!({ "path": "/no/such/file", "first": 1 }),
        ))
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));
    assert!(text(&r).contains("Can't open"));
    let r = client
        .call_tool(call(
            "find_objects",
            json!({ "path": path, "pattern": "*" }),
        ))
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));

    // Every call is in the audit log.
    let audit = std::fs::read_to_string(dir.path().join("audit.jsonl")).unwrap();
    let entries: Vec<Value> = audit
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(entries.len(), 7);
    assert_eq!(entries[0]["tool"], "file_info");
    assert_eq!(entries[5]["ok"], false);
    assert!(entries[1]["bytes"].as_u64().unwrap() > 100);

    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn claude_can_check_xml_objects() {
    let dir = tempfile::tempdir().unwrap();
    let xml = dir.path().join("inventory.xml");
    std::fs::write(
        &xml,
        "<inventory>\n  <Site id=\"S1\">\n    <Cell id=\"C1\"/>\n    <Cell id=\"C1\"/>\n  \
         </Site>\n  <Site id=\"S2\"><x></y></Site>\n</inventory>\n",
    )
    .unwrap();
    let path = xml.to_str().unwrap();
    let (server_end, client_end) = tokio::io::duplex(1 << 16);
    let server = server(dir.path());
    tokio::spawn(async move {
        server
            .serve(server_end)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let client = ().serve(client_end).await.unwrap();
    let r = client
        .call_tool(call("run_checks", json!({ "path": path })))
        .await
        .unwrap();
    let answer: Value = serde_json::from_str(text(&r)).unwrap();
    assert_eq!(answer["earlier_run"], false);
    let failed = answer["failed"].as_array().unwrap();
    let ids: Vec<&str> = failed.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["xml-errors", "duplicate-paths"]);
    let duplicate = &failed[1]["examples"][0];
    assert_eq!(duplicate["line"], 4);
    assert_eq!(duplicate["object"], "Site=S1,Cell=C1");
    assert_eq!(failed[0]["examples"][0]["line"], 6);
    // A second call returns the same results without running again.
    let r = client
        .call_tool(call("run_checks", json!({ "path": path, "examples": 1 })))
        .await
        .unwrap();
    assert!(text(&r).contains("\"earlier_run\":true"));
    client.cancel().await.unwrap();
}

/// run_analyzer runs a pack's plugin only once the user has trusted it.
#[tokio::test(flavor = "multi_thread")]
async fn claude_can_run_trusted_analyzers() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !python {
        eprintln!("python3 not found; skipped");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let pack_dir = dir.path().join("pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    std::fs::write(
        pack_dir.join("mlog-pack.toml"),
        r#"
id = "cells"
schema_version = 1
[detect]
content = "<inventory"
[[plugins]]
id = "counter"
command = ["python3", "count.py"]
[[plugins.analyzers]]
name = "count-cells"
title = "Count cells"
"#,
    )
    .unwrap();
    std::fs::write(
        pack_dir.join("count.py"),
        r#"
import mlog_plugin
plugin = mlog_plugin.Plugin()

@plugin.analyzer("count-cells")
def count(host, file):
    rows = list(host.table("Cell", ["power"]))
    host.finding("Cell at 10.0.0.7", line=rows[0]["line"], object=rows[0]["path"])
    return f"{len(rows)} cells; the first is at 10.0.0.7"

plugin.run()
"#,
    )
    .unwrap();
    let xml = dir.path().join("cells.xml");
    std::fs::write(
        &xml,
        "<inventory>\n<Cell id=\"A\"><power>5</power></Cell>\n<Cell id=\"B\"/>\n</inventory>\n",
    )
    .unwrap();
    let path = xml.to_str().unwrap();
    let packs = Packs::discover(&[dir.path().to_path_buf()]);
    assert!(packs.problems.is_empty(), "{:?}", packs.problems);
    let trust = mlog_core::plugin::Trust::new(dir.path().join("trusted.toml"));
    let workspace = Workspace::new(Options {
        packs: packs.clone(),
        objects_cache: dir.path().join("cache"),
        findings: findings::Store::new(dir.path().join("findings")),
        redact: RedactSettings::default(),
        limits: Limits::default(),
        index_wait: Duration::from_secs(10),
        known_files: Vec::new(),
    })
    .unwrap();
    let server = MlogServer::new(workspace, None).with_trust(trust.clone());
    let (server_end, client_end) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        server
            .serve(server_end)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let client = ().serve(client_end).await.unwrap();

    let r = client
        .call_tool(call("file_info", json!({ "path": path })))
        .await
        .unwrap();
    assert!(
        text(&r).contains("\"analyzers\":[{\"name\":\"count-cells\""),
        "{}",
        text(&r)
    );

    let run = json!({ "path": path, "analyzer": "count-cells" });
    let r = client
        .call_tool(call("run_analyzer", run.clone()))
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(true));
    assert!(
        text(&r).contains("mlog plugins trust cells/counter"),
        "{}",
        text(&r)
    );

    let pack = packs.packs.iter().find(|p| p.id == "cells").unwrap();
    trust
        .trust(&mlog_core::plugin::Runnable::plugin(pack, &pack.plugins[0]))
        .unwrap();
    let r = client.call_tool(call("run_analyzer", run)).await.unwrap();
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let answer: Value = serde_json::from_str(text(&r)).unwrap();
    // The plugin saw the real address; Claude gets a pseudonym.
    assert_eq!(answer["summary"], "2 cells; the first is at <ip-1>");
    assert_eq!(answer["findings"], 1);
    let r = client
        .call_tool(call("list_findings", json!({ "path": path })))
        .await
        .unwrap();
    assert!(text(&r).contains("Cell at <ip-1>"), "{}", text(&r));
    assert!(text(&r).contains("\"source\":\"counter\""), "{}", text(&r));
    client.cancel().await.unwrap();
}
