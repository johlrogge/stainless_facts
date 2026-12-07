//! The MDMA scenario: a track's content hash changes, the new hash absorbs
//! the old one, and un-absorbing restores both.

use super::*;
use crate::folding::{AttrRule, Lineage, Projection};
use crate::{aggregate_facts_into_with, LatestWins, RefKind, Union};

/// A content hash, the track's entity id.
type Digest = u32;
type Source = &'static str;

const OLD: Digest = 10;
const NEW: Digest = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Track {
    /// The absorb edge: this hash replaces an older one.
    Replaces(Digest),
    /// A tag: the latest wins, across the lineage.
    Genre(&'static str),
    /// Derived from the file: the head's own, if it has one.
    Duration(u32),
    /// Every purchase, from every hash.
    Purchase(&'static str),
    /// Every play, by a writer-minted id.
    Play(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum TrackRef {
    Replaces,
}

impl RefSchema<Digest> for Track {
    type Attr = TrackRef;
    const REF_TAGS: &'static [&'static str] = &["Replaces"];

    fn ref_target(&self) -> Option<(TrackRef, &Digest)> {
        match self {
            Track::Replaces(old) => Some((TrackRef::Replaces, old)),
            _ => None,
        }
    }

    fn kind(_: TrackRef) -> RefKind {
        RefKind::Ref
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackKey {
    Replaces,
    Genre,
    Duration,
    Purchase,
    Play,
}

impl FoldKey<Track> for TrackKey {
    fn fold_key(value: &Track) -> Self {
        match value {
            Track::Replaces(_) => TrackKey::Replaces,
            Track::Genre(_) => TrackKey::Genre,
            Track::Duration(_) => TrackKey::Duration,
            Track::Purchase(_) => TrackKey::Purchase,
            Track::Play(_) => TrackKey::Play,
        }
    }
}

fn policy() -> FoldPolicy<TrackRef, TrackKey> {
    FoldPolicy::new()
        .absorbs(|attr| attr == TrackRef::Replaces)
        .rule(|key| match key {
            AttrKey::Known(TrackKey::Duration) => {
                AttrRule::new(Projection::Latest, Lineage::KeepTarget)
            }
            AttrKey::Known(TrackKey::Purchase | TrackKey::Play) => {
                AttrRule::new(Projection::Union, Lineage::Merge)
            }
            _ => AttrRule::default(),
        })
}

#[derive(Debug, Default)]
struct TrackView {
    genre: LatestWins<&'static str, Source>,
    duration: LatestWins<u32, Source>,
    purchases: Union<&'static str, Source>,
    /// `(play id, origin hash)`.
    plays: Union<(u32, Digest), Source>,
}

/// What a reader sees: no stamps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    genre: Option<&'static str>,
    duration: Option<u32>,
    purchases: Vec<&'static str>,
    plays: Vec<(u32, Digest)>,
}

impl TrackView {
    fn seen(&self) -> Seen {
        Seen {
            genre: self.genre.current().copied(),
            duration: self.duration.current().copied(),
            purchases: self.purchases.values().copied().collect(),
            plays: self.plays.values().copied().collect(),
        }
    }
}

impl FactAggregator<Digest, Track, Source> for TrackView {
    fn apply(&mut self, fact: &Fact<Digest, Track, Source>) {
        let (op, at, by) = (fact.operation(), *fact.timestamp(), fact.source());
        match fact.value() {
            Track::Replaces(_) => {}
            Track::Genre(genre) => {
                self.genre.update(op, genre, at, by);
            }
            Track::Duration(duration) => {
                self.duration.update(op, duration, at, by);
            }
            Track::Purchase(id) => {
                self.purchases.update(op, id, at, by);
            }
            Track::Play(id) => {
                self.plays.update(op, &(*id, *fact.entity()), at, by);
            }
        }
    }

    fn assert(&mut self, _: &Track, _: &Source) {
        unreachable!("apply handles every fact")
    }

    fn retract(&mut self, _: &Track, _: &Source) {
        unreachable!("apply handles every fact")
    }

    fn is_retired(&self) -> bool {
        self.genre.is_empty()
            && self.duration.is_empty()
            && self.purchases.is_empty()
            && self.plays.is_empty()
    }
}

fn fact(hash: Digest, value: Track, at: i64, by: Source) -> Fact<Digest, Track, Source> {
    Fact::new(hash, value, t(at), by, Operation::Assert)
}

fn retract(hash: Digest, value: Track, at: i64, by: Source) -> Fact<Digest, Track, Source> {
    Fact::new(hash, value, t(at), by, Operation::Retract)
}

fn view(_: &Digest) -> TrackView {
    TrackView::default()
}

type Tracks = FoldingAggregates<Digest, Track, Source, TrackView, TrackKey>;

fn seen(tracks: &Tracks, hash: Digest) -> Option<Seen> {
    tracks.get(&hash).map(TrackView::seen)
}

#[test]
fn a_rehashed_track_reads_as_one_and_unfolds_exactly() {
    let old_hash = [
        fact(OLD, Track::Duration(200), 1, "scanner"),
        fact(OLD, Track::Purchase("p1"), 2, "store"),
        fact(OLD, Track::Play(1), 3, "player"),
        fact(OLD, Track::Genre("pop"), 5, "user"),
    ];
    // The new file is scanned later, but its embedded tag is older.
    let new_hash = [fact(NEW, Track::Genre("rock"), 4, "scanner")];
    let edge = fact(NEW, Track::Replaces(OLD), 10, "scanner");
    let after = [
        fact(NEW, Track::Duration(201), 11, "scanner"),
        fact(NEW, Track::Purchase("p2"), 12, "store"),
    ];
    let late_play = fact(OLD, Track::Play(2), 13, "player");

    let mut tracks = Tracks::new(policy());
    tracks.apply_facts(old_hash.iter().chain(&new_hash).cloned(), view);
    tracks.apply_facts([edge.clone()], view);

    // One track: the newer tag on the old hash wins, the old file's
    // duration shows while the new hash has none.
    assert_eq!(tracks.status(&OLD), EntityStatus::FoldedInto(&NEW));
    assert_eq!(seen(&tracks, OLD), None);
    let (head, _) = tracks.get_resolved(&OLD).expect("resolves");
    assert_eq!(*head, NEW);
    assert_eq!(
        seen(&tracks, NEW),
        Some(Seen {
            genre: Some("pop"),
            duration: Some(200),
            purchases: vec!["p1"],
            plays: vec![(1, OLD)],
        })
    );

    tracks.apply_facts(after.clone(), view);
    let touched = tracks.apply_facts([late_play.clone()], view);
    assert_eq!(touched, [NEW].into_iter().collect());
    assert_eq!(
        seen(&tracks, NEW),
        Some(Seen {
            genre: Some("pop"),
            duration: Some(201),
            purchases: vec!["p1", "p2"],
            plays: vec![(1, OLD), (2, OLD)],
        })
    );
    // The view agrees: the late play's origin is the old hash.
    {
        let folded = tracks.folding().view(&NEW).expect("live head");
        let plays = folded.attr(&AttrKey::Known(TrackKey::Play));
        let late = plays
            .union()
            .iter()
            .find(|l| l.value == &Attr::Known(Track::Play(2)))
            .expect("listed");
        let origins: Vec<Digest> = late.origins.iter().map(|o| *o.entity).collect();
        assert_eq!(origins, vec![OLD]);
    }

    // Un-fold: both hashes read as if the edge had never been written.
    let touched = tracks.apply_facts([retract(NEW, Track::Replaces(OLD), 14, "user")], view);
    assert!(touched.is_superset(&[NEW, OLD].into_iter().collect()));

    let everything: Vec<_> = old_hash
        .iter()
        .chain(&new_hash)
        .chain(&after)
        .chain([&late_play])
        .cloned()
        .collect();
    let mut plain = HashMap::new();
    aggregate_facts_into_with(&mut plain, everything, view);
    for hash in [OLD, NEW] {
        assert_eq!(seen(&tracks, hash), plain.get(&hash).map(TrackView::seen));
    }
    assert_eq!(
        seen(&tracks, NEW).map(|s| s.genre),
        Some(Some("rock")),
        "the new hash's own tag again"
    );
}
