use std::{
    collections::HashMap,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

pub const FRAME_TTL: Duration = Duration::from_secs(10);
const SESSION_BYTES: usize = 8 * 1024 * 1024;
const TOTAL_BYTES: usize = 16 * 1024 * 1024;
const SESSION_FRAMES: usize = 2;
// Drive 1.1b: bounds memory for a single session's action-dedup table. Reaching it
// refuses NEW client-chosen ids outright (LIMIT_EXCEEDED) rather than evicting an
// existing entry — an Uncertain entry in particular must never be silently dropped just
// to make room, since dropping it is indistinguishable from "safe to repeat" to a client
// that later resends the same id.
const MAX_ACTIONS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Observer,
    Control,
}

pub type Ticket = u64;
// Drive 1.1b: pixels, pixel dimensions, expiry, and (X11 only) the root-coordinate anchor
// a later actuation transforms frame-pixel coordinates through.
pub type FrameView = (Arc<[u8]>, [usize; 2], Instant, Option<[i32; 4]>);

struct Frame {
    size: [usize; 2],
    pixels: Arc<[u8]>,
    expires: Instant,
    // Drive 1.1b: the window's root-coordinate rect at the moment THIS frame was
    // captured (`capture::Snapshot::window_rect`) — `None` for the fixture backend.
    // act_click/act_move revalidate this against the window's CURRENT geometry (zero
    // tolerance) before transforming a frame-pixel coordinate through it; a frame with no
    // anchor can never back an actuation, by construction, not by a runtime check anyone
    // could forget.
    anchor: Option<[i32; 4]>,
}

struct Session {
    role: Role,
    grant: Option<Ticket>,
    // Drive 1.1a: a second, fully independent grant. Capture and actuation are separate
    // permissions from the wire down to this struct — authorizing or revoking one must
    // never read or write the other's field, and each has its own generation counter
    // below so a capture revoke/reauthorize can never bump an actuation ticket or vice
    // versa. There is no physical actuation backend yet (see server.rs's
    // `actuation_enabled`/ACTUATION_DISABLED) — this field exists purely as the
    // permission plumbing Drive 1.1b+ will read from.
    act_grant: Option<Ticket>,
    // Drive 1.1c: the emergency generation `act_grant` (when `Some`) was minted under —
    // opaque to `State` itself (just a `u64` it never interprets), compared by the
    // caller against the LIVE emergency generation to decide whether this grant is still
    // usable. This is what lets an active stop invalidate every existing grant's
    // observable authorization status INSTANTLY, from the moment the stop itself happens
    // (a lock-free generation bump in `emergency.rs`), without the monitor or anyone else
    // needing to touch `State` at all — the invalidation is a property of the READ, not
    // a write that has to race to keep up with the stop.
    act_grant_epoch: u64,
    frames: HashMap<String, Frame>,
    // Drive 1.1b: client-chosen action ids, scoped to this session and permanent for
    // its lifetime — never cleared on revoke/reauthorize. See ActionLookup's doc
    // comment for why a used id is never reusable again, in any later generation.
    actions: HashMap<String, ActionRecord>,
}

// Drive 1.1b: the four outcomes a physical actuation request may end in, exactly as
// required: an action that was refused before any physical event was sent is distinct
// from one whose effect is genuinely unknown because it was interrupted mid-flight.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ActionStatus {
    Pending,
    Succeeded,
    Rejected,
    Uncertain,
}

struct ActionRecord {
    params_hash: u64,
    status: ActionStatus,
    // Only meaningful (Some) when `status == Rejected` — the specific reason a Rejected
    // action never sent any physical event, so a repeated lookup reports the exact same
    // error a fresh attempt would have, instead of a generic one.
    error: Option<&'static str>,
}

