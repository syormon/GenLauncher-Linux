//! A folder whose mod files are kept track of, for the command line.
//!
//! What was installed is recorded in [`RECORD`] inside the folder. Only files
//! in that record are ever deleted; everything else in the folder stays.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::{fs, io};

use crate::util::{fs as gfs, md5_file};

pub const RECORD: &str = ".genlauncher.json";

/// `name` as a path inside the folder, in lower case with `/`. Names come from
/// a server or the record, so one that would lead out of the folder is refused.
pub fn relative(name: &str) -> Result<String> {
    let path = name.replace('\\', "/").to_lowercase();
    let safe = path
        .split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.contains([':', '\0']));
    if !safe || path == RECORD {
        bail!("'{name}' is not a usable file name");
    }
    Ok(path)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    /// What is installed. Empty while an installation is unfinished.
    contents: String,
    files: BTreeMap<String, Installed>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Installed {
    md5: String,
    size: u64,
    modified: Option<SystemTime>,
}

impl Installed {
    fn at(path: &Path, md5: String) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            md5,
            size: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    /// Reads the file only if its size or time has changed.
    fn is_intact(&self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        meta.is_file()
            && meta.len() == self.size
            && ((self.modified.is_some() && meta.modified().ok() == self.modified)
                || md5_file(path).is_ok_and(|md5| md5 == self.md5))
    }
}

pub struct Folder {
    root: PathBuf,
    record: Record,
}

