//! Transfers that seed the same data, in groups. Two transfers are in one
//! group when a cross-seed reads the files of the other, or when one of their
//! files is the same: at the same path, or the same file on disk, one device
//! and inode, as hard links are. A transfer shares with every transfer it is
//! linked to that way, directly or through another one.
//!
//! The groups are built from what the table already keeps of each transfer:
//! its folder and files, its seed record, and the device and inode of its
//! files that its last check saved in the state folder. They are built again
//! only when a transfer comes, leaves or changes place, never for each reply,
//! and building them reads nothing on disk.
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::path::{Path, PathBuf};

/// What tells whether a transfer seeds the same data as another.
pub(super) struct Place<'a> {
    pub id: &'a str,
    /// The folder its files are in.
    pub folder: &'a str,
    /// Each file's path, from that folder, and its length.
    pub files: &'a [(String, u64)],
    /// The transfer whose files a cross-seed reads.
    pub source_id: Option<&'a str>,
    /// Downloaded by Mynou into a folder of its own.
    pub own: bool,
    /// The device and inode of its files, as its last check found them.
    pub inodes: &'a [(u64, u64)],
    pub added_at: Option<u64>,
    /// The host of its first tracker; none for a trackerless torrent.
    pub tracker: Option<&'a str>,
}

/// A transfer of a group, and what Mynou knows of its part in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Member {
    pub id: String,
    /// `original` for the transfer Mynou downloaded, whose files the others
    /// seed; `cross_seed` for one that seeds another transfer's files; `None`
    /// when nothing says which came first, as between torrents added over
    /// the same files.
    pub role: Option<&'static str>,
}

/// Transfers that seed the same data.
#[derive(Debug)]
pub(super) struct Group {
    /// The smallest identity of its transfers: one key for all of them.
    pub key: String,
    /// The oldest first.
    pub members: Vec<Member>,
    /// How many tracker hosts its transfers are on, trackerless ones left
    /// out: with one, that tracker is the only one this data is on.
    pub hosts: usize,
}

/// Every group of two transfers or more, and the group of each of them.
#[derive(Debug, Default)]
pub(super) struct Groups {
    of: BTreeMap<String, usize>,
    groups: Vec<Group>,
}

/// The first transfer of the set that holds `at`, every step shortened.
fn root(parents: &mut [usize], mut at: usize) -> usize {
    while parents[at] != at {
        parents[at] = parents[parents[at]];
        at = parents[at];
    }
    at
}

fn join(parents: &mut [usize], a: usize, b: usize) {
    let (a, b) = (root(parents, a), root(parents, b));
    parents[a.max(b)] = a.min(b);
}

/// Joins `at` with the first transfer that held `key`.
fn meet<K: Ord>(parents: &mut [usize], seen: &mut BTreeMap<K, usize>, key: K, at: usize) {
    match seen.entry(key) {
        Entry::Occupied(first) => join(parents, *first.get(), at),
        Entry::Vacant(slot) => {
            slot.insert(at);
        }
    }
}

/// Older first; a transfer of unknown age last.
fn by_age(a: &Place, b: &Place) -> Ordering {
    match (a.added_at, b.added_at) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| a.id.cmp(b.id))
}

/// A cross-seed reads its source's files; Mynou's own download is the
/// original. Another transfer that shares the files of an original holds
/// links of them: it is a cross-seed of it too.
fn role(place: &Place, original: bool) -> Option<&'static str> {
    if place.source_id.is_some() {
        Some("cross_seed")
    } else if place.own {
        Some("original")
    } else if original {
        Some("cross_seed")
    } else {
        None
    }
}

