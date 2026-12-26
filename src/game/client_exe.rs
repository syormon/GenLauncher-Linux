//! Game executables that replace the game's own: the Generals Online client,
//! and any executable the user picked from their own disk.
//!
//! Generals Online ships a small menu, `GeneralsOnlineZH.exe`, which only
//! starts the game itself, `GeneralsOnlineZH_60.exe`, with the arguments it was
//! given. The menu needs Microsoft's .NET desktop runtime, which few people
//! have in its 32-bit edition and no Proton prefix has; the game does not. So
//! the game is started directly.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::config;
use crate::game::symlinks;
use crate::model::{ModVersion, ModificationType};
use crate::util::fs as gfs;

/// The Generals Online menu, and the games it starts, preferred first.
const ONLINE_MENU: &str = "GeneralsOnlineZH.exe";
const ONLINE_GAMES: [&str; 2] = ["GeneralsOnlineZH_60.exe", "GeneralsOnlineZH_30.exe"];

/// Where Generals Online keeps data of its own in the game folder. Nothing in
/// here is a mod, though it holds the same kinds of file.
const ONLINE_DATA_FOLDER: &str = "GeneralsOnlineGameData";

const GENTOOL: &str = "d3d8.dll";

/// Folders a client loads from the folder it runs in.
const CLIENT_FOLDERS: [&str; 2] = [ONLINE_DATA_FOLDER, "plugins"];

/// Stops Generals Online loading its community balance patch, which its
/// authors say to turn off for total conversions: its INI files would mix with
/// the mod's. Clients too old to have the patch ignore the argument.
const NO_COMMUNITY_PATCH: &str = "-disableCommunityDataPatch";

/// The executable that starts `version`, a file name in the game folder once
/// [`link_picked`] or the launcher's own links are in place.
pub fn file_to_start(version: &ModVersion) -> String {
    let declared = version.info.executable_file_name.clone();
    if !declared.eq_ignore_ascii_case(ONLINE_MENU) {
        return declared;
    }
    let folder = source_folder(version);
    ONLINE_GAMES
        .iter()
        .map(|game| gfs::resolve_case_insensitive(&folder, Path::new(game)))
        .find(|path| path.is_file())
        .map(|path| gfs::file_name_of(&path))
        .unwrap_or(declared)
}

/// What the launcher adds to the command line of `exe`.
pub fn extra_args(exe: &str, versions: &[ModVersion]) -> Vec<String> {
    let has_mod = versions.iter().any(|v| v.kind() == ModificationType::Mod);
    if has_mod && exe.to_ascii_lowercase().starts_with("generalsonline") {
        vec![NO_COMMUNITY_PATCH.to_owned()]
    } else {
        Vec::new()
    }
}

/// Does `file` belong to a Generals Online client installed in the game folder?
pub fn is_client_data(file: &Path) -> bool {
    file.strip_prefix(config::game_dir())
        .unwrap_or(file)
        .iter()
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(ONLINE_DATA_FOLDER))
}

/// The folder an executable's own files are in.
fn source_folder(version: &ModVersion) -> PathBuf {
    match version.picked_exe_path() {
        Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
        None => version.folder_path(),
    }
}

/// Make an executable the user picked runnable from the game folder.
///
/// The game reads its data, and so any linked mod, from the folder it runs in.
/// An executable kept anywhere else is therefore linked into the game folder,
/// along with the programs and libraries beside it that the game folder does
/// not have. Archives beside it stay out: they would change the game's data.
/// So does GenTool, which the launcher updates in place: through a link, that
/// would write to the user's other folder. `restore_game_folder` undoes it all.
pub fn link_picked(version: &ModVersion) -> Result<()> {
    link_into(config::game_dir(), &source_folder(version), &file_to_start(version))
}

fn link_into(root: &Path, folder: &Path, start: &str) -> Result<()> {
    if same_folder(folder, root) {
        return Ok(());
    }

    let source = gfs::resolve_case_insensitive(folder, Path::new(start));
    anyhow::ensure!(source.is_file(), "{} no longer exists", source.display());
    let target = gfs::resolve_case_insensitive(root, Path::new(start));
    symlinks::create_mirror_for_non_big(&source, &target)
        .with_context(|| format!("cannot link {start} into the game folder"))?;

    let binaries = gfs::list_files(folder)
        .into_iter()
        .filter(|f| matches!(gfs::extension_of(f).as_str(), "exe" | "dll"))
        .filter(|f| !gfs::file_name_of(f).eq_ignore_ascii_case(GENTOOL));
    for file in binaries {
        link_if_missing(root, &file, gfs::symlink_file);
    }
    for name in CLIENT_FOLDERS {
        let dir = gfs::resolve_case_insensitive(folder, Path::new(name));
        if dir.is_dir() {
            link_if_missing(root, &dir, gfs::symlink_dir);
        }
    }
    Ok(())
}

