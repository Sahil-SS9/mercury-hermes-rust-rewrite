# OpenAI-compatible Chat Completions and Responses

Follow the [single-profile startup instructions](../../gateway/README.md#optional-inbound-chat-completions-and-responses). The default gateway build excludes this plugin. A feature-enabled listener without the flag also leaves the routes unmounted.

Use a profile owner bearer token over the same protected transport as the gateway. `GET /v1/models` lists the configured model and `GET /v1/models/{model_id}` retrieves it. Send a JSON object with `messages` to `POST /v1/chat/completions`. The initial model must match the profile. Supply an `Idempotency-Key` when retrying a request and keep the payload unchanged.

Model discovery accepts IDs such as `vendor/model` with literal or URL-encoded slashes. Both model endpoints include `mercury_capabilities`, which describes the adapter’s protocol support independently of the underlying provider. Only text output is supported. A request for JSON mode or a JSON schema returns HTTP 400 before inference.

The response header `X-Hermes-Session-Id` identifies the saved conversation. Return it with a new user message to continue. A continuation uses the saved session model even after the profile switches models. Omitting the model selects the saved one. A conflicting name returns 404 before inference. Consecutive user messages, including a final group, form a single prompt separated by blank lines.

Retries using only the idempotency key restore the original session model before validation. A changed prompt returns 409 without rewriting settings or history. Both continuation paths require gateway-issued ownership metadata. Native sessions labeled `api` and unmarked sessions from earlier development builds cannot be resumed through the adapter.

Send each session and idempotency header at most once. Omit the session header to start a chat. An empty session header returns HTTP 400. The adapter accepts an omitted or null `n` as one completion. It rejects legacy `functions` and `function_call` requests and history before contacting the provider.

A new chat saves the provider group with its named endpoint. Reopening that chat retains the original group after a profile change. Without a saved endpoint binding, the gateway resolves the group from the current profile when opening the session.

System instructions become part of the stored prompt. User images must be supported base64 data URLs. The server uses profile generation settings and ignores client sampling overrides. Both protocols reject client tool definitions, tool results and tool history.

## Streaming and retries

Each Chat or Responses admission has its own execution, answer and usage, even when several requests wait behind a busy turn. A full replay buffer from an earlier turn does not delay new text. If the current turn loses events, the observer waits for the committed result before adding more text.

The local operator can retry a keyed Chat request created by the previous adapter in its original API session. Use the same history, prompt and attachments. A conflicting retry returns HTTP 409.

Use `stream: true` for an event stream. Chat sends `chat.completion.chunk` objects, a terminal reason and `[DONE]`. Set `stream_options.include_usage` to true for a final usage chunk. Responses sends named events with sequence numbers, content deltas and a terminal response. Read the terminal object to distinguish a completed turn from cancellation or failure. An interrupted connection never authorizes a second tool call.

A retry starts a new observer of the same admission. Use the original session header if you sent one, the same request body and the same key. You may switch between streaming and JSON. A completed retry reads the receipt and can return the full final text in one delta. Replace any partial rendering when reconnecting. If already streamed text differs from the final reply, the stream reports an error so the client can recover the committed text.

## Responses

The completed stream, lookup and keyed replay use the same output items. Assistant text spoken before a tool call has its own message ID. The final answer keeps its subsequent ID, including after a restart.

Send `POST /v1/responses` with `input` as text or a list of messages. Supported content includes text and user images in data URLs. The optional `instructions` field forms part of the stored prompt. Use `X-Hermes-Session-Id` and the next user input for continuation. The server rejects `previous_response_id`, `store: false`, client tool calls and unsupported output formats before submitting the turn.

```json
{"input":"Describe the current workspace","background":true}
```

- `GET /v1/responses/{id}` returns the current receipt projection. Add `?stream=true` for a fresh observer. The ID only works for an adapter-owned Responses admission retained by the original profile.
- `POST /v1/responses/{id}/cancel` stops that background admission. A queued cancellation or an acknowledged interruption yields `cancelled`. An unknown execution outcome yields `failed`. Reusing a settled ID never cancels a later turn.
- Chat and foreground Responses decline tools requiring approval. Background Responses can wait for the operator. Filter and approve the exact request through the gateway’s [native HTTP controls](../../gateway/README.md#http-runs). The JSON `mercury` field provides `session_id` and `admission_id`. On a stream, use the `X-Hermes-Session-Id` and `X-Mercury-Admission-Id` headers. The server runs approved tools in the session workspace. Completed Responses show paired tool items with redacted arguments and outputs.

For SDK clients, use the listener’s `/v1` base URL, its profile token and a model returned by discovery. The gateway keeps ownership of the model route and tool policy.

Run `cargo test --locked -p mercury-openai-plugin` for parsing and real HTTP integration tests with an isolated provider. Run `cargo test --locked -p mercury-gateway-core --lib capture_images_refuses_over_cap_sets` for attachment staging.
