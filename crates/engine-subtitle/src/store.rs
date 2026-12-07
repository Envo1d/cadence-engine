//! The cues of several tracks, queried by time.

use std::time::Duration;

use crate::Cue;

/// A track in a [`CueStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackId(pub usize);

#[derive(Debug, Default)]
struct Track {
    /// Sorted by start time.
    cues: Vec<Cue>,
    /// The longest cue, which bounds how far back an active cue can start.
    longest: Duration,
    /// Cues whose end is not known yet (`end == Duration::MAX`), until the
    /// ended cue replaces them.
    open: Vec<Cue>,
}

/// Cues per track, sorted by time. Cues can arrive in any order and more
/// than once (a track read again after a seek): duplicates are dropped.
///
/// A cue ending at `Duration::MAX` is *open*: shown until the same cue with
/// a real end arrives and takes its place (bitmap subtitles learn their end
/// from the next subtitle, see [`Decoder::open_cues`](crate::Decoder::open_cues)).
#[derive(Debug, Default)]
pub struct CueStore {
    tracks: Vec<Track>,
}

impl CueStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new, empty track.
    pub fn add_track(&mut self) -> TrackId {
        self.tracks.push(Track::default());
        TrackId(self.tracks.len() - 1)
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Adds cues to `track` (ignored for an unknown track).
    pub fn insert(&mut self, track: TrackId, cues: impl IntoIterator<Item = Cue>) {
        let Some(t) = self.tracks.get_mut(track.0) else {
            return;
        };
        for cue in cues {
            if cue.end == Duration::MAX {
                let known = t.open.contains(&cue)
                    || t.cues[t.cues.partition_point(|c| c.start < cue.start)..]
                        .iter()
                        .take_while(|c| c.start == cue.start)
                        .any(|c| same_but_end(c, &cue));
                if !known {
                    t.open.push(cue);
                }
                continue;
            }
            t.open.retain(|o| !same_but_end(o, &cue));
            let from = t.cues.partition_point(|c| c.start < cue.start);
            let to = from + t.cues[from..].partition_point(|c| c.start == cue.start);
            if t.cues[from..to].contains(&cue) {
                continue;
            }
            t.longest = t.longest.max(cue.end.saturating_sub(cue.start));
            t.cues.insert(to, cue);
        }
    }

    /// Forgets the open cues of `track`: after a seek the decoder starts
    /// over, and the subtitle that would end them may not be read again.
    pub fn drop_open(&mut self, track: TrackId) {
        if let Some(t) = self.tracks.get_mut(track.0) {
            t.open.clear();
        }
    }

    /// Number of cues in `track`.
    pub fn len(&self, track: TrackId) -> usize {
        self.tracks
            .get(track.0)
            .map_or(0, |t| t.cues.len() + t.open.len())
    }

    pub fn is_empty(&self, track: TrackId) -> bool {
        self.len(track) == 0
    }

    /// The cues of `track` shown at `t`, lowest layer first (draw in
    /// order), then by start time.
    pub fn active(&self, track: TrackId, t: Duration) -> Vec<&Cue> {
        let Some(tr) = self.tracks.get(track.0) else {
            return Vec::new();
        };
        let upto = tr.cues.partition_point(|c| c.start <= t);
        let earliest = t.saturating_sub(tr.longest);
        let from = tr.cues[..upto].partition_point(|c| c.start < earliest);
        let mut active: Vec<&Cue> = tr.cues[from..upto]
            .iter()
            .filter(|c| c.is_active(t))
            .chain(tr.open.iter().filter(|c| c.start <= t))
            .collect();
        active.sort_by_key(|c| c.layer);
        active
    }

    /// When the cues shown in `track` change next after `t`: a cue starts
    /// or one that is shown ends. `None` if nothing changes any more.
    pub fn next_change(&self, track: TrackId, t: Duration) -> Option<Duration> {
        let tr = self.tracks.get(track.0)?;
        let upto = tr.cues.partition_point(|c| c.start <= t);
        let next_start = tr
            .cues
            .get(upto)
            .map(|c| c.start)
            .into_iter()
            .chain(tr.open.iter().map(|c| c.start).filter(|&s| s > t))
            .min();
        // An open cue has no end to wait for.
        let next_end = self
            .active(track, t)
            .iter()
            .map(|c| c.end)
            .filter(|&e| e != Duration::MAX)
            .min();
        match (next_start, next_end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// `a` and `b` are the same cue but perhaps for when it ends.
fn same_but_end(a: &Cue, b: &Cue) -> bool {
    a.start == b.start && {
        let mut a = a.clone();
        a.end = b.end;
        a == *b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Text;

    fn cue(from: u64, to: u64, text: &str) -> Cue {
        Cue::new(
            Duration::from_millis(from),
            Duration::from_millis(to),
            Text::plain(text),
        )
    }

    fn texts(cues: Vec<&Cue>) -> Vec<String> {
        cues.iter().map(|c| c.text.to_plain()).collect()
    }

    #[test]
    fn active_cues_overlaps_and_duplicates() {
        let mut s = CueStore::new();
        let a = s.add_track();
        let b = s.add_track();
        s.insert(
            a,
            [
                cue(5000, 6000, "c"),
                cue(1000, 9000, "long"),
                cue(2000, 3000, "b"),
            ],
        );
        // Read again after a seek: nothing doubles.
        s.insert(a, [cue(2000, 3000, "b"), cue(2000, 3000, "b2")]);
        assert_eq!(s.len(a), 4);
        assert!(s.is_empty(b));
        let ms = Duration::from_millis;
        assert_eq!(texts(s.active(a, ms(500))), Vec::<String>::new());
        assert_eq!(texts(s.active(a, ms(2500))), ["long", "b", "b2"]);
        assert_eq!(texts(s.active(a, ms(3000))), ["long"]);
        assert_eq!(texts(s.active(a, ms(5500))), ["long", "c"]);
        assert_eq!(s.next_change(a, ms(0)), Some(ms(1000)));
        assert_eq!(s.next_change(a, ms(2500)), Some(ms(3000)));
        assert_eq!(s.next_change(a, ms(6000)), Some(ms(9000)));
        assert_eq!(s.next_change(a, ms(9000)), None);
        assert_eq!(s.next_change(TrackId(7), ms(0)), None);
    }

    #[test]
    fn open_cues_until_the_ended_cue_replaces_them() {
        let mut s = CueStore::new();
        let a = s.add_track();
        let ms = Duration::from_millis;
        let open = cue(1000, 0, "x");
        let open = Cue {
            end: Duration::MAX,
            ..open
        };
        s.insert(a, [cue(0, 500, "before"), open.clone(), open.clone()]);
        assert_eq!(s.len(a), 2);
        assert_eq!(texts(s.active(a, ms(60_000))), ["x"]);
        // Nothing ends while only an open cue is shown.
        assert_eq!(s.next_change(a, ms(1500)), None);
        assert_eq!(s.next_change(a, ms(600)), Some(ms(1000)));
        s.insert(a, [cue(1000, 3000, "x")]);
        assert_eq!(s.len(a), 2);
        assert_eq!(s.next_change(a, ms(1500)), Some(ms(3000)));
        // Read again after a seek: the ended cue is known already.
        s.insert(a, [open.clone()]);
        assert_eq!(s.len(a), 2);
        s.insert(
            a,
            [cue(5000, 0, "y")].map(|c| Cue {
                end: Duration::MAX,
                ..c
            }),
        );
        s.drop_open(a);
        assert_eq!(texts(s.active(a, ms(6000))), Vec::<String>::new());
    }
}
