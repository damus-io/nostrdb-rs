//! Lookups by id prefix: every stored note whose id, or every stored profile
//! whose pubkey, starts with a given run of hex nibbles.
//!
//! Ids can be ground to share a prefix, so a short prefix may name several
//! notes. The iterators here yield all of them in id order and leave the limit
//! to the caller: `.take(n + 1)` tells "exactly one" from "ambiguous" without
//! walking further.

use crate::{bindings, NoteKey, ProfileKey, Transaction};
use std::marker::PhantomData;

/// A prefix of a 32-byte id or pubkey, 1 to 64 hex nibbles long. An odd
/// nibble count covers only the high half of its last byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IdPrefix {
    bytes: [u8; 32],
    nibbles: u8,
}

impl IdPrefix {
    /// Parse 1 to 64 hex digits, either case.
    pub fn from_hex(hex: &str) -> Option<IdPrefix> {
        let digits = hex.as_bytes();
        if digits.is_empty() || digits.len() > 64 {
            return None;
        }

        let mut bytes = [0u8; 32];
        for (i, digit) in digits.iter().enumerate() {
            let nibble = (*digit as char).to_digit(16)? as u8;
            bytes[i / 2] |= if i % 2 == 1 { nibble } else { nibble << 4 };
        }

        IdPrefix::new(bytes, digits.len() as u8)
    }

    /// The first `nibbles` nibbles of `bytes`. Anything past them is ignored.
    pub fn new(bytes: [u8; 32], nibbles: u8) -> Option<IdPrefix> {
        if nibbles == 0 || nibbles > 64 {
            return None;
        }

        let mut masked = [0u8; 32];
        let whole = nibbles as usize / 2;
        masked[..whole].copy_from_slice(&bytes[..whole]);
        if nibbles % 2 == 1 {
            masked[whole] = bytes[whole] & 0xF0;
        }

        Some(IdPrefix {
            bytes: masked,
            nibbles,
        })
    }

    pub fn nibbles(&self) -> usize {
        self.nibbles as usize
    }

    /// Does `id` start with this prefix?
    pub fn matches(&self, id: &[u8; 32]) -> bool {
        let whole = self.nibbles as usize / 2;
        if id[..whole] != self.bytes[..whole] {
            return false;
        }
        if self.nibbles % 2 == 1 {
            (id[whole] & 0xF0) == self.bytes[whole]
        } else {
            true
        }
    }
}

/// A stored note whose id starts with the prefix. `id` borrows the index
/// entry in place; pass `key` to [`crate::Ndb::get_note_by_key`] to borrow
/// the note from the same transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoteIdMatch<'txn> {
    pub id: &'txn [u8; 32],
    pub key: NoteKey,
}

/// A pubkey with a stored profile that starts with the prefix. `key` is the
/// newest stored profile for it, the same one
/// [`crate::Ndb::get_profilekey_by_pubkey`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfilePubkeyMatch<'txn> {
    pub pubkey: &'txn [u8; 32],
    pub key: ProfileKey,
}

/// Which index a prefix scan walks.
#[derive(Clone, Copy)]
enum PrefixIndex {
    NoteId,
    ProfilePubkey,
}

/// The id and key the C iterator is sitting on.
struct RawMatch<'txn> {
    id: &'txn [u8; 32],
    key: u64,
}

/// Owns the C cursor; closes it on drop, which always happens before the
/// transaction it borrows ends.
struct RawPrefixIter<'txn> {
    iter: bindings::ndb_id_prefix_iter,
    /// `begin` already landed on a match that `next` hasn't yielded yet
    pending_first: bool,
    _txn: PhantomData<&'txn Transaction>,
}

impl<'txn> RawPrefixIter<'txn> {
    fn new(txn: &'txn Transaction, index: PrefixIndex, prefix: &IdPrefix) -> Self {
        // SAFETY: an all-zero ndb_id_prefix_iter is valid (null pointers,
        // zero ints), and begin initializes it fully either way.
        let mut iter: bindings::ndb_id_prefix_iter = unsafe { std::mem::zeroed() };
        let begin = match index {
            PrefixIndex::NoteId => bindings::ndb_note_id_prefix_begin,
            PrefixIndex::ProfilePubkey => bindings::ndb_profile_pubkey_prefix_begin,
        };
        // SAFETY: txn is a live read transaction for 'txn, prefix.bytes is
        // 32 bytes and nibbles is 1..=64.
        let found = unsafe {
            begin(
                txn.as_mut_ptr(),
                &mut iter,
                prefix.bytes.as_ptr(),
                prefix.nibbles as std::os::raw::c_int,
            )
        };

        RawPrefixIter {
            iter,
            pending_first: found == 1,
            _txn: PhantomData,
        }
    }

    fn next_match(&mut self) -> Option<RawMatch<'txn>> {
        if self.pending_first {
            self.pending_first = false;
        } else if unsafe { bindings::ndb_id_prefix_next(&mut self.iter) } != 1 {
            return None;
        }

