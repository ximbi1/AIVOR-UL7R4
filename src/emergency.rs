// Drive 1.1c: the independent emergency-stop subsystem — a physical, XInput2-based kill
// switch that works regardless of whether AIVOR CLI, the model, or the IPC client are
// responsive, and that is never reachable or overridable through the IPC socket itself.
//
// Two pieces of state here are deliberately lock-free (plain atomics, no `Mutex`), so a
// hung backend lock or a stuck dispatcher thread can never prevent the monitor from
// signalling a stop or any worker from noticing one:
//   - `EmergencyState::packed` — a generation counter plus a stopped bit, packed into one
//     `u64` and updated via compare-exchange, so a stop and a rearm racing each other
//     always resolve correctly (see `trigger_stop`/`try_clear`'s own doc comments) — a new
//     stop always prevails over a concurrently in-flight clear attempt.
//   - `EmergencyState::monitor_healthy` — starts `false` and is only ever published `true`
//     once the monitor thread has actually finished its own startup checks; any later
//     failure flips it back to `false` permanently (no auto-recovery in this entry).
//
// The monitor thread itself only ever does two things on a detected gesture or a fatal
// error: flip the shared state, and hand off cleanup to a short-lived, independent thread
// (`spawn_emergency_cleanup`) — it never blocks on acquiring the actuator's own lock
// itself, so a stuck worker can never prevent the NEXT gesture from being observed.

use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::atomic::AtomicBool;

// Test-only fault injection seam — see `spawn_supervisor`'s own doc comment for why this
// exists instead of trying to force a real OS thread-spawn failure.
#[cfg(test)]
static FORCE_SUPERVISOR_SPAWN_FAILURE: AtomicBool = AtomicBool::new(false);

use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xinput::{self, ConnectionExt as _},
        xproto::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

use crate::{capture::Backend, server};

// Two deliberate, non-deliberate presses of Escape, with a genuine release/no-repeat in
// between (see `EscapeGestureDetector`'s own doc comment), landing within this window of
// each other.
const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(700);
const ESCAPE_KEYSYM: u32 = 0xff1b;
// Review fix (condition 4): how often the supervisor sends a cheap, bounded round-trip
// request on the SAME connection the event-reading loop blocks on — proves the
// connection is genuinely responsive, independent of whether any physical event has
// happened recently (silence is normal and healthy; an unanswered round-trip is not).
const SUPERVISION_INTERVAL: Duration = Duration::from_secs(2);
const SUPERVISION_TIMEOUT: Duration = Duration::from_secs(2);

fn pack(generation: u64, stopped: bool) -> u64 {
    (generation << 1) | u64::from(stopped)
}

fn unpack(packed: u64) -> (u64, bool) {
    (packed >> 1, packed & 1 != 0)
}

// Review fix (round 3, finding 4): the monitor's own health was a plain `AtomicBool`,
// which let a LATE, unconditional `store(true, ...)` (publishing healthy after startup
// finished) silently overwrite a permanent failure that had already landed in the
// meantime (e.g. the supervisor's own `FailClosed` firing before the main monitor thread
// got around to publishing healthy). A tri-state value with a one-way CAS closes this:
// `NEVER_STARTED` may only ever advance to `HEALTHY` via a compare-exchange that fails
// harmlessly if the state has already moved past it — and `FAILED` is reached via a plain
// store that always wins, exactly like `trigger_stop`'s own "a stop always wins" CAS.
// There is no code path back from `FAILED` (no auto-restart in this entry — see this
// module's own top doc comment), so this is a strictly one-directional ratchet.
const MONITOR_NEVER_STARTED: u8 = 0;
const MONITOR_HEALTHY: u8 = 1;
const MONITOR_FAILED: u8 = 2;

pub struct EmergencyState {
    packed: AtomicU64,
    monitor_status: AtomicU8,
    // Drive 1.1c, condition 2: an EXPLICIT count of actuation requests admitted into the
    // dedup table (see server.rs's `actuate`) but not yet fully resolved — incremented at
    // admission, decremented via `AdmissionGuard`'s `Drop`. `clear_emergency_stop` refuses
    // to even attempt confirming the backend is clear while this is nonzero: acquiring the
    // backend `Mutex` alone never proves a request isn't still between "admitted" and
    // "has started its worker thread and taken the lock" — a window during which the lock
    // is simply not held by anyone yet, but the request is very much still pending.
    admitted: AtomicU64,
}

impl Default for EmergencyState {
    fn default() -> Self {
        Self::new()
    }
}

impl EmergencyState {
    pub fn new() -> Self {
        Self {
            packed: AtomicU64::new(pack(0, false)),
            // Fail-closed: nothing may ever report actuation as available until a real
            // monitor thread has proven itself operational (see `mark_monitor_healthy`).
            monitor_status: AtomicU8::new(MONITOR_NEVER_STARTED),
            admitted: AtomicU64::new(0),
        }
    }

    pub fn is_stopped(&self) -> bool {
        unpack(self.packed.load(Ordering::Acquire)).1
    }

    pub fn generation(&self) -> u64 {
        unpack(self.packed.load(Ordering::Acquire)).0
    }