impl Folder {
    /// Reads the record; the folder need not exist yet.
    pub fn open(root: &Path) -> Result<Self> {
        let file = root.join(RECORD);
        let record: Record = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is damaged", file.display()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Record::default(),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
        };
        for path in record.files.keys() {
            relative(path).with_context(|| format!("{} is damaged", file.display()))?;
        }
        Ok(Self {
            root: root.to_owned(),
            record,
        })
    }

    /// What is installed; empty if nothing is, or not completely.
    pub fn contents(&self) -> &str {
        &self.record.contents
    }

    /// Whether every installed file is still as it was installed.
    pub fn is_intact(&self) -> bool {
        self.record
            .files
            .iter()
            .all(|(path, file)| file.is_intact(&self.on_disk(path)))
    }

    pub fn is_empty(&self) -> bool {
        self.record.files.is_empty()
    }

    /// Where a file is, or would go, in the casing already on disk.
    fn on_disk(&self, path: &str) -> PathBuf {
        gfs::resolve_case_insensitive(&self.root, Path::new(path))
    }

    /// The files in the way of `wanted` that were not installed by us, except
    /// those that are the same anyway.
    pub fn in_the_way(&self, wanted: &BTreeMap<String, PathBuf>) -> Vec<String> {
        wanted
            .iter()
            .filter(|(path, source)| {
                let target = self.on_disk(path);
                !self.record.files.contains_key(*path)
                    && fs::symlink_metadata(&target).is_ok()
                    && !matches!((md5_file(&target), md5_file(source)), (Ok(a), Ok(b)) if a == b)
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Moves the `wanted` files (path in the folder, and where each is now)
    /// into the folder and deletes the installed ones that are not wanted.
    pub fn install(&mut self, contents: &str, wanted: &BTreeMap<String, PathBuf>) -> Result<()> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("cannot create {}", self.root.display()))?;
        self.record.contents.clear();
        self.save()?;

        for (path, source) in wanted {
            let target = self.on_disk(path);
            let installed = (|| {
                let md5 = md5_file(source)?;
                gfs::move_file(source, &target)?;
                Installed::at(&target, md5)
            })()
            .with_context(|| format!("cannot install {}", target.display()))?;
            self.record.files.insert(path.clone(), installed);
            self.save()?;
        }

        let kept: BTreeSet<&String> = wanted.keys().collect();
        let old: Vec<String> = self
            .record
            .files
            .keys()
            .filter(|p| !kept.contains(p))
            .cloned()
            .collect();
        for path in old {
            let target = self.on_disk(&path);
            match fs::remove_file(&target) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("cannot delete {}", target.display()));
                }
                _ => {}
            }
            // Fails for a folder that still holds something: the place to stop.
            let mut dir = target.parent();
            while let Some(d) = dir.filter(|d| *d != self.root && fs::remove_dir(d).is_ok()) {
                dir = d.parent();
            }
            self.record.files.remove(&path);
            self.save()?;
        }

        self.record.contents = contents.to_owned();
        self.save()
    }

    fn save(&self) -> Result<()> {
        let file = self.root.join(RECORD);
        let partial = self.root.join(format!("{RECORD}.part"));
        fs::write(&partial, serde_json::to_vec_pretty(&self.record)?)
            .and_then(|()| fs::rename(&partial, &file))
            .with_context(|| format!("cannot write {}", file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two scratch folders, `to` and `from`, deleted afterwards.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("gl-folder-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.0.join(path)).ok()
        }

        fn folder(&self) -> Folder {
            Folder::open(&self.0.join("to")).unwrap()
        }

        /// Fresh downloads; each file holds its own text.
        fn downloads(&self, files: &[(&str, &str)]) -> BTreeMap<String, PathBuf> {
            files
                .iter()
                .map(|(path, text)| {
                    (
                        relative(path).unwrap(),
                        self.write(&format!("from/{path}"), text),
                    )
                })
                .collect()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn another_mod_takes_the_place_of_the_last_and_nothing_else() {
        let s = Scratch::new("switch");
        s.folder()
            .install(
                "A 1",
                &s.downloads(&[
                    ("!A.big", "a"),
                    ("Data/Scripts/a.scb", "s"),
                    ("both.big", "1"),
                ]),
            )
            .unwrap();
        assert_eq!(s.folder().contents(), "A 1");
        assert!(s.folder().is_intact());

        s.write("to/INIZH.big", "game");
        s.write("to/Data/mine.txt", "mine");
        s.folder()
            .install("B 1", &s.downloads(&[("!b.big", "b"), ("Both.big", "2")]))
            .unwrap();
        assert_eq!(s.read("to/!a.big"), None);
        assert!(
            !s.0.join("to/data/scripts").exists(),
            "an emptied folder goes too"
        );
        assert_eq!(s.read("to/both.big").as_deref(), Some("2"));
        assert_eq!(s.read("to/INIZH.big").as_deref(), Some("game"));
        assert_eq!(s.read("to/Data/mine.txt").as_deref(), Some("mine"));
    }

    #[test]
    fn notices_changed_and_missing_files() {
        let s = Scratch::new("intact");
        s.folder()
            .install("A 1", &s.downloads(&[("a.big", "aa"), ("b.big", "bb")]))
            .unwrap();
        // The same bytes with another time are still fine.
        s.write("to/a.big", "aa");
        assert!(s.folder().is_intact());
        s.write("to/a.big", "xx");
        assert!(!s.folder().is_intact());
        s.write("to/a.big", "aa");
        fs::remove_file(s.0.join("to/b.big")).unwrap();
        assert!(!s.folder().is_intact());
    }

    #[test]
    fn names_the_files_of_others_that_are_in_the_way() {
        let s = Scratch::new("way");
        s.folder()
            .install("A 1", &s.downloads(&[("a.big", "a")]))
            .unwrap();
        s.write("to/INIZH.big", "game");
        s.write("to/same.big", "same");
        let wanted = s.downloads(&[
            ("a.big", "a2"),
            ("inizh.big", "mod"),
            ("same.big", "same"),
            ("new.big", "n"),
        ]);
        assert_eq!(s.folder().in_the_way(&wanted), ["inizh.big"]);
    }

    #[test]
    fn an_unfinished_installation_is_not_taken_for_a_finished_one() {
        let s = Scratch::new("unfinished");
        s.folder()
            .install("A 1", &s.downloads(&[("a.big", "a1")]))
            .unwrap();
        let mut wanted = s.downloads(&[("a.big", "a2")]);
        wanted.insert("b.big".into(), s.0.join("from/missing"));
        assert!(s.folder().install("A 2", &wanted).is_err());
        assert_eq!(s.folder().contents(), "");
        s.folder()
            .install("A 2", &s.downloads(&[("a.big", "a2"), ("b.big", "b2")]))
            .unwrap();
        assert_eq!(s.folder().contents(), "A 2");
    }

    #[test]
    fn names_cannot_leave_the_folder() {
        for name in [
            "../a",
            r"a\..\..\b",
            "/etc/a",
            r"C:\a",
            "a//b",
            "",
            ".",
            "a:b",
            RECORD,
        ] {
            assert!(relative(name).is_err(), "{name}");
        }
        assert_eq!(relative(r"Data\INI\A.ini").unwrap(), "data/ini/a.ini");

        let s = Scratch::new("record");
        s.write(
            &format!("to/{RECORD}"),
            r#"{"contents":"","files":{"../x":{"md5":"","size":0,"modified":null}}}"#,
        );
        assert!(Folder::open(&s.0.join("to")).is_err());
        s.write(&format!("to/{RECORD}"), "{");
        assert!(Folder::open(&s.0.join("to")).is_err());
    }
}
