# Copilot and automation

[User guide](README.md) · [Troubleshooting](troubleshooting.md)

RLiveTuner was developed with AI assistance. The optional runtime copilot can inspect application state and request tools. You can log, edit and review files without a model. [Tune Assist](tune-assist.md) provides local analysis, optional AI explanations and individually approved RAM trials with a host-side watchdog.

The **AI** button at the left of the tab bar hides or shows the copilot pane, and the app remembers your choice. While the pane is hidden, the button shows how many agent actions are waiting for approval.

## Try a read-only question

1. Start with **mock**, select **read-only** in the left pane and record a short log.

   ![Read-only selected with the local MCP address and an offline copilot.](images/automation-policy.png)
2. Configure a trusted OpenAI-compatible chat provider as described below and restart if needed. Check the model shown in the pane.
3. Enter a question and click **Send**. Try “Which channels have samples, what units do they use, and where are the gaps?” Check the answer against Telemetry.

   ![An unsent question asking which channels have samples.](images/automation-question.png)
4. In **Logger → Setup**, describe a task and click **Ask AI** to put a proposed profile request into chat. Review it before pressing **Send**. Saving or applying a profile needs action permission. **Draft copilot narration** in log comparison can summarize the report. Validate interpretations yourself before taking action.

   ![Logger task field with Monitor a cold start beside Ask AI.](images/automation-profile.png)

Provider requests can include prompts, session context and tool results such as sample data, paths and vehicle details. Confirm the endpoint and data-handling terms first. Keep credentials out of prompts, reports, screenshots and the repository.

## Configure a provider

Set `RLIVETUNER_AI_BASE` to the API base URL and `RLIVETUNER_AI_MODEL` to a model supporting tool calls. Supply `RLIVETUNER_AI_KEY` through the process environment if authentication is required. The client appends `/chat/completions`. With only a key configured it uses the OpenAI endpoint. For a keyless local provider, merge the following example into `%APPDATA%\RLiveTuner\config.json`, replacing the URL and model with the values served locally.

```json
{
  "ai": {
    "base_url": "http://127.0.0.1:8080/v1",
    "model": "your-local-model"
  }
}
```

Environment settings override the corresponding configuration fields. Remove an unrelated cloud key before using a different endpoint. Leave the AI variables and the AI configuration block unset for offline chat.

## Review permissions

The policies apply to copilot and MCP requests. Direct desktop actions have their own checks.

| Policy | Behavior |
| --- | --- |
| **read-only** | Blocks tools classified as actions. Some ECU reads also require action permission because they initiate traffic. |
| **confirm** | Default. Review the tool name, target, path and arguments on the approval card. Choose **Approve** or **Deny**. |
| **unattended** | Allows many actions without per-call review. Physical writes, restores, general ECM reset, confirmed fault clearing, wideband configuration, RAM loads, RAM edits, activation, release, capture and trial actions still require approval. |

A queued request has not executed. Check the resulting state and logs after approval. Deny stale requests after switching a vehicle, reconnecting or changing the open image. The application keeps an action audit at `%APPDATA%\RLiveTuner\audit.jsonl`.

In this example, the request would save only RPM, TPS and CLT in the Warm-up profile. If you expected more channels, choose **Deny** and revise the request.

![Confirm policy with a pending save_logging_profile request and Approve and Deny buttons.](images/automation-confirm.png)

## Connect a local MCP client

For Tune Assist, start with `list_logging_profiles` and use a returned stage key in `analyze_tune`, for example `{"stage":"maf","seconds":30}`. The seconds setting limits the report and recent safety checks. Live MAF and VE proposals aggregate steady hits across the current logging session. A unit-tagged CSV path selects offline analysis. `tune_assist_status` returns monitoring progress and recovery results. Only an exact live `proposal_id` can be submitted to `request_tune_trial`, `revert_tune_trial` or `accept_tune_trial`. Each agent action requires human review. For immediate manual recovery, use **Revert now** on the desktop. Read-only policy blocks trial approval and acceptance. Switching to it during a trial requests rollback.

The app hosts newline-delimited JSON-RPC over TCP on `127.0.0.1`. Check the displayed MCP port. The default is 7381. `RLIVETUNER_MCP_PORT` selects a different port and 0 requests a free port. If the requested port is busy the app can choose another. Use a client that supports this transport. Keep the listener local and restrict access to trusted software.

With the desktop app running, send one JSON object per line. These examples inspect the available tools and current state without connecting to a vehicle.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"local-reader","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"worker_status","arguments":{}}}
```

Use the returned schemas for arguments. Check both JSON-RPC errors and the tool result's `isError`. A connection epoch identifies a particular connection. Re-read status after reconnecting and obtain a fresh vehicle context when changing records.

| Task | Useful starting tools |
| --- | --- |
| Vehicle and adapter status | `list_vehicles`, `get_vehicle`, `list_interfaces`, `worker_status` |
| Live signals and profiles | `list_logging_params`, `list_logging_profiles`, `get_dynamic_push_v2`, `get_gauge_dashboard`, `wideband_status` |
| Recordings and markers | `get_marker_trigger`, `read_log_window`, `log_stats`, `read_csv_log`, `compare_csv_logs` |
| Calibration and patch inspection | `list_rom_tables`, `get_rom_table`, `compare_rom_revisions`, `ecu_patch_catalog`, `tune_state` |
| Diagnostics | `get_dtc_history` for saved reports, `list_dtcs` for cached Logger state |
| Standalone logging | `list_logcfg_params`, `generate_logcfg` |

For physical work follow [how to read and write an ECU](tuning.md). `worker_status` reports the detected `flash_method` and `flash_kernel`. A read with the bundled CAN kernel has to be started in the desktop UI.