    // Review fix (round 3, finding 2): `generation()` and `is_stopped()` are each their
    // own, separate atomic load — calling both back-to-back (as `authorize_actuation`
    // once did) leaves a window between them in which a stop can land, bumping the
    // generation a caller then reads as if it were still the pre-stop value while having
    // already missed the `stopped` bit flipping. A single load of the packed word, read
    // and unpacked together, can never tear that way — whoever reads it either observes
    // the state entirely before a given transition or entirely after it, never a mix.
    pub fn snapshot(&self) -> (u64, bool) {
        unpack(self.packed.load(Ordering::Acquire))
    }

    pub fn monitor_healthy(&self) -> bool {
        self.monitor_status.load(Ordering::Acquire) == MONITOR_HEALTHY
    }

    // Called only by the monitor thread itself, only once its startup checks (connect,
    // XInput2 version negotiation, event selection, keycode discovery, AND successfully
    // starting its supervisor — see `run_monitor`) have all actually succeeded. A
    // compare-exchange guarded by `MONITOR_NEVER_STARTED`: if the status has already
    // moved to `MONITOR_FAILED` (e.g. the supervisor's own `FailClosed` already fired
    // before this call runs — review condition 4's "no debe poder sobrescribir un fallo
    // permanente con una publicación tardía de healthy"), this is a harmless no-op
    // instead of clobbering that failure back to healthy. `pub(crate)` (rather than
    // private) solely so integration tests in server.rs can drive a real, healthy
    // `EmergencyState` without needing to stand up an actual XInput2 connection for
    // scenarios that aren't specifically testing the monitor itself.
    pub(crate) fn mark_monitor_healthy(&self) {
        let _ = self.monitor_status.compare_exchange(
            MONITOR_NEVER_STARTED,
            MONITOR_HEALTHY,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    // A new stop ALWAYS wins: a compare-exchange loop that only ever increments the
    // generation and sets the stopped bit, regardless of what the current value is —
    // there is no precondition under which this can fail to take effect, including a
    // `clear_emergency_stop` attempt racing concurrently (its own CAS is keyed to the
    // OLD generation, so it will simply fail once this one lands — see `try_clear`).
    pub fn trigger_stop(&self) -> u64 {
        loop {
            let current = self.packed.load(Ordering::Acquire);
            let (generation, _) = unpack(current);
            let new_generation = generation.wrapping_add(1);
            let new = pack(new_generation, true);
            if self
                .packed
                .compare_exchange_weak(current, new, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return new_generation;
            }
        }
    }

    // Losing the ability to ever detect a FUTURE emergency is itself treated as one: a
    // fatal monitor failure stops actuation immediately, exactly like a deliberate
    // gesture, AND permanently disables any future rearm (no auto-restart in this entry —
    // see `monitor_healthy`'s own doc comment). A plain store, not a CAS: a failure always
    // wins over whatever the status currently is (including a concurrent, legitimate
    // first-time "healthy" publish — see `mark_monitor_healthy`'s own doc comment for why
    // that direction is instead guarded).
    pub fn mark_monitor_unhealthy_and_stop(&self) -> u64 {
        self.monitor_status.store(MONITOR_FAILED, Ordering::Release);
        self.trigger_stop()
    }

    // Attempts to clear a stop observed at exactly `expected_generation`. Fails, changing
    // nothing, if the generation has since moved — whether because a NEWER stop occurred
    // (which must always win) or because a concurrent clear already succeeded.
    pub fn try_clear(&self, expected_generation: u64) -> Result<(), ()> {
        let expected = pack(expected_generation, true);
        let new = pack(expected_generation, false);
        self.packed
            .compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| ())
    }

    pub fn admitted_count(&self) -> u64 {
        self.admitted.load(Ordering::Acquire)
    }

    // RAII admission marker — see `admitted`'s own doc comment for exactly what window
    // this must cover.
    pub fn admit(self: &Arc<Self>) -> AdmissionGuard {
        self.admitted.fetch_add(1, Ordering::AcqRel);
        AdmissionGuard {
            state: Arc::clone(self),
        }
    }
}

pub struct AdmissionGuard {
    state: Arc<EmergencyState>,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.state.admitted.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
enum GestureState {
    Idle,
    SeenOnce { at: Instant },
}

// Pure, directly unit-testable (no X server involved): the double-Escape gesture itself,
// decoupled from however its two inputs (`physical`, `repeat`) were determined. Condition
// 7's "seam exclusivo de testing" for the full pipeline lives in the monitor plumbing
// below; this type alone is what proves the TIMING/DEBOUNCE logic is correct, exhaustively,
// without Xvfb or even a running thread.
pub struct EscapeGestureDetector {
    state: GestureState,
    window: Duration,
}

impl EscapeGestureDetector {
    pub fn new(window: Duration) -> Self {
        Self {
            state: GestureState::Idle,
            window,
        }
    }

