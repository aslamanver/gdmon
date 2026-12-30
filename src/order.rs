//! In which order new and changed items are sent and fetched.
//!
//! 1. Files that were edited, the smallest first.
//! 2. New files and folders, folder by folder from the top: a folder's own files,
//!    the smallest first, then its subfolders, the one with the fewest subfolders
//!    inside first. The same rule again inside each of them.
//!
//! So a project's own files are safe within seconds, and something like
//! `node_modules`, with thousands of folders, comes last.

use crate::paths::*;
use crate::sync::Action;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

type Item = (String, Action);

/// All subfolders inside a folder, at every level, and the bytes of all files.
type Weight = (usize, u64);

/// Put these uploads, downloads and new Drive folders in order. Each folder
/// comes before everything inside it.
pub fn arrange(l: &Entries, r: &Entries, items: Vec<Item>) -> VecDeque<Item> {
    let size = |(key, action): &Item| if *action == Action::Download { r } else { l }.get(key).map_or(0, |e| e.size);
    let (mut edits, new): (Vec<Item>, Vec<Item>) =
        items.into_iter().partition(|(key, _)| l.contains_key(key) && r.contains_key(key));
    edits.sort_by_cached_key(|item| (size(item), item.0.clone()));
    let mut all: VecDeque<Item> = edits.into();
    if new.len() < 2 {
        all.extend(new);
        return all;
    }

    // What is to be done inside each folder, and which folders lead there.
    let mut files: HashMap<&str, Vec<(u64, &str, usize)>> = HashMap::new();
    let mut inside: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut to_create: HashMap<&str, usize> = HashMap::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (i, item) in new.iter().enumerate() {
        let key = item.0.as_str();
        let mut folder = parent_of(key);
        if item.1 == Action::MkdirRemote {
            to_create.insert(key, i);
            folder = key;
        } else {
            files.entry(folder).or_default().push((size(item), key, i));
        }
        while !folder.is_empty() && seen.insert(folder) {
            inside.entry(parent_of(folder)).or_default().push(folder);
            folder = parent_of(folder);
        }
    }

    let choice = inside.values().any(|folders| folders.len() > 1);
    let weights = if choice { weigh(l, r) } else { HashMap::new() };
    let weight = |folder: &str| weights.get(folder).copied().unwrap_or_default();
    let mut order = Vec::with_capacity(new.len());
    let mut next = vec![""]; // the last one is the next
    while let Some(folder) = next.pop() {
        order.extend(to_create.get(folder));
        if let Some(mut files) = files.remove(folder) {
            files.sort_unstable();
            order.extend(files.into_iter().map(|(_, _, i)| i));
        }
        if let Some(mut folders) = inside.remove(folder) {
            folders.sort_unstable_by_key(|f| Reverse((weight(f), *f)));
            next.extend(folders);
        }
    }
    let mut new: Vec<Option<Item>> = new.into_iter().map(Some).collect();
    all.extend(order.into_iter().filter_map(|i| new[i].take()));
    all
}

