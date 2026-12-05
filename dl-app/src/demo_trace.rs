//! TEMPORARY: sample timelines for reviewing tool-call rendering. Remove
//! this module and its two call sites when the review is done.
use dl_backend::{TraceCall, TraceStep};
use serde_json::{Value, json};

fn call(
    alias: &str,
    tool: Option<&str>,
    arguments: Value,
    result: Option<Value>,
    ms: u64,
) -> TraceStep {
    TraceStep {
        thinking: String::new(),
        thinking_ms: 0,
        call: Some(TraceCall {
            alias: alias.into(),
            tool: tool.map(Into::into),
            arguments,
            error: result.as_ref().is_some_and(|r| r.get("Failure").is_some()),
            result,
            duration_ms: Some(ms),
            stages: Vec::new(),
        }),
    }
}

fn think(text: &str, ms: u64) -> TraceStep {
    TraceStep {
        thinking: text.into(),
        thinking_ms: ms,
        call: None,
    }
}

fn pipeline(cmd: &str, stages: Vec<TraceStep>) -> TraceStep {
    let mut step = call(
        "bash",
        None,
        json!({"cmd":cmd}),
        Some(json!({"exit_code":0})),
        900,
    );
    step.call.as_mut().unwrap().stages = stages.into_iter().filter_map(|step| step.call).collect();
    step
}

/// Every tool the main agent (and the Router) can call.
pub(crate) fn main_agent() -> Vec<TraceStep> {
    vec![
        think(
            "The user wants a plan. I should split the research across Workers.\nFirst check the earlier thread message they referenced.\nThen delegate.",
            1800,
        ),
        call(
            "read_thread_message",
            None,
            json!({"message_id": 42}),
            Some(json!({"message":{"author":"owner","text":"Compare the three vendors"}})),
            120,
        ),
        call(
            "delegate",
            None,
            json!({"goal":"Summarize vendor A's pricing page"}),
            Some(json!({"outcome":{"Success":{"text":"A charges $12/seat"}}})),
            15400,
        ),
        call(
            "delegate_parallel",
            None,
            json!({"goals":["Check vendor B","Check vendor C"]}),
            Some(json!({"outcomes":["B: $10/seat","C: $15/seat"]})),
            21000,
        ),
        call(
            "create_team",
            None,
            json!({"goals":[{"goal":"Risks of vendor B"},{"goal":"Risks of vendor C"}]}),
            Some(json!({"results":["B: no SSO","C: EU only"]})),
            9800,
        ),
        call(
            "save_note",
            None,
            json!({"text":"Vendor comparison done on 2026-12-03"}),
            Some(json!({"saved":true})),
            40,
        ),
        call(
            "route_workers",
            None,
            json!({"goals":["Follow up on vendor B contract"]}),
            Some(json!({"dispatched":1})),
            60,
        ),
        call(
            "read_link",
            None,
            json!({"link":{"task":{"core":1,"key":7,"children":[2]}}}),
            None,
            0,
        ),
        think("All results are in. B is cheapest but lacks SSO.", 900),
    ]
}

/// Every tool a Worker can call.
pub(crate) fn worker() -> Vec<TraceStep> {
    vec![
        think("I need to inspect the repository first.", 700),
        call(
            "bash",
            None,
            json!({"cmd":"cargo test --workspace","workdir":"/work/dl","tty":false,"yield_time_ms":5000}),
            Some(
                json!({"Success":{"text":"test result: ok. 42 passed","attachments":[],"constraints":[]}}),
            ),
            4800,
        ),
        call(
            "write_stdin",
            None,
            json!({"session_id":"s-1","chars":""}),
            Some(json!({"output":"still running…"})),
            1000,
        ),
        call(
            "write_stdin",
            None,
            json!({"session_id":"s-2","chars":"y\n"}),
            Some(json!({"output":"Proceeding"})),
            300,
        ),
        call(
            "bash",
            None,
            json!({"cmd":"rm -rf /etc"}),
            Some(json!({"Failure":"Permission denied by the sandbox"})),
            20,
        ),
        call(
            "request_write_access",
            None,
            json!({"operation":"read","path":"C:/Users/me/Documents/specs","reason":"Read the spec files"}),
            Some(json!({"submitted":true})),
            30,
        ),
        call(
            "request_write_access",
            None,
            json!({"operation":"write","path":"D:/build/out","reason":"Write build artifacts"}),
            Some(json!({"submitted":true})),
            30,
        ),
        pipeline(
            "github read … | head -n 5",
            vec![
                call(
                    "github_read",
                    None,
                    json!({"repository":"example/project","number":252,"operation":"diff"}),
                    Some(json!({"text":"diff --git a/src/lib.rs b/src/lib.rs\n+fn new() {}"})),
                    900,
                ),
                call(
                    "bash",
                    None,
                    json!({"cmd":"head -n 5"}),
                    Some(json!({"exit_code":0})),
                    5,
                ),
            ],
        ),
        call(
            "run_device_profile",
            None,
            json!({}),
            Some(json!({"device_receipt":{"exit":0,"stdout":"battery 82%"}})),
            2100,
        ),
        call(
            "mcp__search_repositories",
            Some("search_repositories"),
            json!({"query":"vivo Buds Clip bluetooth reverse","perPage":10,"minimal_output":false}),
            Some(json!({"incomplete_results":false,"items":[],"total_count":0})),
            2300,
        ),
        call(
            "mcp__create_issue",
            Some("create_issue"),
            json!({"owner":"tessera-ui","repo":"tessera","title":"Drag selection stalls"}),
            None,
            0,
        ),
        call(
            "save_note",
            None,
            json!({"text":"Tests pass on Windows"}),
            Some(json!({"saved":true})),
            30,
        ),
        think("Done. Report back.", 300),
    ]
}