impl Groups {
    /// The groups of `places`, at the cost of one map entry per file.
    pub fn build(places: &[Place]) -> Self {
        let mut parents: Vec<usize> = (0..places.len()).collect();
        let index: BTreeMap<&str, usize> = places
            .iter()
            .enumerate()
            .map(|(at, place)| (place.id, at))
            .collect();
        let mut paths: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut inodes: BTreeMap<(u64, u64), usize> = BTreeMap::new();
        for (at, place) in places.iter().enumerate() {
            if let Some(source) = place.source_id.and_then(|id| index.get(id)) {
                join(&mut parents, *source, at);
            }
            let folder = Path::new(place.folder);
            // An empty file holds no data to share.
            for (path, _) in place.files.iter().filter(|(_, length)| *length > 0) {
                meet(&mut parents, &mut paths, folder.join(path), at);
            }
            for inode in place.inodes {
                meet(&mut parents, &mut inodes, *inode, at);
            }
        }
        let mut sets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for at in 0..places.len() {
            let top = root(&mut parents, at);
            sets.entry(top).or_default().push(at);
        }
        let mut groups = Self::default();
        for (_, mut set) in sets {
            if set.len() < 2 {
                continue;
            }
            set.sort_by(|a, b| by_age(&places[*a], &places[*b]));
            let original = set
                .iter()
                .any(|at| places[*at].own && places[*at].source_id.is_none());
            let hosts: BTreeSet<&str> = set.iter().filter_map(|at| places[*at].tracker).collect();
            let number = groups.groups.len();
            let mut members = Vec::with_capacity(set.len());
            for at in set {
                let place = &places[at];
                groups.of.insert(place.id.to_owned(), number);
                members.push(Member {
                    id: place.id.to_owned(),
                    role: role(place, original),
                });
            }
            let key = members.iter().map(|member| &member.id).min();
            groups.groups.push(Group {
                key: key.cloned().unwrap_or_default(),
                members,
                hosts: hosts.len(),
            });
        }
        groups
    }