fn link_if_missing(root: &Path, source: &Path, link: fn(&Path, &Path) -> std::io::Result<()>) {
    let target = gfs::resolve_case_insensitive(root, Path::new(&gfs::file_name_of(source)));
    if target.exists() || gfs::is_symlink(&target) {
        return;
    }
    if let Err(e) = link(source, &target) {
        log::warn!("cannot link {}: {e}", source.display());
    }
}

fn same_folder(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Describe an executable the user picked, ready to add to the list.
pub fn picked(path: &Path) -> Result<ModVersion> {
    use std::io::Read;

    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .with_context(|| format!("cannot read {}", path.display()))?;
    anyhow::ensure!(&magic == b"MZ", "{} is not a Windows program", path.display());

    // Kept relative inside the game folder, so moving the folder is harmless.
    let stored = path.strip_prefix(config::game_dir()).unwrap_or(path);
    let world_builder = crate::game::custom_engine::is_world_builder(path);

    let mut version = ModVersion { picked_exe: stored.display().to_string(), installed: true, ..Default::default() };
    let info = &mut version.info;
    info.name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    info.modification_type = ModificationType::Executable;
    info.dependence_name = config::ORIGINAL_GAME_ALIAS.to_owned();
    info.executable_file_name = gfs::file_name_of(path);
    info.replaces_original_wb_file = world_builder;
    info.replaces_original_game_file = !world_builder;
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gl-client-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: PathBuf, text: &str) -> PathBuf {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn generals_online_starts_its_game_rather_than_the_menu_that_needs_dotnet() {
        let dir = scratch("start");
        let menu = write(dir.join("GeneralsOnlineZH.exe"), "MZ menu");
        let version = picked(&menu).unwrap();
        assert_eq!(file_to_start(&version), "GeneralsOnlineZH.exe", "with no game beside it, the menu is all there is");

        write(dir.join("GeneralsOnlineZH_30.exe"), "MZ");
        assert_eq!(file_to_start(&version), "GeneralsOnlineZH_30.exe");
        write(dir.join("generalsonlinezh_60.EXE"), "MZ");
        assert_eq!(file_to_start(&version), "generalsonlinezh_60.EXE");

        // Any other program is what the user asked for.
        let other = picked(&write(dir.join("GeneralsZH.exe"), "MZ")).unwrap();
        assert_eq!(file_to_start(&other), "GeneralsZH.exe");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_community_patch_is_turned_off_only_for_a_mod_on_generals_online() {
        let of_kind = |modification_type| {
            vec![ModVersion {
                info: crate::model::ReposVersion { modification_type, ..Default::default() },
                ..Default::default()
            }]
        };
        let (a_mod, an_exe) = (of_kind(ModificationType::Mod), of_kind(ModificationType::Executable));

        assert_eq!(extra_args("GeneralsOnlineZH_60.exe", &a_mod), ["-disableCommunityDataPatch"]);
        assert!(extra_args("GeneralsOnlineZH_60.exe", &an_exe).is_empty(), "unmodded play keeps the patch");
        assert!(extra_args("modded.exe", &a_mod).is_empty());
    }

    #[test]
    fn only_the_clients_own_folder_counts_as_its_data() {
        assert!(is_client_data(Path::new("GeneralsOnlineGameData/MapCacheGO.ini")));
        assert!(is_client_data(Path::new("generalsonlinegamedata/500_Patch.big")));
        assert!(!is_client_data(Path::new("Data/INI/GeneralsOnlineGameData.ini")));
        assert!(!is_client_data(Path::new("!Mod.big")));
    }

    #[test]
    fn a_program_from_elsewhere_is_linked_in_without_its_archives_or_gentool() {
        let dir = scratch("link");
        let (root, away) = (dir.join("game"), dir.join("client"));
        write(root.join("BINKW32.DLL"), "the game's");
        write(root.join("client.exe"), "older");
        for name in ["client.exe", "helper.exe", "libcurl.dll", "binkw32.dll", "d3d8.dll", "INIZH.big", "notes.txt"] {
            write(away.join(name), "the client's");
        }
        write(away.join("plugins/anticheat/anticheat.dll"), "plugin");

        link_into(&root, &away, "client.exe").unwrap();

        let read = |name: &str| fs::read_to_string(root.join(name)).ok();
        assert_eq!(read("client.exe").as_deref(), Some("the client's"), "the picked program wins");
        assert_eq!(read("libcurl.dll").as_deref(), Some("the client's"));
        assert!(root.join("helper.exe").exists() && root.join("plugins/anticheat/anticheat.dll").exists());
        assert_eq!(read("BINKW32.DLL").as_deref(), Some("the game's"), "the game's own files stay");
        for name in ["d3d8.dll", "INIZH.big", "notes.txt"] {
            assert!(!root.join(name).exists(), "{name} must stay out");
        }
        assert!(link_into(&root, &away, "gone.exe").is_err());

        // A program already in the game folder runs as it is.
        let before = gfs::list_files(&root).len();
        link_into(&root, &root, "client.exe").unwrap();
        assert_eq!(gfs::list_files(&root).len(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_picked_file_must_be_a_program_and_a_world_builder_is_told_apart() {
        let dir = scratch("picked");
        assert!(picked(&write(dir.join("fake.exe"), "not a program")).is_err());

        let game = picked(&write(dir.join("My Game.exe"), "MZ")).unwrap();
        assert_eq!((game.name(), game.info.executable_file_name.as_str()), ("My Game", "My Game.exe"));
        assert!(game.info.replaces_original_game_file && !game.info.replaces_original_wb_file);

        let builder = format!("MZ{}CWorldBuilder", " ".repeat(1_000_000));
        let builder = picked(&write(dir.join("WB.exe"), &builder)).unwrap();
        assert!(builder.info.replaces_original_wb_file && !builder.info.replaces_original_game_file);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs the real client on a scratch copy of the game, through the
    /// launcher's own linking, and puts the folder back. Close the game, or let
    /// the caller stop it, to finish.
    ///
    /// ```text
    /// GL_GAME_DIR=<scratch game> [GL_CLIENT=<exe>] [GL_MOD=<mod>/<version>] cargo test
    ///   game::client_exe::tests::runs_a_real_client -- --ignored --exact --nocapture
    /// ```
    ///
    /// Without `GL_CLIENT` it runs the repository's Generals Online, unpacked
    /// where the launcher installs it.
    #[test]
    #[ignore = "starts a real game; see the doc comment"]
    fn runs_a_real_client() {
        use crate::game::launcher;

        let Some(game) = std::env::var_os("GL_GAME_DIR") else {
            eprintln!("skipped: GL_GAME_DIR is not set");
            return;
        };
        config::set_game_dir(PathBuf::from(game));

        let mut versions = Vec::new();
        if let Ok(selected) = std::env::var("GL_MOD") {
            let (name, version) = selected.split_once('/').expect("GL_MOD is <mod>/<version>");
            versions.push(ModVersion {
                info: crate::model::ReposVersion { name: name.into(), version: version.into(), ..Default::default() },
                installed: true,
                ..Default::default()
            });
        }
        versions.push(match std::env::var_os("GL_CLIENT") {
            Some(client) => picked(Path::new(&client)).unwrap(),
            None => crate::model::ReposVersion {
                name: "Generals Online".into(),
                version: "1.0.0".into(),
                modification_type: ModificationType::Executable,
                dependence_name: config::ORIGINAL_GAME_ALIAS.into(),
                executable_file_name: ONLINE_MENU.into(),
                replaces_original_game_file: true,
                ..Default::default()
            }
            .into(),
        });

        let session = config::SessionInfo {
            connected: false,
            game_mode: config::Game::ZeroHour,
            game_files: crate::game::stock_files::for_game(config::Game::ZeroHour),
        };
        launcher::prepare_game_files(&versions, &session, 0, versions.len() > 1, false, false);
        println!("starting {}", file_to_start(&versions[versions.len() - 1]));
        let outcome = launcher::run_game(&versions, true, true, "", None, &Default::default());
        launcher::restore_game_folder();
        println!("ran long enough: {:?}", outcome.map(|o| o.played_long_enough));
    }
}
