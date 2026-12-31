# Iris protocol, version 1

One WebSocket connection carries a session between a **host** (the machine being
controlled) and a **client**.

- **Text messages** are JSON control messages (`iris_proto::protocol::ControlMessage`).
- **Binary messages** are media and high-rate input (`iris_proto::frame::BinaryFrame`).

Each WebSocket message holds exactly one control message or frame. Frames can also take an optional
[QUIC connection](#quic-media).

## Control messages

Every message is an object with a snake_case `type`:

```json
{"type": "select_display", "display_id": "d1"}
```

Byte fields (keys, nonces, signatures, hashes, PNG data) are standard padded base64.
Unknown fields are ignored. An unknown `type` or a missing field is an error.
`*_ts_us` and `timestamp_us` are microseconds on the sender's own clock, so values
from the two peers cannot be compared directly.

| Group | Client → host | Host → client | Either way |
| --- | --- | --- | --- |
| Session | `client_hello`, `auth_response`, `pair_request` | `server_hello`, `auth_challenge`, `pair_decision`, `auth_result` | |
| Displays | `select_display`, `set_follow_mode`, `set_show_host_cursor`, `request_keyframe`, `set_video_codec`, `set_media_transport` | `display_list`, `display_changed`, `cursor_shape` | |
| Input | `set_input_mode`, `input_event` | | |
| Clipboard | | | `clipboard_update` |
| Audio | `set_host_audio_mute` | | |
| Secure desktop | `send_sas`, `wake_display` | `desktop_state_changed` | |
| Telemetry | `ping` | `pong`, `stream_stats` | |
| [Cameras](#camera-and-microphone-monitor) | `start_camera_monitor`, `set_camera_monitor` | `cameras`, `error` | |

## Handshake and pairing

```text
client                                  host
  | client_hello  ----------------------> |
  | <----------------------  server_hello |
  | <--------------------  auth_challenge |  fresh random 32-byte nonce
  | auth_response  ---------------------> |  Ed25519 signature
  | <-----------------------  auth_result |  accepted | pairing_required | rejected
  |                                       |
  |        only after pairing_required    |
  | pair_request  ----------------------> |  host asks its user
  | <----------------------  pair_decision|
  | <-----------------------  auth_result |  accepted | rejected
```

Both hellos carry `protocol_version`, `public_key`, `device_name` and `capabilities`.
A peer that receives a different `protocol_version` closes the connection.

`server_hello` may also carry `addresses`, a list of `host:port` strings: the IPv4 addresses of
the host's network interfaces, those of the LAN before those of Tailscale. The client saves them once
it is accepted, and tries them when the host stops answering where it was. They prove nothing, so
the client still checks the certificate wherever they lead. Hosts leave the field out when they have
nothing to list, as do versions before 0.1.18.

It may carry `mac_addresses` too, a list of strings such as `AA:BB:CC:DD:EE:FF`: the hardware addresses
of the host's network adapters. The client saves them once it is accepted, and wakes the host with
them over Wake-on-LAN: a UDP broadcast to port 9 of six `FF` bytes and 16 times the address. Hosts
that have none to tell, and older versions, leave the field out.

The client signs these bytes, concatenated:

```text
"iris-auth-v1" (12 bytes) || host public key (32) || nonce (32)
```

The host verifies the signature with the key from `client_hello` before anything else:

- Invalid signature: `rejected`, then close.
- Valid signature from a paired key: `accepted`. This message also carries `session_token`,
  which authorizes [file transfer](#file-transfer) and [QUIC](#quic-media). The other statuses leave the field out.
- Valid signature from an unknown key: `pairing_required`. The client may then send
  `pair_request`. The host shows its user the client's name and device ID. If the user
  accepts, the host stores the client's full public key.
- Valid signature from a key that the user has blocked: `rejected`, without asking the user.

A `rejected` can carry `reason`, a text for the client's user. The host sends one when nobody could
be asked about a `pair_request`.

A host whose user disconnects a client answers that client with `rejected` for the next 10 seconds,
even though it stays paired, so that it doesn't reconnect by itself.

The host uses a new nonce for every connection. Until it has sent `accepted`, it must
ignore everything except the handshake messages above, including binary frames.

### Device ID

The ID people compare is the first 80 bits of `SHA-256(public key)` in base32, grouped
as `XXXX-XXXX-XXXX-XXXX`. It is for display only: stored trust uses the full key.
`device_name` is chosen by the peer and proves nothing.

### What this does not cover

The handshake proves the client's identity to the host. It does not prove the host's
identity to the client, and it does not encrypt. The transport must provide both, for
example TLS with the host's certificate pinned by the client.

### Capabilities

`capabilities` is an integer bit set. A feature is usable when both peers set its bit.
Unknown bits are ignored.

| Bit | Name |
| --- | --- |
| 0 | `GAME_MODE` |
| 1 | `MULTI_MONITOR` |
| 2 | `AUTO_FOLLOW` |
| 3 | `CLIPBOARD` |
| 4 | `FILE_TRANSFER` (over HTTP, see [File transfer](#file-transfer)) |
| 5 | `REMOTE_UNLOCK_SAS` |
| 6 | `FULL_HOTKEY_CAPTURE` |
| 7 | `HW_ENCODE` |
| 8 | `AUTO_GAME_MODE` (see [Automatic game mode](#automatic-game-mode)) |
| 9 | `AUDIO` (see [Audio](#audio)) |
| 10 | `HOST_AUDIO_MUTE` |
| 11 | `HOST_CURSOR` (see [Host cursor](#host-cursor)) |
| 12 | `CURSOR_SHAPE` (see [Cursor shape](#cursor-shape)) |
| 13 | `HEVC` (see [Video codec](#video-codec)) |
| 14 | `QUIC_MEDIA` (see [QUIC media](#quic-media)) |
| 15 | `STREAM_QUALITY` (see [Stream quality](#stream-quality)) |
| 16 | `KEEP_AWAKE` (see [Keeping the host awake](#keeping-the-host-awake)) |
| 17 | `GAMEPAD` (see [Gamepads](#gamepads)) |
| 18 | `TARGET_FPS` (see [Frame rate](#frame-rate)) |
| 19 | `HOST_ACTIONS` (see [Host actions](#host-actions)) |
| 20 | `PRIVACY_SCREEN` (see [Privacy screen](#privacy-screen)) |
| 21 | `MATCH_RESOLUTION` (see [Matching the client's resolution](#matching-the-clients-resolution)) |
| 22 | `MIC` (see [Microphone](#microphone)) |
| 23 | `MIC_VIRTUAL_DEVICE` (see [Microphone](#microphone)) |
| 24 | `CAMERA_MONITOR` (see [Camera and microphone monitor](#camera-and-microphone-monitor)) |
| 25 | `BITRATE_LIMIT` (see [Bitrate limit](#bitrate-limit)) |
| 26 | `REMOTE_CONTROL` (see [Remote control](#remote-control)) |

## Binary frames

Integers are big-endian. The first byte is the frame type. "Rest" runs to the end of the
WebSocket message, QUIC stream or datagram.

| Type | Frame | Layout after the type byte |
| --- | --- | --- |
| `0x01` | Video, H.264 or HEVC NAL units in Annex B format | `flags: u8`, `timestamp_us: u64`, `display_gen: u32`, data: rest |
| `0x02` | [Audio](#audio), host → client | `timestamp_us: u64`, data: rest |
| `0x03` | [Microphone](#microphone), client → host | PCM: rest |
| `0x04` | Relative mouse move | `dx: i32`, `dy: i32` |
| `0x05` | Raw key | `hid_usage: u16`, `down: u8` (0 or 1) |
| `0x06` | [Gamepad](#gamepads), client → host | `index: u8`, `buttons: u16`, `left_trigger: u8`, `right_trigger: u8`, `lx: i16`, `ly: i16`, `rx: i16`, `ry: i16` |
| `0x07` | [Gamepad rumble](#gamepads), host → client | `index: u8`, `low_freq: u16`, `high_freq: u16` |
| `0x09` | [Camera picture](#camera-and-microphone-monitor), host → client | `index: u8`, JPEG: rest |
| `0x0A` | [Host microphone](#camera-and-microphone-monitor), host → client | PCM: rest |

Video flag bit 0 marks a keyframe. Bit 1 marks HEVC; without it, the frame is H.264. The other bits
must be zero.

Decoders reject unknown types, short headers, reserved flag bits, other `down` values, and
extra bytes after the fixed-size frames `0x04` to `0x07`.

## QUIC media

A client can attach one QUIC connection to its session. It then carries the binary frames, and the
WebSocket everything else. Hosts that set `QUIC_MEDIA` listen on the UDP port with the same number
as the TCP one. A host that can't have that port leaves the bit out.

1. The client connects with ALPN `iris-media-1`. The host presents the same certificate as on TCP,
   and the client must check that.
2. The client opens a bidirectional stream, sends the `session_token` from `accepted` as it is, and
   finishes the stream. It has 5 seconds for all of this.
3. The host answers `ok` and finishes the stream too. If no session has the token, it closes the
   connection with error code 1.

A new connection replaces the one before. Attaching and detaching both start a new generation, so
that the video goes on with a keyframe on the other transport. Clients drop video of older
generations, which can still arrive on the transport before.

| Frame | Sent as |
| --- | --- |
| Video | A unidirectional stream for each frame, opened in the order of the frames |
| Audio | A datagram, or a unidirectional stream if it is too large for one. PCM always is |
| Relative mouse move | A datagram, or a unidirectional stream |
| Microphone | Datagrams of up to 10 ms each. Hosts also take a unidirectional stream |
| Gamepad | A datagram. Hosts also take a unidirectional stream |
| Gamepad rumble | A datagram. When both motors stop, also the WebSocket |
| Raw key | The WebSocket, because nothing makes up for a lost key. Hosts also take it over QUIC |

Clients read all streams at the same time. Each picture builds on the one before, so they decode
video in the order of the stream IDs, except that a keyframe doesn't wait for earlier streams and
makes those obsolete. Sound never waits for video.

The host takes the acknowledgement of a stream for the arrival of its picture, and lowers the bitrate
when pictures arrive late. It therefore asks for acknowledgements within 2 ms, with QUIC's
acknowledgement frequency extension. When the picture stops changing, the host sends it again until it
is sharp, so a video frame can show the same as the one before.

`set_media_transport` has a `transport`, `tcp` or `quic`. With `tcp`, the host closes the QUIC
connection. `quic` changes nothing, because attaching is enough. Clients send it only to hosts that
set `QUIC_MEDIA`.

When the QUIC connection ends for any reason, the host goes on over the WebSocket at once. Both
peers send keepalives, and clients should set an idle timeout of a few seconds: until it has passed,
a network that starts to drop UDP freezes the picture.

## Input modes

The client picks a mode with `set_input_mode`. Sessions start in `desktop`.
Each `input_event` wraps an `event` object with its own `kind`.

| | `desktop` | `game` |
| --- | --- | --- |
| Pointer | `mouse_move_abs` | `mouse_move_rel` or frame `0x04` |
| Keyboard | `key_sym`, `text_input`, `raw_key` or frame `0x05` | `raw_key` or frame `0x05` |
| Both modes | `mouse_button`, `mouse_scroll`, `release_all_keys` | same |

- `mouse_move_abs` has `x` and `y` from 0.0 to 1.0 across the streamed display, so it does
  not depend on video scaling. The host clamps out-of-range values.
- `mouse_scroll` counts wheel notches and may be fractional. Positive is right and up.
- `key_sym` is an X11 keysym: the symbol the client's layout produced.
- `raw_key` is a USB HID page 0x07 usage: the physical key. The host's layout decides what
  it types. In `desktop` mode, clients send it while they capture all hotkeys, so that
  shortcuts such as Alt+Tab reach the host.
- Clients should use the binary frames for high-rate game input; the JSON forms mean the same.

Clients send `release_all_keys` when they lose focus or change mode. The host also releases
all held keys and buttons when the mode changes or the connection ends.

The host's user can turn off input, the clipboard, sound and file transfer for a session at any
time, and on again. The host then ignores or leaves out the messages in question without telling the
client; file requests get `403`, and transfers that are running break off.

### Gamepads

Hosts that can make virtual Xbox 360 gamepads set `GAMEPAD`. Older hosts don't know the frame and
hang up, so clients send it only to those. On Windows it takes the
[ViGEmBus](https://github.com/nefarius/ViGEmBus) driver; the host looks for it at every connection.

Frame `0x06` has everything that is held on one gamepad, in both input modes. `index` is 0 to 3;
hosts ignore others. The first frame for an index plugs that gamepad in, and it stays until the
session ends. Triggers go from 0 to 255. Sticks go from -32768 to 32767, and positive is right and
**up**. `buttons` has the bits of XInput:

| Bit | Button | Bit | Button |
| --- | --- | --- | --- |
| `0x0001` | D-pad up | `0x0100` | Left shoulder |
| `0x0002` | D-pad down | `0x0200` | Right shoulder |
| `0x0004` | D-pad left | `0x0400` | Guide |
| `0x0008` | D-pad right | `0x1000` | A |
| `0x0010` | Start | `0x2000` | B |
| `0x0020` | Back | `0x4000` | X |
| `0x0040` | Left stick pressed | `0x8000` | Y |
| `0x0080` | Right stick pressed | | |

Datagrams can get lost or arrive out of order. So clients send a frame when something changes, repeat
it about every 100 ms while anything is held, and also repeat the first few with nothing held. A
gamepad that nobody touches sends nothing. Clients let go of everything when they lose focus.

Frame `0x07` has the speed of the motors from now on, 0 to 65535: `low_freq` for the heavy one and
`high_freq` for the light one. Clients stop both when they lose focus or the connection.

### Automatic game mode

`mouse_grab_changed` has a boolean `grabbed`: whether a game on the host has taken the mouse for
itself. The host sends it only to clients that set `AUTO_GAME_MODE`, and only when it changes. A
session starts with `grabbed` false, so if a game already has the mouse, the host says so shortly
after `accepted`.

The mouse counts as grabbed while either is true:

- The cursor is confined to a part of the desktop.
- The cursor is hidden and the active window covers a display. A hidden cursor alone doesn't
  count, because many programs hide it while the user types.

It has to be grabbed for 150 ms or released for 80 ms before the host reports the change.

The message changes nothing on the host. A client that wants to follow it sends `set_input_mode`.

## Displays and follow mode

After `accepted`, the host sends `display_list`, and sends it again when displays are added,
removed or rearranged. `x` and `y` place a display on the host's virtual desktop and may be
negative.

`select_display` picks the display to stream. `set_follow_mode` lets the host switch by itself:

| Mode | The stream follows |
| --- | --- |
| `off` | Nothing; only `select_display` switches. This is the default. |
| `cursor` | The display with the mouse cursor |
| `active_window` | The display with the focused window |
| `both` | Whichever of the two changed last |

The cursor or window has to stay on another display for 120 ms to count, so grazing the edge
between two does nothing.

A `select_display` sent while following takes effect at once, and following continues from there.

Whenever the streamed display or its geometry changes, for any reason, the host:

1. increments `display_gen`;
2. sends `display_changed` with the new display;
3. starts the new generation with a keyframe.

A client whose decoder cannot continue sends `request_keyframe`, and the host starts a new
generation in the same way. Clients should wait at least a second before they ask again.

`mouse_move_abs` repeats the `display_gen` of the frame the user was looking at. The host
drops moves from older generations, so they cannot land on the wrong display.

### Video codec

Sessions start with H.264. `set_video_codec` has a `codec`, `h264` or `hevc`, that the client would
like from now on. The host ignores `av1`. Older hosts don't know the message and hang up, so clients
send it only to hosts that set `HEVC`, which those do that have a hardware encoder for it. Clients set it if they can decode it.

A new choice starts a new generation. If the host can't encode HEVC after all, it goes back to H.264
by itself, which may also happen in the middle of a generation, and stays there until the client
chooses again. The codec changes only at a keyframe. Clients go by bit 1 of each video frame's
flags, not by what they asked for.

### Stream quality

`set_stream_quality` has a `quality`: how much of the display's resolution the video keeps from now
on. Sessions start with `balanced`. Older hosts don't know the message and hang up, so clients send
it only to hosts that set `STREAM_QUALITY`. It applies only to the session that sent it, and stays on
across display switches.

| `quality` | macOS | Windows |
| --- | --- | --- |
| `balanced` | One pixel for each point, up to 2560x1600 | Up to 2560x1440 |
| `sharp` | Every pixel, up to 3200x2000 | Up to 3200x1800 |
| `native` | Every pixel, up to 4096x2304 | Every pixel, up to 4096x2304 |

The limits are for the number of pixels, so the shape of the display stays, and no side is longer than
4096. The video is never scaled up. Windows hosts scale only on a GPU that also encodes. Others always
stream as with `native`.

A new choice starts a new generation. `display_changed` still has the size of the display, so clients
take the size of the video from the video itself.

### Frame rate

`set_target_fps` has an `fps`: the most pictures a second that the host sends from now on, `30`, `60`,
`90` or `120`, or `0` for `Auto`, with which sessions start. `Auto` is the refresh rate of the streamed
display, but no less than 60 and no more than 120, and 60 if the host doesn't know it. Hosts take any
other number as `0`. Hosts before 0.2.1 start with `60`, and take `0` for it. Even older hosts don't know
the message and hang up, so clients send it only to hosts that set `TARGET_FPS`. It applies only to the
session that sent it, and stays on across display switches.

A new choice starts a new generation. No host sends more pictures than its display shows. Above 60, the
highest bitrate grows with the square root of the frame rate, unless the client sets a limit.

### Bitrate limit

`set_bitrate_limit` has an `mbps`: the most megabits of video that the host sends a second from now on.
Hosts take more than `100` as `100`. Sessions start with `0`, which leaves it to the host: 18 for 1080p,
25 for 1440p and 35 for 4K, at 60 pictures a second. Hosts use less when the connection can't carry it
or the picture doesn't need it, and get to a limit above their own only gradually. Older hosts don't
know the message and hang up, so clients send it only to hosts that set `BITRATE_LIMIT`. It applies only
to the session that sent it, and stays on across display switches. A new choice starts a new generation.

### Matching the client's resolution

`set_preferred_resolution` has a `width` and a `height`: how many pixels the client has for the video.
The host changes all its displays, each to the mode that is closest, going by its shape first, then its
size and then its refresh rate. It never picks one below 800x600, and changes nothing if the size of the
display is the closest already. With `0` and `0`, with which sessions start, the display has its own
resolution. Older hosts don't know the message and hang up, so clients send it only to hosts that set
`MATCH_RESOLUTION`. Clients send it again when their size changes, but not while it is still changing.

Sizes on macOS are in points, so a Retina display has more pixels than the client. Switching between
displays changes none of them, and one that is plugged in later is matched too. All are matched again
whenever one comes or goes, because the system may have undone the changes. They get their own
resolutions back when the session ends, and while the host's user has turned off input for the session.
Hosts before 0.2.1 match only the streamed display. If several sessions ask for the same display, the last one to ask decides, and
the display gets its own resolution back after the last of them.

The change is never saved in the host's settings, and a host that crashed undoes it at its next start. A new resolution is a new geometry, so the host sends
`display_list` and `display_changed` as it does for any other.

### Host actions

`host_action` has an `action`: `lock` locks the host's screen, `task_manager` opens the Task Manager, or
the Activity Monitor on macOS, and `restart` restarts the computer at once. Clients should ask the user
before they send `restart`. The host doesn't answer. It ignores the message while its user has turned
off input for the session. Older hosts don't know it and hang up, so clients send it only to hosts that
set `HOST_ACTIONS`.

### Keeping the host awake

`set_keep_host_awake` has a boolean `enabled`: whether the host keeps its displays from going to
sleep. Older hosts don't know the message and hang up, so clients send it only to hosts that set
`KEEP_AWAKE`. A session starts with it off, and it ends with the session. The displays may sleep
again once no session asks for them to stay on. It doesn't turn on a display that sleeps already;
`wake_display` does.

### Privacy screen

`set_privacy_screen` has a boolean `enabled`: whether the host blacks out its own displays, so that
nobody in the room sees what the client does, and ignores its own mouse and keyboard. The video still
shows the desktop. Older hosts don't know the message and hang up, so clients send it only to hosts
that set `PRIVACY_SCREEN`.

A session starts with it off, and it ends with the session. The displays, mouse and keyboard come back
once no session asks for it. The host ignores a request to turn it on while its user doesn't let the
session control the computer, and turns it off when they take that permission away. It isn't turned on
again by itself. The host doesn't say whether it worked.

The black displays say how someone at the host can end it: with Ctrl+Alt+Shift+Esc, or
Control+Option+Shift+Esc on macOS. Only the host's own keyboard counts. That ends it for all sessions,
and the host sends `set_privacy_screen` with `enabled` false to each client that had it on. Such a
client then no longer asks for it when it reconnects. Hosts never send it otherwise, and older clients
ignore it.

It is no lock. Ctrl+Alt+Del and the secure desktop still work on Windows, and so do touch screens,
and the keyboard and mouse in programs that run as administrator unless the host does too. On macOS,
trackpad gestures still work, and so may typing in password fields. Where the keyboard isn't
blocked, the shortcut doesn't work either. Older hosts don't block input at all. The mouse pointer
stays visible, and so do the few windows that the system puts in front of all others, such as
Windows' Start menu. The lock screen and UAC prompts of Windows aren't covered.

### Host cursor

The video leaves the host's cursor out, because clients show their own. `set_show_host_cursor` has a
boolean `show`: whether the host draws its cursor into the video, in its current shape. It needs
`HOST_CURSOR`, applies only to the session that sent it, and stays on across display switches. A
session starts with it off. Changing it starts no new generation.

### Cursor shape

`cursor_shape` lets a client give its own cursor the look of the host's, so that the pointer moves
without delay. The host sends it only to clients that set `CURSOR_SHAPE`, shortly after `accepted`
and then whenever the look changes, but not while `set_show_host_cursor` is on. Its `shape` object
has a `kind`:

| `kind` | Fields |
| --- | --- |
| `hidden` | None |
| `standard` | `cursor`: `arrow`, `i_beam`, `pointer`, `crosshair`, `resize_ew`, `resize_ns`, `resize_nesw`, `resize_nwse`, `move`, `not_allowed` or `wait` |
| `custom` | `hash`, `width`, `height`, `hotspot_x`, `hotspot_y`, `rgba` |
| `cached` | `hash` of an earlier `custom` |

`rgba` has 4 bytes per pixel, rows from the top without padding, and straight alpha. Both sides are
at most 128 pixels, in pixels of the host's display. `hash` is an unsigned 64-bit number that the
host chooses; the same cursor has the same one throughout a session.

Both peers remember the 64 custom cursors used last in the session, counting `custom` and `cached`
alike. The host sends `cached` for those and `custom` for others. Clients show their default cursor
for a `custom` they can't use.

## Audio

A host sends what it plays to clients that have `AUDIO`. The data of each audio frame starts with a
byte for its format:

| Format | Rest of the data |
| --- | --- |
| `0x01` | PCM: 48 kHz, stereo, interleaved `i16`, **little-endian**. 960 samples per channel, 20 ms. |
| `0x02` | One Opus packet, 48 kHz stereo. Hosts send only PCM for now. |

Clients skip formats they do not know. Nothing is sent during silence.

`set_host_audio_mute` mutes or unmutes the host's default output device, and needs
`HOST_AUDIO_MUTE`. The state is shared by all clients. When the last one disconnects, the host puts
its speakers back as they were.

### Microphone

Hosts that can play a client's microphone set `MIC`, and clients send frame `0x03` only to those. If the
host also had a virtual audio cable when the client connected, it sets `MIC_VIRTUAL_DEVICE`. Clients keep
the microphone off without that bit, which hosts before 0.2.1 never set. After
the type byte, it has nothing but samples: PCM, 48 kHz, mono, `i16`, **little-endian**. Clients send
20 ms at a time, 960 samples or 1920 bytes. That is too large for a datagram, so over QUIC they send
two frames of 10 ms. Hosts take any length up to 120 ms.

No message starts or ends it. The host opens an output device at the first frame, and closes it when
none has come for 2 seconds, when the session ends, or when its user turns off sound for the session.
It waits for 40 ms of sound before it plays, and drops the oldest when more than 120 ms are waiting.

The device is the first virtual audio cable found, whose other end programs record from: VB-CABLE,
Voicemeeter and the like on Windows, and BlackHole, Loopback, VB-Cable or Soundflower on macOS. Without
one the host plays nothing.

Clients start every session with the microphone off, and turn it off when the connection is lost.

## Camera and microphone monitor

A client can watch all of the host's webcams and listen to its microphone, on a connection that is only
for that. The host's user has to allow it first, and it is off by default. Hosts set `CAMERA_MONITOR`
only while it is allowed.

1. The client sets `CAMERA_MONITOR` in the `capabilities` of its `client_hello`, and no other bit. **It
   must leave the bit out of all other connections**, because it makes this one a monitor from the start:
   the host sends no displays, video, sound or clipboard, ignores input, and shows its user that this
   session has the cameras and the microphone. `accepted` has no `session_token`, so there is no QUIC
   and no file transfer.
2. If `server_hello` lacks the bit, the client gives up. Older hosts would take it for a normal session
   and hang up at the next step.
3. The client sends `start_camera_monitor`. The host answers with `cameras`, a list of objects with an
   `id`, a `name`, and the `width` and `height` of the largest picture that the camera takes, or 0 if
   that is not known. Listing them turns none of them on. The list is empty if there are none.
4. `set_camera_monitor` has `camera_ids`, a list of all cameras to send from now on, and a boolean
   `listen_mic`. The host turns on what is new and turns off the rest. IDs it doesn't know are ignored.
   Clients send it whenever the user changes something.

Each camera frame `0x09` is a whole JPEG picture. `index` is the place of the camera in `cameras`, from 0.
The host sends about 15 of them a second for each camera, of up to 1280x720 pixels if there is only one
and up to 640x480 if there are more. It leaves pictures out when the connection is slow.

Frame `0x0A` has 20 ms of the host's default microphone, in the format of the
[client's microphone](#microphone): 48 kHz, mono, `i16`, **little-endian**, 1920 bytes. It comes over the
WebSocket like the rest.

If the host's user doesn't allow it, or no longer does, the host answers `error`, with a `message` for the
client's user, and ends the session. Clients then don't reconnect by themselves. The host turns off its
cameras and its microphone as soon as the session ends, for whatever reason. Turning off sound for the
session turns off only the microphone.

In any other session, the host ignores `start_camera_monitor` and `set_camera_monitor`.

## Remote control

A client can point and type without getting the host's screen. It sets `REMOTE_CONTROL` in the
`capabilities` of its `client_hello`, and no other bit. **It must leave the bit out of all other
connections**, because the host then sends no displays, video, sound or clipboard. `accepted` has no
`session_token`, so there is no QUIC and no file transfer. If `server_hello` lacks the bit, the client
gives up, because older hosts would start to stream.

The host sends `desktop_state_changed` as in other sessions, and takes [input](#input-modes) as in
`desktop` mode, but with relative mouse moves: there is no display that `mouse_move_abs` could refer to.
The media keys are the `key_sym`s of X11: `0x1008FF11` to `0x1008FF13` for volume down, mute and volume
up, `0x1008FF14` for play and pause, `0x1008FF16` for the previous track and `0x1008FF17` for the next.

## Clipboard

`clipboard_update` carries `text` or `image_png` content, a `sequence` that increases with each
update from that sender, and `content_hash`: the SHA-256 of the UTF-8 text or PNG bytes.

A host sends only what is copied while the session lasts, not what was on its clipboard before. It
passes an update from one client on to the others.

To prevent loops, a peer remembers the hash of the last content it applied or sent, and does not
send content with that same hash. It ignores updates whose sequence is not newer than the last
one from the peer.

## File transfer

Files move over HTTPS on the same port as the session. Each request needs
`Authorization: Bearer <session_token>`, with the token from `accepted`. The token stops working
when its session ends.

`path` is URL-encoded. It is an absolute path in the host's own style, such as `C:\Users\me` or
`/Users/me`, without `..`. An empty path lists the drives on Windows and `/` elsewhere. A host
started with `--files-root` gives access to that folder only. Paths are then relative to it and
separated by `/`; `.` or an empty path is the folder itself.

| Request | Answer |
| --- | --- |
| `GET /files/list?path=` | `{"current_path", "parent_path", "shortcuts": [{"label", "path"}], "entries": [{"name", "path", "is_dir", "size", "modified_unix"}]}` |
| `GET /files/download?path=` | The file |
| `PUT /files/upload?path=` | `201`. The body becomes a new file; an existing one gives `409`. |

Folders come before files. Entries that the host cannot read are left out. `parent_path` is `null` at
the top. `shortcuts` has those of `Drives`, `Home`, `Desktop`, `Downloads` and `Documents` that exist,
and is empty for a single folder. Version 0.1.1 and older hosts always share a single folder, and
send only `entries`, without `path`.

Errors are `{"error": "<reason>"}` with a matching status code.

## Secure desktop

`desktop_state_changed` reports `user_desktop`, `lock_screen`, `secure_uac` or `unknown`.
`send_sas` asks the host to raise Ctrl+Alt+Del and needs `REMOTE_UNLOCK_SAS`. `wake_display`
turns on a sleeping display, which the host also does by itself after `accepted`.

## Keepalive and statistics

The host answers each `ping` with a `pong` that copies `client_ts_us`, so the client can measure
round-trip time on its own clock. About once a second, `stream_stats` reports frame rate, bitrate,
encode time and the codec in use (`h264`, `hevc` or `av1`). Video frames carry H.264 or HEVC only.
