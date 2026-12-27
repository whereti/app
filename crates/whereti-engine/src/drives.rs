//! The drives whereti has seen, and whether each one is searched.
//!
//! Settings lists them, with a box to leave one out (a backup disk connected
//! only to back up). A drive connected for the first time after whereti was
//! set up is not read until the user says (the search window asks once);
//! the drives there when whereti was set up are searched, as before.
//!
//! A drive is known by its volume serial number, not its letter: an external
//! disk can come back as another letter. Drives made by a program (Google
//! Drive's) are not listed: the service does not choose for them.
//!
//! A searched drive that is unplugged stays in the index, names and text:
//! instead of a letter it goes by its mark (whereti_query::is_away). Back
//! in, its files are found under its letter at once, while it is read again
//! (it may have been written to elsewhere, also by a system that keeps no
//! journal). The documents' index knows a drive by an id that never changes,
//! whatever its letter: only what changed is read again.

use std::path::PathBuf;

use parking_lot::Mutex;
use whereti_ipc::{DriveChoice, DriveEntry};

use whereti_query::{is_away, AWAY_FIRST, AWAY_LAST};

use crate::walk::{same_volume, Drive};

#[derive(Debug, Clone, PartialEq)]
struct Known {
    serial: u32,
    choice: DriveChoice,
    letter: char,
    label: String,
    size: u64,
    /// Stands for its letter while it is not connected.
    mark: char,
    /// What it goes by in the documents' index; `None` until it is indexed.
    id: Option<char>,
}

/// A mark no drive has yet.
fn next_mark(known: &[Known]) -> char {
    (AWAY_FIRST..=AWAY_LAST).find(|m| known.iter().all(|k| k.mark != *m)).unwrap_or(AWAY_LAST)
}

struct Inner {
    known: Vec<Known>,
    /// No list saved yet (a new install, or an earlier version): the drives
    /// seen now are searched, without asking.
    fresh: bool,
    /// The serial numbers of the drives connected at the last look.
    connected: Vec<u32>,
}

pub struct Drives {
    path: PathBuf,
    system: char,
    inner: Mutex<Inner>,
}

impl Drives {
    /// The list kept at `path` (one drive per line). `system`: the drive
    /// Windows runs from, always searched.
    pub fn open(path: PathBuf, system: char) -> Drives {
        let (known, fresh) = match std::fs::read_to_string(&path) {
            Ok(text) => (parse(&text), false),
            Err(_) => (Vec::new(), true),
        };
        Drives { path, system: system.to_ascii_uppercase(), inner: Mutex::new(Inner { known, fresh, connected: Vec::new() }) }
    }

    /// The drives an index loaded from disk covers: searched, when no list
    /// was saved yet (an external disk unplugged while an earlier version
    /// was updated is not asked about when it comes back).
    pub fn adopt(&self, drives: impl IntoIterator<Item = (char, u64)>) {
        let mut inner = self.inner.lock();
        if !inner.fresh {
            return;
        }
        for (letter, serial) in drives {
            let serial = serial as u32;
            if !inner.known.iter().any(|k| k.serial == serial) {
                let mark = next_mark(&inner.known);
                inner.known.push(Known { serial, choice: DriveChoice::Search, letter, label: String::new(), size: 0, mark, id: None });
            }
        }
    }

    /// The mark of a drive to remember while it is unplugged; `None` for one
    /// that is not searched, or cannot be told from another.
    pub fn keep(&self, serial: u64) -> Option<char> {
        let serial = serial as u32;
        if serial == 0 {
            return None;
        }
        self.inner.lock().known.iter().find(|k| k.serial == serial && k.choice == DriveChoice::Search).map(|k| k.mark)
    }

    /// What each volume of the index (letter, serial) goes by in the
    /// documents' index. A drive gets its id once: the letter it has then,
    /// or its mark when another drive already has that letter for an id.
    pub fn ids(&self, volumes: &[(char, u64)]) -> Vec<char> {
        let mut inner = self.inner.lock();
        let mut changed = false;
        let mut out: Vec<char> = Vec::new();
        for &(letter, serial) in volumes {
            let taken = |inner: &Inner, c: char| inner.known.iter().any(|k| k.id == Some(c));
            let id = match inner.known.iter().position(|k| k.serial == serial as u32) {
                Some(i) => match inner.known[i].id {
                    Some(id) => id,
                    None => {
                        let id = if is_away(letter) || taken(&inner, letter) { inner.known[i].mark } else { letter };
                        inner.known[i].id = Some(id);
                        changed = true;
                        id
                    }
                },
                // made by a program: by its letter
                None if !taken(&inner, letter) => letter,
                None => other_id(letter),
            };
            // two drives with one serial number (a clone): told apart
            out.push(if out.contains(&id) { other_id(letter) } else { id });
        }
        if changed {
            self.save(&inner.known);
        }
        out
    }

