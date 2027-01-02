# VVWS/1: vvmux WebSocket session protocol

VVWS/1 is the public, renderer-neutral protocol for attaching a browser terminal to sessions owned
by vvmux. It is distinct from the private, same-user VVMX IPC protocol. VVWS/1 carries terminal
text and session control; its `vivid-bridge-v1` capability brokers Vivid 1.5 Control and Track
connections over separate binary WebSockets. Vivid records are not translated into VVWS JSON.

## Transport and authentication

The endpoint is `GET /v1/ws` over WebSocket with the `vvmux.v1` subprotocol. The server accepts
only exact configured `Origin` values. Missing origins, `null`, wildcard origins, and a missing
subprotocol are rejected during the HTTP upgrade.

The first WebSocket message must arrive within five seconds and must be a UTF-8 text frame:

```json
{"type":"hello","protocol":1,"token":"BASE64URL_TOKEN"}
```

No session information is available before this succeeds. The token is 32 random bytes encoded as
unpadded base64url. Create or rotate it with:

```sh
vvmux token create
vvmux token create --rotate
```

The raw token is printed once. vvmux stores only a domain-separated SHA-256 hash in an owner-only
record and compares hashes in constant time. A token grants shell access to every vvmux session
owned by the gateway's OS user.

### Tunnel-asserted authentication

A `vvmux serve --connect` gateway serves its sessions through outbound VVTUN/1 tunnel legs
([VVTUN-1.md](VVTUN-1.md)) instead of the loopback listener. On such a leg there is no bearer token,
and inventing one would recreate the "one token equals shell access to everything" property the
tunnel exists to avoid. The first message on a tunnel leg is therefore:

```json
{"type":"hello","protocol":1,"auth":"tunnel"}
```

`auth` is `"tunnel"` and the `token` field must be absent. The loopback listener rejects this form
and continues to require the bearer token; the two authentication modes are mutually exclusive and
neither is accepted on the other's transport. The connection identity is asserted by the tunnel
handshake itself and by the account the server presented in the leg's `open_leg` frame, never by
anything the browser sends.

A tunnel leg's `hello` reply advertises the additional capability `tunnel-attached-v1`. When the
gateway was started with `--allow-kill`, it also advertises `session-kill-v1` and accepts the
`kill_session` control; the default is off, matching the loopback gateway's refusal to expose
session kill. VVWS/1 remains protocol version 1 for both transports.

On success, the server replies:

```json
{
  "type":"hello",
  "protocol":1,
  "server_version":"0.1.2",
  "capabilities":[
    "terminal-v1",
    "session-list-v1",
    "session-create-v1",
    "vivid-bridge-v1",
    "attach-instance-v1"
  ],
  "vivid": {
    "endpoint":"/v1/vivid",
    "subprotocol":"vvmux.vivid.v1",
    "wire_version":"1.5",
    "connection":"EPHEMERAL_CONNECTION_ID",
    "token":"EPHEMERAL_BASE64URL_TOKEN"
  }
}
```

The Vivid access values are scoped to this authenticated VVWS connection, disappear when it
closes, and must not be logged or placed in a URL. The decoded ephemeral 32-byte route token is
also the Vivid 1.5 root secret. A browser opens the advertised endpoint with
four WebSocket subprotocol values: `vvmux.vivid.v1`, `vvmux.connection.<connection>`,
`vvmux.auth.<token>`, and `vvmux.kind.<kind>`. Kind is Control (`0`) or Track (`2`); Lane (`1`) and
all other values are rejected. The gateway selects only `vvmux.vivid.v1` in the upgrade response.
Each resulting WebSocket is one
ordinary binary Vivid connection; the producer-side preface is the first bytes sent by vvmux.

VVWS/1 has no direct-network TLS mode. `vvmux serve` binds only an IPv4 or IPv6 loopback address;
remote deployments use an SSH tunnel or a trusted TLS reverse proxy.

### Private IPC compatibility

VVWS/1 remains protocol version 1. Its server-side session adapter uses private VVMX version 20,
which is a hard cutover from every earlier VVMX version. VVMX 7 moved render and media byte
payloads out of JSON into bounded binary records. VVMX 8 added transport-loss recovery without
inventing a new producer epoch. VVMX 9 added bridge-instance correlation and bounded,
metadata-only media recovery traces. VVMX 10 is the hard Vivid 1.5 surface/track/channel cutover.
VVMX 11 reports host terminal focus as its own client message instead of pane input.
VVMX 17 distinguishes cell and pixel mouse reports and mirrors the focused pane's Kitty keyboard
mode flags into native host terminals. VVMX 18 reports recreated retained tracks so the session
adapter can restore image/raster bodies after a tab switch. Media snapshots preserve live/timed
plus active-slot state for relayed tracks. It remains a hard cutover: mixed client/server versions
are rejected.

