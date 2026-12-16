# Architecture

The main Win32/Slint thread, media worker, and artwork decoder run throughout
the application's lifetime. The optional spectrum uses a worker while visible.
Windows also creates its own COM/WinRT thread-pool
threads. The application does not run an asynchronous runtime or a second GUI
framework.

```mermaid
flowchart LR
    Windows[GSMTC events] --> Media[Media worker]
    Media -->|Latest snapshot| UI[Win32 message loop + Slint]
    UI -->|Playback command| Media
    Media -->|Supported controls| Windows
    Media -->|Latest thumbnail job| Art[Windows imaging worker]
    Art -->|Session + track revision| Media
    Native[Hotkey / tray / display events] --> UI
```

## Media and artwork

The media worker initializes an MTA, requests the GSMTC manager, and subscribes to
session-list, current-session, playback, metadata, and timeline notifications.
Callbacks set atomic flags and send a coalesced wakeup through a bounded queue.
WinRT objects and subscription tokens stay with their owning worker. RAII removes
handlers, releases objects, and then uninitializes the apartment.

Windows can publish fresh wrapper objects for still-open sessions. Reconciliation
uses COM identity first, then unique source application IDs, then metadata for
applications with multiple sessions. Indistinguishable sessions use source-relative
order because GSMTC does not expose a public persistent session ID.

Automatic selection prefers a playing configured application, Windows' current
playing session, any playing session, the configured application, Windows' current
session, and finally the first available session. A valid manual selection takes
precedence. Application preferences are separate from temporary session IDs.

Display names are resolved on the media worker when sessions are discovered.
Known players have readable aliases; other sources use the Windows AppsFolder
display name before falling back to browser aliases or a readable executable ID.
This resolves installation-specific browser hashes without assigning them to a
particular website. Unresolved opaque IDs use a generic label. Snapshots carry
both the cached display name and the original ID; reconciliation and saved
preferences always use the original ID. Shell lookups never run during UI updates.

Metadata and controls have bounded asynchronous waits. Thumbnail references cross
apartments through `AgileReference`; they are resolved and decoded on a separate
worker with a single replaceable pending job and a three-second deadline. Results
carry a session ID and metadata revision. Late results from an old track are
discarded. Only the selected session retains decoded artwork, at most 256 × 256
RGBA pixels. Encoded images over 8 MiB, dimensions over 8192, and images over 16
million pixels are rejected before pixel transfer.

The UI mailbox retains only the latest snapshot and at most one queued UI
notification. Unchanged artwork is not converted to a new Slint image on playback
or timeline updates. Controls are checked again immediately before dispatch, since
a player can change its supported capabilities after the UI update.

## Discord presence

With `discord_presence` on, each media snapshot is reduced to the selected
session's title, artist, album, player, and start/end times. The media worker
only compares and stores these fields. A `discord` worker, started the first
time the feature is enabled, waits on a condition variable. One second after a
change, and at least four seconds after its previous update (Discord allows five
per 20 seconds), it sends `SET_ACTIVITY` (type Listening) over Discord's local
named pipe `\\.\pipe\discord-ipc-N`. No connection is made while nothing
plays; while something plays and Discord is closed, it looks again every 20
seconds. Pausing clears the activity. Disabling the feature, or exiting,
closes the pipe, which makes Discord clear it. Replies are read with
`PeekNamedPipe` and a five-second deadline, so a stalled client cannot block exit.
Extrapolated progress drifts between snapshots, so only jumps over two seconds
count as seeks.

Spotify sessions are skipped by default, since Spotify publishes its own status.
The player icon comes from the application's uploaded art assets. With
`discord_covers`, the worker asks Apple's public iTunes Search API for the album
(or, failing that, the song). It accepts only results whose artist and album or
title match, and caches up to 64 answers. Without a cover, the player icon is
the large image.



While the flyout has a visible selection, a Core Audio worker enumerates sessions
across active render endpoints once per second. It checks the single-process
owner's Windows application ID or exact executable path. For unpackaged apps it
can resolve the GSMTC ID through an installed shortcut without launch arguments.
A publisher that supplies only an executable filename must resolve to one path
among running processes with that name. Display names never participate.