    /// Of the drives present, those to index; remembers the new ones.
    pub fn usable(&self, present: Vec<Drive>) -> Vec<Drive> {
        let mut inner = self.inner.lock();
        let mut changed = inner.fresh;
        let mut connected = Vec::new();
        let mut out = Vec::new();
        for d in present {
            if d.by_program {
                out.push(d);
                continue;
            }
            let serial = d.serial as u32;
            let system = d.letter.to_ascii_uppercase() == self.system;
            connected.push(serial);
            let i = match inner.known.iter().position(|k| k.serial == serial) {
                Some(i) => i,
                None => {
                    let choice = if inner.fresh || system { DriveChoice::Search } else { DriveChoice::Ask };
                    let mark = next_mark(&inner.known);
                    inner.known.push(Known { serial, choice, letter: d.letter, label: String::new(), size: 0, mark, id: None });
                    changed = true;
                    inner.known.len() - 1
                }
            };
            let k = &mut inner.known[i];
            if system && k.choice != DriveChoice::Search {
                k.choice = DriveChoice::Search;
                changed = true;
            }
            if k.letter != d.letter || k.label != d.label || k.size != d.size {
                (k.letter, k.label, k.size) = (d.letter, d.label.clone(), d.size);
                changed = true;
            }
            if k.choice == DriveChoice::Search {
                out.push(d);
            }
        }
        inner.connected = connected;
        inner.fresh = false;
        if changed {
            self.save(&inner.known);
        }
        out
    }

    /// Is this drive still to be searched? A scan asks it as it goes: a
    /// drive left out meanwhile stops being read at once.
    pub fn wanted(&self, d: &Drive) -> bool {
        let serial = d.serial as u32;
        d.by_program || self.inner.lock().known.iter().find(|k| k.serial == serial).is_none_or(|k| k.choice == DriveChoice::Search)
    }

    /// Search a drive (`true`) or leave it out. The system drive is always
    /// searched.
    pub fn set(&self, serial: u32, search: bool) -> Result<(), String> {
        let mut inner = self.inner.lock();
        let system = self.system;
        let Some(k) = inner.known.iter_mut().find(|k| k.serial == serial) else {
            return Err("this drive is not known".into());
        };
        if !search && k.letter.to_ascii_uppercase() == system {
            return Err("the drive Windows runs from is always searched".into());
        }
        k.choice = if search { DriveChoice::Search } else { DriveChoice::LeaveOut };
        let known = inner.known.clone();
        self.save(&known);
        Ok(())
    }

    /// For Settings: the drives connected now, then the ones away: those
    /// whose files are remembered (their marks in `kept`), and those left
    /// out (to put back before connecting them).
    pub fn entries(&self, kept: &[char]) -> Vec<DriveEntry> {
        let inner = self.inner.lock();
        let entry = |k: &Known, connected: bool| DriveEntry {
            serial: k.serial,
            letter: k.letter,
            label: k.label.clone(),
            size: k.size,
            connected,
            system: k.letter.to_ascii_uppercase() == self.system && connected,
            choice: k.choice,
            mark: k.mark,
            kept: !connected && kept.contains(&k.mark),
        };
        let mut out: Vec<DriveEntry> =
            inner.known.iter().filter(|k| inner.connected.contains(&k.serial)).map(|k| entry(k, true)).collect();
        out.sort_by_key(|e| e.letter);
        out.extend(
            inner
                .known
                .iter()
                .filter(|k| !inner.connected.contains(&k.serial))
                .filter(|k| k.choice == DriveChoice::LeaveOut || kept.contains(&k.mark))
                .map(|k| entry(k, false)),
        );
        out
    }