// Drive 1.1b: what a caller should do with a given (clientActionId, params) pair before
// dispatching anything. `Fresh` is reported ONLY for an id this session has genuinely
// never seen before — once any record exists for an id, it is permanently claimed for
// that session's whole lifetime, regardless of how many times actuation is revoked and
// reauthorized in between. This is deliberate: an id is a client-chosen, potentially
// observable/replayable value, and letting it become `Fresh` again after a generation
// change would let a captured old request execute for real under a later authorization.
#[derive(Debug, PartialEq, Eq)]
pub enum ActionLookup {
    Fresh,
    InFlight,
    Known(ActionStatus, Option<&'static str>),
    Conflict,
}

#[derive(Default)]
pub struct State {
    sessions: HashMap<String, Session>,
    grant_serial: Ticket,
    act_grant_serial: Ticket,
}

pub fn opaque_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl State {
    pub fn open(&mut self, role: Role) -> io::Result<String> {
        loop {
            let id = opaque_id()?;
            if !self.sessions.contains_key(&id) {
                self.sessions.insert(
                    id.clone(),
                    Session {
                        role,
                        grant: None,
                        act_grant: None,
                        act_grant_epoch: 0,
                        frames: HashMap::new(),
                        actions: HashMap::new(),
                    },
                );
                return Ok(id);
            }
        }
    }

    pub fn close(&mut self, id: &str) {
        self.sessions.remove(id);
    }

    pub fn set_grant(&mut self, id: &str, authorized: bool) -> bool {
        let Some(session) = self
            .sessions
            .get_mut(id)
            .filter(|s| s.role == Role::Observer)
        else {
            return false;
        };
        // Repeated authorization is idempotent. Revocation invalidates the
        // previous ticket even when the operator immediately grants again.
        if authorized && session.grant.is_none() {
            let Some(serial) = self.grant_serial.checked_add(1) else {
                return false;
            };
            self.grant_serial = serial;
            session.grant = Some(serial);
        } else if !authorized {
            session.grant = None;
            session.frames.clear();
        }
        true
    }

    pub fn ticket(&self, id: &str) -> Option<Ticket> {
        self.sessions.get(id)?.grant
    }

    // Drive 1.1a: the actuation-plane twin of set_grant/ticket above, deliberately
    // duplicated rather than parameterized over a grant field — a shared helper would
    // tempt a future change to thread one generation counter through both, which is
    // exactly the coupling this permission model must never have. Unlike set_grant,
    // revoking an actuation grant never touches `frames` — frames are a capture-only
    // resource; there is nothing actuation-owned to release here yet in 1.1a (Drive
    // 1.1b+ will track held keys/buttons separately, per session, not here).
    pub fn set_act_grant(&mut self, id: &str, authorized: bool) -> bool {
        let Some(session) = self
            .sessions
            .get_mut(id)
            .filter(|s| s.role == Role::Observer)
        else {
            return false;
        };
        if authorized && session.act_grant.is_none() {
            let Some(serial) = self.act_grant_serial.checked_add(1) else {
                return false;
            };
            self.act_grant_serial = serial;
            session.act_grant = Some(serial);
        } else if !authorized {
            session.act_grant = None;
        }
        true
    }

    // Drive 1.1c: production code consults `act_ticket_valid_at` instead everywhere that
    // "is this session's grant currently usable" matters (capabilities, admission) — see
    // its own doc comment. This plain, epoch-oblivious lookup survives as a test-only
    // introspection helper (e.g. confirming a grant is still PHYSICALLY present in
    // `State` even while its epoch has gone stale, or absent after a revoke).
    #[cfg(test)]
    pub fn act_ticket(&self, id: &str) -> Option<Ticket> {
        self.sessions.get(id)?.act_grant
    }

    // Drive 1.1c: the SAME grant/idempotency semantics as `set_act_grant(id, true)` —
    // implemented by calling it directly — plus stamping the emergency generation this
    // grant was minted under, atomically within this same call (one `State` lock
    // acquisition from the caller's side). `epoch` is opaque here; see `act_grant_epoch`'s
    // own doc comment.
    pub fn set_act_grant_at_epoch(&mut self, id: &str, epoch: u64) -> bool {
        if !self.set_act_grant(id, true) {
            return false;
        }
        if let Some(session) = self.sessions.get_mut(id) {
            session.act_grant_epoch = epoch;
        }
        true
    }

    // Drive 1.1c: returns the ticket only if a grant exists AND it was minted under
    // EXACTLY `epoch` — `None` for an absent grant, same as `act_ticket`, but ALSO
    // `None` for a grant that exists but was minted under a now-stale generation (an
    // emergency stop happened since). This is the authoritative "is this session's
    // actuation authorization usable right now" check — used wherever that truthfully
    // observable status matters (capabilities, admission), never by the dedup/worker
    // machinery that already has its own, separate, lock-free stop check.
    pub fn act_ticket_valid_at(&self, id: &str, epoch: u64) -> Option<Ticket> {
        let session = self.sessions.get(id)?;
        let ticket = session.act_grant?;
        (session.act_grant_epoch == epoch).then_some(ticket)
    }

    // Drive 1.1c: called ONLY by a confirmed, successful emergency rearm
    // (`clear_emergency_stop`) — revokes every open session's actuation grant
    // unconditionally, before availability is republished. "Tras el rearme, cada sesión
    // necesita una nueva autorización explícita": an old ticket must never silently
    // survive a stop/clear cycle, so this never checks whether a session even had one —
    // it simply ensures none does, same effect as calling `set_act_grant(id, false)` for
    // every session, without needing each session's id individually.
    pub fn revoke_all_act_grants(&mut self) {
        for session in self.sessions.values_mut() {
            session.act_grant = None;
        }
    }

    // Review fix: a clientActionId, once used by a session, is claimed PERMANENTLY for
    // that session — never just "for its generation". The previous version treated a
    // record whose stored ticket didn't match the CURRENT ticket as `Fresh`, meaning a
    // captured/replayed request bearing an old (but otherwise valid-looking) id could be
    // resent after a revoke+reauthorize and be executed as if it were a genuinely new
    // action — exactly backwards from the intent ("no permitir que solicitudes antiguas
    // reenviadas recuperen capacidad de actuación bajo una nueva generación"). The ticket
    // is still recorded on the entry (for audit/diagnostics — see ActionRecord), but it
    // is no longer part of the Fresh/Known/Conflict decision: ANY existing record for
    // this id, from ANY past generation, is resolved exactly like one from the current
    // generation. The only way to execute a genuinely new action is a client-chosen id
    // that has never been seen before for this session, full stop — never mutates,
    // never records a Pending entry itself. A caller must follow `Fresh` with
    // `begin_action` before actually dispatching anything, so a lookup alone can be used
    // freely (including from a second, independent check) without any side effect on the
    // table.
    pub fn action_lookup(
        &self,
        session_id: &str,
        client_action_id: &str,
        params_hash: u64,
    ) -> Option<ActionLookup> {
        let session = self.sessions.get(session_id)?;
        let Some(record) = session.actions.get(client_action_id) else {
            return Some(ActionLookup::Fresh);
        };
        if record.params_hash != params_hash {
            return Some(ActionLookup::Conflict);
        }
        Some(match record.status {
            ActionStatus::Pending => ActionLookup::InFlight,
            other => ActionLookup::Known(other, record.error),
        })
    }

    // Records a NEW Pending entry. Callers must have just observed `Fresh` from
    // `action_lookup` — this does not re-check that itself, since the two must be called
    // back to back under the same state-lock critical section to avoid a TOCTOU gap
    // between them.
    pub fn begin_action(
        &mut self,
        session_id: &str,
        client_action_id: &str,
        params_hash: u64,
    ) -> Result<(), &'static str> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or("SESSION_UNAVAILABLE")?;
        if !session.actions.contains_key(client_action_id) && session.actions.len() >= MAX_ACTIONS {
            return Err("LIMIT_EXCEEDED");
        }
        session.actions.insert(
            client_action_id.to_owned(),
            ActionRecord {
                params_hash,
                status: ActionStatus::Pending,
                error: None,
            },
        );
        Ok(())
    }