/// The weight of each folder that holds anything, on either side. What is synced
/// already counts too, so the order stays the same after a restart.
fn weigh<'a>(l: &'a Entries, r: &'a Entries) -> HashMap<&'a str, Weight> {
    let mut weights: HashMap<&str, Weight> = HashMap::new();
    let mut folders = Vec::new();
    for (key, entry) in l.iter().chain(r.iter().filter(|(key, _)| !l.contains_key(*key))) {
        if entry.kind == Kind::Dir {
            folders.push(key.as_str());
        } else {
            weights.entry(parent_of(key)).or_default().1 += entry.size;
        }
    }
    folders.sort_unstable();
    // A folder comes after its parent, so from the end each one is complete.
    for folder in folders.into_iter().rev() {
        let (count, size) = weights.get(folder).copied().unwrap_or_default();
        let parent = weights.entry(parent_of(folder)).or_default();
        *parent = (parent.0 + count + 1, parent.1 + size);
    }
    weights
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    fn file(size: u64) -> Entry {
        Entry { size, ..Entry::file("x", "x") }
    }

    /// "name" with a size is a file, without one a folder.
    fn side(items: &[(&str, Option<u64>)]) -> Entries {
        items.iter().map(|(key, size)| (key.to_string(), size.map_or_else(|| Entry::dir(*key), file))).collect()
    }

    /// The order for everything that is only here, or differs.
    fn order(l: &Entries, r: &Entries) -> Vec<String> {
        let mut items: Vec<Item> = l.iter().filter(|(k, e)| r.get(*k).is_none_or(|o| o.size != e.size))
            .map(|(k, e)| (k.clone(), if e.kind == Kind::Dir { MkdirRemote } else { Upload })).collect();
        items.extend(r.iter().filter(|(k, e)| e.kind != Kind::Dir && !l.contains_key(*k)).map(|(k, _)| (k.clone(), Download)));
        let count = items.len();
        let all: Vec<String> = arrange(l, r, items).into_iter().map(|(k, _)| k).collect();
        assert_eq!(all.len(), count);
        all
    }

    fn project() -> Entries {
        side(&[
            ("todo.txt", Some(1)), ("package.json", Some(3)),
            ("photos", None), ("photos/big.jpg", Some(9_000_000)),
            ("app", None), ("app/index.js", Some(2)),
            ("app/assets", None), ("app/assets/logo.png", Some(50)),
            ("app/src", None), ("app/src/main.js", Some(5)), ("app/src/ui", None), ("app/src/ui/button.js", Some(4)),
            ("node_modules", None),
            ("node_modules/react", None), ("node_modules/react/index.js", Some(1)),
            ("node_modules/react/cjs", None), ("node_modules/react/cjs/react.js", Some(7)),
            ("node_modules/lodash", None), ("node_modules/lodash/lodash.js", Some(500)),
            ("node_modules/a", None), ("node_modules/a/b", None), ("node_modules/a/b/c", None),
        ])
    }

    const PROJECT: [&str; 22] = [
        "todo.txt", "package.json",
        "photos", "photos/big.jpg", // no subfolders, however large
        "app", "app/index.js", "app/assets", "app/assets/logo.png",
        "app/src", "app/src/main.js", "app/src/ui", "app/src/ui/button.js",
        "node_modules", "node_modules/lodash", "node_modules/lodash/lodash.js",
        "node_modules/react", "node_modules/react/index.js", "node_modules/react/cjs", "node_modules/react/cjs/react.js",
        "node_modules/a", "node_modules/a/b", "node_modules/a/b/c", // empty folders too
    ];

    #[test]
    fn fewest_subfolders_first() {
        assert_eq!(order(&project(), &Entries::new()), PROJECT);
    }

    #[test]
    fn a_restart_goes_on_in_the_same_order() {
        let all = project();
        for done in 0..PROJECT.len() {
            let r = all.iter().filter(|(k, _)| PROJECT[..done].contains(&k.as_str())).map(|(k, e)| (k.clone(), e.clone())).collect();
            assert_eq!(order(&all, &r), PROJECT[done..], "after {done}");
        }
    }

    #[test]
    fn downloads_use_the_same_order() {
        let r = project();
        let l = r.iter().filter(|(_, e)| e.kind == Kind::Dir).map(|(k, e)| (k.clone(), e.clone())).collect();
        let files: Vec<&str> = PROJECT.into_iter().filter(|k| r[*k].kind != Kind::Dir).collect();
        assert_eq!(order(&l, &r), files);
    }

    #[test]
    fn edits_first_then_ties_by_size_and_name() {
        let mut l = side(&[("z", None), ("z/f", Some(5)), ("a", None), ("a/f", Some(6)), ("c", None), ("c/f", Some(6)),
                           ("deep", None), ("deep/er", None), ("deep/er/small", Some(1)), ("deep/er/large", Some(80)), ("0", Some(0))]);
        let mut r = l.clone();
        for new in ["z", "z/f", "a", "a/f", "c", "c/f", "0"] {
            r.remove(new);
        }
        l.insert("deep/er/small".into(), file(90));
        l.insert("deep/er/large".into(), file(70));
        assert_eq!(order(&l, &r), ["deep/er/large", "deep/er/small", "0", "z", "z/f", "a", "a/f", "c", "c/f"]);
    }

    /// Follow the rule literally, however slow, for many random trees.
    #[test]
    fn random_trees_follow_the_rule() {
        fn literal(all: &Entries, folder: &str, found: &mut Vec<String>) {
            let here = |dir: bool| all.iter().filter(move |(k, e)| parent_of(k) == folder && (e.kind == Kind::Dir) == dir);
            let mut files: Vec<_> = here(false).map(|(k, e)| (e.size, k)).collect();
            files.sort();
            found.extend(files.into_iter().map(|(_, k)| k.clone()));
            let below = |k: &str| all.iter().filter(|(b, _)| b.starts_with(&format!("{k}/"))).map(|(_, e)| e).collect::<Vec<_>>();
            let mut folders: Vec<_> = here(true).map(|(k, _)| {
                let below = below(k);
                (below.iter().filter(|e| e.kind == Kind::Dir).count(), below.iter().map(|e| e.size).sum::<u64>(), k)
            }).collect();
            folders.sort();
            for (_, _, k) in folders {
                found.push(k.clone());
                literal(all, k, found);
            }
        }
        let mut seed = 7u64;
        let mut below = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..300 {
            let (mut all, mut folders) = (Entries::new(), vec![String::new()]);
            for _ in 0..below(40) {
                let parent = &folders[below(folders.len())];
                // Such names sort differently from the tree: "a-b" lies between "a" and "a/".
                let name = ["a", "a-b", "a.b", "b", "a b", "é", "0"][below(7)];
                let key = if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") };
                if all.contains_key(&key) {
                    continue;
                }
                if below(2) == 0 {
                    all.insert(key.clone(), Entry::dir(key.clone()));
                    folders.push(key);
                } else {
                    all.insert(key, file(below(4) as u64));
                }
            }
            let mut right = Vec::new();
            literal(&all, "", &mut right);
            assert_eq!(order(&all, &Entries::new()), right);
            // With a part of it done already, the rest keeps its order.
            let mut r = Entries::new();
            for (key, entry) in &all {
                if (parent_of(key).is_empty() || r.contains_key(parent_of(key))) && below(3) > 0 {
                    r.insert(key.clone(), entry.clone());
                }
            }
            right.retain(|k| !r.contains_key(k));
            assert_eq!(order(&all, &r), right);
        }
    }

    #[test]
    fn very_deep_folders_are_no_problem() {
        let mut l = Entries::new();
        let mut path = String::new();
        for _ in 0..3000 {
            path += if path.is_empty() { "d" } else { "/d" };
            l.insert(path.clone(), Entry::dir(path.clone()));
        }
        assert_eq!(order(&l, &Entries::new()).len(), 3000);
    }
}
