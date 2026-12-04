//! Where one session's end is recorded. A client holds one session at a
//! time and may hold several one after the other; each has a life of its
//! own, so a session that ended leaves nothing in the next one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tst_core::transport::{EndReason, EndReasonHandle};

use crate::transport::record_end;

/// One session's end, shared by the client, its thread and the session's
/// receivers. Clones share it.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionLife {
    /// Why the session ended, first writer wins: what the client and a
    /// publisher read.
    pub(crate) end_reason: EndReasonHandle,
    /// The session is known dead (see `RtspClient::is_session_alive`).
    pub(crate) session_dead: Arc<AtomicBool>,
    /// The slot of each media's receiver. A receiver's own close or cancel
    /// goes into its slot alone; what ends the session goes into every one.
    medias: Arc<Mutex<Vec<EndReasonHandle>>>,
    /// The reason phrase of the `454` that expired the session.
    expired: Arc<OnceLock<String>>,
}

impl SessionLife {
    /// Record why the session ended, for the client and for every media's
    /// receiver; in each slot the first reason recorded stays.
    pub(crate) fn record(&self, reason: EndReason) {
        self.end(reason, false);
    }

    /// [`Self::record`], and with `dead` the session reads dead: once the
    /// session's own slot holds the reason, so whoever reads the session
    /// dead finds why, and before a media's slot holds it, so a receiver
    /// that reads its session's end finds the session dead.
    pub(crate) fn end(&self, reason: EndReason, dead: bool) {
        // Under the lock, so a slot made meanwhile misses no reason.
        let medias = self.medias.lock().unwrap_or_else(|e| e.into_inner());
        record_end(&self.end_reason, reason.clone());
        if dead {
            self.session_dead.store(true, Ordering::Release);
        }
        for media in medias.iter() {
            record_end(media, reason.clone());
        }
    }

    /// A slot for the receiver of one more media of the session. It holds
    /// the session's reason when the session has ended already. The slots
    /// nobody holds any more (a media set up again, its earlier session
    /// value and receiver gone) are let go here, so a session holds as
    /// many as it has holders, not as many as it has had SETUPs.
    pub(crate) fn media_slot(&self) -> EndReasonHandle {
        let slot = EndReasonHandle::default();
        let mut medias = self.medias.lock().unwrap_or_else(|e| e.into_inner());
        medias.retain(EndReasonHandle::is_shared);
        if let Some(reason) = self.end_reason.get() {
            slot.record(reason);
        }
        medias.push(slot.clone());
        slot
    }

    /// The server expired the session: a keepalive ping was answered `454`
    /// with this reason phrase.
    pub(crate) fn set_expired(&self, reason: String) {
        let _ = self.expired.set(reason);
    }

    /// The reason phrase of the `454` that expired the session, if one did.
    pub(crate) fn expired(&self) -> Option<String> {
        self.expired.get().cloned()
    }

    /// How many media slots the life holds.
    #[cfg(test)]
    pub(crate) fn media_slots(&self) -> usize {
        self.medias.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.session_dead.load(Ordering::Acquire)
    }

    /// Whether anything of a session was recorded here: a life that has
    /// ended is not the next session's.
    pub(crate) fn has_ended(&self) -> bool {
        self.is_dead() || self.end_reason.get().is_some()
    }
}

/// Where the client's thread puts the life of each session that starts on
/// a client whose last one is over, for the client to read: `None` while
/// the client's first life is the current one.
#[derive(Debug, Clone, Default)]
pub(crate) struct LaterLife(Arc<Mutex<Option<SessionLife>>>);

impl LaterLife {
    pub(crate) fn get(&self) -> Option<SessionLife> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, life: SessionLife) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(life);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ends_the_session_reaches_every_media_and_a_medias_own_end_only_itself() {
        let life = SessionLife::default();
        let (a, b) = (life.media_slot(), life.media_slot());
        // One receiver closes: its own slot, nothing else.
        a.record(EndReason::Cancelled);
        assert_eq!(b.get(), None);
        assert_eq!(life.end_reason.get(), None);
        assert!(!life.has_ended());
        // The session ends: every slot that holds nothing yet.
        life.record(EndReason::CleanTeardown);
        assert_eq!(a.get(), Some(EndReason::Cancelled));
        assert_eq!(b.get(), Some(EndReason::CleanTeardown));
        assert_eq!(life.end_reason.get(), Some(EndReason::CleanTeardown));
        assert!(life.has_ended());
        // The first reason stays, in the session's slot and in a media's.
        life.record(EndReason::Cancelled);
        assert_eq!(b.get(), Some(EndReason::CleanTeardown));
        assert_eq!(life.end_reason.get(), Some(EndReason::CleanTeardown));
        // A media set up on a session that has ended reads why.
        assert_eq!(life.media_slot().get(), Some(EndReason::CleanTeardown));
    }

    /// A session keeps no slot nobody reads: one whose session value and
    /// receiver are gone is dropped at the next media's slot, however often
    /// a media is set up again, while a slot still held, by its receiver or
    /// by a handle taken from it, is told what ends the session.
    #[test]
    fn a_session_keeps_only_the_slots_somebody_still_holds() {
        let life = SessionLife::default();
        let held = life.media_slot();
        // A handle taken from a receiver that is dropped afterwards.
        let dropped_receiver = life.media_slot();
        let handle_of_a_dropped_receiver = dropped_receiver.clone();
        drop(dropped_receiver);
        for _ in 0..1_000 {
            drop(life.media_slot());
        }
        let last = life.media_slot();
        assert_eq!(life.media_slots(), 3);
        life.record(EndReason::CleanTeardown);
        for slot in [&held, &handle_of_a_dropped_receiver, &last] {
            assert_eq!(slot.get(), Some(EndReason::CleanTeardown));
        }
    }

    #[test]
    fn an_end_that_kills_the_session_marks_it_dead_and_names_why_everywhere() {
        let life = SessionLife::default();
        let media = life.media_slot();
        life.end(EndReason::SessionExpired, true);
        assert!(life.is_dead());
        assert_eq!(life.end_reason.get(), Some(EndReason::SessionExpired));
        assert_eq!(media.get(), Some(EndReason::SessionExpired));
        // An end that leaves the session alive for the client's flag.
        let life = SessionLife::default();
        life.end(EndReason::CleanTeardown, false);
        assert!(!life.is_dead());
        assert!(life.has_ended());
    }

    #[test]
    fn a_new_life_holds_nothing_of_the_one_before() {
        let later = LaterLife::default();
        assert!(later.get().is_none());
        let first = SessionLife::default();
        first.set_expired("Session Not Found".into());
        first.record(EndReason::SessionExpired);
        first.session_dead.store(true, Ordering::Release);
        later.set(SessionLife::default());
        let second = later.get().unwrap();
        assert!(!second.has_ended());
        assert_eq!(second.expired(), None);
        assert_eq!(first.expired().as_deref(), Some("Session Not Found"));
        assert_eq!(first.end_reason.get(), Some(EndReason::SessionExpired));
    }
}
