# vvmux architecture

Windows TCP transports use the SDK's `Transport::from_tcp` adapter for bounded
readiness waits and cancellation. Named-pipe read deadlines cancel and await the
specific overlapped operation before releasing its buffer or event. A completion
that races the deadline retains its bytes, so polling cannot lose a partial VVMX
record or leave the kernel writing into reused storage.

## Held and synchronized timed playback

`timed-media-sync-v1` is negotiated independently on terminating hops. Removing a timed surface
from projection publishes an immediate control-plane hold. A bounded background worker pauses
and queries the physical clock before retiring its tracks; replacement slot activation waits
for that retirement. Abrupt loss retains the last physical observation as an estimate.
Downstream holds are translated to the owning inner surface, with local and downstream hold
reasons composed independently. VVMX version 23 also qualifies retained delivery results by bridge
instance and reports failed retained deliveries.

Synchronized PLAY admits buffering without starting the clock. Bootstrap output readiness permits
activation; target-picture readiness and audio prebuffer release physical playback together.
Activated tracks use their bounded channel credit rather than a cumulative GOP packet ceiling.
Neither withheld credit nor an elapsed media-write stopwatch proves session failure. vvssh remains
an authenticated carrier with independent control, realtime, and bulk transport health.

## Microphone uplink

`audio-input-v1` is separate from playback projection. Prepared pane-local `vvmic` helpers own
OS devices while the native foreground `OuterBridge` owns independently authenticated outer
uplink tracks. VVMX binary record kind 4 maps the current bridge instance plus the complete
producer/context/surface/track/generation tuple back to the inner presenter; no audio uses JSON or
the PTY. Queues are bounded and detach revokes channels without killing devices. Selection is
explicit in local Vivido, pinned independently of pane focus/visibility, and shown by the local
MIC label and remote receiving-pane indicator. See [setup](../vvmic/README.md) and the
[process overview](../docs/vvmux/architecture.md#microphone-input).

## Attached clients and the media presenter

The actor keeps a bounded map of attached clients (`MAX_ATTACHED_CLIENTS`) that share one view.
Everything describing what one terminal shows or has acknowledged lives on that client — its frame
numbering and acknowledgement window, its diff base, its tab-list click targets, its reported input
mode — so rendering is a per-client loop in which a client with a full backlog is skipped and
stays pending while every other client is served. Composition runs once per client, bounded by the
client limit, because the tab list sits at each terminal's own edge and transient UI is drawn only
for the client that owns it.

Non-timed image/raster tracks have per-client retained subscriptions, including on the presenter.
The SDK composes the incoming raster delta chain once; each subscriber has at most one retained
body per source outstanding and catches up from the latest complete state. Ingress allowance is
released independently of subscribers; only a successful outer delivery marks presentation.
Outgoing subscriber updates are full composed rasters, using each hop's negotiated compression.
Viewer projection acknowledgements, failed writes, full-frame requests, and reconnects affect
only that viewer. Read-only snapshot inspection cannot change the timed projection or its holds.

One client, the presenter, still owns live audio/video, all timed tracks, vector overlays, host
services, microphone routing, and Kitty transfers. Only its playback acknowledgements and feedback
can change that shared state. The role moves by explicit claim and stays vacant on detach.

Plain text measurements and retained-layout batches bypass queued media for their
surface and use the bounded outer host-service workers. Neither kind describes
a displayed scene, so waiting for media would unnecessarily stall layout.

Role changes reset the exclusive projection, but each client keeps its bridge and shared visuals.
`set_presenter` sends nothing to the promoted client and neither relayouts nor syncs, because an
attach must put `Attached` on the stream before any projection.

The layout display is derived, not reported: `general.window_size` picks columns and rows from the
clients that can type, and cell pixels come from the presenter. `layout_view` is the tab view whose
pane area the layout takes inside that display. Clients that attached with a view of their own can
leave the panes different room at the same size, so `smallest` and `largest` then compare pane areas
and the layout display is all pane area (`Hidden`).

A client's tab list decides where the shared layout starts on its terminal. `session/placement.rs`
holds that offset, and everything crossing between the two coordinate systems goes through it: the
composed cells and cursor, pointer cells and pixels, media nodes and overlay windows, and screenshot
crops. Automation pointer input names layout cells and is never moved. A client whose placement
changes while the layout does not (its own `cycle-tab-view`, or a resize that does not set the size)
forces a media sync, since no relayout would. Input from a client passes through
`begin_client_input`, which refuses read-only clients, records the current client for routing, and
assigns the owner of any transient UI the message opens. The owner is cleared once that UI closes.

## Session actor and pending work

The session actor is the single writer for terminal, layout, scene-projection, and automation
state. Events enter through a bounded synchronous channel and are admitted in receive order. Code
running on the actor must not perform device I/O, wait for media, join a thread, or wait for a PTY
write.

Media payloads use a dedicated bounded receiver, but that receiver is serviced in finite batches:
a live producer can refill a bounded channel while it is being drained, so exhaustion is not a
fairness boundary. Media/projection wakeups are dirty-bit coalesced, keeping at most one redundant
wake in the general actor queue until the actor observes the pending work. Detach, pane input,
delivery acknowledgements, and projection control therefore retain a scheduling turn under
continuous playback.

Video recovery remains pending from inner keyframe ingest through the foreground bridge's outer
delivery acknowledgement. The level-triggered recovery bit is edge-coalesced before crossing VVMX,
so media-only projection revisions cannot queue duplicate requests that arrive after the good
keyframe and force the producer to skip to the next GOP.

Linked audio is parked only while a replacement video keyframe has not been *accepted* yet.
Accepting one arms the catch-up floor that discards retired-epoch samples, which is what keeps them
out of the new physical audio clock, so the park is released there rather than on the outer
acknowledgement. It has to be: the outer relay publishes the replacement PLAY only once every
linked member has submitted pre-roll, so audio held for that acknowledgement holds the activation
the acknowledgement is waiting for. For the same reason the first record of a replacement
generation on an already-presented audio track — a seek's handoff — passes the gate outright.

Each media track starts with one record of flow allowance so recovery control can overtake at most
one stale packet. Its first completed outer delivery expands only that track to the bounded rolling
window declared by its immutable inflight-byte limit. In particular, linked audio can prebuffer and
absorb acknowledgement jitter without borrowing capacity from video or another producer. A seek's
replacement generation is re-granted that window on its handoff record instead, because the outer
delivery that would earn it cannot complete until the PLAY the prebuffer gates.

A paused timed outer track keeps one writer handoff outstanding before activation and forwards
within a finite 32-record bootstrap ceiling using the outer channel's authenticated credit.
Completion of the socket write admits the next packet; it does not wait for returned capacity or
a readiness query after every access unit. The background status observer checks output readiness
without blocking media assembly or delivery, and activation still requires the presenter's
authoritative output-ready milestone. This avoids multiplying SSH round trips by both the number
of chunks in an image and the decoder's reorder/threading delay in packets.

Ordinary timed audio/video packets update delivery and query status without advancing the virtual
scene projection. PLAY, PAUSE, EOS, recovery edges, track lifecycle, and retained image/raster
updates still advance it. This separation prevents a packet burst from placing hundreds of no-op
projection reconciliations ahead of the media records they describe.

An operation that cannot complete promptly follows the pending-work pattern:

1. Validate and admit the operation on the actor in receive order.
2. Reserve a key in the session-wide `pending_actor_work` set. The set is bounded by
   `MAX_PENDING_ACTOR_WORK`; exhaustion rejects new work instead of growing a queue.
3. Give only the blocking or computational portion to a named worker.
4. Return completion through a typed `ActorEvent`.
5. Release the pending key and apply any resulting mutation or reply on the actor.

`automation_input` is the reference implementation: PTY completion waits happen on a worker while
the actor continues servicing media delivery, rendering, client events, and unrelated automation.
Vivid queries, waits, device operations, and status work use the same pattern.
Workers must never mutate `SessionActor` state directly or write session replies themselves.

Agent launch uses the same pattern for fresh process-table probes. The actor admits and scopes the
request, but a bounded probe worker performs `/proc` and platform process inspection; the actor
never performs process I/O. Its typed result is revalidated against pane identity before launch.
Prompt submission uses the bounded PTY input path with a delayed-input queue: prompt bytes and the
later Enter are separate ordered writes, while the actor remains free to process unrelated work.

Alternate-screen reads are a bounded actor-owned state machine rather than a blocking transcript
scrape. Admission requires an idle detected agent, alternate-screen mode, mouse reporting, and no
copy mode. Upward wheel steps, stable-snapshot checks, overlap alignment, fixed-header-safe merges,
and viewport restoration advance on actor deadlines through the PTY queue. A read is capped at
1000 lines, the session admits at most eight concurrently, and each operation uses its frozen
admission snapshot so concurrent terminal changes cannot silently redefine its merge baseline.

Lifecycle state reports and session-only reports share one monotonic source sequence but have
different authority. `report-agent` may supersede screen classification until cleared or process
identity changes. `report-agent-session` stores only resumable native identity and never creates a
reported state, blocked message, or lifecycle transition. Broad inspection surfaces expose only
`session_present`; the session ID/path remain confined to exact-pane inspection.

Session shape is persisted by the same discipline every other actor-owned periodic job follows. A
payload-free dirty bit coalesces changes, a five-second debounce turns a burst into one write, and
the capture runs on the actor — it reads live state, so it must — while the serialization and the
filesystem write run on a named worker that reports back through an actor event. One write is in
flight at a time; a change arriving during one re-arms the debounce rather than being lost. Shutdown
writes inline, because there is no loop left to deliver a completion to.

Restore reuses the startup-layout path rather than reimplementing it: a snapshot embeds the layout
schema, is lowered by the same `lower`, and is applied by the same `apply_layout_plan`, so slot
pre-allocation, failed-leaf pruning, and float placement have one implementation. What a layout file
cannot describe — active tab, zoom, synchronized input, float position — rides alongside as extras
keyed by the pane slots that lowering assigns, and both are produced by a single capture walk so the
two orderings cannot drift. Pane IDs are assigned in layout-tree order and are therefore not stable
across a restart; agent names are the durable target.

Persisted pane history is a second, opt-in document beside the shape snapshot, keyed by the same
pane slots and written in the same pass so the two always describe one generation. It is stored as
styled runs — text plus a deduplicated style table — and never as a byte stream, because restoring it
must not re-run it: `Terminal::feed` turns bytes into events, and a persisted line can contain a
clipboard write, a device query, a graphics packet, or a media anchor. `Terminal::restore_history`
places cells directly and returns no events, so the parser never sees a byte that came from a file.
Hyperlinks, graphics placements, anchors, cursor position, and modes are dropped rather than
restored. Restored lines enter scrollback, never the viewport, which belongs to the newly spawned
program.

Native agent resume is armed at restore and fired on attach. Arming records the agent kind, the
reporting source, and the session reference; the command line is resolved only when the resume fires,
because the agent catalog is compiled from the plugin registry and reaches the actor by event after
it is constructed — there is nothing to resolve against at restore time, and resolving late also
means a provider disabled in between simply does not resume. The resume argument template lives in
the provider's manifest rather than in a table, so a plugin can declare its own. One conversation
resumes once: the reference is reserved across the whole restore, and a second pane naming it stays a
plain shell. The reporting source must own the agent kind, because a session reference becomes a
command line on the user's machine.

Firing waits for a client because a full-screen agent reads its terminal size as it starts, and the
restore geometry is a placeholder until the first attach. The restored pane's shell is identified
without a process scan — this session spawned it moments earlier with a shell it chose, so the
foreground-group check settles it and the actor never reads `/proc`. A restored name is applied only
once the agent is detected again, since the resume is typed at a shell and the agent's process
arrives afterwards, when process observation would otherwise clear it.

A snapshot is untrusted input. It is bounded before it is allocated, its schema is read before its
body, and anything unusable starts a fresh session rather than failing to start one. It is owner-only
and lives outside the config directory, because it records working directories and native agent
session identity.

A request names its pane by ID, by agent name, or not at all, and one function on the actor
reconciles all three: an explicit pane ID wins, then a live agent's name, then the focused pane for
the verbs that permit it. Naming both a pane and an agent is refused rather than resolved. Agent
names are held on the per-pane agent runtime rather than on the pane, so they are released by the
same process-observation paths that release reports, session identity, and metadata — a name cannot
outlive the agent it was given to, and cannot be inherited by whatever runs in that pane next. They
are deliberately outside the lifecycle snapshot: renaming an agent is a display change, and folding
it into the snapshot would advance the per-pane transition counter that `agent-prompt` reads as its
stall baseline.

The config watcher is the third worker that wakes the actor, after the PTY readers and the media
wakeup. It polls the config path, requires one further identical observation before acting so a
half-written file is never read, and treats a missing file as no change rather than a reset to
defaults. Its wake is a payload-free `ConfigChanged` coalesced through a dirty bit, exactly like
the media wakeup; the actor re-reads the file itself, so the watcher, `SIGUSR1`, and
`msg reload-config` converge on one parse-validate-apply path and a dropped wake costs nothing.

Reload adopts only what a live session can change. A parse or validation failure leaves the
running config untouched. `[media]` was moved into the running `VirtualVivid` at startup, so its
values are carried forward rather than swapped under live retained media and in-flight tracks.
`general.prefix` and `[keys.prefix]` belong to the client's prefix parser, so new values are stored
but reported as deferred. `[server]` belongs to a separate `vvmux serve` process, so the session
carries its old values forward and reports an edit as ignored. Changing `general.tab_view`, or
cycling the session's tab view, moves the tab bar or sidebar in or out of the pane area, so the
stored displays are re-normalized before anything derives geometry from them, followed by exactly
one `relayout` for the whole change. The pane area is not anchored at the origin: a top bar or left
sidebar offsets it, and every pane, float, and media rectangle derives from it.

Startup layouts are parsed and bounded in the foreground process before daemonization, then loaded
again by the server and lowered to pane-slot plans before the session actor starts. The actor
allocates every tab-local slot before spawning, substitutes owner-scoped pane IDs only after that,
and closes failed leaves out of the candidate tree; one owner's failed spawn cannot broaden cleanup
to another session that reused the same numeric IDs. Weighted startup constructors deliberately do
not enforce the placeholder 80x23 display's interactive minimums. The first real attach supplies
authoritative geometry and relayouts once; interactive splits continue to validate the live area.

Synchronized input is tab-owned actor state. Its target snapshot deliberately enumerates the tiled
tree and the complete floating layer rather than the visible projection, so zoomed and hidden live
shells remain members; panes in copy mode are filtered out. PTY writes are attempted across the
owned snapshot first and failures are reported only after iteration. Reporting may close a pane,
remove its tab, refocus, and relayout, so mutating lifecycle state inside the fan-out loop would
invalidate both the target set and its tab. Paste uses the same collect-then-report discipline and
builds bracketed payloads per pane because terminal modes are pane-local.

## Vivid 1.5 nested presenter and revision domains

The pane-facing virtual presenter and the outer presenter are different Vivid sessions. Virtual
scene/surface/track revisions, observation sequences, channel generations, record sequences,
raster bases, media IDs, epochs, flow maxima, and EOS state never cross the boundary as authority.
Every relay key contains the complete inner session, context, surface, and track identity.

What does cross is the *shape* of the media. The outer raster track mirrors the nested track's
compression and delta grant, so the relay re-encodes each frame with the outer track's own identity
and sends it compressed whenever that is the smaller of the two forms. Raster tracks never reach
PLAY, so their writers pace one record at a time only until the outer slot is activated; after that
the outer channel's byte and record flow is the sole bound. Both matter only when the outer
connection is forwarded, where a raw framebuffer per page turn and a presenter round trip per frame
are what a nested document reader actually pays.

The session actor separately
tracks a monotonic outer compatibility revision and apply sequence; the current foreground bridge
reports its own instance ID and local revision. Replacing a bridge cannot move compatibility state
backward or perturb pane-owned virtual revisions.

Private VVMX version 25 is a hard cutover. In addition to complete track identity and binary media,
it retains deterministic outer/rendered completion waits, stable tab-ID selection, correlated
diagnostics, PTY-write reports, and process-anchored recovery traces. Its binary media header carries complete track identity
and bounded binary render/media records,
pane-scoped sanitized media status and waits, bridge-instance correlation, and metadata-only media
traces. Host terminal focus, pixel mouse input, and focused-pane Kitty keyboard flags retain their
coordinate and mode semantics across the nested terminal boundary. Focus reaches only a pane whose
program enabled focus reporting. The frontend sends each input-mode change to the host. Between
input reads the parser needs the latest keyboard flags and coordinate mode, plus any intervening
Kitty reset. Keeping this state in one slot lets the IPC reader continue delivering media during
a blocking Windows console read. Media snapshots also preserve each inner track's live/timed mode
and whether the authoritative surface slot map currently activates it, so live raster/audio groups
are reactivated without inventing a PLAY transition. Applied projections report recreated retained
tracks explicitly, allowing the actor to rehydrate a fresh outer image/raster attachment even when
the preceding snapshot still described an older attachment as resident. The inner presenter
terminates raster delta chains into a retained latest framebuffer; restoration re-encodes those
composed pixels as a hop-local full frame, so an interactive canvas does not fall back to its old
pre-drawing full frame. Mixed VVMX versions are rejected with restart guidance.

Version 20 also carries an attachment-scoped Kitty graphics capability, without a wire change for
host probing. Native Unix clients trust exact `TERM=xterm-kitty` and `TERM=xterm-ghostty` hosts.
`TERM=vivido` and outer Vivid credentials select candidates for a standard Kitty query followed by
a primary device-attributes sentinel before attachment and alternate-screen entry. An `OK` reply
for the probe's image ID enables the capability; the sentinel ends the wait, capped at one second.
A restoring raw-mode guard protects every exit, typed-ahead bytes seed the normal input parser,
and a bounded one-shot reply filter continues across the deadline. Other hosts receive no probe;
nested vvmux, Windows and gateway clients keep the capability false. The terminal parser recognizes
bounded fragmented APC packets beside the Vivid marker scanner. Quiet Unicode virtual placements
keep their existing passthrough path, including omitted or zero `c,r` dimensions that the host
derives from the image's natural size. Continuations may omit the initial packet's `q=2`; the
session accepts them only within an admitted transfer from the same pane.
Standard direct RGB/RGBA cursor uploads are assembled into a
pane-local pixel cache, with 64 MiB charged process-wide before allocation, including incomplete
uploads. Placement requests crop those pixels locally, assign a fresh host ID, and produce quiet
virtual-image uploads plus placeholder cells at the pane cursor. Explicit application placement
IDs replace their previous host images; image and range/global deletes enumerate only that pane's
cursor images. Ordinary grid composition clips and hides the placeholders. This is a compatibility
translation with no general image layering or automatic graphics lifecycle/recovery implementation.
Per-pane image counts, per-image placement counts, and Unicode dimensions are bounded. Encoded
in-progress plus ready transfers remain accounted against the 64 MiB session bound.
Standard direct single-packet queries and unsupported-transport errors are answered in output-event
order, ahead of a following device-attributes sentinel. Cursor-upload acknowledgements follow
queue admission and carry application IDs, never host IDs. All replies use the producing pane's
bounded PTY input queue. Host uploads stay quiet, so no host replies need routing across panes.
Replies from one output batch are coalesced into bounded writes, keeping a query and its sentinel
together when possible. Before interpreting a graphics packet, preceding synchronized VT output
is flushed: a producer can await a graphics acknowledgement before sending ESU, and a buffered
clear or cursor move must precede the placement.
Completed packets are prepended to a forced-full screen render, and the foreground client
reassembles all VVMX render chunks before one queue admission, making upload-before-placeholder
ordering atomic. Leading graphics packets are written before synchronized-update brackets, with
only the repaint inside them, so uploads cannot exhaust the host update buffer. Placeholder cells
remain ordinary grid cells through composition and scrollback, but are blanked for incapable
attachments. Encoded transfer state is cleared whenever the physical client
detaches or the presenter changes and is never part of retained session state. Cursor source pixels
remain in the pane cache until explicitly deleted or the pane is removed; they are not automatically
replayed to a replacement presenter. A demoted capable
client receives a one-shot host-image reset before its next repaint; reset output survives frame
supersession and resynchronization. Capable clients also reset their alternate-screen image store
before teardown, leaving the primary screen's images intact. On Unix, PTY resize propagation includes
checked pixel dimensions; Windows accepts the same internal call and continues using ConPTY cells.
This is the sole scoped PTY media exception in vvmux and does not change the Vivid wire stack.

```text
Vyu → inner vvmux presenter → VVMX 31 → outer vvmux producer → Vivido
```


VVMX 27 binds native desktop document publications, replies and edits to the
foreground bridge instance. The hidden server retains the original SDK target
under the host request ID, with up to 64 revisions for each of 32 windows. Each
edit carries its full surface key, original editor and revision, and a sequence
number. The native client and server share a monotonic clock. Serialization,
IPC queueing and locking all consume the original one-second input lifetime.
Clearing an excerpt retires its revisions. Detach and session replacement retire
the attachment's grants and pending publications. Version 28 also carries the automation additions for pane lifecycle, paced mouse input, output observations and row-scoped text waits. Version 29 adds receiver-paced file transfers. Version 30 adds attachment-scoped terminal input. Version 31 adds tab moves, a client's own tab view, and the record that ends an event subscription. Both binaries must use VVMX 31.

### Foreground terminal input

With `[general] typed_input = true`, new native command panes can use a protected PTY owned by
the `vvssh` helper. A single writable native attachment obtains the outer typed grant for the
focused helper pane. The session actor checks the attachment, pane route generation, and sequence
before confirming admission to the pane's bounded queue. The helper owns the inner authenticated
session, drain, grant generation, and receipts. A focus change or detach retires the old route
and clears its held keys. Ordinary shell panes, unsupported helpers, and clients without the
outer profile use the legacy PTY path. Multiple writable attachments, copy mode, synchronized
input, and modal input use legacy input.

Version 21 also carries bounded overlay host requests/replies and native input events. The inner
presenter queues vector frames/assets as acknowledged media deliveries; retained rehydration
uploads assets before the latest frame and reshapes retained text on the new physical host.
Physical host services run on bounded request workers, with independent inner/outer layout and
scene identities. Clipboard, accessibility and typography are only offered inward when accepted
by that host. Pointer capture uses the interactive lane; its native pointer, key, text/IME,
geometry and focus events return to the owning pane. Kitty key messages retain the original bytes
alongside decoded physical keys so declined overlay input reaches the PTY unchanged.

Original vector presentation is distinct from media write completion. Before any
producer authenticates, the hidden server installs the SDK presentation route and
retains its opaque original receipts. VVMX 26 retains the 64-byte media header:
a separate nonzero correlation is valid only on vector frames. The foreground
bridge reserves a bounded external report, then returns `BridgePresentation`
metadata after a physical outcome or abandonment. No original grant or outer
credential crosses this boundary. The actor validates the presenter client,
bridge instance, complete source key and unique correlation before completing
that exact SDK receipt, whose writer/resume/channel/origin checks remain authoritative.
Write/flow ACKs retain their existing meaning and never resolve these originals.

The actor never waits for presentation credit. At most 64 forwarded copies and
64 pending source handoffs are retained; pending encoded bytes are bounded by
`media.ipc_queue_bytes`, with one newest unsent handoff per source. SDK copy credit
also enforces four per owner and 64 globally. Attempts pin the original occurrence
before queueing. Opaque occurrence comparison suppresses retained/live duplicates
without confusing equal numeric revisions after channel/owner replacement. Client
queues preserve per-source ordering and peer service under correlated pressure.
Attachment/source retirement abandons only the affected copies and replays current
retained content; stale outcomes cannot retarget a newer scene or bridge.

The actual macOS two-owner Metal probe now passes with the original assertions:
both scenes remain pending before explicit native display admission, closing one
owner preserves its same-ID peer, and the peer's repaint waits for its own frame.
This is headless native rendering/readback with explicit admission. Ordinary
AppKit mux windows, physical input/device transitions, document
forwarding and broader recovery/load distributions remain unqualified.
Actual mux original outcomes[^historical-1].
A second actual-mux probe qualifies two foreground replacements: graceful
`Ctrl+b d` detach/reattach, then SIGKILL of only the fixture-owned client followed
by explicit media claim. Both producers and the hidden server remain alive.
Each detached interval holds source receipts pending for 100 ms, and old image
callbacks cannot acknowledge the replacement's frame. Source/channel identities
and the compositor pane epoch remain stable while client/bridge instances change.
Native pixels follow the peer's window move by eight pixels, then another eight
after the other owner closes. Each new original scene waits for its exact native
frame admission. Metadata comes from the public, sanitized `list-clients` and
`inspect-media` commands; terminal contents and capabilities are never retained.
This is finite headless Metal qualification. At that checkpoint, documents, ordinary
AppKit mux windows, physical input/devices, leases/input-lane replacement and
sustained or arbitrary recovery/load remain open.
Actual mux replacement[^historical-2].
Input incarnation now crosses the process boundary independently from scene
presentation. The actor retains each SDK `OverlayInputEpoch` and assigns a
checked, monotonic, nonzero correlation to its complete source key. At most 64
entries are published with the authoritative projection. No SDK stamp or grant
is serialized. The foreground configures the gateway's external epoch table
before reconciliation; changed stamps retire only their physical window roles
and queued input. `take_overlay_input_with_epochs` returns the correlation bound
to that physical role, while the untagged drain is refused. Returned VVMX 26
input must match the current presenter, bridge and actor correlation, and
`relay_overlay_input_at_epoch` atomically checks the original SDK incarnation.
A lane change racing ahead of actor projection therefore still rejects old input.
Malformed/oversized tables fail closed; original write/display ACKs remain separate.

The real two-owner macOS Metal probe preserves source/channel IDs and the same
client/bridge through canonical lane generation 1→2. Old admitted-target pointer,
key and text are refused, while its same-ID peer keeps old-target pointer input.
Fresh display admission enables new input; one producer then disconnects and its
peer commits a real generic `UPDATE_NODE` and window move. The frozen old mux
still accepts `stale` text under the identical final assertion. These are finite
synthetic input/display checks, with no physical input or AppKit claim. Pane-side
lease creation returned `UNSUPPORTED_PROFILE` (3) at that checkpoint. The current pane presenter
accepts root-issued session leases as described below.
Actual mux input-lane evidence[^historical-3].
A further actual-mux probe uses only the two original revision-one scenes through
three focus changes and canonical input-lane replacement. Native host-produced
images refresh input eligibility without a producer repaint. Stale input is
rejected, peer old-target input progresses, and each fresh key/text batch is sent
once. Test-only physical source metadata prevents an identical old image from
being mistaken for the replacement role. An ordered read-only host observation
permits an already-current focused image to remain in use; it grants no display,
focus or input authority. Original outcomes stay exactly once. After source loss,
the peer's actual generic `UPDATE_NODE` and native window move still succeed.
The hidden server/client/bridge and original channels remain unchanged. This
adds development-only qualification; no production mux or IPC behavior changes.
Ordinary AppKit mux windows, leased source resume, documents and
broader recovery/load/physical/platform/device acceptance remain open.
Retained mux focus evidence[^historical-4].
The gateway now exposes a bounded external window-action admission primitive for
this process split. It retains the exact independent physical address while an
`ExternalActionClaim` awaits an original-server decision. The original SDK action
receipt remains on the server; only its non-authoritative owner-window barrier
and captured Center rectangle may cross IPC. At that API checkpoint, an adapter still needed to bind each
claim/reply to the current presenter client, bridge incarnation and unique request
correlation, preserve the original deadline, and retire queued or drained claims
on attachment loss. The gateway itself bounds admission waits, shares the existing
worker limits, and retires physical claims on source/session replacement.
The six socket regressions pass with real original SDK claims and same-ID peer
node updates, including a real unanswered ten-second claim hold with peer
updates and both input lanes live. Their decision handoff was in-process; production mux adoption was still open
at that API checkpoint, which used VVMX 25.
External action API evidence[^historical-5].

The actual macOS mux now forwards producer-requested Focus, Raise, Lower,
Center and Close through VVMX 26. The hidden server installs the SDK action route
before producer authentication and retains every original opaque request. Only
bounded request/barrier metadata and Q32.32 Center bounds cross IPC. Claims and
outcomes must match the current presenter client, bridge incarnation and request
ID. Attachment replacement retires the original scope; generic host replies cannot
complete a typed action. The aggregate inner window limit is 32, fitting one outer
owner. Admission shares the gateway's 16-global/four-per-owner workers and keeps
control/input/media polling live.

`OverlayActionRequest::remaining_lifetime` observes the original deadline even
after its one-shot claim. The foreground subtracts the entire claim round trip
from the server's remaining lifetime before `ExternalActionClaim::complete_before`;
the worker rechecks that deadline before dispatch. A delayed positive decision
cannot start a fresh lifetime. The real SDK socket regression rejects wrong
client/bridge/request, duplicate claims/replies and retired attachments, and proves
a same-ID peer can still perform a real `UPDATE_NODE` after owner loss.

The direct-versus-actual-mux Metal probe verifies all five actions with exact
native pixels. Focus raises the requested window and receives once-only key/text;
Raise and Lower change overlap while preserving focus. Center uses the original
pane bounds: mux-local `(55,23,16,16)` becomes physical `(56,24,16,16)`, while the
direct host centers at `(504,504,16,16)`. Close removes only the requested role
before its producer transport closes. Both scenes remain revision one with single
original outcomes through these actions; the surviving same-ID owner's subsequent
node update and yellow repaint succeed on the same client/bridge. The final probe
fails at physical Focus on the frozen pre-adoption mux, with its runtime live and
no keys sent, and passes on the new mux.

A copied-executable control exposed a fixture error: its generic node commit
missed a target-generation announcement and was rejected with code 15. The fixture
now consumes authenticated target announcements and replans only an aborted
generic commit once, following SDK `PaneSession`; keys, typed actions, vector media
and successful commits are never replayed. The copied executable passes after
this correction. Redacted diagnostics retain only error kind and presenter code.

This qualifies finite headless Metal checks with synthetic display/key/text events.
Already-claimed typed actions under foreground replacement, mixed saturation and broader
recovery still need native acceptance. Ordinary-window document editing, generic/font-only
routes, mux lease issuance/resume (`UNSUPPORTED_PROFILE`, code 3), ordinary AppKit
mux windows, physical focus/IME/secure input/accessibility/scanout, display-scale
and device transitions, other platforms/GPUs/devices and broader sustained/fault
matrices remain open. The fixture originally used private VVMX 26;
Vivid 1.5 wire/profile/registry and dependencies are unchanged.
Mux window-action evidence[^historical-6].

A queued window action now also passes actual-mux foreground replacement.
Only the fixture-owned client is stopped with SIGSTOP. Public server diagnostics
prove one original Center is pending and unclaimed while its same-ID peer commits
a real node update. SIGKILL and explicit reattachment retire that request; it is
refused, both revision-one scenes replay without repaint, and the old Center does
not move the replacement window. A fresh Center then succeeds with the original
pane geometry. Source/channel identities and the hidden server/producer survive;
after owner loss the peer commits another real node update and native repaint.
The six mux probes and three-route Metal winding regression pass. This qualifies
that queued, unclaimed abrupt-loss case only. Already-claimed RPCs during
replacement, mixed saturation and ordinary AppKit/physical/platform/device gates
remain explicit. No additional feature work is included in this qualification.
Queued action replacement evidence[^historical-7].

In the ordinary macOS compositor window, four trials held a server-confirmed
claimed Center while an independent producer committed another scene. Graceful
detach and forced frontend termination retired the request in every trial. The
same source identities returned under a new bridge, the green window retained
its original position and a fresh Center moved it. The socket regression also
binds a replacement after a claim for each of Focus, Raise, Lower, Center and
Close. Late successes cannot advance the old window revision or resolve a
same-ID peer's pending request. The test then completes the peer's fresh Center.


The earlier negative probe and API-only checkpoint remain historical evidence:
Receipt gap[^historical-8],
External outcome API[^historical-9].

### Pane session leases

The hidden server authenticates pane controllers against the pane root. An authenticated controller
can reserve capacity for up to four child sessions and request up to ten seconds of disconnect grace.
The controller session, context and lease ID identify an issuance. Activation matches the independent
verifier, and resume checks the child's own prior session, generation and proof. A child does not
receive further delegation capacity. Closing the controller retires its children. A replaced
foreground attachment changes only the physical renderer connection. Resumed source sessions must
adopt retained handles and establish a fresh media channel and input lane.

This uses existing Vivid 1.5 control records, with all authentication confined to the hidden server
and pane producers. Foreground delivery, action and document correlations use the private attachment protocol. Restart
an existing hidden server after installing the updated binary to enable wire lease issuance. A native
macOS Metal check with two same-ID owners covered clean detach, abrupt replacement, source resume
and owner-scoped revocation during an outstanding action.

## Plugin boundary

The stable extension contract lives in the separate `vvmux-plugin-api` workspace crate and is
independently versioned from private VVMX. Strict manifests and self-contained action schemas are
validated before registry mutation or execution. Native plugins use bounded length-prefixed JSON;
component plugins use the WIT world shipped by that crate. Language SDKs never encode VVMX.

Plugin process and schema work belongs outside the session actor. Only resolved, bounded commands
may mutate session state, and the actor remains its sole writer. Exact argv PTY spawning keeps
manifest commands out of shell parsing. Native plugins are trusted same-user code; only WebAssembly
Components receive a sandbox claim. Plugin media continues through the existing pane-scoped Vivid
capability path and never through terminal bytes.

The session owns its collision-resistant instance identity independently of plugin enablement. When
`plugins.enabled` is false, it starts neither a plugin supervisor nor a registry watcher; disabling
plugins in a live session immediately removes the supervisor from the actor's acceptance path,
cancels its jobs, revokes runtime identities, and stops its watcher. Enabling plugins creates those
workers without replacing the session identity. The disabled and no-package paths therefore add no
plugin-originated actor wakeups.

When enabled, each session owns one bounded plugin supervisor outside the actor. Catalog and
capability discovery come from that supervisor's applied registry snapshot, carry its generation,
and include only actions currently invocable in the exact target session. Native services and
Components receive an exact session/plugin-instance identity and a short-lived broker token through
their scrubbed environment; the token is revoked when that runtime stops and is never an argv value
or protocol payload. Native protocol handlers may issue correlated `host_call` replies. One-shot
actions receive no broker token and expose no typed host-call transport. The supervisor validates a
live service or Component token, and the actor lowers both automation and broker requests through
typed `SessionCommand`/`CallerContext` authorization before serving `session.inspect`,
`pane.get_text`, or `pane.input`. Native code remains trusted because it can bypass this broker as
the same OS user.

The same validated registry snapshot compiles a bounded agent catalog from installed
manifest-version-2 providers. vvmux embeds none of its own: an empty registry compiles an empty
catalog, and every provider — including the first-party ones — is an ordinary installed package.
The supervisor publishes the immutable catalog and its generation to the actor, which shares it
with the process detector and uses it for screen/OSC evaluation. Catalog replacement invalidates
process caches and clears only reports whose provider identity or manifest fingerprint
disappeared. The global plugin kill switch also removes this catalog.

Agent lifecycle adapters are the same data. A manifest's `[[integrations]]` declares an agent's
config directory (with the environment override the agent itself honors), the files to place
there, and the registrations — a JSON hook merge or a TOML boolean flag — that make the agent run
them. One generic engine performs exactly those edits, and it runs in the CLI process only: it
writes into `$HOME` behind the ordinary install approval, and the session actor has no part in it
and gains no capability for it. Ownership is two markers in each managed file's first lines, so a
path holding anything else is refused rather than replaced, writes are atomic replaces of
owner-only temporaries, and each JSON file is rewritten once with foreign entries preserved. An
absent config directory is a skip; an adapter failure is reported and never rolls back a package
commit, and a foreign file never blocks a package removal. The `integration.write` permission
gates the whole table and flows through the existing approval delta, so a package that gains an
adapter in an update has to be confirmed again.

Manifest PTY panes are resolved by the supervisor, then lowered as exact-argv `pane.create` commands
through the same actor service. The actor attaches complete session/plugin-instance/package
generation ownership before spawn and alone commits split, float, or tab placement. Sync keyboard
and paste share the manifest opt-in predicate. `media.produce` gates issuance of the existing
pane-scoped Vivid capability; held exit revokes it before displaying a core diagnostic. Generation
change, disable, removal, kill switch, and shutdown reuse the ordinary pane close path, so teardown
never matches only a numeric pane ID.

The actor also owns the monotonic plugin-event sequence and a bounded metadata-only replay journal.
Screen, layout, focus, configuration, and media revisions coalesce at the existing render boundary;
pane and plugin lifecycle entries remain individually ordered. Persistent VVMX subscribers use a
dedicated bounded writer and consume neither automation-waiter nor job slots. The actor only uses
`try_send` toward subscribers and the supervisor, so a stalled client or runtime cannot delay PTY,
render, or media work; overflow becomes an explicit sequence gap. A subscription the server ends
closes with `SubscriptionEnded` and a reason, written after the events already queued for it within
one bounded wait; `msg subscribe` streams survive the plugin system being turned off, and only
subscriptions that belong to it end then. The supervisor permission-checks
manifest hooks, activates `session` runtimes, and dispatches native protocol events or Component
`on-event` calls on bounded per-plugin workers. Broker-triggered mutations retain correlation and
causation identity, hooks exclude self-caused events by default, and dispatch stops at depth eight.

The Rust SDK owns the guest-side WIT bindings used to build `wasm32-wasip2` Components. Component
invocations reset a private log accumulator before entering guest code; host log imports sanitize
line breaks, serialize bounded JSON entries, and retain explicit truncation metadata with detached
jobs instead of writing guest-controlled text directly to the host's stderr. Component storage,
cache, config, and data paths use independent plugin-ID-derived components. Cache deserialization
requires the complete engine/host/artifact key and serialized payload digest; a mismatch recompiles
the pinned source artifact.

The inner presenter accepts Control and Track only, verifies root and channel authentication,
consumes marker-v3 anchors, and grants cumulative flow per track. The outer producer allocates all
of its own identities and re-encodes portable media headers. Per-track bridge queues are
independently bounded and scheduled fairly; no media writer runs on the session actor.

Session-client VVMX output is admitted without blocking into an ordered per-connection writer
queue, bounded to 128 MiB (including the in-flight write) and 1,024 chunks. Saturation or a
partial record write cancels that connection; subsequent records cannot reuse the damaged
stream. A successful actor send means queue admission, not delivery. Bridge shutdown cancels
client IPC and outer SDK control/carrier I/O before joining the worker. Custom blocking
connection factories provide route cancellation through `ConnectionFactory::cancel`.

Bridge ingress admits only source tuples from the current authoritative snapshot. In addition
to the per-track bound, it limits queued payload capacity to 64 MiB, 4,096 chunks, and 1,024
sources. Snapshot replacement removes retired source queues. Pending rejected-delivery IDs
are capped at 4,096; exceeding that bound cancels the route so recovery cannot grow without
limit. The VVWS adapter retains structured server messages as bounded JSON and charges their
allocated encoded capacity; binary render/media retain their direct path and capacity charge.
Its client writer uses the same binary microphone encoder as the native client.

Each outer track has its own blocking writer. Timed pre-roll completion reports a successful
socket write; the background readiness observer separately gates ACTIVATE_TRACK on actual
decoded output. The outer channel's normal bounded flow window applies throughout. Linked audio
can stay buffered at device rate
without sharing a blocking write, decoder wait, or acknowledgement round trip with video. EOS is
queued behind all earlier records for the same track.

The `serve` Vivid WebSocket adapter splits writes at the Vivid web profile's 64 KiB
message ceiling, including image bodies that occupy a single larger Vivid record.
Each write completes after its bounded message is sent, preserving byte order and
backpressure. Local and hosted Vivid sockets use the same receive ceiling.
Terminal output on VVWS is also a byte stream and uses bounded 64 KiB binary messages;
the larger local IPC render chunks must not become oversized hosted WebSocket messages.

## Remote playback policy and position feedback

Every Vivid-enabled pane receives `VIVID_AUDIO_FALLBACK=deny` along with its freshly scoped
endpoint and root secret. This policy survives persistent sessions and reattach; it does not
inherit the attaching client's outer credentials or depend on `VIVID_REMOTE` surviving scrubbing.
A producer can explicitly opt into local-device fallback with `VIVID_AUDIO_FALLBACK=allow`.

The presenting client forwards gateway `BridgePosition` observations to the daemon. The session
actor admits them only from the active client and current bridge instance, then the SDK virtual
presenter checks complete source ownership, decoder generation and playback request. Inner
TRACK_STATUS thus reports physical clock/picture observations rather than media admission.

## Historical artifact availability

Only the recorded descriptions were available for the following results on 2026-11-27. The original artifacts were absent from the checkout, reachable project commits and local snapshots inspected.

[^historical-1]: `2026-11-15-sdk-vector-mux-original-outcomes-macos.json`
[^historical-2]: `2026-11-15-sdk-vector-mux-replacement-macos.json`
[^historical-3]: `2026-11-15-sdk-vector-mux-input-lane-macos.json`
[^historical-4]: `2026-11-15-sdk-vector-mux-static-focus-macos.json`
[^historical-5]: `2026-11-15-sdk-vector-external-actions-macos.json`
[^historical-6]: `2026-11-15-sdk-vector-mux-window-actions-macos.json`
[^historical-7]: `2026-11-15-sdk-vector-mux-pending-action-macos.json`
[^historical-8]: `2026-11-15-sdk-vector-mux-receipt-gap-macos.json`
[^historical-9]: `2026-11-15-sdk-vector-external-outcomes-macos.json`


### Terminating file transfers

A writable local foreground advertises file transfer only after its physical presenter accepts
`file-drop-v1` and `file-drop-withdraw-v1` profiles. The hidden server then enables inner
producer negotiation. A pane-wide grant follows focus for new offers. Switching to an
unbound pane withdraws the physical binding. A copy accepted before the focus change stays
with its original receiver. Replacing or detaching the foreground retires that attachment's
transfers.

VVMX 29 carries a validated basename, declared length and owner descriptor, then one 16 KiB
chunk per server request. Each attachment admits four transfers of up to one MiB each, with
one pending transfer per original producer. Both Vivid sessions have their own grants, credit
and result correlation. Only the inner receiver supplies the successful final basename.