Pane media inspection reports separate `virtual_projection_revision`,
`virtual_scene_revision`, `outer_projection_revision` (the monotonic compatibility sequence),
`outer_apply_sequence`, `bridge_instance_id`, and `bridge_local_revision`. `surfaces` and `tracks`
are reported separately. Track entries include complete session/context/surface/track identity,
kind/lifecycle, revision, epoch, explicitly independent inner/outer channel generations,
milestones, queue utilization, and cumulative flow availability. Relay/bridge counters are
diagnostic only; no inner identity or counter is outer-hop authority.

The binary forms carry terminal frame bytes and Vivid media bodies only. They never enter VVWS
JSON control messages and never contain root secrets, channel keys, authenticators, payload
hashes, or derived capability material. Gateway/session processes from different VVMX versions
must reject one another and the
older session must be restarted.

## Connection states and terminal data

After authentication a connection is detached. It may list or create sessions and attach to one
session. While attached, management requests are rejected until it detaches.

Client-to-server binary frames are terminal input. Server-to-client binary frames are ordered ANSI
terminal output for direct delivery to an xterm.js terminal. Binary input is accepted only while
attached. vvmux sends its terminal-mode initialization immediately after `attached` and its
restoration sequence before `detached`.

The gateway must not drop ANSI output frames: later frames may be diffs against earlier output. If
the bounded outbound queue fills, it cancels only that VVMX attachment and closes the WebSocket
with code 1013. A later attachment receives a new full render.

JSON control frames and terminal input are limited to 64 KiB. A WebSocket frame or assembled
message is limited to 1 MiB.

## Client controls

Every JSON object is strict: unknown fields and unknown enum values are errors.

List live sessions:

```json
{"type":"list_sessions","request_id":1}
```

Create a detached session using the gateway's vvmux configuration:

```json
{"type":"create_session","request_id":2,"name":"work"}
```

Terminate a session and all of its panes (tunnel gateways with `--allow-kill` only, and never the
loopback listener):

```json
{"type":"kill_session","request_id":3,"name":"work"}
```

Attach to an existing session:

```json
{
  "type":"attach",
  "request_id":3,
  "name":"work",
  "display":{"columns":120,"rows":40,"cell_width":9,"cell_height":18},
  "takeover":false,
  "vivid":true
}
```

`columns` must be 10–1000 and `rows` 4–500. Cell dimensions may be zero when unknown and otherwise
must not exceed 4096. A session may have several attached clients — native terminals and other
gateway connections — that share its tabs, layout, and input. An attach joins them; setting
`takeover` to true cleanly detaches every other client before admission. `session_occupied` is
returned only when the session cannot admit another client: it is at its client limit, or it is
attached to one pane directly.
With the capability `attach-instance-v1`, an attach may also have `expected_instance`, the
`session_instance` that the client saw. If another session has taken the name since, the attach fails
with `session_instance_changed` and attaches to nothing. A gateway without the capability refuses the
field like every other unknown one.
`vivid` defaults to false for generic xterm.js clients. When true, `text_only` is false and the
client must concurrently open the kind-0 Vivid WebSocket so the normal Vivid HELLO/WELCOME handshake
can finish. Every such attachment receives non-timed images and raster canvases. Other media and
host services reach only the session's presenter; this attachment takes that role only if vacant.
Media connections use the same endpoint and credentials with the connection kind requested by
Vivid. A gateway attachment cannot claim the exclusive role later.

Resize and detach:

```json
{"type":"resize","display":{"columns":100,"rows":30,"cell_width":9,"cell_height":18}}
{"type":"detach"}
```

Mux actions use a nested tagged object:

```json
{"type":"action","action":{"name":"split","axis":"horizontal"}}
{"type":"action","action":{"name":"focus","direction":"left"}}
{"type":"action","action":{"name":"select_tab","index":2}}
```

Action names are `split`, `focus`, `resize`, `new_tab`, `next_tab`, `previous_tab`, `select_tab`,
`close_pane`, `toggle_zoom`, `toggle_sync_input`, `enter_copy_mode`, `copy_input`, `paste`, `new_floating_pane`,
`toggle_floating_panes`, `toggle_pane_pinned`, `enter_floating_move_mode`, and
`enter_floating_resize_mode`. Axes are `horizontal` (new pane beside, like tmux `-h`) or
`vertical` (new pane below, like tmux `-v`); directions are `left`, `right`, `up`, or `down`. `copy_input` carries a JSON byte array named `bytes`.

Raw terminal input is passed through the same prefix, mouse, close-confirmation, and floating-edit
state machine as the native vvmux client, so normal `Ctrl-b` bindings work without action frames.

## Automation

