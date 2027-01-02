# VVTUN/2 hosted WebSocket contract

This version trusts HAProxy as the public TLS endpoint. The edge-to-relay hop is protected by
local isolation or mutually authenticated TLS. It does not offer end-to-end TLS-exporter binding.
An active trusted edge can forward challenges: protecting the edge is part of the deployment
trust boundary. Do not weaken VVTUN/1 or silently negotiate down to it.

Control endpoint `/t/v2/control`, subprotocol `vvtun.v2`. Data endpoint `/t/v2/leg`, subprotocol
`vvtun.leg.v2`. JSON control messages are bounded to 64 KiB. Reject unknown fields/types/versions.
Challenge and initial status each have a five-second relay deadline (client wait ten seconds).
At most 128 unauthenticated connections. Existing VVTUN/1 open_leg, close_leg, ping/pong,
machine_status, going_away and leg ticket semantics apply with version 2 names; tickets are
random 32-byte one-use values bound to owner, control generation and a thirty-second expiry.
Tickets must be presented in-band on v2 data legs, not URLs, headers, or subprotocols.

A gateway that will not or cannot open a leg sends `{type:"leg_failed",leg_id,code}`. The relay
then drops that ticket and ends the waiting client stream at once, instead of waiting for the ticket
to expire. This holds for every kind of leg. Relays without mobile streams ignore the message and wait
for the expiry. Codes are `invalid_request`, `invalid_subprotocols`, `not_permitted`, `capacity`,
`ticket_rejected` and `transport_error`. A relay treats one it does not know like `transport_error`.
A `leg_failed` for a leg that is not waiting changes nothing else.

## Authentication

Relay sends `{type:"challenge",protocol:2,nonce,hostname}`. `hostname` now contains the canonical
public origin (retained field name for the control codec). Canonical origin: lowercase ASCII/IDNA
host, https scheme, no path/query/fragment/credentials, omit default 443; explicit nondefault port
is retained. Client fixtures may use loopback http and omit default 80; the deployed relay configuration
requires a canonical HTTPS public origin, including when HAProxy is on the same host. Client derives the expected
origin from its configured deployment and compares exactly before signing; no redirects allowed.

nonce is canonical unpadded base64url of 32 cryptographically random bytes. It also identifies
this authentication connection. The exact signed transcript is:

```
ASCII("vvmux tunnel auth v2\0") || nonce[32] ||
uint16_be(origin_utf8_length) || origin_utf8 || machine_public_key[32]
```

Machine ID is canonical unpadded base64url of the Ed25519 public key. Client sends
`{type:"auth",machine_id,signature}` with the 64-byte signature in canonical base64url. Relay
verifies against that public key before asking control for enrollment/tenant/lease authorization.
Challenge accepted once on its issuing connection. Replay on another connection has a different
nonce and fails. Relay returns `{type:"authed",protocol:2,server_version,reconnect_after_seconds:0}`;
client then sends bounded machine_status. Errors close the connection, without authentication
fallback. Existing enrolled identities are unchanged.

## Metadata commands

Relay sends `{type:"session_request",request_id,operation_id,owner,account,action,name?}`; account is the immutable
issuer#subject identity, and gateway applies its existing allow-account restrictions. Actions:
list, create, result. Request and operation IDs are 32 lowercase hexadecimal characters. The request ID correlates
one transport exchange; operation_id identifies a retained mutation across exchanges. owner is
the trusted tenant/user context, scoped separately from the allow-account identity. Name is validated by
existing session APIs, at most 128 bytes. At most four requests concurrently, each result at most
64 KiB. Gateway replies `{type:"session_result",request_id,result}` where result is either the
session directory response or `{error:"..."}` with bounded nonsecret error codes. Creation is
idempotent only within the documented process lifetime and retention window; unknown outcomes
require reconciliation. Duplicate IDs with different account/action/name are rejected.