One active session must match. If all matches are inactive, only a single match
is accepted. System sounds and expired sessions are excluded. The worker reads volume
and mute from its `ISimpleAudioVolume` every 250 ms and publishes changes.
Before writing, it repeats discovery and checks the session instance ID that
the UI showed. A new selection or dismissal cancels pending input and releases
the worker. This path opens no audio stream. [Windows session volume API](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nn-audioclient-isimpleaudiovolume)

## Lyrics

The Lyrics panel and the optional on-screen lyrics share one `lrclib` worker
thread, which looks up a track's title, artist, album and duration on LRCLIB
and keeps the eight most recent answers for ten minutes. It runs only while the
panel is open or `lyrics_overlay` is on. Turning both off cancels the pending
lookup and forgets the song.

Synced lyrics are not polled. After each media snapshot, and at each scheduled
wake-up, the UI thread renders the panel and overlay from the extrapolated
playback position, then starts one single-shot timer for the next word or
line boundary, scaled by the playback rate. Paused playback and tracks without
synced lyrics schedule nothing.

The overlay is a third native window that, like the track notification, is
`WS_EX_NOACTIVATE | WS_EX_TRANSPARENT` and returns `HTTRANSPARENT`. It is
created the first time a line is sung and destroyed when the setting is
turned off. It shows the latest line to start while it is sung and for 1.5
seconds after. Line-synced (LRC) lines have no end time, so they count as sung
for at most ten seconds. Blank lines are instrumental breaks. The window fades
in and out with a 300 ms layered-window alpha fade. Two text slots crossfade
inside the card when the line changes. The card's width comes from its text
size. Its height fits the text and only grows during a track, so the card
doesn't change size from line to line. While the card is visible and
full-screen hiding is on, the foreground window is checked every 500 ms.

## Audio spectrum

