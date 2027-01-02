# Embedder API

The surface a user agent programs against: what you can send, what you can receive, what works today, and the ordering rules the type system does not enforce.

See [tutorial.md](tutorial.md) for a walkthrough that gets one page on screen, and [zones-and-tabs.md](zones-and-tabs.md) for why the runtime is shaped this way.

``` text
             commands (mpsc, down)                      events (broadcast, up)
   UA ─────────────────────────────► Engine ─► Zone ─► Tab ─────────────────────────► UA
    ▲                                                   │
    │                     frames (ExternalHandle)       │
    └────────────── CompositorSink ◄────────────────────┘
```

Commands travel down over per-object mpsc channels. Events travel up onto a single broadcast bus, tagged with `tab_id`/`zone_id`. Frames do not use the event bus: they go to a `CompositorSink` that you own and read from directly (see [Frames](#frames)).

------------------------------------------------------------------------

## The `unstable-api` feature

Everything reachable in a default build is wired up. Every `EngineEvent` variant you can name is emitted somewhere; every `TabCommand` variant you can name reaches a handler.

Variants that are declared but never emitted, or accepted and dropped with a log line, sit behind the non-default `unstable-api` feature on `gosub_engine`. Matching one without the feature is a compile error rather than a runtime no-op.

``` toml
# For work on the engine itself, or to code against where it is going. Those
# events still never arrive and those commands are still dropped.
gosub_engine = { version = "0.1", features = ["unstable-api"] }
```

Gated entries are marked **· gated ·** in the tables below.

Because the variant set depends on features, `EngineEvent`, `NavigationEvent` and `ResourceEvent` are `#[non_exhaustive]`: every `match` on them needs a `_` arm.

------------------------------------------------------------------------

## Lifecycle and ordering

Several of these steps only work in one order, and the signatures do not say so.

1.  `GosubEngine::new(config, backend, compositor)`. See [configuration.md](configuration.md) for choosing `C`.

2.  `settings()` and `internal_pages()` work before or after `start()`. Internal pages resolve when navigated to, so register them whenever. `net.*` settings are read when a zone makes its first request: set `net.user_agent` before that zone fetches and it applies; a zone already fetching keeps the values it started with.

3.  Call `subscribe_events()` **before** `start()`. It is a `tokio::sync::broadcast` channel, so a receiver only sees messages sent after it subscribed, and `EngineStarted` is emitted synchronously inside `start()`. The same applies to `TabCreated` and `create_tab`.

4.  `start()` returns a future for you to drive; it does not spawn one. You `spawn`, `await`, or `select!` it, which keeps the engine from imposing a threading model on a GTK or winit main loop. A second call returns `EngineError::AlreadyRunning`.

5.  `engine.zone_builder() … .create()`. Everything is optional: with nothing set you get an ephemeral in-memory profile under the engine's default `ZoneConfig` and a fresh id. Set `.config(..)` for limits, `.id(..)` to restore a persisted profile, and `.services(..)` (or the per-field setters: `.storage`, `.cookie_jar`, `.cookie_store`, `.partition_policy`, `.places`) for the isolation boundary. `.known_hosts(..)` keeps the certificates `gemini://` trusted on first use; the default holds them in memory, so a profile that should remember them across runs passes a `KnownHosts` (`net::protocols::known_hosts`), such as `SqliteKnownHosts` (feature `sqlite_known_hosts`). A store that cannot read a pin returns an error from `pin`, and the request fails: taking it for a first visit would trust whatever the server shows. A server showing another certificate than the pinned one fails the load with `LoadError::Tls` whose `fingerprint` is the new certificate; to let the user trust it, call `remember` on your store with `CertPin::from_digest(&fingerprint)` under the page's `key_for(&url)`, then reload. That holds for the server the page asked for. A server a redirect led to that shows another certificate fails with `fingerprint: None`, so nothing is pinned under the wrong key; the user decides about it by loading its URL directly. Trust exactly that one rather than calling `forget`, which pins whatever the server shows next. `.client_identities(..)` holds the client certificates `gemini://` presents. A server asking for one fails the load with `LoadError::ClientCertificate`, carrying its status, its message and whether one was presented; to let the user answer, make one with `ClientIdentity::generate(IdentityScope::for_url(&url)?, name)` (`net::protocols::identities`), `add` it to your store and reload. The engine never makes one on its own. The default store is in memory; `SqliteClientIdentities` (feature `sqlite_client_identities`) keeps them; it holds private keys, so open it with a key (`open(path, Some(key))`, feature `sqlcipher`), as `SqliteKnownHosts::open` takes one too.

6.  `zone.tab_builder() … .create().await?` returns a `TabHandle`. Optional: `.url(..)` to navigate at once, `.title(..)`, `.viewport(..)`; and per-tab isolation with `.cookie_jar(..)`, `.storage(..)`, `.partition_key(..)`, `.accept_language(..)`.

7.  Send `ResumeDrawing { fps }`. A fresh tab has `drawing_enabled: false`, so without it no frame is rasterized and no `Redraw` fires however much you navigate. This keeps a backgrounded tab free, and it is the usual reason a first integration renders a blank window.

8.  `engine.shutdown()` drains in-flight requests and flushes cookie and storage state.

A shell that can ask the user calls `set_dns_fallback_prompt(true).await`, before or after `start()`. Until then `dns.remote.fallback = ask` acts as `off`: no `DnsFallbackAsked` is sent and lookups fail while the DoH or DoT server cannot be used.

------------------------------------------------------------------------

## Commands in: `TabCommand`

Sent with `tab.send(cmd).await`. Some have wrappers on `TabHandle` (`navigate`, `set_title`, `set_viewport`, `set_scroll`, `go_back`, `go_forward`, `render_download`). All are fire-and-forget: the return value says the worker accepted the message, not what it did with it.

| Command | Notes |
|---|---|
| **Navigation and lifecycle** | |
| `Navigate { url }` | A fragment-only change of the current document does not refetch. |
| `LoadHtml { html, base_url, failed_nav_id }` | Bypasses the network; `base_url` resolves relative subresources. For an error page, `failed_nav_id` is the `nav_id` of the `NavigationEvent::Failed` it is for: the page is not shown if that navigation was started again since, after the user allowed the DNS fallback. Without it the page is always shown, and one that is late cancels that new load. `None` for any other HTML. |
| `Reload { ignore_cache }` | Always refetches, fragment or not. |
| `SetCacheDisabled { disabled }` | Devtools "Disable cache": while set, every request of the tab skips the HTTP cache (no read, no revalidation; responses are still stored), with or without the network process. Per tab, off for a new tab. |
| `SetMediaOverrides { overrides }` | Devtools media emulation: what the tab's `@media`, `light-dark()` and engine-drawn controls answer to instead of the user's settings, per feature (media type incl. `print`, `prefers-color-scheme`, `prefers-reduced-motion`, `prefers-contrast`, `forced-colors`; `None` follows the setting). Replaces the earlier set; the page is styled again at once, in process or in its renderer process. Per tab, none for a new tab. `print` and `forced-colors: active` only change what `@media` matches. |
| `CancelNavigation` | |
| `GoBack` / `GoForward { entry }` / `GoToHistoryEntry { entry }` | History is a tree rather than a stack. `GoForward { None }` takes the most recently visited child. Entry ids come from `NavigationEvent::HistoryChanged`. |
| `RestoreHistory { history }` | Replace the tab's history with one saved from `tab.history()` and load its current entry at its saved scroll offset. Entries that answer a POST stay in the tree but are not loaded again; back and forward pass them by. |
| `RenderDownload { offer }` | Load a pending `DownloadRequested` offer as the page instead of saving it - the override for a misclassified response. Wrapped by `tab.render_download(offer)`. |
| `StartDownload { id, url, target_path, offer }` | `id` is minted by you. With `offer` set, the already-captured body is moved into place and the URL is never re-requested; an offer no longer pending fails rather than fetching. With `offer: None` (save-link-as), `url` is fetched. |
| `CloseTab` | |
| **Rendering control** | |
| `ResumeDrawing { fps }` / `SuspendDrawing` | Nothing paints before the first `ResumeDrawing`. |
| `SetViewport { x, y, width, height }` | CSS px: the screen area the tab draws into. With [mobile viewport](#mobile-viewport) handling on, the page may be laid out at another size. |
| `SetDisplayScale { scale }` | Device px per CSS px the tab is shown at: the display scale times the page zoom (1.5 at 150% on a 1x screen). The tab rasterizes its tiles at this scale (held to 0.25..4; past that, scale them), so you draw them pixel for pixel (`composite_tiles`, or place each tile at `tile_screen_pos`), and the page sees it as its device pixel ratio. On backends that composite GPU tiles the frame is the screen at this scale. Until set, `DEVICE_PIXEL_RATIO` stands in. Page zoom: shrink the layout viewport by the zoom (`SetViewport`) and send the new scale. |
| `SetDevicePixelRatio { dpr: Option<f32> }` | Devtools DPR emulation: the ratio the page sees instead of the tab's display scale (`SetDisplayScale`), in `resolution` queries, `srcset` / `<picture>` choice and the `hairline` border width. Tiles are still drawn at the tab's scale. `None`, or a ratio that is not finite or not above 0, goes back to the display scale. The page is styled again at once, in process or in its renderer process. Per tab, none for a new tab. |
| `PinchZoom { focus_x, focus_y, factor }` | One step of a pinch, about a screen point: see [mobile viewport](#mobile-viewport). |
| `SetScroll { x, y }` | Absolute; cancels any scroll animation. See [Scrolling](#scrolling). |
| `SetTitle { title }` | A UA-set title, e.g. for a `LoadHtml` page with no `<title>`. |
| **Input** | |
| `MouseMove` / `MouseDown` / `MouseUp { x, y, button }` | CSS px, viewport-relative. `MouseDown` drives click-to-focus and link activation. |
| `MouseScroll { delta_x, delta_y, precise }` | A delta; the engine decides where it lands. A `precise` delta (trackpad, pixel-exact) lands at once; a wheel notch animates. |
| `KeyDown` / `KeyUp { key, code, modifiers }` | `key` is a `String`; see [Rough edges](#rough-edges). |
| `QueryHitTest { x, y, token }` | `token` is minted by you and echoed back in `HitTestResult`. The input for a native context menu. |
| `FetchSource { url, token, reload }` | Fetch `url` for a source view, as the user's own navigation to it would be (cookies, cache), without touching the tab's page or history. `token` is minted by you, unique per tab, and echoed back in `SourceFetched`; subscribe to events before sending. `reload` is `None` for a first look, `Some(ignore_cache)` as for `Reload`. http(s), `file:` and `data:` only. |
| `TextInput { text }` | Committed text for the focused control: IME output, or the clipboard contents in answer to `PasteRequested`. The only text-input path; there is no per-character command. |
| `PickerChanged { value }` / `PickerClosed` | Answer `PickerRequested`: the platform picker's value as it moves (sanitised to the control's own form on arrival), and its close. |
| **Scripting** | |
| `ExecuteScript { source }` | Runs in the global scope of the tab's current document, after the scripts sent before it; answered with `ScriptResult` or `JavaScriptError`. Without the cargo feature `js`, or with JavaScript off, it fails. See [javascript.md](javascript.md). |
| **Not yet implemented** | |
| `SetCookie` / `ClearCookies` · gated · | Cookies are reachable through the zone's jar today. |
| `SetStorageItem` / `RemoveStorageItem` / `ClearStorage` · gated · | |
| `PlayMedia` / `PauseMedia` · gated · | |
| `DumpDomTree` · gated · | |

------------------------------------------------------------------------

## Events out: `EngineEvent`

`subscribe_events()` gives each listener its own receiver on the **control bus**: lifecycle, navigation, downloads, input feedback, crashes. Per-resource detail and page console output are not on it - see [Three streams](#three-streams).

| Event | Notes |
|---|---|
| **Engine and zone lifecycle** | |
| `EngineStarted` | Emitted inside `start()`; subscribe first. |
| `ZoneCreated` / `ZoneClosed { zone_id }` | |
| **Rendering** | |
| `Redraw { tab_id }` | Carries no frame data. See [Frames](#frames). |
| **Navigation and resources** | |
| `Navigation { tab_id, event }` | Wraps `NavigationEvent`, below. |
| **Tab state** | |
| `HoverUrl { url }` | `None` when the pointer leaves a link. |
| `CursorChanged { cursor }` | Change-only; resets on navigation. Map to your native cursor. |
| `FocusChanged { focused, editable }` | `editable` is the cue for an on-screen keyboard or IME. |
| `TitleChanged { title }` | `<title>` parsed, or a renderer process reported one. `tab.title()` mirrors it. |
| `ClipboardWrite { text }` / `PasteRequested` | A text control copied or cut `text`: put it on the clipboard. A paste wants the clipboard back as `TextInput`. |
| `PickerRequested { kind, x, y, width, height, value, min, max, step }` | A colour, date, time, `datetime-local`, month or week input was activated. The engine draws no picker: open the platform's over the control's box (the page's CSS px, like pointer input; see [mobile viewport](#mobile-viewport) for scaling it to the screen) and answer with `PickerChanged` / `PickerClosed`. |
| `FormInvalid { x, y, width, height, message }` | A submit was stopped: a control fails its constraints (`required`, `pattern`, `min`/`max`/`step`, lengths, email/URL syntax). Nothing is navigated and the control has the focus (`FocusChanged` comes first). A control off screen is brought on screen first: scrolled to, or zoomed in, panned to (`VisualViewportChanged`). Show `message` in a bubble at the box, which is the part of the control's border box on screen, not the whole box (same space as `PickerRequested`'s). When no invalid control is rendered and visible (`display: none`, `visibility: hidden`), the submit is stopped without this event and without `FocusChanged`. |
| `HitTestResult { token, hit }` | Answers `QueryHitTest` with the same token. |
| `SourceFetched { token, result }` | Answers `FetchSource` with the same token: the status and decoded body of the final response (an error status too), or `Err` for an address that cannot be fetched, an http(s) body over `net.document.max_bytes`, another scheme, a refused `file:` or a failed request. |
| `FavIconChanged { favicon }` | Raw bytes as served (ICO/PNG/SVG); decode them yourself. Emitted once per committed navigation, and not at all when there is no reachable icon, so keep your placeholder. |
| `PageScaleChanged { layout_width, layout_height, scale, min_scale, max_scale, user_scalable }` | The page is laid out at another size than the screen you set, and shown at `scale`. Only with [mobile viewport](#mobile-viewport) handling on. |
| `VisualViewportChanged { scale, offset_x, offset_y, width, height }` | A pinch zoom or a pan while zoomed in moved the part of the page on screen. See [mobile viewport](#mobile-viewport). |
| **DNS** | |
| `DnsFallbackAsked(DnsFallbackQuestion { token, server, host, reason, proxy })` | Only with `dns.remote.fallback = ask` and `set_dns_fallback_prompt(true)`. The DoH or DoT server `server` cannot be used (`reason`: unreachable, or its certificate was rejected, which deserves a warning): may the system's resolver look names up, unencrypted? `proxy` says that resolver would go past the proxy in use. Lookups fail until the answer; answer with `engine.answer_dns_fallback(token, answer)`: `UntilRecovered` (every name), `ThisName` (`host` only; another name asks again) or `Deny` (every name not allowed on its own before), each for this `reason` until the server answers again. An answer whose `token` is not the question out is ignored. An allow is in force when the call returns, and each navigation that failed waiting for it starts again (a form submission is not sent again). One question at a time for the engine. Nothing takes a question back when the server recovers; the next question comes when it is needed. |
| **Downloads** | |
| `DownloadRequested { offer, url, suggested_filename, ... }` | The navigation was cancelled and the page stayed. Answer with `StartDownload` or `RenderDownload` carrying `offer`, or ignore it. The body is already spooled to a temp file (up to `net.download.max_spool_bytes`, and `net.download.max_total_spool_bytes` for every tab's pending offers together; a body over either fails, at the headers when it says its length, else when accepted). Ignoring the event does not release it: the tab keeps an offer until it is accepted or rendered, until newer offers evict it (8 per tab, oldest first), or until the tab closes. Missed it to `Lagged`? `tab.pending_downloads()` lists what is still there. |
| `DownloadProgress` / `DownloadFinished` / `DownloadFailed { id, ... }` | Correlated by the `DownloadId` you minted. `DownloadProgress` only appears for downloads the engine had to fetch (save-link-as) - an accepted offer is already on disk and finishes at once. `DownloadFailed` may leave a partial file. |
| **Tab lifecycle** | |
| `TabCreated` / `TabClosed { tab_id, zone_id }` | |
| `TabCrashed { tab_id, zone_id, error }` | The worker panicked. The tab is dead: its handle's commands now fail and no further events arrive for it. Show a crash page and offer reload by recreating the tab. |
| `RendererCrashed { tabs, error }` | With process isolation on, a renderer process died or could not start. The engine replaces it on the tabs' next render, so most recover on their own; with one tab and an error naming the fork server, that tab could not be rendered at all. |
| **Storage** | |
| `StorageChanged { key, value, scope, origin, ... }` | `value: None` means the key was removed. An empty `key` means the whole area was cleared, not that a key named `""` changed: the underlying `StorageEvent.key: Option<String>` is flattened with `unwrap_or_default()` on the way out. |
| **Scripting** | |
| `ScriptResult { result }` / `JavaScriptError { message, line, column }` | Answer `ExecuteScript`: its value as JSON (null for what JSON cannot say), or why it did not run to its end. A page script that fails is a `JavaScriptError` too. Console lines go to the console stream, see [Three streams](#three-streams). |
| **Not yet implemented** | |
| `LocationChanged` · gated · | Use `NavigationEvent::Finished` or read `tab.url()`. |
| `FrameComplete` · gated · | |
| `TabResized` · gated · | You told the engine the size; it has nothing to add yet. |
| `Warning` / `EngineShutdown` / `BackendChanged` · gated · | |
| `ConnectionEstablished` / `NetworkError` · gated · | Network failures surface as `NavigationEvent::Failed` and `ResourceEvent::Failed`. |
| `CookieAdded` · gated · | |
| `MediaStarted` / `MediaPaused` · gated · | Awaiting media integration. |

### `NavigationEvent`

Events for the main document. Every event in one navigation carries the same `NavigationId`.

| Variant | Notes |
|---|---|
| `Started { url }` | |
| `Finished { url }` | The final URL after redirects. |
| `Failed { url, error }` | The load failed; `error` is a typed [`LoadError`](#errors). |
| `FailedUrl { url, error }` | The URL string did not parse, as opposed to `Failed`. `error` is `LoadError::InvalidUrl`. |
| `Cancelled { url, reason }` | `CancelReason` distinguishes new navigation, tab close, timeout, and explicit cancel. |
| `HistoryChanged { history }` | The whole `HistorySnapshot`, emitted after the corresponding `Finished`, so shells can drive back/forward menus without querying. |
| `Diagnostics { diagnostics }` | What the engine could not use from the page, sent once per navigation after a frame has been rendered, once the report is ready - usually right after the first frame, but with a renderer process it can come a frame or more later, so do not tie it to the first frame: the HTML parser's errors (message, line, column) and the CSS the page's own stylesheets said that was dropped (stylesheet, kind, subject, line). Lists are capped at 500 entries each; the counts say how many there were. A value is checked when an element first uses its rule, so one in a rule nothing matched is not reported; everything the CSS parse rejects is. A value rejected that way carries its rule's first line, not its own. A drop in an `@import`ed sheet names that sheet, with its line there. In `gosub_engine::diagnostics`. |
| `Committed` · gated · | There is no separate commit point yet; a load goes `Started` → `Finished`. |
| `Progress { received_bytes, expected_length, elapsed, .. }` | Load progress of the main document, throttled. |

### `ResourceEvent`

Events for everything else the page loads, delivered as `ResourceUpdate { tab_id, event }` on the separate stream from `subscribe_resource_events()`. Each carries a `RequestId` and a `RequestReference` saying what the resource belongs to.

`Started`, `Redirected`, `Headers`, `Progress`, `Finished`, `Failed` and `Cancelled` are live, as are the devtools detail events `RequestSent` (the request line and headers as sent), `DnsResolved` and `Connected` (connection timings) and `BodyPreview` (the first bytes of the body, when capture is on). `Queued` · gated ·: requests currently go straight to `Started`.

What the network stack did to a request on the way arrives as its own events, per hop, with or without a network process. Their types are in `gosub_engine::events`.

| Variant | Notes |
|---|---|
| `Joined { leader }` | The request shares a fetch another identical request already started. Comes right after the request's `Started`. Of the fetch it gets `Progress`, `SecurityUpgraded`, the end, and a refusal or TLS failure as its `Failed`; everything else the fetch reports (`RequestSent`, `Headers`, `Cache`, connection timings, redirects) goes to the request that started it. `leader` is that request's `RequestId`, which may be another tab's (identical requests from tabs can share a fetch), or `None` when it is no engine request in flight: one already ended (cancelled while the fetch went on), or a background revalidation. |
| `Cache { outcome }` | `CacheOutcome`: `Hit` (no request went out, so no `RequestSent` or `Headers` for that hop), `Validated` (a `304`), `Stored`, `Invalidated`. |
| `AuthRequired { target, challenges, retried }` | A `401` (`AuthTarget::Server`) or `407` (`Proxy`), once per challenged response. Each `AuthChallenge` has the `scheme` and `realm` only; nonces and tokens stay in the network stack. `retried: false` means the `401`/`407` is the response. |
| `SecurityUpgraded { from, to, reason }` | An `http` hop sent as `https`. `UpgradeReason`: `Hsts`, `MixedContent`. |
| `RequestModified { url, change }` | A policy changed the hop instead of refusing it, one event per change, before its `RequestSent`. `RequestChange`: credentials removed from the URL, `Referer` reduced, `Origin` sent as `null`, credentials withheld, headers stripped on a cross-origin redirect, method downgraded. Most are invisible in the response. |
| `Retrying { url, attempt, delay, reason }` | The attempt that just ended with `Failed` will be made again after `delay`; a new `Started` follows. |
| `CorsPreflight { url }` / `CorsPreflightDone { url, elapsed }` | A preflight `OPTIONS` was sent, and its response arrived. A refusal follows as `Failed` with `BlockReason::Cors`. A hop covered by a cached grant sends neither. |
| `ResponseConnection { url, version, peer }` | Right after each `Headers` of an `http(s)` response, one per response, so each leg of a redirect chain. `HttpVersion`: `Http09`, `Http10`, `Http11`, `Http2`, `Http3`. `ConnectionPeer`: `Origin(addr)` (the host), `Proxy(addr)` (the proxy's address, not the host's) or `Unknown`. None for a cache hit, `file:`, `data:`, gopher, finger or gemini, nor on `wasm32`. New or reused connection is not a field: a new one normally reports `Connected` before the response's `Headers`, but a CORS preflight's connection does too. |

URLs in these events are reported like every other URL: without `user:password@` unless sensitive values are switched on.

------------------------------------------------------------------------

## Three streams

Events arrive on three independent broadcast channels. They differ in volume, and in what it costs to miss one.

| | `subscribe_events()` | `subscribe_resource_events()` | `subscribe_console_events()` |
|---|---|---|---|
| Carries | `EngineEvent` - lifecycle, navigation, downloads, input feedback, crashes | `ResourceUpdate { tab_id, event }` | `ConsoleMessage { tab_id, level, text, origin }` |
| Volume | A handful per navigation | Network rate: one `Progress` per chunk, per subresource | Script rate: one per `console.*` call, unbounded for a page that logs in a loop |
| Buffer | 512 | 4096 | 4096 |
| Missing one | Can matter - `TabCrashed`, `DownloadRequested` and `DnsFallbackAsked` are on here; `tab.pending_downloads()` recovers the second. A missed `DnsFallbackAsked` is read back with `engine.dns_fallback_question()`, which gives the question out with its token | `Progress` loss is harmless; a missed `Finished`/`Failed`/`Cancelled` leaves that resource's state unknown, so treat a lag as "re-derive from the next event" | The oldest console lines are gone; nothing else is |

On a shared bus, a page pulling a hundred subresources, or a script logging in a loop, can push a `TabCrashed` out of the buffer before a busy shell reads it. Keeping them apart also means a shell that shows no per-resource detail or console never subscribes to those channels.

All three are bounded, so all three can still lag - see [Contracts](#contracts). Nothing is ordered *between* the streams; a `ResourceUpdate` and a `NavigationEvent` from the same load have no defined relative order. One rule does hold: a console line is in the console stream before the `ScriptResult` or `JavaScriptError` that follows it is sent, so once that event arrives the line can be read without waiting - unless the receiver lagged and the line was already dropped from the 4096-line buffer. Console lines and `JavaScriptError`s are not otherwise ordered against each other.

------------------------------------------------------------------------

## Errors

Failures arrive as a typed [`LoadError`](https://docs.rs/gosub_engine), not an opaque error string. The discriminant is what decides which error page a shell shows, and whether retrying could help.

| Variant | Means | Retry? |
|---|---|---|
| `Blocked { reason }` | Refused before or instead of loading. `reason` is a `BlockReason`: `Policy`, `MixedContent`, `UrlPolicy`, `UnsupportedScheme`, `Cors`, `NotCached`, `BadPort`, `DnsPolicy`. | No |
| `InvalidUrl { message }` | The URL string did not parse. | No |
| `Connect { message }` | No connection was established: the name did not resolve, or nothing accepted it. The client does not separate the two. | Maybe |
| `Tls { kind, host, fingerprint, message }` | The TLS handshake with `host` failed. `kind` is a `TlsFailureKind`: `Expired`, `NotYetValid`, `UnknownIssuer`, `HostnameMismatch`, `Revoked`, `InvalidCertificate` (all `is_certificate_error()`), `Handshake`, `Other`. `fingerprint` is set only when the `gemini://` server the page asked for (not one a redirect led to) showed another certificate than the pinned one and proved it holds its key: the SHA-256 of that new certificate. Other failures leave it `None`. | No |
| `Timeout { message }` | The request did not finish within the time limit. | Maybe |
| `Transfer { message }` | The connection worked and then broke part way through. | Maybe |
| `Redirect { message }` | A redirect could not be followed: too many hops, or an invalid target. | No |
| `Io { message }` | A local I/O failure: writing a download, opening storage. | Maybe |
| `Cancelled { message }` | A new navigation, the tab closing, or an explicit cancel. | n/a |
| `Content { message }` | The bytes arrived but could not be made into a document. | No |
| `ClientCertificate { url, status, message, presented }` | The `gemini://` server at `url` asked for a client certificate, or did not accept the one presented. `status` and `message` are the server's; `presented` says whether the request presented one. | Once the user made an identity for `url` |
| `Other { message }` | Unclassified. | Unknown |

The same type arrives on both streams: `NavigationEvent::Failed` and `ResourceEvent::Failed` carry a `LoadError`, classified from the network stack's own typed error rather than from its message. It implements `Display`, so code that only prints the error needs no change from the days when this was an `Arc<anyhow::Error>`. It is `#[non_exhaustive]`: match with a `_` arm, because variants will be added as the engine learns to tell failures apart.

------------------------------------------------------------------------

## Frames

Two things arrive per frame, and only one of them is the frame.

When a tab finishes rendering, the worker calls `CompositorSink::submit_frame(tab_id, handle)` with the backend's `ExternalHandle` (CPU pixels, a tile cache, or a GPU texture id, depending on the backend), then emits `EngineEvent::Redraw { tab_id }`.

The sink is the data channel. You constructed it, passed it to `GosubEngine::new`, and read the current frame out of it when you paint. The event is only the wakeup: it carries a `TabId` and nothing else, and maps onto your toolkit's invalidate call.

``` rust
// GTK4: the event invalidates, the draw handler reads the sink.
EngineEvent::Redraw { .. } => drawing_area.queue_draw(),
```

Present from the sink, not from the event. The bus drops messages for slow consumers, and a dropped wakeup costs one coalesced repaint because the next one still finds the newest frame in the sink. A dropped frame would cost the frame.

------------------------------------------------------------------------

## Scrolling

Both sides track the offset. The engine is authoritative: it clamps to the real page height, restores the saved offset when you traverse to a history entry, and runs the smooth-scroll animation. A shell will usually also keep its own offset so it can shift already-rasterized tiles at input rate without a round trip through the tab worker.

The two converge through the frame. The tile cache handed to the sink carries the offset it was composited at, so a shell drawing at its own local offset is corrected as frames arrive.

Which command you send says who is deciding:

| | `MouseScroll { delta_x, delta_y }` | `SetScroll { x, y }` |
|---|---|---|
| Carries | A delta | An absolute offset |
| Engine may animate | Yes | No; cancels any animation in flight |
| Use for | Raw wheel and trackpad input | Scrollbar drag, UA-side kinetic scrolling, restored session |

Do not mix the two within one gesture. An absolute set landing mid-animation will fight the animator.

------------------------------------------------------------------------

## Mobile viewport

On a phone, a page written for a desktop window would be squeezed into the screen's width. Mobile browsers lay it out at a desktop-like width instead and show it scaled down, unless the page's `<meta name="viewport">` says it was written for the device. Set `useragent.viewport.mobile` with `set_transient` before creating tabs to get the same, for that run only:

-   No viewport `<meta>`: the page is laid out 980px wide.
-   `width=device-width` (or `initial-scale=1`): it is laid out at the screen's width, unscaled.
-   Otherwise the width the tag asks for, by css-device-adapt's translation of the tag.

`SetViewport` stays the screen size. When the page's layout size differs from it, the tab emits `PageScaleChanged`, and again whenever it changes (a navigation, a rotation). From then on:

-   Draw the frame into your screen rect. It covers the layout viewport, drawn at the scale that fits it to the screen times `SetDisplayScale`'s, so it is already the screen's pixels: show it pixel for pixel. That product is held to 0.25..4, though: past it (a 980px page on a 200px screen at 1x is 0.2) the tiles are drawn at the nearest end, the `scale` the frame carries, and you scale the frame by the product over that `scale` to fit the screen. On backends that composite GPU tiles it is the screen at the scale from `SetDisplayScale`, also shown pixel for pixel.
-   Send pointer and touch positions and scroll deltas in screen CSS px, as without mobile handling. The tab maps them into the page itself.
-   Positions the tab reports, such as `PickerRequested`'s and `FormInvalid`'s boxes, are layout-viewport CSS px. Unzoomed they are on screen at `scale` times that; zoomed in, see below.
-   Send `SetDisplayScale` with the display scale (times the page zoom, if any), not times `scale`: the tab draws its tiles at that times `scale` itself, the pixels the screen shows.

A page starts at the scale that fits its width to the screen. On backends that composite GPU tiles the user can then zoom in, between that scale and `max_scale`, unless the page says `user-scalable=no`. Send `PinchZoom` once per frame of a two-finger gesture, with the fingers' midpoint and how much their distance changed since the last step. The tab zooms about that point and answers with `VisualViewportChanged`: the visual viewport, the part of the layout viewport now on screen, at `scale` screen px per page px and at `offset_x`, `offset_y` inside the layout viewport. A position the tab reports is then on screen at `(x - offset_x) × scale`, `(y - offset_y) × scale`. Zoomed in, a swipe moves the visual viewport first, and scrolls the layout viewport only once it reaches its edge, so `position: fixed` content stays with the layout viewport, as in other mobile browsers. While the scale moves, the frame shows the page stretched; once a pinch has held still for a moment the tab draws it again at the new scale, sharp, with no further command. A navigation, a rotation or a new layout viewport starts over unzoomed.

While the scale moves, the frame scales the tiles it already has, so text gets softer the further in you go until the pinch holds. A layer the tiles at the new scale do not cover yet keeps to its unzoomed tiles, soft as well. On those scaled frames, edges against transparency (a fixed or translucent layer over the page) can show a thin dark fringe. Where the tag asks for an initial scale other than fitting the width, the page still starts fitted. Pages a renderer process lays out (process isolation), and backends that do not composite GPU tiles, keep to fitting the width with no zoom.

------------------------------------------------------------------------

## Reading tab state

Read it off the handle when you need an answer now, such as painting a tab strip, saving a session, or enabling a Back button:

``` rust
tab.url()             // Option<Url>, None before the first commit
tab.title()           // String, empty until the document supplies one
tab.can_go_back()     // bool
tab.can_go_forward()  // bool
tab.history()         // History, with the shown page's scroll offset as it is now
```

Every tab-scoped event - `Navigation`, `Redraw`, the input feedback and download events, `TabCreated`/`TabClosed`/`TabCrashed` - carries a `TabId`; `zone.tab(id)` turns one back into a `TabHandle`, so a shell does not need its own id-to-handle map. `EngineStarted` and the zone events do not.

These are synchronous and never block on the worker. They read a snapshot the worker republishes as it commits navigations, so during an in-flight navigation they still describe the previous document, which is what an address bar should show.

Subscribe to events instead when you need the moment something changes, or detail the accessors do not carry: the full history tree (`HistoryChanged`), per-resource progress, download lifecycle, crashes.

------------------------------------------------------------------------

## Contracts

-   **Downloads arrive as an offer, not a question, and the bytes are already yours.** When a response is not a renderable page (content-type or `Content-Disposition` says download, or the type is unknown) the engine decides on its own: it cancels the navigation, leaves the page in place, and emits `EngineEvent::DownloadRequested`. Answer with `StartDownload` or ignore it. There is no blocking ask; the offer is the ask, and `RenderDownload` is the answer that overrides the engine's classification. The response body is spooled to a temp file at that point, so accepting places what was already fetched instead of issuing a second request. An ignored offer is kept until newer offers evict it or the tab closes. Offers ride the bounded control bus: after a `Lagged`, call `tab.pending_downloads()` - anything listed can still be accepted or rendered by its `offer` id.
-   **`ResumeDrawing` before anything paints.** See [Lifecycle](#lifecycle-and-ordering) step 7.
-   **Tokens are yours to mint.** `HitTestToken` and `DownloadId` are chosen by the embedder and echoed back. Uniqueness is your responsibility; the engine does not check.
-   **`TabCrashed` means the tab is gone.** Stop sending to that handle and recreate the tab.
-   **Handle `Lagged`.** All three streams are bounded, so `broadcast::Receiver::recv` returns `Err(Lagged(n))` when your consumer fell behind and `n` messages were dropped. Continue the loop; treating it as `Closed` and breaking kills your event handling on the first busy page. Lagging the control bus is worth logging - it means something like a `TabCrashed` may have gone missing.
-   **Zone services are the isolation boundary.** Two zones sharing a `StorageService` or cookie jar are not isolated, whatever their `ZoneId`s say.

------------------------------------------------------------------------

## Rough edges

-   **`Redraw` is still on the control bus.** It fires per frame, so a shell scrolling at 60fps puts real traffic alongside `TabCrashed`. It sits there because shells overwhelmingly want it in the same loop as navigation, and because a dropped one costs a coalesced repaint. If it becomes a problem it wants a third stream, not a bigger buffer.
-   **The input model is thin.** `KeyDown.key` is a `String` rather than a typed key, and there is no IME composition, touch, or pointer id. `TextInput` carries committed text only, so a composition preview is the shell's to draw. `FocusChanged { editable }` is the hook for an on-screen keyboard.
-   **`LoadError::Connect` cannot tell a name that did not resolve from a host that refused**, because the HTTP client reports both as one transport failure. Splitting them wants a change in gosub-sonar; `LoadError` is `#[non_exhaustive]` so it will not be breaking.
-   **`#![deny(missing_docs)]` is commented out** at the top of `lib.rs`. Some of what is public is public by accident.

------------------------------------------------------------------------

## See also

-   [tutorial.md](tutorial.md) — the same material as a walkthrough, with a runnable `examples/tutorial.rs`.
-   [zones-and-tabs.md](zones-and-tabs.md) — why zones and tab workers are shaped this way.
-   [configuration.md](configuration.md) — choosing the render backend, font system, and the rest of `C`.
-   [examples.md](examples.md) — the GTK4, winit and egui shells.
-   [headless.md](headless.md) — driving the same API with no window.