    // `physical` must already reflect this event's device classification (see
    // `classify_physical`) — a synthetic (XTEST-sourced) press is invisible here: it
    // neither starts nor resets a pending sequence, exactly like a key-repeat press.
    // `repeat` must reflect the X server's own authoritative autorepeat flag (see
    // `KeyEventFlags::KEY_REPEAT`) — holding Escape down produces a stream of presses,
    // and relying on the server's own signal is simpler and more precise than
    // re-deriving "was this a hold" from release-tracking of our own.
    pub fn observe(&mut self, repeat: bool, physical: bool, now: Instant) -> bool {
        if !physical || repeat {
            return false;
        }
        match self.state {
            GestureState::Idle => {
                self.state = GestureState::SeenOnce { at: now };
                false
            }
            GestureState::SeenOnce { at } => {
                if now.saturating_duration_since(at) > self.window {
                    // The first press has expired — this one starts a fresh sequence,
                    // rather than being silently dropped (which would require a THIRD
                    // press to ever trigger after any single timeout).
                    self.state = GestureState::SeenOnce { at: now };
                    false
                } else {
                    self.state = GestureState::Idle;
                    true
                }
            }
        }
    }
}

// X.Org's XTEST extension registers two fixed virtual devices (conventionally named with
// an "XTEST" substring, e.g. "Virtual core XTEST keyboard") specifically so clients can
// filter them out of XInput2 raw-event streams — the same technique referenced in this
// project's own Freefall audit (see THIRD_PARTY_NOTICES.md) for an equivalent kill-switch.
fn is_xtest_device_name(name: &[u8]) -> bool {
    name.windows(5).any(|window| window == b"XTEST")
}

// Review condition 6: classified FRESH per candidate event (never from a cached,
// startup-time snapshot) — so neither a recycled device id after a hotplug/removal nor a
// device that only appears later in the session can ever be silently misclassified.
// Fail-open: any inability to verify (query error, vanished device) is treated as
// physical — a spurious extra stop is always the safe direction to err in; silently
// swallowing a genuine emergency because of a transient query failure is not.
fn classify_physical<C: Connection>(conn: &C, source: xinput::DeviceId) -> bool {
    let Ok(cookie) = conn.xinput_xi_query_device(source) else {
        return true;
    };
    let Ok(reply) = cookie.reply() else {
        return true;
    };
    !reply
        .infos
        .iter()
        .any(|info| is_xtest_device_name(&info.name))
}

fn discover_escape_keycode<C: Connection>(conn: &C) -> Option<u8> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(min).saturating_add(1);
    let reply = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    reply
        .keysyms
        .chunks(per)
        .position(|row| row.contains(&ESCAPE_KEYSYM))
        .map(|offset| min + offset as u8)
}

// Review fix (condition 4): the ONLY thing that may ever flip `monitor_healthy` back to
// `false` on an exit path — installed once at the top of EVERY thread this module spawns
// that `monitor_healthy` depends on (the event-reading loop and its supervisor), and
// never explicitly disarmed. "Ante pérdida de supervisión, falla cerrado": whether a
// thread exits via a clean `Result::Err`, an early `return`, or an unwinding panic, this
// guard's `Drop` runs regardless (panics still unwind through local destructors) and
// unconditionally marks the monitor unhealthy and attempts cleanup — there is no code
// path in this module where a thread can silently die while `monitor_healthy` stays
// stuck `true`.
struct FailClosed {
    state: Arc<EmergencyState>,
    backend: Arc<Mutex<Backend>>,
}

impl Drop for FailClosed {
    fn drop(&mut self) {
        // Review fix (round 3, finding 1): `mark_monitor_unhealthy_and_stop` itself
        // ADVANCES the generation (it calls `trigger_stop` internally) — a generation
        // captured earlier (e.g. at the moment this guard was constructed) is already
        // stale by the time this runs. Cleanup must be scoped to the generation this
        // very stop just produced, or `spawn_emergency_cleanup`'s own staleness check
        // would discard it on arrival, defeating the whole point of this guard.
        let generation = self.state.mark_monitor_unhealthy_and_stop();
        spawn_emergency_cleanup(
            Arc::clone(&self.backend),
            Arc::clone(&self.state),
            generation,
        );
    }
}

// Drive 1.1c: spawns the independent monitor thread (event loop) and its supervisor
// (liveness probe) together. Returns as soon as both are launched — startup verification
// (XInput2 availability, event selection, keycode discovery) happens INSIDE the event
// loop thread, asynchronously; `state.monitor_healthy()` only becomes `true` once all of
// it has actually succeeded. There is no automatic restart in this entry (see this
// module's top doc comment) — recovering from ANY failure requires restarting the
// process.
pub fn spawn_monitor(
    display: String,
    state: Arc<EmergencyState>,
    backend: Arc<Mutex<Backend>>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("vision-emergency".into())
        .spawn(move || {
            // The guard's own cleanup is scoped by whatever generation
            // `mark_monitor_unhealthy_and_stop` actually produces WHEN IT FIRES, never a
            // value captured here at spawn time (see `FailClosed`'s own doc comment).
            let _guard = FailClosed {
                state: Arc::clone(&state),
                backend: Arc::clone(&backend),
            };
            let _ = run_monitor(&display, &state, &backend);
            // `_guard` drops here (or during an unwind if `run_monitor` or anything it
            // calls panics) — its `Drop` is unconditional; see `FailClosed`'s own doc
            // comment.
        })
}

fn run_monitor(
    display: &str,
    state: &Arc<EmergencyState>,
    backend: &Arc<Mutex<Backend>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Wrapped in `Arc` immediately — shared with the supervisor thread below, which
    // issues its own requests on this SAME connection while this loop blocks in
    // `wait_for_event` (x11rb's `RustConnection` is documented safe for exactly this).
    let (raw, screen) = RustConnection::connect(Some(display))?;
    let conn = Arc::new(raw);
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let root = conn.setup().roots[screen].root;
    conn.xinput_xi_select_events(
        root,
        &[xinput::EventMask {
            // 0 = XIAllDevices: raw events are only ever delivered via this pseudo-device
            // selection, never per a specific device, per the XInput2 protocol.
            deviceid: 0,
            mask: vec![xinput::XIEventMask::RAW_KEY_PRESS],
        }],
    )?
    .check()?;
    let mut escape_keycode =
        discover_escape_keycode(&*conn).ok_or("no Escape keycode in current keymap")?;

    // Review fix (condition 4): a separate, bounded liveness probe — distinct from "no
    // physical events arrived", which is a perfectly normal, healthy state this loop can
    // sit in indefinitely. Shares this SAME connection (x11rb's `RustConnection` is
    // documented safe to issue requests from other threads while one thread blocks in
    // `wait_for_event`) rather than opening a second one, so a probe genuinely exercises
    // the connection this loop depends on, not a different one that could still be fine
    // while this one is wedged.
    //
    // Review fix (round 3, finding 4): the spawn's own `Result` is now propagated (`?`)
    // instead of discarded — if the supervisor thread itself fails to start (e.g. OS
    // resource exhaustion), this function returns before ever reaching
    // `mark_monitor_healthy` below, so the monitor can never publish healthy with no
    // supervision actually running. The outer `FailClosed` guard (see `spawn_monitor`)
    // then fails closed exactly as it would for any other startup failure.
    spawn_supervisor(Arc::clone(&conn), Arc::clone(state), Arc::clone(backend))?;

    // Everything above must succeed before actuation can ever be considered available.
    // A no-op if the status has already moved to `MONITOR_FAILED` in the meantime (e.g.
    // the supervisor's own `FailClosed` already fired) — see `mark_monitor_healthy`'s own
    // doc comment.
    state.mark_monitor_healthy();

    let mut detector = EscapeGestureDetector::new(DOUBLE_ESCAPE_WINDOW);
    loop {
        let event = conn.wait_for_event()?;
        match event {
            Event::XinputRawKeyPress(raw) => {
                if raw.detail != u32::from(escape_keycode) {
                    continue;
                }
                let repeat =
                    u32::from(raw.flags) & u32::from(xinput::KeyEventFlags::KEY_REPEAT) != 0;
                let physical = classify_physical(&*conn, raw.sourceid);
                if detector.observe(repeat, physical, Instant::now()) {
                    let generation = state.trigger_stop();
                    // Review condition 3: handed off immediately, never awaited — the
                    // monitor's own loop resumes observing on the very next iteration
                    // regardless of how long cleanup takes or whether it succeeds.
                    spawn_emergency_cleanup(Arc::clone(backend), Arc::clone(state), generation);
                }
            }
            // Review fix (condition 4): the keyboard mapping can change during the
            // session (layout switch, remapping) — re-discovering the Escape keycode
            // here keeps the monitor correct rather than silently watching for a keycode
            // that may no longer mean Escape (or missing one that now does). Delivered
            // to every client automatically by the core protocol; no separate event-mask
            // selection is needed for it, unlike the XInput2 raw events above.
            Event::MappingNotify(_) => {
                escape_keycode = discover_escape_keycode(&*conn)
                    .ok_or("no Escape keycode after a keymap change")?;
            }
            _ => {}
        }
    }
}

// Drive 1.1c, review condition 4: an independent, bounded liveness probe — proves the
// SAME connection the event loop blocks on is genuinely responsive, never confusing "no
// physical events happened" (normal) with "this connection stopped answering" (not).
// Exits (dropping its own `FailClosed` guard, which marks the monitor unhealthy) the
// first time a probe fails OR doesn't answer within `SUPERVISION_TIMEOUT` — including if
// this very thread panics, per `FailClosed`'s own doc comment.
//
// Review fix (round 3, finding 4): returns the real `io::Result` of spawning the
// supervisor thread instead of discarding it — the caller (`run_monitor`) propagates a
// failure here with `?`, BEFORE ever publishing healthy, rather than silently running
// with no supervision at all.
fn spawn_supervisor(
    conn: Arc<RustConnection>,
    state: Arc<EmergencyState>,
    backend: Arc<Mutex<Backend>>,
) -> io::Result<thread::JoinHandle<()>> {
    // Test-only fault injection: there is no portable, deterministic way to make a real
    // OS thread spawn actually fail on demand, so this lets a test exercise the REAL
    // `run_monitor` control flow (not a reimplementation of it) for "the supervisor
    // itself never started" without needing OS-level resource exhaustion. Armed and
    // auto-disarmed by the test that uses it; always `false` outside `cargo test`.
    #[cfg(test)]
    if FORCE_SUPERVISOR_SPAWN_FAILURE.swap(false, Ordering::AcqRel) {
        return Err(io::Error::other("test-forced supervisor spawn failure"));
    }
    thread::Builder::new()
        .name("vision-emergency-supervisor".into())
        .spawn(move || {
            let _guard = FailClosed {
                state: Arc::clone(&state),
                backend,
            };
            loop {
                thread::sleep(SUPERVISION_INTERVAL);
                if !probe_once(&conn, SUPERVISION_TIMEOUT) {
                    return; // `_guard` drops here, marking unhealthy and cleaning up.
                }
            }
            // An unreachable `#[allow(unreachable_code)]`-free end: the loop above only
            // ever exits via the early `return`, keeping `_guard`'s unconditional Drop as
            // the single place this thread's exit is ever handled.
        })
}

// A cheap, harmless, bounded round-trip request on `conn` — `GetInputFocus` has no side
// effects and no special permissions, making it a safe choice purely to prove the
// connection answers. Bounded via a short-lived probing thread + channel (the SAME
// pattern `bounded_backend_release` uses), since x11rb itself has no built-in per-call
// read timeout — a genuinely hung connection could leave that inner thread blocked
// forever; this function still returns promptly either way, documented honestly as a
// residual limitation (see `bounded_backend_release`'s own doc comment for the same
// caveat elsewhere in this project).
fn probe_once(conn: &Arc<RustConnection>, timeout: Duration) -> bool {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let probe_conn = Arc::clone(conn);
    let spawned = thread::Builder::new()
        .name("vision-emergency-probe".into())
        .spawn(move || {
            let ok = probe_conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some();
            let _ = send.send(ok);
        });
    if spawned.is_err() {
        return false;
    }
    receive.recv_timeout(timeout).unwrap_or(false)
}

// Drive 1.1c, review condition 3: cleanup delegated to its own short-lived thread, never
// performed inline by the monitor or supervisor (see their own call sites and this
// module's top doc comment). Best-effort and bounded via `bounded_backend_release` (whose
// own bound now covers the release operation itself, not merely the lock wait — review
// condition 5) — a later `clear_emergency_stop` attempt is the authoritative, confirmed
// check; this is purely a proactive head start so a retained button doesn't sit untouched
// until an operator happens to call it.
//
// Review fix (condition 5): `generation` is the episode this cleanup was spawned FOR —
// checked again, fresh, right before the release actually runs (while already holding
// the backend lock, which is what makes this check race-free: a rearm needs that SAME
// lock to complete, so it cannot be racing past this point while we hold it). If a rearm
// (or an even newer stop) has already happened, this attempt backs off untouched —
// whatever the backend holds now belongs to a DIFFERENT episode, quite possibly a
// legitimate action admitted after the rearm, and must never be touched by a stale
// cleanup left over from a previous one.
pub fn spawn_emergency_cleanup(
    backend: Arc<Mutex<Backend>>,
    state: Arc<EmergencyState>,
    generation: u64,
) {
    let _ = thread::Builder::new()
        .name("vision-emergency-cleanup".into())
        .spawn(move || {
            server::bounded_backend_release(backend, crate::wire::IO_TIMEOUT, move |b| {
                if state.generation() != generation || !state.is_stopped() {
                    return true;
                }
                b.emergency_release()
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    // No X server, no thread, nothing time-dependent beyond plain `Instant` arithmetic —
    // exhaustively exercises the gesture/debounce logic condition 7 asked to be provable
    // without Xvfb.
    mod gesture_detector {
        use super::*;

        #[test]
        fn two_real_presses_within_the_window_trigger() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            let t0 = Instant::now();
            assert!(!detector.observe(false, true, t0));
            assert!(detector.observe(false, true, t0 + Duration::from_millis(200)));
        }

        #[test]
        fn a_single_press_never_triggers_alone() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            assert!(!detector.observe(false, true, Instant::now()));
        }

        #[test]
        fn two_presses_outside_the_window_do_not_trigger_but_the_second_restarts_the_count() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            let t0 = Instant::now();
            assert!(!detector.observe(false, true, t0));
            // Past the window: must NOT trigger...
            assert!(!detector.observe(false, true, t0 + Duration::from_millis(900)));
            // ...but that second press must itself have started a fresh countdown, not
            // been silently dropped — a third press shortly after DOES trigger.
            assert!(detector.observe(
                false,
                true,
                t0 + Duration::from_millis(900) + Duration::from_millis(100)
            ));
        }

        #[test]
        fn autorepeat_presses_are_invisible_and_never_substitute_for_a_second_deliberate_press() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            let t0 = Instant::now();
            assert!(!detector.observe(false, true, t0));
            // A burst of autorepeat must neither trigger nor reset the pending sequence.
            for i in 1..10 {
                assert!(!detector.observe(true, true, t0 + Duration::from_millis(10 * i)));
            }
            // The original press is still live — a genuine second press still triggers.
            assert!(detector.observe(false, true, t0 + Duration::from_millis(300)));
        }

        #[test]
        fn synthetic_presses_are_invisible_and_never_substitute_for_a_second_deliberate_press() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            let t0 = Instant::now();
            assert!(!detector.observe(false, true, t0));
            // A synthetic (XTEST-sourced) press must neither trigger nor reset.
            assert!(!detector.observe(false, false, t0 + Duration::from_millis(50)));
            assert!(detector.observe(false, true, t0 + Duration::from_millis(300)));
        }

        #[test]
        fn a_lone_synthetic_press_never_starts_a_sequence() {
            let mut detector = EscapeGestureDetector::new(Duration::from_millis(700));
            let t0 = Instant::now();
            assert!(!detector.observe(false, false, t0));
            // Immediately following with a REAL press must start fresh (count as the
            // FIRST of a new pair), not be treated as the second of a pair that was
            // never real to begin with.
            assert!(!detector.observe(false, true, t0 + Duration::from_millis(10)));
        }
    }