    fn save(&self, known: &[Known]) {
        let text: String = known
            .iter()
            .map(|k| {
                let choice = match k.choice {
                    DriveChoice::Search => "search",
                    DriveChoice::LeaveOut => "out",
                    DriveChoice::Ask => "ask",
                };
                // a label has no tab or line break in it
                let label: String = k.label.chars().filter(|c| !c.is_control()).collect();
                let id = k.id.map(String::from).unwrap_or_default();
                format!("{:08x}\t{choice}\t{}\t{}\t{label}\t{}\t{id}\n", k.serial, k.letter, k.size, k.mark)
            })
            .collect();
        let tmp = self.path.with_extension("drives.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
}

/// An id for a volume whose letter is another drive's id.
fn other_id(letter: char) -> char {
    char::from_u32(0xF000 + letter as u32 % 0x800).unwrap_or(letter)
}

/// How the index's volumes (letter, serial) are to be called now that the
/// drives `present` are there: `(volume, new letter)`. A drive that is gone,
/// or whose letter another disk took, goes by its mark (`keep`); one that is
/// back, by its letter. And the letters of the volumes to drop: away, and
/// not to be remembered any more. A drive gone that is not remembered is not
/// named here: its letter is simply not there.
pub fn letters_now(volumes: &[(char, u64)], present: &[Drive], keep: impl Fn(u64) -> Option<char>) -> (Vec<(usize, char)>, Vec<char>) {
    let mut now: Vec<char> = volumes.iter().map(|v| v.0).collect();
    for (v, &(letter, serial)) in volumes.iter().enumerate() {
        let there = present.iter().any(|d| d.letter == letter && same_volume(d.serial, serial));
        if is_away(letter) || there {
            continue;
        }
        if let Some(mark) = keep(serial).filter(|m| !now.contains(m)) {
            now[v] = mark;
        }
    }
    for d in present {
        if now.contains(&d.letter) {
            continue;
        }
        if let Some(v) = (0..now.len()).find(|&v| is_away(now[v]) && same_volume(volumes[v].1, d.serial)) {
            now[v] = d.letter;
        }
    }
    let drop = (0..now.len()).filter(|&v| is_away(now[v]) && keep(volumes[v].1) != Some(now[v])).map(|v| now[v]).collect();
    let moved = (0..now.len()).filter(|&v| now[v] != volumes[v].0).map(|v| (v, now[v])).collect();
    (moved, drop)
}

fn parse(text: &str) -> Vec<Known> {
    let mut out: Vec<Known> = text
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(7, '\t');
            let serial = u32::from_str_radix(parts.next()?, 16).ok()?;
            let choice = match parts.next()? {
                "search" => DriveChoice::Search,
                "out" => DriveChoice::LeaveOut,
                "ask" => DriveChoice::Ask,
                _ => return None,
            };
            let letter = parts.next()?.chars().next()?;
            let size = parts.next()?.parse().ok()?;
            let label = parts.next().unwrap_or("").to_string();
            // (before 1.4.0 there were no marks: given below)
            let mark = parts.next().and_then(|m| m.chars().next()).filter(|&m| is_away(m)).unwrap_or('\0');
            let id = parts.next().and_then(|i| i.chars().next());
            Some(Known { serial, choice, letter, label, size, mark, id })
        })
        .collect();
    for i in 0..out.len() {
        if out[i].mark == '\0' {
            out[i].mark = next_mark(&out);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(letter: char, serial: u64, label: &str) -> Drive {
        Drive {
            letter,
            fs: "NTFS".into(),
            serial,
            removable: false,
            label: label.into(),
            size: 1 << 40,
            by_program: false,
        }
    }

    fn file(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("whereti-drives-{name}-{}.drives", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn letters(list: &[Drive]) -> String {
        list.iter().map(|d| d.letter).collect()
    }

    #[test]
    fn the_drives_there_at_first_are_searched_and_a_new_one_is_asked_about() {
        let path = file("first");
        let drives = Drives::open(path.clone(), 'C');
        let first = drives.usable(vec![drive('C', 1, "Windows"), drive('D', 2, "Data")]);
        assert_eq!(letters(&first), "CD");
        // a backup disk connected later waits for an answer
        let later = drives.usable(vec![drive('C', 1, "Windows"), drive('D', 2, "Data"), drive('E', 3, "Backup")]);
        assert_eq!(letters(&later), "CD");
        let asked = drives.entries(&[]);
        assert_eq!(asked.iter().find(|e| e.serial == 3).map(|e| e.choice), Some(DriveChoice::Ask));
        // and is remembered after a restart
        let again = Drives::open(path.clone(), 'C');
        assert_eq!(letters(&again.usable(vec![drive('C', 1, ""), drive('E', 3, "Backup")])), "C");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_drive_left_out_stays_out_under_another_letter_and_while_away() {
        let path = file("out");
        let drives = Drives::open(path.clone(), 'C');
        drives.usable(vec![drive('C', 1, ""), drive('E', 3, "Backup")]);
        drives.set(3, false).unwrap();
        // back as F:, an NTFS scan's 64-bit serial has the same low half
        assert_eq!(letters(&drives.usable(vec![drive('C', 1, ""), drive('F', 0x77_0000_0003, "Backup")])), "C");
        // unplugged: still listed, to be put back
        drives.usable(vec![drive('C', 1, "")]);
        let away = drives.entries(&[]);
        assert!(away.iter().any(|e| e.serial == 3 && !e.connected && e.choice == DriveChoice::LeaveOut));
        drives.set(3, true).unwrap();
        assert_eq!(letters(&drives.usable(vec![drive('C', 1, ""), drive('E', 3, "")])), "CE");
        // a scan going on asks as it reads
        assert!(drives.wanted(&drive('E', 3, "")));
        drives.set(3, false).unwrap();
        assert!(!drives.wanted(&drive('E', 3, "")));
        assert!(drives.wanted(&drive('Z', 42, "never seen")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_windows_drive_cannot_be_left_out() {
        let path = file("system");
        let drives = Drives::open(path.clone(), 'C');
        drives.usable(vec![drive('C', 1, "")]);
        assert!(drives.set(1, false).is_err());
        assert!(drives.set(9, false).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn drives_of_an_earlier_index_are_searched_when_they_come_back() {
        let path = file("adopt");
        let drives = Drives::open(path.clone(), 'C');
        // unplugged while an earlier version was updated
        drives.adopt([('C', 1), ('E', 0x99_0000_0003)]);
        drives.usable(vec![drive('C', 1, "")]);
        assert_eq!(letters(&drives.usable(vec![drive('C', 1, ""), drive('E', 3, "")])), "CE");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn drives_made_by_a_program_are_not_listed() {
        let path = file("program");
        let drives = Drives::open(path.clone(), 'C');
        drives.usable(vec![drive('C', 1, "")]);
        let g = Drive { by_program: true, ..drive('G', 7, "Google Drive") };
        assert_eq!(letters(&drives.usable(vec![drive('C', 1, ""), g])), "CG");
        assert!(drives.entries(&[]).iter().all(|e| e.serial != 7));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_drive_keeps_its_id_under_any_letter() {
        let path = file("ids");
        let drives = Drives::open(path.clone(), 'C');
        drives.usable(vec![drive('C', 1, ""), drive('E', 3, "Backup"), drive('F', 4, "Photos")]);
        // as the documents were indexed until now: by letter
        assert_eq!(drives.ids(&[('C', 1), ('E', 3)]), ['C', 'E']);
        // the letters change, the ids do not; F's drive comes as E: now
        assert_eq!(drives.ids(&[('C', 1), ('G', 3), ('E', 4)])[..2], ['C', 'E']);
        let photos = drives.ids(&[('E', 4)])[0];
        assert!(is_away(photos), "E is the other drive's id");
        // also after a restart, and while away
        let again = Drives::open(path.clone(), 'C');
        assert_eq!(again.ids(&[(again.keep(3).unwrap(), 3), ('E', 4)]), ['E', photos]);
        // a clone (the same serial number), or a program's drive under E:
        let two = again.ids(&[('E', 3), ('H', 3), ('E', 99)]);
        assert_eq!(two[0], 'E');
        assert!(two[1] != 'E' && two[2] != 'E' && two[1] != two[2]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_drive_unplugged_goes_by_its_mark_until_it_is_back() {
        let mark = |serial: u64| match serial as u32 {
            3 => Some('\u{E001}'),
            4 => Some('\u{E002}'),
            _ => None,
        };
        let c = || drive('C', 1, "");
        // nothing changed
        assert_eq!(letters_now(&[('C', 1), ('E', 3)], &[c(), drive('E', 3, "")], mark), (vec![], vec![]));
        // unplugged: remembered. One left out is not named
        assert_eq!(letters_now(&[('C', 1), ('E', 3), ('F', 9)], &[c()], mark), (vec![(1, '\u{E001}')], vec![]));
        // back as F:
        let away = [('C', 1), ('\u{E001}', 3)];
        assert_eq!(letters_now(&away, &[c(), drive('F', 3, "")], mark), (vec![(1, 'F')], vec![]));
        // still away, and nothing to do
        assert_eq!(letters_now(&away, &[c()], mark), (vec![], vec![]));
        // left out while away: dropped
        assert_eq!(letters_now(&away, &[c()], |_| None), (vec![], vec!['\u{E001}']));
        // another remembered disk takes the letter of one unplugged
        let both = [('E', 3), ('\u{E002}', 4)];
        assert_eq!(letters_now(&both, &[drive('E', 4, "")], mark), (vec![(0, '\u{E001}'), (1, 'E')], vec![]));
        // two swap letters
        let swapped = [drive('F', 3, ""), drive('E', 4, "")];
        assert_eq!(letters_now(&[('E', 3), ('F', 4)], &swapped, mark), (vec![(0, 'F'), (1, 'E')], vec![]));
    }

    #[test]
    fn the_list_reads_back_what_was_saved() {
        let text = "00000003\tout\tE\t1099511627776\tBackup 14TB\n0000000a\tsearch\tD\t0\t\nbad line\n";
        let known = parse(text);
        assert_eq!(known.len(), 2);
        assert_eq!((known[0].mark, known[1].mark), ('\u{E000}', '\u{E001}'));
        assert_eq!((known[0].id, known[1].id), (None, None));
        assert_eq!(known[0].label, "Backup 14TB");
        assert_eq!(known[0].choice, DriveChoice::LeaveOut);
        assert_eq!(known[1].serial, 10);
    }
}