        // SAFETY: on a match, id points at the 32-byte id inside an index
        // key, which stays valid until the read transaction ('txn) ends.
        let id = unsafe { &*(self.iter.id as *const [u8; 32]) };
        Some(RawMatch {
            id,
            key: self.iter.key,
        })
    }
}

impl Drop for RawPrefixIter<'_> {
    fn drop(&mut self) {
        // SAFETY: end is safe on any iterator begin has seen, matched or not.
        unsafe { bindings::ndb_id_prefix_end(&mut self.iter) }
    }
}

/// Stored notes whose id starts with a prefix, in id order. See
/// [`crate::Ndb::get_notekeys_by_id_prefix`].
pub struct NoteIdPrefixIter<'txn> {
    raw: RawPrefixIter<'txn>,
}

impl<'txn> NoteIdPrefixIter<'txn> {
    pub(crate) fn new(txn: &'txn Transaction, prefix: &IdPrefix) -> Self {
        NoteIdPrefixIter {
            raw: RawPrefixIter::new(txn, PrefixIndex::NoteId, prefix),
        }
    }
}

impl<'txn> Iterator for NoteIdPrefixIter<'txn> {
    type Item = NoteIdMatch<'txn>;

    fn next(&mut self) -> Option<Self::Item> {
        let m = self.raw.next_match()?;
        Some(NoteIdMatch {
            id: m.id,
            key: NoteKey::new(m.key),
        })
    }
}

/// Pubkeys with a stored profile that start with a prefix, in pubkey order,
/// each once. See [`crate::Ndb::get_profilekeys_by_pubkey_prefix`].
pub struct ProfilePubkeyPrefixIter<'txn> {
    raw: RawPrefixIter<'txn>,
}

impl<'txn> ProfilePubkeyPrefixIter<'txn> {
    pub(crate) fn new(txn: &'txn Transaction, prefix: &IdPrefix) -> Self {
        ProfilePubkeyPrefixIter {
            raw: RawPrefixIter::new(txn, PrefixIndex::ProfilePubkey, prefix),
        }
    }
}

impl<'txn> Iterator for ProfilePubkeyPrefixIter<'txn> {
    type Item = ProfilePubkeyMatch<'txn>;

    fn next(&mut self) -> Option<Self::Item> {
        let m = self.raw.next_match()?;
        Some(ProfilePubkeyMatch {
            pubkey: m.id,
            key: ProfileKey::new(m.key),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_util, Config, Filter, Ndb};

    fn id(hex: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        hex::decode_to_slice(hex, &mut out).expect("64 hex chars");
        out
    }

    #[test]
    fn from_hex_lengths_and_case() {
        assert_eq!(IdPrefix::from_hex(""), None);
        assert_eq!(IdPrefix::from_hex("abg"), None);
        assert_eq!(IdPrefix::from_hex(&"a".repeat(65)), None);
        assert_eq!(IdPrefix::from_hex(&"a".repeat(64)).unwrap().nibbles(), 64);

        let odd = IdPrefix::from_hex("abc").unwrap();
        assert_eq!(odd.nibbles(), 3);
        assert_eq!(&odd.bytes[..3], &[0xab, 0xc0, 0x00]);
        assert_eq!(IdPrefix::from_hex("ABC"), Some(odd));
    }

    #[test]
    fn new_ignores_bytes_past_the_prefix() {
        let mut bytes = [0xffu8; 32];
        bytes[0] = 0xab;
        bytes[1] = 0xcd;
        assert_eq!(IdPrefix::new(bytes, 3), IdPrefix::from_hex("abc"));
        assert_eq!(IdPrefix::new(bytes, 0), None);
        assert_eq!(IdPrefix::new(bytes, 65), None);
    }

    #[test]
    fn matches_at_the_half_byte() {
        let prefix = IdPrefix::from_hex("abc").unwrap();
        let mut id = [0u8; 32];
        id[0] = 0xab;
        id[1] = 0xcf;
        assert!(prefix.matches(&id));
        id[1] = 0xbf;
        assert!(!prefix.matches(&id));
        id[1] = 0xd0;
        assert!(!prefix.matches(&id));
        assert!(IdPrefix::from_hex("ab").unwrap().matches(&id));
    }

    const PK: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const SIG: &str = "00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

    const NOTE_IDS: [&str; 5] = [
        "abc12f3d00000000000000000000000000000000000000000000000000000001",
        "abc12f3d00000000000000000000000000000000000000000000000000000002",
        "abc12f3e00000000000000000000000000000000000000000000000000000000",
        "abc0000000000000000000000000000000000000000000000000000000000000",
        "abd0000000000000000000000000000000000000000000000000000000000000",
    ];

    const BEEF1: &str = "beef000000000000000000000000000000000000000000000000000000000001";
    const BEEF2: &str = "beef000000000000000000000000000000000000000000000000000000000002";

    fn event(id: &str, pubkey: &str, created_at: u64, kind: u64, content: &str) -> String {
        format!(
            r#"["EVENT","s",{{"id":"{id}","pubkey":"{pubkey}","created_at":{created_at},"kind":{kind},"tags":[],"content":"{content}","sig":"{SIG}"}}]"#
        )
    }

    async fn ingest(ndb: &Ndb, kind: u64, events: &[String]) {
        let sub = ndb
            .subscribe(&[Filter::new().kinds([kind]).build()])
            .expect("sub");
        let waiter = ndb.wait_for_all_notes(sub, events.len() as u32);
        for ev in events {
            ndb.process_event(ev).expect("process");
        }
        waiter.await.expect("ingested");
    }

    fn note_ids<'a>(ndb: &Ndb, txn: &'a Transaction, hex: &str) -> Vec<&'a [u8; 32]> {
        let prefix = IdPrefix::from_hex(hex).unwrap();
        ndb.get_notekeys_by_id_prefix(txn, &prefix)
            .map(|m| m.id)
            .collect()
    }

