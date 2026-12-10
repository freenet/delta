use dioxus::prelude::*;

#[cfg(target_arch = "wasm32")]
use freenet_stdlib::client_api::WebApi;

/// Global WebApi connection (only meaningful on WASM).
#[cfg(target_arch = "wasm32")]
pub static WEB_API: GlobalSignal<Option<WebApi>> = GlobalSignal::new(|| None);

/// Connection status.
pub static CONNECTION_STATUS: GlobalSignal<ConnectionStatus> =
    GlobalSignal::new(|| ConnectionStatus::Disconnected);

#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

/// Initial reconnect backoff ceiling (ms), matching the pre-backoff 2 s delay.
pub(crate) const RECONNECT_BASE_DELAY_MS: u32 = 2_000;

/// Upper bound on reconnect backoff delay (ms).
pub(crate) const RECONNECT_MAX_DELAY_MS: u32 = 60_000;

/// Compute the reconnect delay in milliseconds for zero-based `attempt`
/// with equal jitter driven by `jitter_unit` in `[0.0, 1.0]`.
///
/// The unjittered ceiling doubles each attempt (`2 s, 4 s, 8 s, 16 s, 32 s,
/// 60 s`), capped at [`RECONNECT_MAX_DELAY_MS`]. Equal jitter picks uniformly
/// in `[ceiling / 2, ceiling]` so open tabs desynchronize immediately on the
/// first reconnect while never collapsing to a 0 ms tight loop.
pub(crate) fn reconnect_delay_ms(attempt: u32, jitter_unit: f64) -> u32 {
    let shift = attempt.min(31);
    let ceiling = RECONNECT_BASE_DELAY_MS
        .saturating_mul(1u32 << shift)
        .min(RECONNECT_MAX_DELAY_MS);
    let half = ceiling / 2;
    let u = if jitter_unit.is_finite() {
        jitter_unit.clamp(0.0, 1.0)
    } else {
        0.5
    };
    let jitter = ((ceiling - half) as f64 * u).round() as u32;
    half.saturating_add(jitter).min(RECONNECT_MAX_DELAY_MS)
}

/// Tracks consecutive reconnect attempts for exponential backoff.
///
/// Backed by a plain atomic (like `DISCOVERY_GENERATION` in `delegate.rs`) so
/// native unit tests can drive escalation and reset directly without a Dioxus
/// runtime.
pub(crate) struct ReconnectBackoff {
    attempts: std::sync::atomic::AtomicU32,
}

impl ReconnectBackoff {
    pub(crate) const fn new() -> Self {
        Self {
            attempts: std::sync::atomic::AtomicU32::new(0),
        }
    }

