#![allow(clippy::expect_used, clippy::unwrap_used)]

use anyhow::Result;
use codex_core::config::Config;
use codex_core::features::Feature;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SandboxPolicy;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::ev_shell_command_call;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use serde_json::Value;
use std::path::Path;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_use_hooks_are_triggered_for_shell_command() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = core_test_support::responses::start_mock_server().await;
    let call_id = "call-hook-shell";

    let first_response = sse(vec![
        ev_response_created("resp-1"),
        ev_shell_command_call(call_id, "printf hook-ok"),
        ev_completed("resp-1"),
    ]);
    let second_response = sse(vec![
        ev_response_created("resp-2"),
        ev_assistant_message("msg-1", "done"),
        ev_completed("resp-2"),
    ]);
    let request_log = mount_response_sequence(
        &server,
        vec![sse_response(first_response), sse_response(second_response)],
    )
    .await;

    let mut builder = test_codex()
        .with_config(|config: &mut Config| {
            config
                .features
                .enable(Feature::CodexHooks)
                .expect("enable hooks feature");
        })
        .with_pre_build_hook(|home| install_tool_use_hooks(home));

    let test = builder.build(&server).await?;
    let session_model = test.session_configured.model.clone();

    test.codex
        .submit(Op::UserTurn {
            items: vec![UserInput::Text {
                text: "run one shell command".into(),
                text_elements: Vec::new(),
            }],
            final_output_json_schema: None,
            cwd: test.cwd_path().to_path_buf(),
            approval_policy: AskForApproval::Never,
            sandbox_policy: SandboxPolicy::DangerFullAccess,
            model: session_model,
            effort: None,
            summary: None,
            service_tier: None,
            collaboration_mode: None,
            personality: None,
        })
        .await?;

    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;

    let pre_started = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookStarted(event)
            if event.turn_id.as_deref() == Some(turn_id.as_str())
                && event.run.event_name == HookEventName::PreToolUse =>
        {
            Some(event.clone())
        }
        _ => None,
    })
    .await;
    let pre_completed = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookCompleted(event)
            if event.turn_id.as_deref() == Some(turn_id.as_str())
                && event.run.event_name == HookEventName::PreToolUse =>
        {
            Some(event.clone())
        }
        _ => None,
    })
    .await;
    let post_started = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookStarted(event)
            if event.turn_id.as_deref() == Some(turn_id.as_str())
                && event.run.event_name == HookEventName::PostToolUse =>
        {
            Some(event.clone())
        }
        _ => None,
    })
    .await;
    let post_completed = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::HookCompleted(event)
            if event.turn_id.as_deref() == Some(turn_id.as_str())
                && event.run.event_name == HookEventName::PostToolUse =>
        {
            Some(event.clone())
        }
        _ => None,
    })
    .await;

    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;

    assert_eq!(pre_started.run.event_name, HookEventName::PreToolUse);
    assert_eq!(pre_completed.run.event_name, HookEventName::PreToolUse);
    assert_eq!(post_started.run.event_name, HookEventName::PostToolUse);
    assert_eq!(post_completed.run.event_name, HookEventName::PostToolUse);

    let pre_log = std::fs::read_to_string(test.codex_home_path().join("pre-tool-log.jsonl"))?;
    let post_log = std::fs::read_to_string(test.codex_home_path().join("post-tool-log.jsonl"))?;

    let pre_payload: Value =
        serde_json::from_str(pre_log.lines().last().expect("pre hook payload"))?;
    let post_payload: Value =
        serde_json::from_str(post_log.lines().last().expect("post hook payload"))?;

    assert_eq!(pre_payload["hookEventName"], "PreToolUse");
    assert_eq!(pre_payload["toolName"], "shell_command");
    assert_eq!(pre_payload["callId"], call_id);
    assert_eq!(post_payload["hookEventName"], "PostToolUse");
    assert_eq!(post_payload["toolName"], "shell_command");
    assert_eq!(post_payload["callId"], call_id);
    assert_eq!(post_payload["executed"], true);
    assert_eq!(post_payload["success"], true);

    let requests = request_log.requests();
    assert_eq!(requests.len(), 2);
    let output = requests[1]
        .function_call_output_text(call_id)
        .expect("shell command output present");
    assert!(
        output.contains("hook-ok"),
        "tool should still execute after pre hook: {output}"
    );

    Ok(())
}

fn install_tool_use_hooks(home: &Path) {
    let pre_log = home.join("pre-tool-log.jsonl");
    let post_log = home.join("post-tool-log.jsonl");
    let hook_script = home.join("capture_hook.py");
    let hooks_json = home.join("hooks.json");

    std::fs::write(
        &hook_script,
        r#"import json
import pathlib
import sys

payload = json.load(sys.stdin)
target = pathlib.Path(sys.argv[1])
with target.open("a", encoding="utf-8") as handle:
    handle.write(json.dumps(payload) + "\n")
print('{"continue": true}')
"#,
    )
    .expect("write hook capture script");

    let config = serde_json::json!({
        "hooks": {
            "PreToolUse": [{
                "matcher": "shell_command",
                "hooks": [{
                    "type": "command",
                    "command": format!("python3 '{}' '{}'", hook_script.display(), pre_log.display())
                }]
            }],
            "PostToolUse": [{
                "matcher": "shell_command",
                "hooks": [{
                    "type": "command",
                    "command": format!("python3 '{}' '{}'", hook_script.display(), post_log.display())
                }]
            }]
        }
    });

    std::fs::write(
        &hooks_json,
        serde_json::to_vec_pretty(&config).expect("serialize hooks"),
    )
    .expect("write hooks.json");
}