    mod emergency_state {
        use super::*;

        #[test]
        fn starts_unhealthy_and_unstopped() {
            let state = EmergencyState::new();
            assert!(!state.monitor_healthy());
            assert!(!state.is_stopped());
            assert_eq!(state.generation(), 0);
        }

        #[test]
        fn trigger_stop_always_bumps_generation_and_sets_stopped() {
            let state = EmergencyState::new();
            let g1 = state.trigger_stop();
            assert!(state.is_stopped());
            assert_eq!(state.generation(), g1);
            let g2 = state.trigger_stop();
            assert!(g2 > g1, "a second stop must still advance the generation");
            assert!(state.is_stopped());
        }

        #[test]
        fn try_clear_succeeds_only_against_the_exact_observed_generation() {
            let state = EmergencyState::new();
            let generation = state.trigger_stop();
            assert!(state.try_clear(generation + 1).is_err());
            assert!(state.is_stopped(), "a mismatched clear must change nothing");
            assert!(state.try_clear(generation).is_ok());
            assert!(!state.is_stopped());
        }

        // Review condition 1: a stop that occurs WHILE a clear attempt is in flight
        // (i.e. after the clear already captured its target generation, but before it
        // performs the CAS) must always win — the stale clear's CAS must fail, never
        // silently re-stop-then-clear the NEWER stop.
        #[test]
        fn a_new_stop_racing_a_stale_clear_always_wins() {
            let state = EmergencyState::new();
            let generation = state.trigger_stop();
            // A second, independent stop arrives before the clear's own CAS runs.
            state.trigger_stop();
            assert!(state.try_clear(generation).is_err());
            assert!(
                state.is_stopped(),
                "the newer stop must still be in effect after the stale clear fails"
            );
        }