Heartbeat interval 30 seconds, three misses close the connection. Reconnection uses existing
bounded jitter and never kills local session daemons. Saturated data legs cannot block metadata,
authentication renewal, cancellation, or heartbeats. See PRIVATE-API.md for authorization expiry.

## Mobile stream

Status: specified, not implemented yet. Until both sides implement it, no peer offers or selects
`vvtun.v2.mobile`, and everything above is the whole protocol.

A phone app controls the sessions of a machine through one stream. It carries the commands and
subscriptions of the [mobile contract](https://github.com/vivido-dev/vvmux_server/blob/HEAD/docs/mobile-architecture.md)
(`gvmux.mobile.v1`), with the meaning, guards and results described there. Terminal and Vivid media
stay on their own `vvws` and `vivid` legs, and a mobile stream never carries them.

### Negotiation

The offer is made in the WebSocket upgrade of the control connection, because both sides reject
fields, messages and capabilities they do not know.

| Gateway offers | Relay selects | Result |
| --- | --- | --- |
| `vvtun.v2` | `vvtun.v2` | As above, without mobile streams |
| `vvtun.v2.mobile`, `vvtun.v2` | `vvtun.v2` | The same. The relay is older, or mobile access is switched off |
| `vvtun.v2.mobile`, `vvtun.v2` | `vvtun.v2.mobile` | Mobile streams are possible |

A gateway makes the offer only while it has something that carries out mobile commands, and always
offers `vvtun.v2` as well. With any other selection, or none, it closes the connection.

`vvtun.v2.mobile` changes three things. Everything else, including the challenge, the signed
transcript and `protocol:2`, is the same:

- `machine_status` may list the capability `mobile-v1`. A machine without it gets no mobile stream.
- `open_leg` may have the kind `mobile`. It then has one more field, `rate`, described below.
- `leg_failed` may name a leg of that kind.

On `vvtun.v2` each of these is an error that closes the connection. A trusted edge that removes the
offer takes mobile access away and gains nothing. When mobile access is switched off, the relay closes
the mobile streams, mints no more admissions for them, and selects `vvtun.v2` on the next connection.
Terminal, Vivid and metadata traffic goes on.

### Opening

1. The app gets a one-use admission for the purpose `mobile` from the hosted service.
2. It connects to `/stream/mobile` with the subprotocol `vvmux.mobile.v1`. Browsers are not meant to
   come here: the relay answers a request that has an `Origin` with 403.
3. Its first message is the 32-byte ticket, in binary, within five seconds. It is never in a URL, a
   header or a subprotocol.
4. The relay consumes the ticket. It checks the purpose, owner, login, machine, route and tunnel
   generation, and sends `{type:"open_leg",leg_id,kind:"mobile",route,account,ticket,subprotocols:[],rate}`.
5. The gateway applies its account restrictions to `account`, as for every leg. It opens a data leg
   with that ticket, or sends `leg_failed`.
6. The gateway's first message on the leg is `hello`. The app waits for it before it sends anything.

An admission for another purpose does not open this endpoint, and a mobile admission opens no other.
Both are consumed by the attempt.

### Messages

Text messages are JSON objects with a `type`. Each binary message is one part of an answer. No message
is larger than 64 KiB, so a command has slightly less room than on the direct route, and the app
reports a longer one as `too_large` without sending it. An unknown `type`, a malformed message or a
broken rule about ids ends the stream with `invalid`. Unknown fields are ignored.

From the gateway:

- `{type:"hello",protocol:"gvmux.mobile.v1",features:[...],pin?}`. `features` are those of
  `/v1/capabilities`. `pin` is the certificate fingerprint of the machine's direct route, if it has
  one. It is a claim for the app to compare, and no permission.
- A part: `uint32_be(id) || flags || bytes`. Bit 0 of `flags` marks the last part, and the other bits
  are zero. The bytes of all parts of an answer, in order, are the JSON that the direct route would
  have sent. Parts of answers with different ids may alternate.
- `{type:"end",id,error}`. The request failed, or the subscription is over. `error` is a code of the
  mobile contract. Parts that came before it without a last one are discarded.

From the app:

- `{type:"request",id,command}`. Exactly one answer or `end` follows.
- `{type:"follow",id,command}`. Each view is one answer with this id, until an `end`.
- `{type:"ack",id}`. The app has taken the last view.
- `{type:"stop",id}`. The app is no longer interested. It gets an `end` with `stopped`, unless one is
  already on its way. An action that has started is not undone.

The app chooses ids from 1 to 4294967295. Each is larger than the one before and is used once.

Example: the answer `{"ok":true}` to request 7 is the binary message
`00 00 00 07 01 7b 22 6f 6b 22 3a 74 72 75 65 7d`.

### Flow and limits

- **One view at a time.** After a view, the gateway waits for its `ack` before it sends the next one of
  that subscription, and then sends the newest. Buffers between the two would otherwise hide that an
  app is slow. Without an `ack` within thirty seconds, the subscription ends with `unavailable`.
- **Small things first.** The gateway alternates between the parts of waiting answers, and sends an
  `end` and the answer to an action ahead of a view.
- **Pace.** `rate` is the number of bytes per second the gateway may send on this leg, at least 262144.
  It sends no faster, with at most one second's worth at once. The relay holds a mobile stream back
  when its tenant exceeds the bandwidth quota, and does not close it: a large view would fail again
  after each new connection.
- **Sizes.** An answer has at most 8 MiB and is complete within sixty seconds of its first part. An app
  closes the stream when a gateway exceeds this.
- **Counts.** A stream has at most eight requests and eight subscriptions at a time. One more of either
  ends with `unavailable`. A phone has one stream per machine, and it counts toward the leg limits of its
  route and its machine.
- **Workers.** A machine limits hosted commands on their own, so that they cannot keep out phones on the
  direct route.
- **Liveness.** Both hops use WebSocket pings every thirty seconds, and three misses close them.

Parts, queues and waiting requests of one stream never delay another stream, metadata, heartbeats or
the end of an authorization.

### Access

The stream is the grant of the mobile contract. It holds while the leg is open and `account` is
permitted. The gateway checks it when a command arrives, right before an action runs, and before each
part is sent. The relay closes both ends when the login, the account, the machine, the route or the
tunnel generation ends, within the limits of PRIVATE-API.md. Two streams never share ids,
subscriptions or results, also when they belong to the same account.

### Ending and failures

The relay passes the gateway's close code and reason on to the app. When it closes a stream by itself,
it uses the codes of the mobile contract:

| What happened | Close | Reason |
| --- | --- | --- |
| Ticket unknown, used, expired, for another purpose or another tunnel generation | 1008 | `denied` |
| Login, route or machine authorization ended | 1008 | `denied` |
| `leg_failed` with `not_permitted` | 1008 | `refused` |
| Any other `leg_failed`, no leg within thirty seconds, machine offline, tunnel lost, drain | 1013 | `unavailable` |
| Limit on streams reached | 1013 | `unavailable` |
| Malformed message | 1008 | `invalid` |
| Message above 64 KiB | 1009 | `too_large` |

When a stream ends, the outcome of every action without an answer is `unknown`. The app shows that and
reads the state again. **Neither the app, the relay nor the gateway repeats an action**, and nothing
is resumed: the app gets a new admission, waits for `hello`, and subscribes again for complete views.
After `denied` it does so only once it has checked its login. After `unavailable` it waits, starting at
one second and doubling up to thirty.

The end of a stream ends no session, and no other stream.

## Test vectors

Use deterministic Ed25519 test seed bytes 0..31, nonce bytes 32..63, origin
`https://vvmux.example`, and its derived public key. Generate and store transcript hex, public key,
and signature with the shared test fixture. Both implementations verify the vector. Negative
vectors change nonce, audience, public key, version domain, or origin length; all must fail.
