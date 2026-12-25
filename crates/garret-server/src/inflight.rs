//! Which objects are being uploaded or deleted right now. This lives in memory
//! and never in the DB: a crash leaves no half-written
//! rows, and the GC orphan sweep consults it to avoid aborting a live multipart.

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use parking_lot::Mutex;

/// What a claim on a store path is for. One claim per path at a time, so
/// it is also what a refused claim reports holding the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An upload is streaming the blob; its row lands once the blob does.
    Upload,
    /// GC, `garret-admin delete` or prune is removing the object: held from
    /// before the row delete until the blob delete returns, so no upload can
    /// write a new blob that the pending blob delete would then remove.
    Delete,
}

/// The shared map of store path hashes being uploaded or deleted. Clones
/// share it.
#[derive(Default, Clone)]
pub struct InFlight(Arc<Mutex<HashMap<String, Kind>>>);

/// Releases the claim on drop, so a panicking or cancelled upload or delete
/// cannot wedge a store path permanently.
pub struct Claim {
    set: InFlight,
    hash: String,
}

impl InFlight {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// An upload claim: first claimer wins; `Err` is the claim already
    /// holding the path.
    pub fn claim(&self, hash: &str) -> Result<Claim, Kind> {
        self.take(hash, Kind::Upload)
    }

    /// A delete claim: first claimer wins; `Err` is the claim already
    /// holding the path.
    pub fn claim_delete(&self, hash: &str) -> Result<Claim, Kind> {
        self.take(hash, Kind::Delete)
    }

    fn take(&self, hash: &str, kind: Kind) -> Result<Claim, Kind> {
        match self.0.lock().entry(hash.to_owned()) {
            Entry::Occupied(held) => Err(*held.get()),
            Entry::Vacant(slot) => {
                slot.insert(kind);
                Ok(Claim {
                    set: self.clone(),
                    hash: hash.to_owned(),
                })
            }
        }
    }

    /// Whether an upload or delete of this path is live — the guard the GC
    /// orphan sweep and fsck check before treating the path as drift.
    pub fn contains(&self, hash: &str) -> bool {
        self.0.lock().contains_key(hash)
    }

    /// How many uploads are in progress (`garret-admin status`).
    pub fn uploads(&self) -> usize {
        let claims = self.0.lock();
        claims
            .values()
            .filter(|kind| **kind == Kind::Upload)
            .count()
    }
}

impl Claim {
    /// The claimed store path hash.
    pub fn hash(&self) -> &str {
        &self.hash
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.set.0.lock().remove(&self.hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_claimer_wins_and_the_claim_is_released() {
        let set = InFlight::new();
        let first = set.claim("abc").expect("first claim should succeed");
        assert_eq!(set.claim("abc").err(), Some(Kind::Upload));
        assert!(set.contains("abc"));
        // A different path is unaffected.
        assert!(set.claim("def").is_ok());

        drop(first);
        assert!(!set.contains("abc"));
        assert!(set.claim("abc").is_ok());
    }

    #[test]
    fn a_deletion_turns_an_upload_away_and_is_not_counted_as_one() {
        let set = InFlight::new();
        let deleting = set.claim_delete("abc").unwrap();
        assert_eq!(set.claim("abc").err(), Some(Kind::Delete));
        assert_eq!(set.uploads(), 0, "a deletion counted as an upload");

        drop(deleting);
        let _uploading = set.claim("abc").unwrap();
        assert_eq!(set.claim_delete("abc").err(), Some(Kind::Upload));
        assert_eq!(set.uploads(), 1);
    }
}
