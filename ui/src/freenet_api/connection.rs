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

/// How long a WebSocket must remain open, current, and have received at least
/// one inbound message before resetting [`RECONNECT_BACKOFF`]. Kept strictly
/// above `LEGACY_SWEEP`'s 15 s + 10 s = 25 s completion horizon so a node that
/// accepts the handshake and drops before recovery seals keeps backing off.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const RECONNECT_BACKOFF_RESET_STABLE_MS: u64 = 30_000;

/// Monotonic id of the active WebSocket connection.
///
/// Every `WebApi::start` callback and stability timer stamps itself with the
/// generation it was created for so a late `onclose`/`onerror` from a dropped
/// `WebApi` cannot clobber a newer socket's `CONNECTION_STATUS`, abort its
/// migration sweeps, or trigger a spurious reconnect loop.
static CONNECTION_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the current `CONNECTION_GENERATION` has received at least one
/// inbound frame from the node. Prevents a handshake-only socket that never
/// produced a single frame from resetting `RECONNECT_BACKOFF`.
static CONNECTION_SAW_RESPONSE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Maximum acceptable wall-clock overshoot on `RECONNECT_BACKOFF_RESET_STABLE_MS`
/// before treating the stability sleep as OS/tab suspend drift and waiting a
/// fresh window rather than resetting backoff immediately on wake.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
const BACKOFF_SUSPEND_DRIFT_ALLOWANCE_MS: f64 = 10_000.0;

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn begin_new_connection_generation() -> u64 {
    CONNECTION_SAW_RESPONSE.store(false, std::sync::atomic::Ordering::SeqCst);
    CONNECTION_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn is_current_connection_generation(generation: u64) -> bool {
    generation == CONNECTION_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn note_connection_response() {
    CONNECTION_SAW_RESPONSE.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn connection_saw_response() -> bool {
    CONNECTION_SAW_RESPONSE.load(std::sync::atomic::Ordering::SeqCst)
}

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

    /// Reset backoff after a stable, responsive WebSocket connection.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn reset(&self) {
        self.attempts.store(0, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn with_attempts(attempts: u32) -> Self {
        Self {
            attempts: std::sync::atomic::AtomicU32::new(attempts),
        }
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
    web_sys::console::log_1(
        &format!("Delta: scheduling WebSocket reconnect in {delay_ms} ms").into(),
    );

    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::sleep(std::time::Duration::from_millis(u64::from(delay_ms))).await;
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

        let conn_gen = begin_new_connection_generation();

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

        let ws_for_error = websocket.clone();
        let web_api = WebApi::start(
            websocket,
            move |result| {
                if !is_current_connection_generation(conn_gen) {
                    return;
                }
                note_connection_response();
                match result {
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
                }
            },
            move |error| {
                if !is_current_connection_generation(conn_gen) {
                    return;
                }
                let msg = error.to_string();
                let truncated = format!("Delta: connection error: {}", truncate_for_log(&msg, 200));
                web_sys::console::error_1(&truncated.into());
                // `freenet-stdlib`'s `WebApi` also invokes `error_handler` on
                // non-disconnect errors (decode/reassembly failures, chunk-cap
                // rejections, or a `send()` while still `CONNECTING`). Do not
                // tear down migrations or schedule a reconnect while the
                // underlying WebSocket is still `OPEN` or `CONNECTING` — an
                // actual close always fires `onclose` with `CLOSED`.
                let ready_state = ws_for_error.ready_state();
                if ready_state == web_sys::WebSocket::OPEN
                    || ready_state == web_sys::WebSocket::CONNECTING
                {
                    return;
                }
                *CONNECTION_STATUS.write() =
                    ConnectionStatus::Error("Connection failed".to_string());
                // Reset any interrupted legacy sweep so the reconnect re-probes,
                // while leaving a completed sweep alone (#53, #57).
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
                if !is_current_connection_generation(conn_gen) {
                    return;
                }
                web_sys::console::log_1(&"Delta: connected to Freenet".into());
                *CONNECTION_STATUS.write() = ConnectionStatus::Connected;
                // Reset backoff only after the connection stays up across a
                // stability window exceeding `LEGACY_SWEEP`'s sealing horizon
                // (retrying the wait if OS/tab suspend drift occurred) AND has
                // received at least one inbound frame from the node.
                wasm_bindgen_futures::spawn_local(async move {
                    loop {
                        let started_ms = js_sys::Date::now();
                        gloo_timers::future::sleep(std::time::Duration::from_millis(
                            RECONNECT_BACKOFF_RESET_STABLE_MS,
                        ))
                        .await;
                        if !is_current_connection_generation(conn_gen)
                            || !matches!(&*CONNECTION_STATUS.read(), ConnectionStatus::Connected)
                        {
                            return;
                        }
                        let elapsed_ms = js_sys::Date::now() - started_ms;
                        if elapsed_ms
                            > RECONNECT_BACKOFF_RESET_STABLE_MS as f64
                                + BACKOFF_SUSPEND_DRIFT_ALLOWANCE_MS
                        {
                            continue;
                        }
                        if connection_saw_response() {
                            RECONNECT_BACKOFF.reset();
                            return;
                        }
                    }
                });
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

    /// If the socket dies after dispatch but before the sweep finishes,
    /// `reset_legacy_migration_for_reconnect` resets the interrupted sweep so
    /// the reconnect re-probes (#53), while leaving a completed sweep alone
    /// (#57).
    #[test]
    fn a_dropped_socket_allows_the_legacy_sweep_to_run_again() {
        let src = include_str!("connection.rs");

        let needle = format!("{}{}", "reset_legacy_migration_", "for_reconnect()");
        assert!(
            src.contains(&needle),
            "the connection error handler must reset an interrupted sweep so \
             the reconnect re-probes the legacy delegates"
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
        use super::{
            reconnect_delay_ms, ReconnectBackoff, RECONNECT_BASE_DELAY_MS, RECONNECT_MAX_DELAY_MS,
        };

        // Test BOTH uncapped attempts (0, 1) — so deleting `.clamp(0.0, 1.0)`
        // cannot be masked by `.min(RECONNECT_MAX_DELAY_MS)` — and capped
        // extreme attempts up to `u32::MAX`.
        let cases: &[(u32, u32)] = &[
            (0, RECONNECT_BASE_DELAY_MS),
            (1, RECONNECT_BASE_DELAY_MS * 2),
            (30, RECONNECT_MAX_DELAY_MS),
            (31, RECONNECT_MAX_DELAY_MS),
            (64, RECONNECT_MAX_DELAY_MS),
            (1_000, RECONNECT_MAX_DELAY_MS),
            (u32::MAX, RECONNECT_MAX_DELAY_MS),
        ];
        for &(attempt, ceiling) in cases {
            let low = ceiling / 2;
            let mid = low + (ceiling - low) / 2;
            for jitter in [
                0.0,
                0.5,
                1.0,
                -10.0,
                10.0,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ] {
                let d = reconnect_delay_ms(attempt, jitter);
                assert!(
                    (low..=ceiling).contains(&d),
                    "attempt={attempt}, jitter={jitter}: got {d} outside [{low}, {ceiling}]"
                );
                if !jitter.is_finite() {
                    assert_eq!(
                        d, mid,
                        "attempt={attempt}, non-finite jitter {jitter} must fall back to midpoint {mid}"
                    );
                }
            }
        }

        // Counter saturates at u32::MAX rather than wrapping back to 0.
        let saturated = ReconnectBackoff::with_attempts(u32::MAX);
        assert_eq!(saturated.next_delay_ms(1.0), RECONNECT_MAX_DELAY_MS);
        assert_eq!(saturated.attempts(), u32::MAX);
    }

    static CONNECTION_GEN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn connection_generation_retires_superseded_sockets() {
        use super::{
            begin_new_connection_generation, connection_saw_response,
            is_current_connection_generation, note_connection_response,
        };

        let _guard = CONNECTION_GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first = begin_new_connection_generation();
        assert!(is_current_connection_generation(first));
        assert!(!connection_saw_response());

        note_connection_response();
        assert!(connection_saw_response());

        let second = begin_new_connection_generation();
        assert_ne!(first, second);
        assert!(!connection_saw_response());
        assert!(
            !is_current_connection_generation(first),
            "a superseded socket's callbacks must be ignored once a new socket starts"
        );
        assert!(is_current_connection_generation(second));
    }

    /// `schedule_reconnect` and `connect_to_freenet` are wasm-only; pin that:
    /// - `schedule_reconnect` guards `RECONNECT_PENDING` before advancing
    ///   `RECONNECT_BACKOFF`, sleeps for `delay_ms`, and has no hardcoded 2 s
    ///   delay;
    /// - `connect_to_freenet` calls `begin_new_connection_generation()`,
    ///   guards all three `WebApi::start` callbacks on `conn_gen`, ignores
    ///   non-disconnect errors while `OPEN`/`CONNECTING`, and records inbound
    ///   traffic with `note_connection_response()`;
    /// - `RECONNECT_BACKOFF.reset()` lives inside the `on_open` closure body
    ///   behind the stability timer AND post-sleep `conn_gen`,
    ///   `connection_saw_response()`, and `ConnectionStatus::Connected` checks.
    #[test]
    fn schedule_reconnect_uses_backoff_and_resets_on_open() {
        let src = include_str!("connection.rs");
        let prod = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];
        let body_of = |sig: &str| -> &str {
            let rest = prod
                .split(sig)
                .nth(1)
                .unwrap_or_else(|| panic!("{sig} must exist"));
            &rest[..rest.find("\n}\n").expect("brace-bounded body")]
        };

        let sched = body_of("fn schedule_reconnect()");
        let pending_guard = format!("{}{}", "if *RECONNECT_", "PENDING.read()");
        let next_delay = format!("{}{}", "RECONNECT_BACKOFF.next_", "delay_ms(");
        let sleep_delay = format!("{}{}", "Duration::from_millis(u64::from(delay_", "ms))");
        let pending_at = sched
            .find(&pending_guard)
            .expect("schedule_reconnect must keep the RECONNECT_PENDING guard");
        let delay_at = sched
            .find(&next_delay)
            .expect("schedule_reconnect must compute delay from RECONNECT_BACKOFF");
        let sleep_at = sched
            .find(&sleep_delay)
            .expect("schedule_reconnect must pass delay_ms to the reconnect sleep");
        assert!(
            pending_at < delay_at && delay_at < sleep_at,
            "RECONNECT_PENDING guard must precede advancing RECONNECT_BACKOFF, \
             which must precede sleeping for delay_ms"
        );
        assert!(
            !sched.contains("2_000") && !sched.contains("2000"),
            "schedule_reconnect must not hardcode a 2 s timeout"
        );

        let connect_fn = body_of("pub fn connect_to_freenet()");
        assert!(
            connect_fn.contains(&format!("{}{}", "begin_new_connection_", "generation()")),
            "connect_to_freenet must advance CONNECTION_GENERATION"
        );
        let gen_guard = format!("{}{}", "is_current_connection_", "generation(conn_gen)");

        // Extract `on_response` (`move |result| { ... },`), `on_error`
        // (`move |error| { ... },`), and `on_open` (`move || { ... },`).
        let on_response_rest = connect_fn
            .split(&format!("{}{}", "move |result| ", "{"))
            .nth(1)
            .expect("WebApi::start must pass an on_response closure");
        let on_response = &on_response_rest[..on_response_rest
            .find("\n            },")
            .expect("on_response closure must close cleanly")];
        let resp_gen_at = on_response
            .find(&gen_guard)
            .expect("on_response must guard on is_current_connection_generation(conn_gen)");
        let note_resp_at = on_response
            .find(&format!("{}{}", "note_connection_", "response()"))
            .expect("on_response must call note_connection_response()");
        assert!(
            resp_gen_at < note_resp_at,
            "on_response must check conn_gen BEFORE calling note_connection_response()"
        );

        let on_error_rest = connect_fn
            .split(&format!("{}{}", "move |error| ", "{"))
            .nth(1)
            .expect("WebApi::start must pass an on_error closure");
        let on_error = &on_error_rest[..on_error_rest
            .find("\n            },")
            .expect("on_error closure must close cleanly")];
        let err_gen_at = on_error
            .find(&gen_guard)
            .expect("on_error must guard on is_current_connection_generation(conn_gen)");
        let open_filter_at = on_error
            .find(&format!("{}{}", "web_sys::WebSocket::", "OPEN"))
            .expect("on_error must ignore non-disconnect errors while OPEN");
        let connecting_filter_at = on_error
            .find(&format!("{}{}", "web_sys::WebSocket::", "CONNECTING"))
            .expect("on_error must ignore non-disconnect errors while CONNECTING");
        let err_status_at = on_error
            .find(&format!("{}{}", "ConnectionStatus::", "Error("))
            .expect("on_error must set ConnectionStatus::Error on real disconnects");
        let reset_legacy_at = on_error
            .find(&format!(
                "{}{}",
                "reset_legacy_migration_", "for_reconnect()"
            ))
            .expect("on_error must call reset_legacy_migration_for_reconnect()");
        assert!(
            err_gen_at < open_filter_at
                && open_filter_at < err_status_at
                && connecting_filter_at < err_status_at
                && err_status_at < reset_legacy_at,
            "on_error must guard on conn_gen, filter OPEN/CONNECTING before setting Error, and then reset sweeps"
        );

        // Extract the exact `on_open` closure (`move || { ... },`).
        let on_open_rest = connect_fn
            .split(&format!("{}{}", "move || ", "{"))
            .nth(1)
            .expect("WebApi::start must pass an on_open closure");
        let on_open = &on_open_rest[..on_open_rest
            .find("\n            },")
            .expect("on_open closure must close cleanly")];

        let stable_sleep = format!("{}{}", "RECONNECT_BACKOFF_RESET_", "STABLE_MS");
        let reset_call = format!("{}{}", "RECONNECT_BACKOFF.", "reset()");
        let sleep_at = on_open
            .find(&stable_sleep)
            .expect("on_open must wait RECONNECT_BACKOFF_RESET_STABLE_MS before resetting backoff");
        let reset_at = on_open
            .find(&reset_call)
            .expect("on_open must call RECONNECT_BACKOFF.reset()");
        assert!(
            sleep_at < reset_at,
            "RECONNECT_BACKOFF.reset() must occur AFTER the stability sleep inside on_open"
        );
        let post_sleep = &on_open[sleep_at..reset_at];
        assert!(
            post_sleep.contains(&gen_guard),
            "on_open must re-check is_current_connection_generation(conn_gen) after the stability sleep"
        );
        assert!(
            post_sleep.contains(&format!("{}{}", "BACKOFF_SUSPEND_DRIFT_", "ALLOWANCE_MS")),
            "on_open must guard stability sleep against OS/tab suspend drift"
        );
        assert!(
            post_sleep.contains(&format!("{}{}", "connection_saw_", "response()")),
            "on_open must require connection_saw_response() before resetting backoff"
        );
        assert!(
            post_sleep.contains(&format!("{}{}", "ConnectionStatus::", "Connected")),
            "on_open must re-check ConnectionStatus::Connected after the stability sleep"
        );
        assert_eq!(
            prod.matches(&reset_call).count(),
            1,
            "RECONNECT_BACKOFF.reset() must only be called from on_open's stability timer"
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
