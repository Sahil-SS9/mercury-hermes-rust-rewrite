//! Map only public receipt fields. The client never gets a provider payload.
use super::*;

pub(super) fn metadata(ticket: &Ticket) -> Value {
    json!({"run_id":ticket.id(),"session_id":ticket.session_id(),"admission_id":ticket.admission_id()})
}

pub(super) fn chat(
    receipt: &Value,
    state: &Value,
    content: Value,
    stream: bool,
    done: bool,
) -> Value {
    let (object, field) = if stream {
        ("chat.completion.chunk", "delta")
    } else {
        ("chat.completion", "message")
    };
    json!({"id":format!("chatcmpl-{}",receipt["run_id"].as_str().unwrap_or_default()),
        "object":object,"created":state["created"],"model":state["model"],
        "choices":[{"index":0,(field):content,"finish_reason":done.then_some(if state["status"]=="completed" {"stop"}else{"length"})}],
        "mercury":receipt})
}

pub(super) fn message_id(run: &str, index: usize) -> String {
    let id = run.strip_prefix("run_").unwrap_or(run);
    match index {
        0 => format!("msg_{id}"),
        _ => format!("msg_{id}_{index}"),
    }
}

pub(super) fn part(text: &str) -> Value {
    json!({"type":"output_text","text":text,"annotations":[],"logprobs":[]})
}

pub(super) fn message(run: &str, index: usize, text: Option<&str>) -> Value {
    let content: Vec<_> = text.into_iter().map(part).collect();
    json!({"id":message_id(run, index),"type":"message","role":"assistant","content":content,
        "status":if text.is_some(){"completed"}else{"in_progress"}})
}

fn append_tools(output: &mut Vec<Value>, run: &str, tools: &Value) {
    for (index, tool) in tools.as_array().into_iter().flatten().enumerate() {
        let key = format!("{run}_{index}");
        let call = format!("call_{key}");
        let summary = json!({"approved":tool["approved"],"redacted":true});
        output.push(
            json!({"id":format!("fc_{key}"),"type":"function_call","call_id":call,
            "name":tool["name"],"arguments":"{}","status":"completed"}),
        );
        output.push(
            json!({"id":format!("fco_{key}"),"type":"function_call_output","call_id":call,
            "output":summary.to_string(),"status":"completed"}),
        );
    }
}

pub(super) fn response(receipt: &Value, state: &Value, opening: bool) -> Value {
    let run = receipt["run_id"].as_str().unwrap_or_default();
    let mut output = Vec::new();
    let status = if opening {
        "in_progress"
    } else {
        state["status"].as_str().unwrap_or("failed")
    };
    if status == "completed" {
        for text in state["narration"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            output.push(message(run, output.len(), Some(text)));
        }
        output.push(message(
            run,
            output.len(),
            Some(state["text"].as_str().unwrap_or_default()),
        ));
        append_tools(&mut output, run, &state["tools"]);
    }
    let failure = (status == "failed").then(||json!({
        "code":"server_error","message":"The run did not finish. Check its native receipt before retrying."
    }));
    let usage = (!opening && !state["usage"].is_null()).then(||json!({
        "input_tokens":state["usage"]["prompt_tokens"],"output_tokens":state["usage"]["completion_tokens"],
        "total_tokens":state["usage"]["total_tokens"],
    }));
    json!({"id":format!("resp_{run}"),"object":"response","created_at":state["created"],
        "model":state["model"],"status":status,"output":output,"error":failure,"incomplete_details":null,
        "tool_choice":"auto","parallel_tool_calls":false,"tools":[],"usage":usage,
        "background":state["background"],"store":true,"mercury":receipt})
}