        #[test]
        fn mark_monitor_unhealthy_and_stop_is_permanent_and_also_stops() {
            let state = EmergencyState::new();
            state.mark_monitor_healthy();
            assert!(state.monitor_healthy());
            state.mark_monitor_unhealthy_and_stop();
            assert!(!state.monitor_healthy());
            assert!(state.is_stopped());
        }

        // Review fix (round 3, finding 4): a late, legitimate "startup finished, publish
        // healthy" call must never be able to overwrite a permanent failure that already
        // landed first — `mark_monitor_healthy` is a one-way CAS guarded by
        // `MONITOR_NEVER_STARTED`, so once the status has moved to `MONITOR_FAILED` this
        // becomes a harmless no-op rather than clobbering it back to healthy.
        #[test]
        fn a_late_publish_of_healthy_can_never_overwrite_a_permanent_failure() {
            let state = EmergencyState::new();
            state.mark_monitor_unhealthy_and_stop();
            assert!(!state.monitor_healthy());
            assert!(state.is_stopped());

            // Simulates the exact race: the supervisor's own `FailClosed` already fired
            // (above) before the main monitor thread got around to calling this.
            state.mark_monitor_healthy();

            assert!(
                !state.monitor_healthy(),
                "a failure that already landed must never be overwritten by a later healthy publish"
            );
            assert!(state.is_stopped());
        }

