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
    frames: HashMap<String, Frame>,
}

#[derive(Default)]
pub struct State {
    sessions: HashMap<String, Session>,
    grant_serial: Ticket,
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
}
