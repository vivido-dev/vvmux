# Frames between the gateway and the program for phones

`vvmux serve --connect URL --mobile-stdio` lets the program that started it serve phones over the
tunnel. That program is [vvmux_server](https://github.com/vivido-dev/vvmux_server). It carries out the
commands, and vvmux only relays messages. [VVTUN-2.md](../VVTUN-2.md#mobile-stream) says what the
messages mean. People use `vvmux_server up --connect`, which starts this gateway, and not this option.

A program finds out whether its vvmux has the option by looking for it in `vvmux serve --help`.

## Frames

Standard input and output carry frames, and nothing else. Messages for people go to standard error.

```
uint32_be(payload length) || uint8(kind) || uint32_be(stream) || payload
```

A payload has at most 64 KiB. A longer one, an unknown kind or a text that is not UTF-8 ends the gateway.

| Kind | From the gateway | From the program |
| --- | --- | --- |
| 1 status | The state of the gateway as JSON, on stream 0 | |
| 2 open | A phone has connected: `{"account":"issuer#subject","rate":1048576}` | |
| 3 text | A message of the phone | A message for the phone |
| 4 binary | | A message for the phone |
| 5 close | The phone is gone | `uint16_be(code) || reason`: end the stream |
| 6 taken | The phone's connection has taken one message | |

- **Streams** have numbers from 1 that are never used again while the gateway runs. Frames for a stream
  that has ended are ignored, because the two sides may notice the end at different times.
- **At most four messages wait.** The program sends no more than four texts and binaries of a stream
  that were not reported as taken. A stream that gets more ends with 1013 and `unavailable`. One `close` may
  always follow. So a phone that is slow holds up nobody else.
- **The program reads everything at once.** The gateway waits once 64 texts are in the pipe, for all
  phones together.
- **The end of its input ends the gateway**, within about two seconds. Sessions go on.

## Status

```json
{"state":"ready","machine_id":"…","origin":"https://vvmux.example"}
{"state":"connected","mobile":true}
{"state":"disconnected"}
```

`ready` comes once, before the first connection. `mobile` says whether the relay accepts phones. All
streams have ended before `disconnected`. The gateway then connects again by itself.

The gateway applies `--allow-account` before it opens a stream. The program must also check the account
again whenever it acts for the phone.