        #[test]
        fn admission_guard_tracks_concurrent_in_flight_count_via_raii() {
            let state = Arc::new(EmergencyState::new());
            assert_eq!(state.admitted_count(), 0);
            let first = state.admit();
            assert_eq!(state.admitted_count(), 1);
            let second = state.admit();
            assert_eq!(state.admitted_count(), 2);
            drop(first);
            assert_eq!(state.admitted_count(), 1);
            drop(second);
            assert_eq!(state.admitted_count(), 0);
        }
    }

    // Review condition 4: `FailClosed` is the ONLY mechanism permitted to flip
    // `monitor_healthy` back to `false` on an exit path — these prove its `Drop` actually
    // fires unconditionally, including through a panic, without needing a real X server.
    mod fail_closed_guard {
        use super::*;

        #[test]
        fn dropping_the_guard_marks_the_monitor_unhealthy_and_stopped() {
            let state = Arc::new(EmergencyState::new());
            state.mark_monitor_healthy();
            assert!(state.monitor_healthy());
            assert!(!state.is_stopped());
            let backend = Arc::new(Mutex::new(Backend::Fixture));
            let guard = FailClosed {
                state: Arc::clone(&state),
                backend,
            };
            drop(guard);
            assert!(!state.monitor_healthy());
            assert!(state.is_stopped());
        }

        #[test]
        fn the_guard_fires_even_when_its_owning_thread_panics() {
            let state = Arc::new(EmergencyState::new());
            state.mark_monitor_healthy();
            let backend = Arc::new(Mutex::new(Backend::Fixture));
            let handle = {
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    let _guard = FailClosed { state, backend };
                    panic!("simulated monitor-thread failure");
                })
            };
            assert!(handle.join().is_err(), "the thread must actually panic");
            assert!(
                !state.monitor_healthy(),
                "a panicking monitor thread must still fail closed via the guard's Drop"
            );
            assert!(state.is_stopped());
        }
    }
}

