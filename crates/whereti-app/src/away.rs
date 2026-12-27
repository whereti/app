//! Files on drives that are not connected now. The service remembers them;
//! their paths start with the drive's mark in place of its letter
//! (whereti_query::is_away_path), so no such path can ever be opened by
//! mistake as a file of another drive that has the letter meanwhile.

use std::borrow::Cow;
use std::sync::RwLock;

use crate::trf;
pub use whereti_query::is_away_path;

/// The drives remembered: mark, name ("Backup (E:)"), letter last had.
static DRIVES: RwLock<Vec<(char, String, char)>> = RwLock::new(Vec::new());

/// From the service's status.
pub fn set_drives(drives: &[whereti_ipc::DriveEntry]) {
    let now: Vec<(char, String, char)> =
        drives.iter().filter(|d| d.kept).map(|d| (d.mark, crate::app::drive_label(d), d.letter)).collect();
    if let Ok(mut list) = DRIVES.write() {
        if *list != now {
            *list = now;
        }
    }
}

fn drive_of(path: &str) -> Option<(String, char)> {
    let mark = path.chars().next().filter(|_| is_away_path(path))?;
    DRIVES.read().ok()?.iter().find(|d| d.0 == mark).map(|d| (d.1.clone(), d.2))
}

/// A folder as shown under a name: "Backup (E:), not connected · Photos\2024"
/// for one on a drive that is away; any other as it is.
pub fn shown_folder(folder: &str) -> Cow<'_, str> {
    if !is_away_path(folder) {
        return folder.into();
    }
    let drive = drive_of(folder).map_or_else(|| "?".to_string(), |d| d.0);
    let place = trf!("{drive}, not connected", drive);
    match folder.split_once('\\') {
        Some((_, rest)) if !rest.is_empty() => format!("{place} · {rest}").into(),
        _ => place.into(),
    }
}

/// A path to copy: with the letter the drive had.
pub fn with_letter(path: &str) -> Cow<'_, str> {
    match drive_of(path) {
        Some((_, letter)) => format!("{letter}{}", path.trim_start_matches(whereti_query::is_away)).into(),
        None => path.into(),
    }
}

/// Said when such a file is asked to do anything.
pub fn connect_first(path: &str) -> String {
    let drive = drive_of(path).map_or_else(|| "?".to_string(), |d| d.0);
    trf!("This file is on {drive}, which is not connected. Connect it to open the file.", drive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_on_an_unplugged_drive_says_where_it_is() {
        let drive = whereti_ipc::DriveEntry {
            serial: 3,
            letter: 'E',
            label: "Backup".into(),
            size: 0,
            connected: false,
            system: false,
            choice: whereti_ipc::DriveChoice::Search,
            mark: '\u{E002}',
            kept: true,
        };
        set_drives(&[drive]);
        assert!(shown_folder("\u{E002}:\\Photos\\2024").starts_with("Backup (E:)"));
        assert!(shown_folder("\u{E002}:\\Photos\\2024").ends_with(" · Photos\\2024"));
        assert!(!shown_folder("\u{E002}:").contains('·'));
        assert_eq!(with_letter("\u{E002}:\\Photos\\a.jpg"), "E:\\Photos\\a.jpg");
        // everything else as it is
        assert_eq!(shown_folder("C:\\Users"), "C:\\Users");
        assert_eq!(with_letter("C:\\Users"), "C:\\Users");
    }
}