A client may run the same automation methods the private VVMX socket serves. The request and reply
are the wire records themselves, carried verbatim, so the remote surface cannot drift from the local
one — there is no second definition of what a method is. `capabilities` remains authoritative for
which methods a release serves and what class each one falls under.

Open a session for automation without taking its terminal attachment:

```json
{"type":"select_session","request_id":1,"name":"work"}
{"type":"session_selected","request_id":1,"name":"work"}
```

Then run methods on it:

```json
{"type":"automation","request_id":2,"request":{"id":2,"pane_id":1,"allow_focused":false,
 "method":{"method":"get_text","rows":null,"source":"visible"}}}
{"type":"automation","request_id":2,"response":{"id":2,"ok":true,"result":{}}}
```

A reply too large for one frame arrives as ordered `automation_chunk` frames terminated by
`"last":true`, matching the private socket's own chunking.

The request's `id` is replaced by the frame's `request_id`, so automation cannot collide with the
interactive traffic already using the connection. Event subscriptions are not carried: they stream
indefinitely and have no frame yet, so they are dropped rather than forwarded as something a client
would mistake for a working subscription.

### Token scopes

Possession of the bearer token is equivalent to shell access to every session that OS user owns,
which is more authority than an agent driving automation needs. A record may hold **scoped** tokens
beside it:

| Scope | May run | May attach |
|---|---|---|
| *(bearer)* | everything | yes |
| `automation_input` | every automation method | no |
| `automation_read` | non-mutating automation methods only | no |

Scope is enforced against the per-method class `capabilities` advertises, so a method added without
a class fails to build rather than silently widening every scoped credential. A refused request
answers `scope_denied`.

A scoped token cannot `attach`, and is answered `scope_denied` whether or not it has already
selected a session — the reason it cannot attach does not depend on connection state. `select_session`
is what it uses instead, and unlike `attach` it does not evict whoever is sitting at the session.

Create one with `vvmux token create-scoped --scope automation-read|automation-input`. The raw token
is printed once; only its hash is retained. Records holding scoped tokens are written at schema 2,
which an older binary refuses outright rather than reading, dropping the tokens it does not
understand, and rewriting the file without them.

## Server controls

Successful correlated replies are:

```json
{"type":"sessions","request_id":1,"sessions":[{"name":"work","pid":1234}]}
{"type":"created","request_id":2,"name":"work"}
{"type":"killed","request_id":3,"name":"work"}
{"type":"attached","request_id":4,"name":"work","text_only":false}
{"type":"session_selected","request_id":5,"name":"work"}
{"type":"automation","request_id":6,"response":{"id":6,"ok":true,"result":{}}}
{"type":"automation_chunk","request_id":6,"index":0,"last":false,"base64":"..."}
```

Uncorrelated terminal events are:

```json
{"type":"title","title":"editor — vvmux"}
{"type":"bell"}
{"type":"clipboard","text":"copied text"}
{"type":"status","message":"status text"}
{"type":"floating_edit_state","mode_id":4,"active":true,"pane":2,"kind":"move"}
{"type":"media_role","presenter":false}
{"type":"detached","reason":"detached"}
```

`media_role` with `presenter` false means another client claimed exclusive playback. The Vivid
route stays open for shared images and rasters; only the exclusive tracks are removed.

Clipboard events do not write the browser clipboard automatically; the client decides whether and
when to request browser permission.

Errors have a stable machine code and an optional correlated request ID:

```json
{"type":"error","request_id":3,"code":"session_occupied","message":"..."}
```

VVWS/1 codes are `invalid_request`, `invalid_state`, `invalid_session`, `invalid_display`,
`invalid_action`, `input_too_large`, `session_exists`, `session_not_found`, `session_occupied`,
`session_unavailable`, and `session_error`. `vivid_unavailable` reports a failed Vivid transport or
handshake for an otherwise valid attach request. Authentication and upgrade failures close the
connection without exposing session state.

WebSocket ping frames receive pong frames with the same payload. Application-level ping messages
are not part of VVWS/1.

## Minimal xterm.js integration

The browser application opens a WebSocket with `vvmux.v1`, sends `hello`, then `attach`. Set
`binaryType = "arraybuffer"`; pass received binary data to `terminal.write`, encode `terminal.onData`
strings with `TextEncoder`, and send `resize` from the fit/resize handler. Title, bell, clipboard,
status, errors, and lifecycle events are handled from JSON text frames. vvmux does not serve HTML,
JavaScript, or other client assets.

The web frontend of the hosted vvmux service is the maintained browser coordinator: it owns
the VVWS hello, the advertised Vivid WebSockets or WebTransport session, and attach/reattach. Over
a public tunnel leg it uses the `auth: "tunnel"` form above; the loopback development path may use
the bearer token form. Text-only clients send the same JSON hello and ignore the `vivid` block.
The retired vivido.js `connectVvmux` API is gone with its submodule; no client asset is served by
this gateway.