// Real-Xvfb regression for the monitor's own device-classification pipeline — the one
// part of this module that genuinely needs a live X server to exercise honestly. Mirrors
// the Xvfb convention already used by capture/x11.rs and server.rs (only runs under
// AIVOR_TEST_XVFB=1, skips cleanly otherwise — see docs/VISION-3.md).
//
// Review condition 7 / this project's own standing honesty requirement: Xvfb gives no
// way to generate a key event that is NOT, at the XInput2 device level, sourced from one
// of the XTEST virtual devices — every synthetic injection available in this environment
// goes through `xtest_fake_input`. This test can therefore only prove the "negative" half
// of the guarantee end-to-end (a double-Escape delivered via XTEST is correctly ignored,
// using the REAL device enumeration and REAL classification logic against a real X
// server) — it does NOT and cannot prove that genuinely physical input would trigger the
// stop; that half is covered, as honestly as it can be without real hardware, by the pure
// `gesture_detector` tests above (which prove the gesture/debounce logic itself is
// correct) plus the integration test in server.rs that drives a real stop via the
// test-only `trigger_stop()` seam.
#[cfg(test)]
mod xvfb_tests {
    use super::*;

    fn xvfb_ready() -> Option<String> {
        if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
            return None;
        }
        std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
    }

    #[test]
    fn the_real_monitor_ignores_a_double_escape_delivered_via_xtest() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let state = Arc::new(EmergencyState::new());
        let backend = Arc::new(Mutex::new(Backend::Fixture));
        let _handle = spawn_monitor(display.clone(), Arc::clone(&state), backend)
            .expect("must spawn the monitor thread");

        let healthy_deadline = Instant::now() + Duration::from_secs(5);
        while !state.monitor_healthy() && Instant::now() < healthy_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            state.monitor_healthy(),
            "the monitor must become healthy against a real Xvfb display"
        );

        // A separate connection, standing in for "some other XTEST client" — exactly the
        // same mechanism act_click itself uses, and exactly what the monitor must ignore.
        let (conn, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = conn.setup().roots[screen].root;
        let escape_keycode =
            discover_escape_keycode(&conn).expect("Escape must be present in a real X keymap");
        let tap = |kind| {
            conn.xtest_fake_input(kind, escape_keycode, 0, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
        };
        use x11rb::protocol::{
            xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT},
            xtest::ConnectionExt as _,
        };
        tap(KEY_PRESS_EVENT);
        tap(KEY_RELEASE_EVENT);
        thread::sleep(Duration::from_millis(100));
        tap(KEY_PRESS_EVENT);
        tap(KEY_RELEASE_EVENT);

        thread::sleep(Duration::from_millis(300));
        assert!(
            !state.is_stopped(),
            "a double-Escape delivered via XTEST must never trigger the physical kill switch"
        );
    }

    // Review fix (round 3, finding 4): if the supervisor thread itself never actually
    // starts, the monitor must never publish healthy — exercises the REAL `spawn_monitor`
    // → `run_monitor` → `spawn_supervisor` control flow (via the fault-injection seam,
    // since a real OS thread-spawn failure can't be forced portably), proving
    // `mark_monitor_healthy` is genuinely unreachable on this path, not merely that it
    // would be skipped in theory.
    #[test]
    fn a_supervisor_that_fails_to_spawn_never_lets_the_monitor_publish_healthy() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        FORCE_SUPERVISOR_SPAWN_FAILURE.store(true, Ordering::Release);
        let state = Arc::new(EmergencyState::new());
        let backend = Arc::new(Mutex::new(Backend::Fixture));
        let _handle = spawn_monitor(display, Arc::clone(&state), backend)
            .expect("must spawn the monitor thread");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.is_stopped() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            state.is_stopped(),
            "a supervisor that fails to spawn must still fail the WHOLE monitor closed"
        );
        assert!(
            !state.monitor_healthy(),
            "healthy must never be published when the supervisor never actually started"
        );
    }

    // Review condition 4's central distinction: "no physical events happened" is a normal,
    // healthy state this loop can sit in indefinitely — it must never be confused with
    // "the connection stopped answering". Idle for well over two full supervision
    // intervals, with zero key events of any kind, must leave the monitor just as healthy
    // as the moment it started.
    #[test]
    fn the_supervisor_keeps_the_monitor_healthy_through_idle_silence_with_no_physical_events() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let state = Arc::new(EmergencyState::new());
        let backend = Arc::new(Mutex::new(Backend::Fixture));
        let _handle = spawn_monitor(display, Arc::clone(&state), backend)
            .expect("must spawn the monitor thread");

        let healthy_deadline = Instant::now() + Duration::from_secs(5);
        while !state.monitor_healthy() && Instant::now() < healthy_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(state.monitor_healthy());

        // Comfortably past two full SUPERVISION_INTERVAL ticks with nothing happening.
        thread::sleep(SUPERVISION_INTERVAL * 2 + Duration::from_millis(500));
        assert!(
            state.monitor_healthy(),
            "pure silence (no physical events) must never be mistaken for an unhealthy monitor"
        );
        assert!(!state.is_stopped());
    }

    // Review condition 4: the keyboard mapping can change mid-session (layout switch,
    // explicit remap) — `MappingNotify` must be handled without ever breaking the
    // monitor's own loop (which would otherwise silently leave `monitor_healthy` stuck,
    // or — correctly, per `FailClosed` — flip it to unhealthy on any real error).
    #[test]
    fn a_keymap_change_is_handled_without_breaking_the_monitor() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let state = Arc::new(EmergencyState::new());
        let backend = Arc::new(Mutex::new(Backend::Fixture));
        let _handle = spawn_monitor(display.clone(), Arc::clone(&state), backend)
            .expect("must spawn the monitor thread");

        let healthy_deadline = Instant::now() + Duration::from_secs(5);
        while !state.monitor_healthy() && Instant::now() < healthy_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(state.monitor_healthy());

        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
        let keycode = discover_escape_keycode(&conn).expect("Escape must be present");
        // A harmless, idempotent remap of this single keycode back to Escape — real
        // clients broadcast exactly this kind of request on a genuine layout change, and
        // the X server delivers `MappingNotify` to every client automatically.
        conn.change_keyboard_mapping(1, keycode, 1, &[ESCAPE_KEYSYM])
            .unwrap()
            .check()
            .unwrap();

        thread::sleep(Duration::from_millis(300));
        assert!(
            state.monitor_healthy(),
            "handling a keymap change must never break the monitor's own event loop"
        );
        assert!(!state.is_stopped());
    }

    // Review condition 4: the liveness probe itself, in isolation, must succeed against a
    // genuinely live connection — the positive half of the "distinguish health from
    // silence" guarantee (the negative half — a connection that stops answering — is not
    // reproducible under Xvfb without killing the X server out from under the whole test
    // process; see this module's own honesty convention).
    #[test]
    fn probe_once_succeeds_against_a_real_live_connection() {
        let Some(display) = xvfb_ready() else {
            eprintln!(
                "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see docs/VISION-3.md)"
            );
            return;
        };
        let (conn, _screen) = RustConnection::connect(Some(&display)).unwrap();
        let conn = Arc::new(conn);
        assert!(probe_once(&conn, SUPERVISION_TIMEOUT));
    }

    // Review fix (round 3, finding 1): `FailClosed::drop` must scope its cleanup to the
    // generation `mark_monitor_unhealthy_and_stop` actually just produced, never one
    // captured earlier — proven here against a REAL retained X11 button, not just the
    // `stopped`/`monitor_healthy` flags (which the earlier, buggy version also flipped
    // correctly; only the cleanup's own staleness guard was silently discarding the
    // release). This reproduces the exact failure mode: the generation observed when the
    // guard was first stood up is deliberately stale by the time it drops.
    mod fail_closed_releases_real_hardware {
        use super::*;
        use crate::capture::{ActuationFailure, ActuationTarget, Button, X11};
        use std::{
            io::{BufRead, BufReader},
            process::{Child, ChildStdout, Command, Stdio},
        };

        struct Fixture {
            child: Child,
            stdout: BufReader<ChildStdout>,
        }

        impl Fixture {
            fn spawn() -> Self {
                let mut child = Command::new("python3")
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/x11_click_fixture.py"
                    ))
                    .args(["420", "270"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Self { child, stdout }
            }

            fn window(&mut self) -> u32 {
                let mut line = String::new();
                self.stdout
                    .read_line(&mut line)
                    .expect("fixture stdout closed unexpectedly");
                let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                value["window"].as_u64().unwrap() as u32
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        fn leave_a_retained_button(x11: &mut X11, owner: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = x11
                .capture(deadline, &|| true)
                .expect("capture must succeed against the real fixture window");
            let target = ActuationTarget {
                anchor_rect: snapshot.window_rect.unwrap(),
                frame_size: [snapshot.width, snapshot.height],
                point: [(snapshot.width / 2) as i64, (snapshot.height / 2) as i64],
            };
            x11.force_send_failure_in(3); // Motion, Press (real), Release (synthetic failure)
            let result = x11.act_click(target, Button::Left, owner, &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "INTERNAL",
                    physical_effect: true
                }),
                "setup precondition: the release must have failed, leaving a real retained button"
            );
            assert!(
                x11.is_held_by(owner),
                "setup precondition: must be retained"
            );
        }

        fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
            while Instant::now() < deadline {
                if done() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            done()
        }

        #[test]
        fn a_simulated_monitor_failure_actually_releases_a_retained_button_not_just_the_flags() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "owner");
            let backend = Arc::new(Mutex::new(Backend::X11(Box::new(x11))));
            let state = Arc::new(EmergencyState::new());
            state.mark_monitor_healthy();

            // Deliberately stale: an earlier version of `FailClosed` captured exactly
            // this value at construction time and handed it to `spawn_emergency_cleanup`
            // unchanged — but `mark_monitor_unhealthy_and_stop` (called from `Drop`)
            // ADVANCES the generation, so that captured value is already one behind by
            // the time cleanup actually needs it.
            let stale_generation_if_captured_too_early = state.generation();

            let guard = FailClosed {
                state: Arc::clone(&state),
                backend: Arc::clone(&backend),
            };
            drop(guard);

            assert!(!state.monitor_healthy());
            assert!(state.is_stopped());
            assert_ne!(
                stale_generation_if_captured_too_early,
                state.generation(),
                "the stop triggered by this guard must have advanced the generation"
            );

            let deadline = Instant::now() + wire_io_timeout() + Duration::from_secs(1);
            let released = wait_until(deadline, || {
                let guard = backend.lock().unwrap();
                let Backend::X11(x11) = &*guard else {
                    panic!("expected the X11 backend")
                };
                !x11.is_held_by("owner")
            });
            assert!(
                released,
                "a monitor failure must actually release what it was holding, not just flip stopped/healthy"
            );
        }

        fn wire_io_timeout() -> Duration {
            crate::wire::IO_TIMEOUT
        }
    }
}