    // Review fix: since a clientActionId can now only ever be begin()'d once per session
    // (for its entire lifetime, not per generation — action_lookup above never reports
    // `Fresh` for an id that already has a record), there is no longer a scenario where a
    // "stale" worker's finish_action could race against a "newer" one for the SAME id —
    // there is only ever one record per id, full stop. `error` is only meaningful (and
    // only ever read back) when `status` is `Rejected`.
    pub fn finish_action(
        &mut self,
        session_id: &str,
        client_action_id: &str,
        status: ActionStatus,
        error: Option<&'static str>,
    ) {
        if let Some(record) = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.actions.get_mut(client_action_id))
        {
            record.status = status;
            record.error = error;
        }
    }

    pub fn expire(&mut self, now: Instant) {
        for session in self.sessions.values_mut() {
            session.frames.retain(|_, frame| frame.expires > now);
        }
    }

    pub fn insert(
        &mut self,
        session_id: &str,
        ticket: Ticket,
        pixels: Arc<[u8]>,
        size: [usize; 2],
        anchor: Option<[i32; 4]>,
        now: Instant,
    ) -> Result<String, &'static str> {
        if self.ticket(session_id) != Some(ticket) {
            return Err("CAPTURE_NOT_AUTHORIZED");
        }
        self.expire(now);
        let total: usize = self
            .sessions
            .values()
            .flat_map(|s| s.frames.values())
            .map(|frame| frame.pixels.len())
            .sum();
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or("CAPTURE_NOT_AUTHORIZED")?;
        let used: usize = session
            .frames
            .values()
            .map(|frame| frame.pixels.len())
            .sum();
        if size[0] == 0
            || size[1] == 0
            || size[0] > 1920
            || size[1] > 1080
            || pixels.len() != size[0] * size[1] * 3
            || session.frames.len() >= SESSION_FRAMES
            || used + pixels.len() > SESSION_BYTES
            || total + pixels.len() > TOTAL_BYTES
        {
            return Err("LIMIT_EXCEEDED");
        }
        let id = loop {
            let candidate = opaque_id().map_err(|_| "INTERNAL")?;
            if !session.frames.contains_key(&candidate) {
                break candidate;
            }
        };
        session.frames.insert(
            id.clone(),
            Frame {
                size,
                pixels,
                expires: now + FRAME_TTL,
                anchor,
            },
        );
        Ok(id)
    }

    pub fn frame(&self, session_id: &str, frame_id: &str, now: Instant) -> Option<FrameView> {
        let frame = self.sessions.get(session_id)?.frames.get(frame_id)?;
        (frame.expires > now).then(|| {
            (
                Arc::clone(&frame.pixels),
                frame.size,
                frame.expires,
                frame.anchor,
            )
        })
    }

    pub fn release(&mut self, session_id: &str, frame_id: &str) {
        if let Some(session) = self.sessions.get_mut(session_id) {
            session.frames.remove(frame_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_and_revoke_drop_ownership_of_all_frames() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_grant(&id, true));
        let ticket = state.ticket(&id).unwrap();
        let now = Instant::now();
        let pixels: Arc<[u8]> = vec![0; crate::fixture::FRAME_BYTES].into();
        state
            .insert(
                &id,
                ticket,
                pixels.clone(),
                [crate::fixture::WIDTH, crate::fixture::HEIGHT],
                None,
                now,
            )
            .unwrap();
        assert_eq!(Arc::strong_count(&pixels), 2);
        state.set_grant(&id, false);
        assert_eq!(Arc::strong_count(&pixels), 1);
        state.set_grant(&id, true);
        let new_ticket = state.ticket(&id).unwrap();
        assert_ne!(ticket, new_ticket);
        assert_eq!(
            state.insert(
                &id,
                ticket,
                pixels.clone(),
                [crate::fixture::WIDTH, crate::fixture::HEIGHT],
                None,
                now
            ),
            Err("CAPTURE_NOT_AUTHORIZED")
        );
        state
            .insert(
                &id,
                new_ticket,
                pixels.clone(),
                [crate::fixture::WIDTH, crate::fixture::HEIGHT],
                None,
                now,
            )
            .unwrap();
        state.close(&id);
        assert_eq!(state.ticket(&id), None);
        assert_eq!(Arc::strong_count(&pixels), 1);
    }

    #[test]
    fn capture_and_actuation_grants_are_fully_independent() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();

        // Authorizing capture must never authorize actuation.
        assert!(state.set_grant(&id, true));
        assert!(state.ticket(&id).is_some());
        assert_eq!(state.act_ticket(&id), None);

        // Authorizing actuation on top must never touch the (already-granted) capture
        // ticket. The two tickets are drawn from separate generation counters
        // (grant_serial vs act_grant_serial), so their raw numeric values may coincide
        // (both start from the same origin) without that implying any shared state —
        // the behavioral assertions below (revoking one never affects the other) are
        // what actually proves independence, not the numeric values themselves.
        assert!(state.set_act_grant(&id, true));
        let capture_ticket = state.ticket(&id).unwrap();
        let act_ticket = state.act_ticket(&id).unwrap();

        // Revoking capture must never revoke actuation.
        state.set_grant(&id, false);
        assert_eq!(state.ticket(&id), None);
        assert_eq!(
            state.act_ticket(&id),
            Some(act_ticket),
            "revoking capture must never affect the actuation grant"
        );

        // Reauthorizing capture mints a new capture ticket, again without touching
        // actuation's.
        state.set_grant(&id, true);
        let new_capture_ticket = state.ticket(&id).unwrap();
        assert_ne!(capture_ticket, new_capture_ticket);
        assert_eq!(state.act_ticket(&id), Some(act_ticket));

        // And the reverse direction: revoking actuation must never revoke capture.
        state.set_act_grant(&id, false);
        assert_eq!(state.act_ticket(&id), None);
        assert_eq!(state.ticket(&id), Some(new_capture_ticket));
    }

    #[test]
    fn revoking_and_reauthorizing_actuation_mints_a_new_ticket_that_invalidates_the_previous_generation()
     {
        // Review fix: the independence test above revokes actuation once and stops —
        // it never proves that a SUBSEQUENT reauthorization is a genuinely new
        // generation, not a resumption of the old one. This is the actuation-plane
        // mirror of state.rs's own close_and_revoke_drop_ownership_of_all_frames,
        // which already proves exactly this for capture via ticket inequality. There is
        // no actuation-owned resource to assert against yet in 1.1a (no physical
        // action/insert exists to reject with a stale ticket the way state::insert()
        // already does for capture) — ticket identity itself is the only thing to
        // assert on at this layer, and it is asserted precisely here.
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();

        assert!(state.set_act_grant(&id, true));
        let first_generation = state.act_ticket(&id).unwrap();

        state.set_act_grant(&id, false);
        assert_eq!(
            state.act_ticket(&id),
            None,
            "revocation must clear the ticket outright, not merely mark it stale"
        );

        assert!(state.set_act_grant(&id, true));
        let second_generation = state.act_ticket(&id).unwrap();
        assert_ne!(
            first_generation, second_generation,
            "reauthorizing after a revoke must mint a strictly new generation, never resume the revoked one"
        );

        // The old generation is gone for good — nothing reads it back as current, and a
        // third revoke+reauthorize cycle keeps advancing, never cycling back.
        assert_ne!(state.act_ticket(&id), Some(first_generation));
        assert_eq!(state.act_ticket(&id), Some(second_generation));

        state.set_act_grant(&id, false);
        assert!(state.set_act_grant(&id, true));
        let third_generation = state.act_ticket(&id).unwrap();
        assert_ne!(third_generation, first_generation);
        assert_ne!(third_generation, second_generation);
    }

    #[test]
    fn set_act_grant_is_idempotent_and_scoped_to_observer_sessions() {
        let mut state = State::default();
        let observer = state.open(Role::Observer).unwrap();
        let control = state.open(Role::Control).unwrap();

        // Repeated authorization without an intervening revoke keeps the same ticket
        // (idempotent), matching set_grant's existing contract for capture.
        assert!(state.set_act_grant(&observer, true));
        let first = state.act_ticket(&observer).unwrap();
        assert!(state.set_act_grant(&observer, true));
        assert_eq!(state.act_ticket(&observer), Some(first));

        // A control-role session can never itself hold an actuation grant — it only
        // ever administers other sessions' grants (mirrors capture's existing rule).
        assert!(!state.set_act_grant(&control, true));
        assert_eq!(state.act_ticket(&control), None);

        // An unknown session id is rejected rather than silently creating state.
        assert!(!state.set_act_grant("not-a-real-session-id", true));
    }

    #[test]
    fn close_drops_the_actuation_grant_along_with_the_capture_grant() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_grant(&id, true));
        assert!(state.set_act_grant(&id, true));
        state.close(&id);
        assert_eq!(state.ticket(&id), None);
        assert_eq!(state.act_ticket(&id), None);
    }

    #[test]
    fn a_fresh_client_action_id_proceeds_and_then_resolves_to_its_recorded_outcome() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));

        assert_eq!(
            state.action_lookup(&id, "a1", 42),
            Some(ActionLookup::Fresh)
        );
        state.begin_action(&id, "a1", 42).unwrap();
        assert_eq!(
            state.action_lookup(&id, "a1", 42),
            Some(ActionLookup::InFlight),
            "a second lookup while still Pending must never look Fresh again"
        );

        state.finish_action(&id, "a1", ActionStatus::Succeeded, None);
        assert_eq!(
            state.action_lookup(&id, "a1", 42),
            Some(ActionLookup::Known(ActionStatus::Succeeded, None))
        );
        // Repeating the identical id+params must keep returning the cached outcome,
        // never re-executing.
        assert_eq!(
            state.action_lookup(&id, "a1", 42),
            Some(ActionLookup::Known(ActionStatus::Succeeded, None))
        );
    }

    #[test]
    fn the_same_client_action_id_with_different_params_is_a_conflict_not_a_replay() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));

        state.begin_action(&id, "a1", 42).unwrap();
        state.finish_action(&id, "a1", ActionStatus::Succeeded, None);

        assert_eq!(
            state.action_lookup(&id, "a1", 999),
            Some(ActionLookup::Conflict),
            "reusing an id with different parameters must never be treated as the same action"
        );
    }

    #[test]
    fn an_uncertain_outcome_is_never_silently_replayed_or_dropped() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));

        state.begin_action(&id, "a1", 42).unwrap();
        state.finish_action(&id, "a1", ActionStatus::Uncertain, None);

        for _ in 0..5 {
            assert_eq!(
                state.action_lookup(&id, "a1", 42),
                Some(ActionLookup::Known(ActionStatus::Uncertain, None)),
                "an uncertain outcome must keep reporting as uncertain, indefinitely — never flip to success, failure, or silently vanish"
            );
        }
    }

    #[test]
    fn a_client_action_id_is_claimed_permanently_for_a_session_never_replayable_across_generations()
    {
        // Review fix: reusing a clientActionId after a revoke+reauthorize must NEVER be
        // treated as a genuinely new action — that would let a captured/replayed old
        // request execute for real under a new authorization, exactly backwards from
        // "no permitir que solicitudes antiguas reenviadas recuperen capacidad de
        // actuación bajo una nueva generación." Once used, an id is claimed for the
        // whole lifetime of the session, regardless of how many times actuation is
        // revoked and reauthorized.
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));
        let old_ticket = state.act_ticket(&id).unwrap();
        state.begin_action(&id, "a1", 42).unwrap();
        state.finish_action(&id, "a1", ActionStatus::Succeeded, None);

        state.set_act_grant(&id, false);
        assert!(state.set_act_grant(&id, true));
        let new_ticket = state.act_ticket(&id).unwrap();
        assert_ne!(old_ticket, new_ticket);

        // The exact same id, same params, under the brand new generation: still resolves
        // to the ORIGINAL recorded outcome — never re-executed, never treated as Fresh.
        assert_eq!(
            state.action_lookup(&id, "a1", 42),
            Some(ActionLookup::Known(ActionStatus::Succeeded, None)),
            "a replayed id must never be able to start a new action under a later generation"
        );

        // An Uncertain outcome is preserved exactly the same way — reauthorization must
        // never convert it into permission to repeat it.
        let id2 = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id2, true));
        state.begin_action(&id2, "a2", 7).unwrap();
        state.finish_action(&id2, "a2", ActionStatus::Uncertain, None);
        assert!(state.set_act_grant(&id2, false));
        assert!(state.set_act_grant(&id2, true));
        assert_eq!(
            state.action_lookup(&id2, "a2", 7),
            Some(ActionLookup::Known(ActionStatus::Uncertain, None)),
            "an uncertain outcome must survive reauthorization unchanged — never silently cleared or replayable"
        );
    }

    #[test]
    fn a_genuinely_new_client_action_id_still_works_after_reauthorization() {
        // The fix above must not make the dedup table "stuck" — a session that revokes
        // and reauthorizes must still be able to issue brand new actions, just never
        // reusing a previously-seen id.
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));
        state.begin_action(&id, "a1", 42).unwrap();
        state.finish_action(&id, "a1", ActionStatus::Succeeded, None);

        assert!(state.set_act_grant(&id, false));
        assert!(state.set_act_grant(&id, true));

        assert_eq!(
            state.action_lookup(&id, "a-never-seen-before", 1),
            Some(ActionLookup::Fresh)
        );
    }

    #[test]
    fn the_action_table_is_bounded_per_session() {
        let mut state = State::default();
        let id = state.open(Role::Observer).unwrap();
        assert!(state.set_act_grant(&id, true));

        for i in 0..MAX_ACTIONS {
            state.begin_action(&id, &format!("a{i}"), 0).unwrap();
        }
        assert_eq!(
            state.begin_action(&id, "one-too-many", 0),
            Err("LIMIT_EXCEEDED")
        );
        // An existing id already accounted for must still be updatable (not itself
        // blocked by the cap it's already within).
        state.begin_action(&id, "a0", 0).unwrap();
    }
}