    /// The group of transfer `id`, when it shares its data.
    pub fn of(&self, id: &str) -> Option<&Group> {
        self.of.get(id).and_then(|at| self.groups.get(*at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        id: String,
        folder: String,
        files: Vec<(String, u64)>,
        source_id: Option<String>,
        own: bool,
        inodes: Vec<(u64, u64)>,
        added_at: Option<u64>,
        tracker: Option<String>,
    }

    fn id(letter: char) -> String {
        letter.to_string().repeat(40)
    }

    /// A torrent added over files in `folder`, of the download folder.
    fn added(letter: char, folder: &str, files: &[(&str, u64)], at: u64) -> Fixture {
        Fixture {
            id: id(letter),
            folder: format!("/data/{folder}"),
            files: files
                .iter()
                .map(|(path, length)| ((*path).to_owned(), *length))
                .collect(),
            source_id: None,
            own: false,
            inodes: Vec::new(),
            added_at: Some(at),
            tracker: None,
        }
    }

    /// A transfer Mynou downloaded into a folder of its own.
    fn downloaded(letter: char, files: &[(&str, u64)], at: u64) -> Fixture {
        Fixture {
            own: true,
            ..added(letter, &id(letter), files, at)
        }
    }

    fn groups(fixtures: &[Fixture]) -> Groups {
        let places: Vec<Place> = fixtures
            .iter()
            .map(|fixture| Place {
                id: &fixture.id,
                folder: &fixture.folder,
                files: &fixture.files,
                source_id: fixture.source_id.as_deref(),
                own: fixture.own,
                inodes: &fixture.inodes,
                added_at: fixture.added_at,
                tracker: fixture.tracker.as_deref(),
            })
            .collect();
        Groups::build(&places)
    }

    fn members(groups: &Groups, letter: char) -> Vec<(char, Option<&'static str>)> {
        groups.of(&id(letter)).map_or_else(Vec::new, |group| {
            group
                .members
                .iter()
                .map(|member| (member.id.chars().next().unwrap(), member.role))
                .collect()
        })
    }

    #[test]
    fn torrents_added_over_the_same_files_share_them() {
        let files = [
            ("Synthetic.Pack/one.bin", 300),
            ("Synthetic.Pack/two.bin", 200),
        ];
        let fixtures = [
            added('b', "seeds", &files, 20),
            added('a', "seeds", &files[..1], 30),
            // The same path, named from another folder.
            added('c', "seeds/Synthetic.Pack", &[("one.bin", 300)], 10),
            added('d', "other", &files, 5),
        ];
        let groups = groups(&fixtures);
        // Oldest first; nothing says which came first, so no role.
        assert_eq!(
            members(&groups, 'a'),
            [('c', None), ('b', None), ('a', None)]
        );
        assert_eq!(groups.of(&id('c')).unwrap().key, id('a'));
        assert!(groups.of(&id('d')).is_none());
    }

    #[test]
    fn a_cross_seed_shares_with_its_source_and_hard_links_with_their_original() {
        let mut cross = downloaded('c', &[("Renamed/one.bin", 300)], 40);
        cross.own = false;
        cross.source_id = Some(id('a'));
        let mut source = downloaded('a', &[("Synthetic/one.bin", 300)], 10);
        source.inodes = vec![(1, 7)];
        // Hard links of the source's file, in another folder.
        let mut linked = added('b', "cross-seeds", &[("Other/one.bin", 300)], 30);
        linked.inodes = vec![(1, 7)];
        let groups = groups(&[cross, linked, source]);
        assert_eq!(
            members(&groups, 'c'),
            [
                ('a', Some("original")),
                ('b', Some("cross_seed")),
                ('c', Some("cross_seed"))
            ]
        );
    }

    #[test]
    fn unrelated_transfers_share_nothing() {
        let mut one = added('a', "seeds", &[("One/data.bin", 300), ("One/empty", 0)], 1);
        one.inodes = vec![(1, 7)];
        // Another device, an empty file at the same path, and a source that
        // is not listed share nothing.
        let mut two = added('b', "seeds", &[("Two/data.bin", 300), ("One/empty", 0)], 2);
        two.inodes = vec![(2, 7)];
        let mut three = downloaded('c', &[("One/data.bin", 300)], 3);
        three.own = false;
        three.source_id = Some(id('f'));
        let four = downloaded('d', &[("One/data.bin", 300)], 4);
        let groups = groups(&[one, two, three, four]);
        for letter in ['a', 'b', 'c', 'd', 'f'] {
            assert!(groups.of(&id(letter)).is_none(), "{letter}");
        }
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    fn place<'a>(id: &'a str, path: &'a [(String, u64)], tracker: Option<&'a str>) -> Place<'a> {
        Place {
            id,
            folder: "/data/seeds",
            files: path,
            source_id: None,
            own: false,
            inodes: &[],
            added_at: None,
            tracker,
        }
    }

    #[test]
    fn a_group_counts_the_tracker_hosts_its_transfers_are_on() {
        let one = [("One/data.bin".to_owned(), 300)];
        let two = [("Two/data.bin".to_owned(), 300)];
        let three = [("Three/data.bin".to_owned(), 300)];
        let ids: Vec<String> = ('a'..='f')
            .map(|letter| letter.to_string().repeat(40))
            .collect();
        let places = [
            // Two torrents of one release on one tracker, and a trackerless one.
            place(&ids[0], &one, Some("tracker-one.example")),
            place(&ids[1], &one, Some("tracker-one.example")),
            place(&ids[2], &one, None),
            // One release on two trackers.
            place(&ids[3], &two, Some("tracker-one.example")),
            place(&ids[4], &two, Some("tracker-two.example")),
            place(&ids[5], &three, Some("tracker-two.example")),
        ];
        let groups = Groups::build(&places);
        assert_eq!(groups.of(&ids[0]).map(|group| group.hosts), Some(1));
        assert_eq!(groups.of(&ids[3]).map(|group| group.hosts), Some(2));
        assert!(groups.of(&ids[5]).is_none());
    }
}