When the spectrum is enabled, showing the flyout starts shared-mode WASAPI
loopback on the default multimedia render endpoint. Its worker downmixes the
endpoint's float or PCM samples into a rolling 2048-sample window. Roughly every
33 ms it applies a Hann window and a real FFT, groups bins into 24 frequency
bands, and smooths each bar with a fast attack and slower decay. Silence skips
the FFT. Only changed heights trigger UI updates, through a single pending frame.
The worker checks the default endpoint once per second and retries capture
errors after two seconds. Hiding or disabling the spectrum wakes the worker,
releases the stream and its buffers, and joins the thread.
[Microsoft's WASAPI loopback documentation](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)

## Window and rendering

The custom Slint `Platform` and `WindowAdapter` use one reusable Win32 `HWND`.
Slint rasterizes directly into a retained 32-bit BGR buffer through its public
`TargetPixel` API. GDI presents that buffer without a second pixel conversion.
`ReusedBuffer` enables Slint's partial rasterization; Windows clips the presentation
to the paint region. Software rendering is the only compiled renderer.

The buffer holds premultiplied BGRA. With the acrylic background on, the flyout
and the track notification each ask DWM for `ACCENT_ENABLE_ACRYLICBLURBEHIND` through
`SetWindowCompositionAttribute`, with the theme surface colour as the accent tint.
The Slint root and card then draw a transparent background. Slint clears dirty
regions to transparent, so partial repaints still work. DWM composites the live
blur under every pixel whose alpha is below 255. The app never reads screen
pixels. The documented `DWMWA_SYSTEMBACKDROP_TYPE` acrylic is not used because
DWM shows its flat fallback for windows that never activate, and the flyout is
`WS_EX_NOACTIVATE`. The layered window keeps `LWA_ALPHA` for fades. DWM draws
the accent blur under the whole window rectangle and ignores window regions, so
with acrylic the 16px window region is removed. Windows 11's
`DWMWCP_ROUND` (8px) corners are used instead, with DWM's border turned off
(`DWMWA_BORDER_COLOR` set to `DWMWA_COLOR_NONE`), and the card switches to an
8px radius with no border of its own, so the edge is pure acrylic. Earlier Windows versions keep square acrylic corners. High-contrast mode and Windows'
transparency-effects switch force the flat surface.

The event loop blocks in `GetMessage` when there is no work. It updates Slint's
monotonic clock after waking, before callbacks schedule timers. Slint timers use
the next required deadline, rather than a permanent frame timer. Hidden windows
are not painted. Short native alpha fades run only during transitions and honor
both configuration and Windows' client-area animation preference.

The tool window is topmost while visible, stays out of the taskbar, and uses
`WS_EX_NOACTIVATE` / `SW_SHOWNOACTIVATE` for pointer entry. The global shortcut
explicitly activates the flyout and focuses its session selector. The native
adapter forwards navigation keys to Slint focus scopes. Dismissal restores the
saved foreground window if the flyout still owns activation and the target exists.
Work-area coordinates exclude taskbars, and margins and
dimensions scale with per-monitor DPI. DPI and display-change notifications
reposition the window; resume reconnects the media manager.

Unfocused Escape and outside clicks use a 50 ms input check **only while visible**. This
keeps input hooks out of the process and preserves foreground focus. Very short
input can be missed. With `open_on_hover`, a 100 ms pointer
check runs **only while hidden**. Three consecutive samples in the top two rows
of a monitor, within half the flyout's width of its centre, open the flyout on
that monitor. Held mouse buttons (Snap Layouts drags) and fullscreen foreground
windows suppress it, and the pointer must leave the zone before it can reopen. Showing
the flyout plays a 280 ms entrance: the full-size window starts just above the
monitor and slides down to its placement while fading in. Hiding plays the same
entrance backwards, so it slides back out of the screen. Reopening during the exit,
or closing during the entrance, turns around from the current frame. If another monitor
lies directly above, or the flyout is placed at the bottom, it slides only 24
logical pixels and stays on its monitor. Each frame only moves the window and
sets its alpha, so DWM recomposes the existing surface; nothing is rendered,
resized, or painted per frame. Track notifications keep a 120 ms alpha fade. Fades and slides paint their first frame
before their clock starts, then run on display-paced frames: a helper thread
waits in `DwmFlush` and posts one frame message per composition, with at most
one queued. It exists only while a transition runs. `WM_TIMER` was too coarse
and uneven for this. Any change in pixel size or scale forces one full repaint,
because partial repaint tracks logical regions only. Progress uses a separate one-second display timer only when
visible and advancing. It extrapolates the last reported position using playback
rate and the provider's update timestamp, then clamps to the valid duration.
The progress bar previews pointer drags locally and sends one seek on release.
Seeks use absolute 100 ns ticks, clamp to the provider's seek range, and recheck
the player's capability on the media worker. Session IDs and metadata revisions
prevent a drag from seeking a different session or track. Dismissal pauses while
dragging and restarts on release. A status message takes the album line above a valid timeline,
so a rejected control or settings warning cannot hide progress or prevent a retry.
Without a timeline it takes the timeline's line instead.
Empty provider timelines remain hidden; see the
[Gecko/YouTube investigation](gecko-youtube-progress.md).

## Configuration and lifecycle

The TOML parser accepts bounded files and validates every field independently.
The editor preserves comments, rereads the file before changing a preference, and
uses a synced temporary file plus atomic rename. Invalid TOML is never overwritten.
A failed reload keeps the last working settings.

Shortcut replacement registers a different native hotkey ID before dropping the
old registration. A conflict therefore preserves the working shortcut. A
session-local mutex prevents duplicate background instances; subsequent launches
send a show request to the original window. `--reload` and `--quit` use parameter-free
application messages. The notification icon is recreated after `TaskbarCreated`.

Exit hides the physical window immediately, stops UI timers, joins the media and
artwork workers, unregisters subscriptions and hotkeys, and removes the tray icon.
Native handles and unavoidable unsafe operations are isolated in the platform,
hotkey, and tray modules with their ownership assumptions documented.
