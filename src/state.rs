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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Observer,
    Control,
}

pub type Ticket = u64;

struct Frame {
    size: [usize; 2],
    pixels: Arc<[u8]>,
    expires: Instant,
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
    frames: HashMap<String, Frame>,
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
                        frames: HashMap::new(),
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

    pub fn act_ticket(&self, id: &str) -> Option<Ticket> {
        self.sessions.get(id)?.act_grant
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
            },
        );
        Ok(id)
    }

    pub fn frame(
        &self,
        session_id: &str,
        frame_id: &str,
        now: Instant,
    ) -> Option<(Arc<[u8]>, [usize; 2], Instant)> {
        let frame = self.sessions.get(session_id)?.frames.get(frame_id)?;
        (frame.expires > now).then(|| (Arc::clone(&frame.pixels), frame.size, frame.expires))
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
}