    /// Return the next reconnect delay (ms) and advance the attempt counter
    /// (saturating so long outages cannot wrap back to 0).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn next_delay_ms(&self, jitter_unit: f64) -> u32 {
        let attempt = self
            .attempts
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| Some(n.saturating_add(1)),
            )
            .unwrap_or(u32::MAX);
        reconnect_delay_ms(attempt, jitter_unit)
    }

    /// Reset backoff after a successful WebSocket connection.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn reset(&self) {
        self.attempts.store(0, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn attempts(&self) -> u32 {
        self.attempts.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
static RECONNECT_BACKOFF: ReconnectBackoff = ReconnectBackoff::new();

/// Whether a reconnect attempt is already scheduled. Prevents the
/// error callback from queueing multiple parallel reconnects when
/// it fires more than once during a teardown.
#[cfg(target_arch = "wasm32")]
static RECONNECT_PENDING: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// Schedule a `connect_to_freenet()` retry with exponential backoff and equal
/// jitter (2 s base, capped at 60 s). Called from the error callback when the
/// WebSocket closes — without this, the iframe stays in `Error` state until
/// the user refreshes, because nothing in the codebase reopens a closed
/// WebSocket.
#[cfg(target_arch = "wasm32")]
fn schedule_reconnect() {
    if *RECONNECT_PENDING.read() {
        return;
    }
    *RECONNECT_PENDING.write() = true;

    let delay_ms = RECONNECT_BACKOFF.next_delay_ms(js_sys::Math::random());

    use wasm_bindgen::prelude::*;
    let cb = Closure::<dyn Fn()>::new(|| {
        *RECONNECT_PENDING.write() = false;
        // Skip if the user has already manually reconnected (e.g.
        // by triggering a hash navigation that fires
        // connect_to_freenet) — `Connecting` and `Connected` both
        // mean we don't want to clobber a fresh socket.
        if matches!(
            &*CONNECTION_STATUS.read(),
            ConnectionStatus::Connected | ConnectionStatus::Connecting
        ) {
            return;
        }
        web_sys::console::log_1(&"Delta: attempting WebSocket reconnect".into());
        connect_to_freenet();
    });
    let scheduled = web_sys::window()
        .and_then(|window| {
            window
                .set_timeout_with_callback_and_timeout_and_arguments_0(
                    cb.as_ref().unchecked_ref(),
                    delay_ms as i32,
                )
                .ok()
        })
        .is_some();
    if scheduled {
        web_sys::console::log_1(
            &format!("Delta: scheduling WebSocket reconnect in {delay_ms} ms").into(),
        );
        cb.forget();
    } else {
        *RECONNECT_PENDING.write() = false;
    }
}

/// Connect to the Freenet node's WebSocket API.
pub fn connect_to_freenet() {
    #[cfg(target_arch = "wasm32")]
    {
        *CONNECTION_STATUS.write() = ConnectionStatus::Connecting;

        let ws_url = get_websocket_url();
        web_sys::console::log_1(&format!("Delta: connecting to {ws_url}").into());

        // Check if we're likely on a Freenet gateway (URL contains /v1/contract/)
        // On a dev server, WebSocket will fail and crash the WASM runtime
        let is_gateway = web_sys::window()
            .and_then(|w| w.location().pathname().ok())
            .map(|p| p.contains("/v1/contract/"))
            .unwrap_or(false);

        if !is_gateway {
            web_sys::console::log_1(&"Delta: not on gateway, skipping WebSocket connection".into());
            *CONNECTION_STATUS.write() = ConnectionStatus::Disconnected;
            // No node, so no delegate discovery will ever run. Settle now
            // rather than leaving "looking for your sites" up forever (#52).
            crate::state::settle_site_discovery();
            return;
        }

        let websocket = match web_sys::WebSocket::new(&ws_url) {
            Ok(ws) => ws,
            Err(e) => {
                let msg = format!("WebSocket creation failed: {e:?}");
                web_sys::console::error_1(&msg.clone().into());
                *CONNECTION_STATUS.write() = ConnectionStatus::Error(msg);
                // Without this the retry chain terminates permanently here and
                // the app is dead until the user refreshes. That is worse than
                // it looks, because the whole value of
                // `reset_legacy_migration_for_reconnect` below rests on the
                // premise that a reconnect WILL happen: the reset reopens
                // discovery and arms a fresh fallback, and if construction then
                // fails on the retry, the user waits out the 90 s deadline and
                // is shown the newcomer welcome with a dead socket and a sweep
                // that never re-ran (#52).
                schedule_reconnect();
                return;
            }
        };

        let web_api = WebApi::start(
            websocket,
            move |result| match result {
                Ok(response) => super::operations::handle_response(response),
                Err(e) => {
                    let msg = format!("Delta: API error: {e:?}");
                    let truncated = truncate_for_log(&msg, 200);
                    web_sys::console::error_1(&truncated.as_ref().into());
                    // If a GET timed out, try restoring from delegate backup
                    if msg.contains("GET operation timed out") {
                        super::operations::handle_get_timeout(&msg);
                    }
                }
            },
            move |error| {
                let msg = error.to_string();
                let truncated = format!("Delta: connection error: {}", truncate_for_log(&msg, 200));
                web_sys::console::error_1(&truncated.into());
                *CONNECTION_STATUS.write() =
                    ConnectionStatus::Error("Connection failed".to_string());
                // The legacy sweep is fire-once per page load, so a socket that
                // dies after it was dispatched but before its replies return
                // would otherwise strand discovery until a full reload. Let the
                // reconnect re-probe (#52).
                super::delegate::reset_legacy_migration_for_reconnect();
                // Schedule a reconnect attempt with exponential backoff and
                // jitter. Without this, the WebSocket stays dead until the
                // user refreshes the iframe — which is what surfaced as
                // Ivvor's "red Error indicator" 2026-05-03 12:20 ("WebSocket
                // connection closed" + "{error:'connection closed'}" in the
                // console).
                schedule_reconnect();
            },
            move || {
                web_sys::console::log_1(&"Delta: connected to Freenet".into());
                RECONNECT_BACKOFF.reset();
                *CONNECTION_STATUS.write() = ConnectionStatus::Connected;
                // Register delegate — hash replay happens after known sites load
                super::delegate::register_delegate();
            },
        );

        *WEB_API.write() = Some(web_api);
    }
}

/// Truncate `msg` to at most `max_bytes` UTF-8 bytes, appending `…`
/// if any bytes were dropped. Always cuts on a char boundary so a
/// long error message containing non-ASCII bytes (which can sit
/// across the cut point) does not panic with `&str[..n]` slicing.
pub(crate) fn truncate_for_log(msg: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
    if msg.len() <= max_bytes {
        return std::borrow::Cow::Borrowed(msg);
    }
    let mut cut = max_bytes;
    while cut > 0 && !msg.is_char_boundary(cut) {
        cut -= 1;
    }
    std::borrow::Cow::Owned(format!("{}…", &msg[..cut]))
}

#[cfg(test)]
mod tests {
    use super::truncate_for_log;

    #[test]
    fn short_message_passes_through() {
        assert_eq!(truncate_for_log("hello", 200).as_ref(), "hello");
    }

    #[test]
    fn long_ascii_message_truncates_with_ellipsis() {
        let s = "x".repeat(250);
        let out = truncate_for_log(&s, 200);
        assert!(out.ends_with('…'));
        // 200 'x' bytes plus the 3-byte ellipsis.
        assert_eq!(out.as_ref().len(), 200 + '…'.len_utf8());
    }

    #[test]
    fn non_ascii_at_boundary_does_not_panic() {
        // "·" is 2 bytes; place it so naive `&s[..3]` would land
        // mid-char.
        let s = format!("ab·{}", "x".repeat(300));
        let out = truncate_for_log(&s, 3);
        // We cut at 2 (start of '·' fails boundary at 3, so we walk
        // back to 2). Output is "ab" + ellipsis.
        assert_eq!(out.as_ref(), "ab…");
    }

    #[test]
    fn equal_length_returns_borrowed() {
        let s = "exactly twenty char!";
        assert_eq!(s.len(), 20);
        let out = truncate_for_log(s, 20);
        assert!(matches!(out, std::borrow::Cow::Borrowed(_)));
    }

    // ---- freenet/delta#52: two wasm-only call sites whose deletion is silent ----
    //
    // Both live in `connect_to_freenet`, which no host test can execute, so
    // deleting either compiles clean and leaves every behavioural test green.
    // Source scrapes are the only available instrument. Needles are assembled
    // at runtime so this module's own text cannot satisfy them — note this
    // `mod tests` sits MID-FILE, so `include_str!` sees it too.

    /// Without this call, a page loaded outside a gateway waits out the full
    /// 90 s fallback on "Looking for your sites" before admitting there is no
    /// node — and it must stay INSIDE the `!is_gateway` branch, because
    /// settling unconditionally at the top of the function would mean
    /// discovery is over before it began, which is #52 restored.
    #[test]
    fn the_no_gateway_path_settles_discovery_immediately() {
        let src = include_str!("connection.rs");

        let start = src
            .find(&format!("{}{}", "if !is_", "gateway {"))
            .expect("connect_to_freenet must branch on gateway detection");
        let rest = &src[start..];
        let branch = &rest[..rest
            .find("return;")
            .expect("the no-gateway branch must return early")];

        let needle = format!("{}{}", "settle_site_", "discovery()");
        assert!(
            branch.contains(&needle),
            "the no-gateway branch must settle discovery before returning, or \
             the user waits out the hard fallback staring at a spinner"
        );
    }

    /// Every path that gives up on a socket must schedule a retry.
    ///
    /// `reset_legacy_migration_for_reconnect` only has value if a reconnect
    /// actually happens — it reopens discovery and arms a fresh 90 s deadline
    /// on the promise of one. A branch that returns without scheduling
    /// terminates the chain permanently, so the user waits out the deadline
    /// and gets the newcomer welcome with a dead socket.
    #[test]
    fn every_giving_up_path_schedules_a_reconnect() {
        let src = include_str!("connection.rs");
        let needle = format!("{}{}", "schedule_", "reconnect()");

        let start = src
            .find(&format!("{}{}", "web_sys::WebSocket::", "new(&ws_url)"))
            .expect("connect_to_freenet must construct the socket");
        let rest = &src[start..];
        let branch = &rest[..rest
            .find("};")
            .expect("the construction match must be brace-terminated")];

        assert!(
            branch.contains(&needle),
            "the WebSocket construction failure branch must schedule a \
             reconnect; without it the retry chain ends and the discovery \
             reset it feeds is built on a promise that is never kept"
        );
    }

    /// The legacy sweep is fire-once per page load. If the socket dies after
    /// dispatch but before the replies land, nothing re-probes and a returning
    /// user is stranded until a full reload.
    #[test]
    fn a_dropped_socket_allows_the_legacy_sweep_to_run_again() {
        let src = include_str!("connection.rs");

        let needle = format!("{}{}", "reset_legacy_migration_", "for_reconnect()");
        assert!(
            src.contains(&needle),
            "the connection error handler must clear the fire-once sweep flag \
             so the reconnect re-probes the legacy delegates"
        );
    }

    // ---- freenet/delta#57: exponential reconnect backoff with jitter ----

    #[test]
    fn reconnect_backoff_grows_exponentially_and_caps_at_max() {
        use super::{reconnect_delay_ms, RECONNECT_BASE_DELAY_MS, RECONNECT_MAX_DELAY_MS};

        // At jitter_unit = 1.0 we observe the unjittered ceiling:
        // 2s, 4s, 8s, 16s, 32s, 60s, 60s.
        let expected = [
            RECONNECT_BASE_DELAY_MS,
            4_000,
            8_000,
            16_000,
            32_000,
            RECONNECT_MAX_DELAY_MS,
            RECONNECT_MAX_DELAY_MS,
        ];
        for (attempt, &want) in expected.iter().enumerate() {
            assert_eq!(
                reconnect_delay_ms(attempt as u32, 1.0),
                want,
                "attempt {attempt} ceiling mismatch"
            );
        }
    }

    #[test]
    fn reconnect_backoff_jitters_within_half_to_ceiling() {
        use super::reconnect_delay_ms;

        // Equal jitter spans [ceiling/2, ceiling], so distinct samples produce
        // distinct delays (tabs desynchronize) and never collapse to 0 ms.
        for attempt in 0..8u32 {
            let low = reconnect_delay_ms(attempt, 0.0);
            let mid = reconnect_delay_ms(attempt, 0.5);
            let high = reconnect_delay_ms(attempt, 1.0);
            assert!(low > 0, "attempt {attempt} must not collapse to 0 ms");
            assert!(
                low < mid && mid < high,
                "attempt {attempt} must vary strictly with jitter: low={low}, mid={mid}, high={high}"
            );
            assert_eq!(low, high / 2, "attempt {attempt} floor must be ceiling/2");
        }
    }

    #[test]
    fn reconnect_backoff_resets_after_connect() {
        use super::{ReconnectBackoff, RECONNECT_BASE_DELAY_MS};

        let backoff = ReconnectBackoff::new();
        let d0 = backoff.next_delay_ms(1.0);
        let d1 = backoff.next_delay_ms(1.0);
        let d2 = backoff.next_delay_ms(1.0);
        assert_eq!((d0, d1, d2), (RECONNECT_BASE_DELAY_MS, 4_000, 8_000));
        assert_eq!(backoff.attempts(), 3);

        backoff.reset();
        assert_eq!(backoff.attempts(), 0);
        assert_eq!(backoff.next_delay_ms(1.0), RECONNECT_BASE_DELAY_MS);
    }

    #[test]
    fn reconnect_backoff_handles_extreme_attempts_and_non_finite_jitter() {
        use super::{reconnect_delay_ms, RECONNECT_MAX_DELAY_MS};

        let max_low = RECONNECT_MAX_DELAY_MS / 2;
        for attempt in [30u32, 31, 64, 1_000, u32::MAX] {
            for jitter in [0.0, 0.5, 1.0, -10.0, 10.0, f64::NAN, f64::INFINITY] {
                let d = reconnect_delay_ms(attempt, jitter);
                assert!(
                    (max_low..=RECONNECT_MAX_DELAY_MS).contains(&d),
                    "attempt={attempt}, jitter={jitter}: got {d} outside [{max_low}, {RECONNECT_MAX_DELAY_MS}]"
                );
            }
        }
    }

    /// `schedule_reconnect` and the `on_open` callback are wasm-only; pin that
    /// `schedule_reconnect` checks `RECONNECT_PENDING` before advancing
    /// `RECONNECT_BACKOFF`, does not hardcode a 2 s timeout, and `on_open`
    /// resets `RECONNECT_BACKOFF`.
    #[test]
    fn schedule_reconnect_uses_backoff_and_resets_on_open() {
        let src = include_str!("connection.rs");
        let prod = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];

        let sched = prod
            .split("fn schedule_reconnect()")
            .nth(1)
            .expect("schedule_reconnect must exist");
        let sched = &sched[..sched.find("\n}\n").expect("brace-bounded body")];

        let pending_guard = format!("{}{}", "if *RECONNECT_", "PENDING.read()");
        let next_delay = format!("{}{}", "RECONNECT_BACKOFF.next_", "delay_ms(");
        let pending_at = sched
            .find(&pending_guard)
            .expect("schedule_reconnect must keep the RECONNECT_PENDING guard");
        let delay_at = sched
            .find(&next_delay)
            .expect("schedule_reconnect must compute delay from RECONNECT_BACKOFF");
        assert!(
            pending_at < delay_at,
            "RECONNECT_PENDING guard must precede advancing RECONNECT_BACKOFF so \
             duplicate error callbacks in one teardown do not double-increment backoff"
        );
        assert!(
            !sched.contains("2_000"),
            "schedule_reconnect must not hardcode a 2_000 ms timeout"
        );

        let reset_call = format!("{}{}", "RECONNECT_BACKOFF.", "reset()");
        let connect_fn = prod
            .split("pub fn connect_to_freenet()")
            .nth(1)
            .expect("connect_to_freenet must exist");
        let connected_marker = format!("{}{}", "ConnectionStatus::", "Connected;");
        let connected_at = connect_fn
            .find(&connected_marker)
            .expect("on_open must set ConnectionStatus::Connected");
        let reset_at = connect_fn
            .find(&reset_call)
            .expect("on_open must reset RECONNECT_BACKOFF on a successful connect");
        assert!(
            reset_at > connected_at.saturating_sub(200),
            "RECONNECT_BACKOFF.reset() must live in the on_open connected callback"
        );
    }
}

#[cfg(target_arch = "wasm32")]
fn get_websocket_url() -> String {
    let window = web_sys::window().expect("no window");
    let location = window.location();

    let protocol = location.protocol().unwrap_or_else(|_| "http:".into());
    let host = location.host().unwrap_or_else(|_| "127.0.0.1:7509".into());

    let ws_protocol = if protocol == "https:" { "wss:" } else { "ws:" };

    let search = location.search().unwrap_or_default();
    let auth_param = search
        .split('&')
        .find(|p| p.contains("authToken="))
        .map(|p| format!("&{}", p.trim_start_matches('?').trim_start_matches('&')))
        .unwrap_or_default();

    format!("{ws_protocol}//{host}/v1/contract/command?encodingProtocol=native{auth_param}")
}