    #[tokio::test]
    async fn note_and_profile_prefix_lookups() {
        let db = "target/testdbs/id_prefix";
        test_util::cleanup_db(db);

        let ndb = Ndb::new(db, &Config::new().skip_validation(true)).expect("ndb");

        {
            let txn = Transaction::new(&ndb).expect("txn");
            assert!(note_ids(&ndb, &txn, "a").is_empty());
        }

        let notes: Vec<String> = NOTE_IDS
            .iter()
            .enumerate()
            .map(|(i, nid)| event(nid, PK, 1_700_000_000 + i as u64, 1, "hi"))
            .collect();
        ingest(&ndb, 1, &notes).await;

        // two versions of beef..01's profile, the older stored first
        ingest(
            &ndb,
            0,
            &[
                event(&"e1".repeat(32), BEEF1, 1000, 0, r#"{\"name\":\"old\"}"#),
                event(&"e2".repeat(32), BEEF2, 1000, 0, r#"{\"name\":\"two\"}"#),
            ],
        )
        .await;
        ingest(
            &ndb,
            0,
            &[event(
                &"e3".repeat(32),
                BEEF1,
                2000,
                0,
                r#"{\"name\":\"new\"}"#,
            )],
        )
        .await;

        let txn = Transaction::new(&ndb).expect("txn");
        let all: Vec<[u8; 32]> = NOTE_IDS.iter().map(|h| id(h)).collect();

        // two ids sharing a prefix, in id order, each borrowing the id the
        // note itself has
        let prefix = IdPrefix::from_hex("abc12f3d").unwrap();
        let matches: Vec<NoteIdMatch> = ndb.get_notekeys_by_id_prefix(&txn, &prefix).collect();
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].id, &all[0]);
        assert_eq!(matches[1].id, &all[1]);
        for m in &matches {
            let note = ndb.get_note_by_key(&txn, m.key).expect("note");
            assert_eq!(note.id(), m.id);
            assert_eq!(ndb.get_notekey_by_id(&txn, m.id).expect("key"), m.key);
        }

        // a half-byte prefix
        assert_eq!(
            note_ids(&ndb, &txn, "abc12f3"),
            vec![&all[0], &all[1], &all[2]]
        );
        assert_eq!(
            note_ids(&ndb, &txn, "abc"),
            vec![&all[3], &all[0], &all[1], &all[2]]
        );
        assert_eq!(note_ids(&ndb, &txn, "a").len(), 5);
        assert_eq!(note_ids(&ndb, &txn, NOTE_IDS[2]), vec![&all[2]]);

        // nothing: the seek lands on abd0.., or runs past the last id
        assert!(note_ids(&ndb, &txn, "abc12f3f").is_empty());
        assert!(note_ids(&ndb, &txn, "ffff").is_empty());

        // an ambiguous prefix stops where the caller does
        let prefix = IdPrefix::from_hex("abc12f3d").unwrap();
        assert_eq!(
            ndb.get_notekeys_by_id_prefix(&txn, &prefix).take(1).count(),
            1
        );
        assert_eq!(note_ids(&ndb, &txn, "abc12f3d").len(), 2);

        // profiles: each pubkey once, with its newest profile
        let prefix = IdPrefix::from_hex("beef").unwrap();
        let profiles: Vec<ProfilePubkeyMatch> = ndb
            .get_profilekeys_by_pubkey_prefix(&txn, &prefix)
            .collect();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].pubkey, &id(BEEF1));
        assert_eq!(profiles[1].pubkey, &id(BEEF2));
        for m in &profiles {
            assert_eq!(
                ndb.get_profilekey_by_pubkey(&txn, m.pubkey).expect("key"),
                m.key
            );
        }
        let newest = ndb
            .get_profile_by_key(&txn, profiles[0].key)
            .expect("profile");
        assert_eq!(
            newest.record().profile().and_then(|p| p.name()),
            Some("new")
        );

        // the two indexes don't mix
        assert!(note_ids(&ndb, &txn, "beef").is_empty());
        let prefix = IdPrefix::from_hex("abc").unwrap();
        assert_eq!(
            ndb.get_profilekeys_by_pubkey_prefix(&txn, &prefix).count(),
            0
        );
    }
}
