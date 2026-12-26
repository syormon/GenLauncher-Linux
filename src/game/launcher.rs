//! Prepares the game folder, starts the game, and puts the folder back the way
//! it was. Port of `GameLauncher`.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::config::{self, Game, SessionInfo};
use crate::game::{big, client_exe, engine_package, proton, symlinks};
use crate::model::{ModVersion, ModificationType, ProtonSettings};
use crate::util::fs as gfs;

/// Loose files a modification may ship that must be hidden before launch.
pub(crate) const CUSTOM_FILE_EXTENSIONS: &[&str] =
    &["w3d", "dds", "tga", "ini", "scb", "wnd", "csf", "str"];

/// Extensions whose checksum is worth verifying against the repository.
const EXTENSIONS_TO_CHECK_HASH: &[&str] =
    &["w3d", "big", "bik", "dds", "tga", "ini", "scb", "wnd", "csf", "str", "gib"];

/// Extensions skipped entirely by the integrity check.
pub const EXCEPT_EXTENSIONS: &[&str] = &["exe", "dll"];

/// Scripts the stock game ships that a mod commonly shadows.
const SCRIPT_FILES: &[&str] =
    &["MultiplayerScripts.scb", "Scripts.ini", "SkirmishScripts.scb"];

/// Undo every link and rename the launcher made. Safe to call at any time.
pub fn restore_game_folder() {
    let root = config::game_dir();

    gfs::visit_files(root, &mut |file| {
        symlinks::remove_symlink_file(file);
        remove_replace_suffixes(file);
    });

    gfs::visit_dirs(root, &mut |dir| {
        symlinks::remove_symlink_folder(dir);
    });
}

/// Delete leftover `*.GLTC` staging folders from an interrupted download.
pub fn delete_temp_folders(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).map(|m| m.is_dir()).unwrap_or(false) {
            continue;
        }
        if gfs::file_name_of(&path).contains(config::VERSION_FOLDER_COPY_SUFFIX) {
            if let Err(e) = std::fs::remove_dir_all(&path) {
                log::debug!("could not remove staging folder {}: {e}", path.display());
            }
        } else {
            delete_temp_folders(&path);
        }
    }
}

/// Link the selected modifications into the game folder.
pub fn prepare_game_files(
    versions: &[ModVersion],
    session: &SessionInfo,
    camera_height: i32,
    has_selected_mod: bool,
    set_camera_height: bool,
    create_links_on_empty_bigs: bool,
) {
    let root = config::game_dir();

    gfs::visit_files(root, &mut |file| {
        rename_non_game_big_file(file, &session.game_files);
        rename_custom_file(file);
        symlinks::remove_symlink_file(file);
    });

    if !has_selected_mod {
        restore_stock_scripts();
    }

    if set_camera_height && session.game_mode == Game::ZeroHour {
        apply_camera_height(versions, camera_height);
    }

    for version in versions.iter().filter(|v| v.picked_exe.is_empty()) {
        let folder = version.folder_path();
        // A game engine package is its executables and libraries, so they
        // are linked in as well; a mod's never are.
        let links_for_mod =
            version.kind() != ModificationType::Executable && !is_engine_package(version, &folder);
        symlinks::create_mirrors_from_folder(&folder, "", create_links_on_empty_bigs, links_for_mod);
    }

    for exe in versions.iter().filter(|v| v.kind() == ModificationType::Executable) {
        if exe.picked_exe.is_empty() {
            symlinks::create_mirrors_for_exe(root, &exe.folder_name());
        } else if let Err(e) = client_exe::link_picked(exe) {
            // Starting it reports the failure.
            log::warn!("{e:#}");
        }
    }
}

/// Only what is selected as a mod can be an engine package, and only with a
/// manifest that can be used.
fn is_engine_package(version: &ModVersion, folder: &Path) -> bool {
    version.kind() == ModificationType::Mod && engine_package::EnginePackage::read(folder).is_some()
}

/// With no mod selected, the stock scripts must come back out of the `.GLR` stash.
fn restore_stock_scripts() {
    for prefix in ["Data/Scripts", &format!("{}/Data/Scripts", config::STEAM_FOLDER_NAME)] {
        for name in SCRIPT_FILES {
            let stashed = config::game_path(format!("{prefix}/{name}{}", config::REPLACE_SUFFIX));
            remove_file_suffix(&stashed, config::REPLACE_SUFFIX);
        }
    }
}

fn remove_replace_suffixes(file: &Path) {
    remove_file_suffix(file, config::REPLACE_SUFFIX);
    remove_file_suffix(file, config::ORIGINAL_FILE_SUFFIX);
}

/// Rename `file` back by stripping `suffix`, replacing whatever is in the way.
///
/// Only the end of the file's own name counts. Mods can hold any name, and
/// one like `...GLR` would turn into `..` and lead out of the game folder.
fn remove_file_suffix(file: &Path, suffix: &str) {
    let name = gfs::file_name_of(file);
    let Some(original) = gfs::without_suffix(&name, suffix) else { return };
    // Never stashed, so this one came with a mod and is not to be trusted.
    // Windows would drop dots and spaces at the end.
    if original.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(engine_package::MANIFEST) {
        return;
    }
    // Not a folder: only a mod has one of that name.
    if !file.is_file() {
        return;
    }
    let restored = file.with_file_name(original);

    if restored.exists() || gfs::is_symlink(&restored) {
        let _ = gfs::remove_symlink(&restored);
        let _ = std::fs::remove_file(&restored);
    }
    if let Err(e) = gfs::move_file(file, &restored) {
        log::debug!("could not restore {}: {e}", restored.display());
    }
}

/// Hide a .big that did not ship with the game, so only linked mods are loaded.
fn rename_non_game_big_file(file: &Path, game_files: &HashSet<String>) {
    let ext = gfs::extension_of(file);
    if !ext.contains("big") {
        return;
    }
    let name = gfs::file_name_of(file).to_ascii_lowercase();
    if game_files.contains(&name) {
        return;
    }
    if file.to_string_lossy().contains(config::STEAM_FOLDER_NAME) || client_exe::is_client_data(file) {
        return;
    }
    if !big::is_big_archive(file) {
        return;
    }
    shadow_file(file);
}

/// Hide a loose mod file (.ini, .w3d, ...) sitting in the game folder.
fn rename_custom_file(file: &Path) {
    let ext = gfs::extension_of(file);
    if !CUSTOM_FILE_EXTENSIONS.contains(&ext.as_str()) {
        return;
    }
    // Files inside our own mod store are the source of the links, not targets.
    if file.to_string_lossy().contains(config::MODS_FOLDER) || client_exe::is_client_data(file) {
        return;
    }
    shadow_file(file);
}

/// Move `file` aside under the `.GLR` suffix, or drop it if a stash exists.
fn shadow_file(file: &Path) {
    let shadowed = PathBuf::from(format!("{}{}", file.display(), config::REPLACE_SUFFIX));
    if shadowed.is_file() {
        let _ = std::fs::remove_file(file);
    } else if let Err(e) = gfs::move_file(file, &shadowed) {
        log::debug!("could not shadow {}: {e}", file.display());
    }
}

/// Patch the camera cap into whichever archive carries `GameData.ini`.
fn apply_camera_height(versions: &[ModVersion], height: i32) {
    if height == 0 {
        return;
    }

    let mut bigs: Vec<PathBuf> =
        versions.iter().flat_map(|v| big::big_files_in_folder(&v.folder_path())).collect();
    bigs.sort_by_key(|p| gfs::file_name_of(p));

    let Some(target) = bigs.into_iter().find(|p| big::file_contains_game_data_ini(p)) else {
        return;
    };

    let pristine =
        PathBuf::from(format!("{}{}", target.display(), config::ORIGINAL_FILE_SUFFIX));
    if !pristine.exists() {
        if let Err(e) = std::fs::copy(&target, &pristine) {
            log::warn!("could not back up {}: {e}", target.display());
            return;
        }
    }

    if let Err(e) = big::set_camera_height(&target, height) {
        log::warn!("could not set camera height in {}: {e}", target.display());
    }
}

/// Files a repository says a modification should consist of.
#[derive(Debug, Clone)]
pub struct RemoteFileInfo {
    pub file_name: String,
    pub hash: String,
    pub size: u64,
}

/// Compare the installed files against the repository listing.
/// Mirrors `AreModFilesCorrect`: a missing or mismatching file fails the check.
pub fn mod_files_are_correct(files: &[RemoteFileInfo]) -> bool {
    for info in files {
        let declared = config::game_path(&info.file_name);
        let ext = gfs::extension_of(&declared);
        if ext.is_empty() || EXCEPT_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }

        // The file may have been linked in under its .big name.
        let as_big = config::game_path(gfs::change_extension(Path::new(&info.file_name), "big"));
        let present = if declared.exists() {
            declared
        } else if as_big.exists() {
            as_big
        } else {
            return false;
        };

        let present_ext = gfs::extension_of(&present);
        let needs_hash =
            EXTENSIONS_TO_CHECK_HASH.contains(&present_ext.as_str()) || big::is_big_archive(&present);

        if needs_hash {
            match crate::util::md5_file(&present) {
                Ok(hash) if hash.eq_ignore_ascii_case(&info.hash) => {}
                _ => return false,
            }
        }
    }
    true
}

/// How a game run finished.
pub struct RunOutcome {
    /// True when the session lasted long enough to be a real game.
    pub played_long_enough: bool,
}

/// An engine to start in place of the game's own: a mod's, or an engine
/// package's, already linked into the game folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineStart {
    /// Relative to the game folder.
    pub exe: String,
    /// Its own arguments, before the launcher's.
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Start the game executable and block until it exits.
pub fn run_game(
    versions: &[ModVersion],
    windowed: bool,
    quick_start: bool,
    extra_params: &str,
    engine: Option<&EngineStart>,
    proton: &ProtonSettings,
) -> Result<RunOutcome> {
    let executables: Vec<&ModVersion> = versions
        .iter()
        .filter(|v| v.kind() == ModificationType::Executable && !v.info.replaces_original_wb_file)
        .collect();

    // A mod's own engine, when the user chose it, comes before everything else.
    let main_exe = engine.map(|e| e.exe.clone()).unwrap_or_else(|| {
        executables
            .iter()
            .find(|v| v.info.replaces_original_game_file)
            .map(|v| client_exe::file_to_start(v))
            .unwrap_or_else(|| "generals.exe".to_owned())
    });

    let mut args = engine.map(|e| e.args.clone()).unwrap_or_default();
    if windowed {
        args.push("-win".to_owned());
    }
    if quick_start {
        args.push("-quickstart".to_owned());
        args.push("-noshellmap".to_owned());
    }
    args.extend(client_exe::extra_args(&main_exe, versions));
    args.extend(
        extra_params.split_whitespace().map(str::to_owned),
    );

    let started = Instant::now();
    let env = engine.map(|e| e.env.as_slice()).unwrap_or_default();
    let mut child =
        spawn_exe(&main_exe, &args, env, proton).with_context(|| format!("cannot start {main_exe}"))?;

    // Companion executables (overlays, online clients) run alongside the game.
    for exe in executables
        .iter()
        .filter(|v| !v.info.replaces_original_game_file && !v.info.executable_file_name.is_empty())
    {
        if let Err(e) = spawn_exe(&exe.info.executable_file_name, &[], &[], proton) {
            log::warn!("could not start {}: {e}", exe.info.executable_file_name);
        }
    }

    let _ = child.wait();
    wait_for_game_processes(&main_exe);

    Ok(RunOutcome { played_long_enough: started.elapsed().as_secs() >= 12 })
}

/// Link the game engine a mod ships into the game folder, and return the
/// executable to start. Like every other link, `restore_game_folder` undoes it
/// and puts the game's own file back.
///
/// Only the engine is linked. The mod's other binaries stay out, as always.
pub fn link_custom_engine(mod_version: &ModVersion, file: &str) -> Result<String> {
    let source = gfs::resolve_case_insensitive(&mod_version.folder_path(), Path::new(file));
    anyhow::ensure!(source.is_file(), "{file} is no longer in the mod's folder");

    // Matched to the game's own casing, so the stashed original is restored
    // under the name it had.
    let target = gfs::resolve_case_insensitive(config::game_dir(), Path::new(file));
    symlinks::create_mirror_for_non_big(&source, &target)
        .with_context(|| format!("cannot link {file} into the game folder"))?;

    // An engine shipped as `game.dat` is started by the game's `generals.exe`.
    Ok(if file.eq_ignore_ascii_case("game.dat") { "generals.exe".to_owned() } else { file.to_owned() })
}

/// Start World Builder and block until it exits.
pub fn run_world_builder(versions: &[ModVersion], proton: &ProtonSettings) -> Result<()> {
    let exe = versions
        .iter()
        .find(|v| {
            v.kind() == ModificationType::Executable && v.info.replaces_original_wb_file
        })
        .map(|v| v.info.executable_file_name.clone())
        .unwrap_or_else(|| "WorldBuilder.exe".to_owned());

    let mut child = spawn_exe(&exe, &[], &[], proton).with_context(|| format!("cannot start {exe}"))?;
    let _ = child.wait();
    wait_for_game_processes(&exe);
    Ok(())
}

/// Launch a Windows executable from the game folder.
///
/// On Windows this is a direct spawn. Elsewhere the game is a Windows binary,
/// so it is handed to Proton; anything else (a future native build) runs as is.
fn spawn_exe(
    exe_name: &str,
    args: &[String],
    env: &[(String, String)],
    settings: &ProtonSettings,
) -> Result<std::process::Child> {
    let root = config::game_dir();
    let exe_path = config::game_path(exe_name);
    let env = env.iter().map(|(k, v)| (k, v));

    if cfg!(windows) || gfs::extension_of(&exe_path) != "exe" {
        return Ok(Command::new(&exe_path).args(args).envs(env).current_dir(root).spawn()?);
    }

    let runner = proton::Proton::resolve(settings)?;
    let desktop = virtual_desktop(settings);
    log::info!(
        "starting {} with {} (prefix {}, virtual desktop {desktop:?})",
        exe_path.display(),
        runner.name(),
        runner.prefix().display()
    );
    Ok(runner.command(&exe_path, root, desktop).args(args).envs(env).spawn()?)
}

/// The Wine virtual desktop to run in, if enabled: the game's own resolution
/// from `Options.ini`, so the game fills it exactly.
fn virtual_desktop(settings: &ProtonSettings) -> Option<(u32, u32)> {
    if !settings.virtual_desktop {
        return None;
    }
    let game = crate::tasks::detect_game().unwrap_or(Game::ZeroHour);
    let resolution = crate::game::options::GameOptions::load(game)
        .map(|o| o.resolution())
        .unwrap_or_default();
    Some(parse_resolution(&resolution).unwrap_or((1024, 768)))
}

/// `1920×1080`, as `GameOptions::resolution` writes it.
fn parse_resolution(text: &str) -> Option<(u32, u32)> {
    let (width, height) = text.split_once('×')?;
    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
}

/// Under Proton the process we spawned may only be a stub (the retail
/// `generals.exe` starts `game.dat` and exits), so wait for the real game too.
fn wait_for_game_processes(exe_name: &str) {
    if cfg!(windows) {
        return;
    }
    let exe = Path::new(exe_name).file_name().and_then(|n| n.to_str()).unwrap_or(exe_name);
    proton::wait_for_processes(&[exe, "game.dat"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_check_skips_binaries_and_extensionless_files() {
        let files = vec![
            RemoteFileInfo {
                file_name: "does-not-exist.dll".into(),
                hash: "0".into(),
                size: 0,
            },
            RemoteFileInfo { file_name: "no-extension".into(), hash: "0".into(), size: 0 },
        ];
        assert!(mod_files_are_correct(&files));
    }

    #[test]
    fn restoring_a_stashed_file_never_moves_it_to_another_folder() {
        use std::fs;

        let dir = std::env::temp_dir().join(format!("gl-restore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |rel: &str| {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel).unwrap();
            path
        };

        // What the launcher stashes comes back under its own name, also over
        // a file that took its place.
        for suffix in [config::REPLACE_SUFFIX, config::ORIGINAL_FILE_SUFFIX] {
            write("game/a.big");
            let stashed = write(&format!("game/a.big{suffix}"));
            remove_replace_suffixes(&stashed);
            assert!(!stashed.exists());
            assert_eq!(fs::read_to_string(dir.join("game/a.big")).unwrap(), format!("game/a.big{suffix}"));
        }

        // Stashed again while already stashed, it still comes back at once.
        let stashed = write("game/twice.ini.GLR.GLR");
        remove_replace_suffixes(&stashed);
        assert!(dir.join("game/twice.ini").exists());

        // The launcher never stashes an engine manifest, so this one is a
        // mod's, hidden from the check when it was installed.
        for suffix in [".GLR", ".GOF", ".GLR.GLR", ".GLR.GOF", ".GOF.GLR"] {
            write(&format!("game/GLM/Mod/1.0/{}{suffix}", engine_package::MANIFEST));
            for _ in 0..3 {
                gfs::visit_files(&dir.join("game/GLM"), &mut |file| remove_replace_suffixes(file));
            }
            let manifest = dir.join("game/GLM/Mod/1.0").join(engine_package::MANIFEST);
            assert!(!manifest.exists(), "{suffix} brought it back");
            fs::remove_dir_all(dir.join("game/GLM")).unwrap();
        }
        // Windows drops dots and spaces at the end, and it would be back too.
        for end in [".", " ", ". ."] {
            let hidden = write(&format!("game/GLM/{}{end}.GLR", engine_package::MANIFEST));
            remove_replace_suffixes(&hidden);
            assert!(hidden.exists(), "{end:?} brought it back");
        }
        fs::remove_dir_all(dir.join("game/GLM")).unwrap();

        // Off Windows a loose file can have these in its name.
        #[cfg(unix)]
        for name in ["a:b.ini", "Data\\INI\\loose.ini"] {
            let stashed = write(&format!("game/{name}{}", config::REPLACE_SUFFIX));
            remove_replace_suffixes(&stashed);
            assert!(dir.join("game").join(name).exists(), "{name} was not restored");
        }

        // A mod can hold any name. `...GLR` without the suffix is `..`.
        let victim = write("victim.txt");
        for name in [
            "...GLR/...GLR/victim.txt",
            "...GOF/...GOF/victim.txt",
            "...GLR/...GLR/victim.txt.GLR",
            "My.GLR Mod/victim.txt",
            "...GLR",
            ".GLR",
        ] {
            let file = write(&format!("game/GLM/{name}"));
            let folder = file.parent().unwrap().to_path_buf();
            remove_replace_suffixes(&file);
            assert_eq!(fs::read_to_string(&victim).unwrap(), "victim.txt", "{name} replaced a file outside");
            assert_eq!(gfs::list_files(&folder).len(), 1, "{name} left its folder");
            fs::remove_dir_all(dir.join("game/GLM")).unwrap();
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// Every file in the game folder `game`, but for the mods, with its contents.
    #[cfg(unix)]
    fn files_of_the_game(game: &Path) -> std::collections::BTreeMap<PathBuf, String> {
        let mut files = std::collections::BTreeMap::new();
        gfs::visit_files(game, &mut |file| {
            if !file.starts_with(game.join(config::MODS_FOLDER)) {
                files.insert(file.to_path_buf(), std::fs::read_to_string(file).unwrap_or_default());
            }
        });
        files
    }

    /// A whole launch under a stand-in Proton in a stand-in Steam library:
    /// link a mod whose folders are cased differently from the game's, start
    /// the game, wait out the `game.dat` the retail stub leaves behind, then
    /// restore the folder.
    ///
    /// It claims the process-wide game folder, so it must run on its own:
    /// `cargo test game::launcher::tests::proton_launch_end_to_end -- --ignored --exact`.
    #[cfg(unix)]
    #[test]
    #[ignore = "claims the process-wide game folder; run on its own with --ignored"]
    fn proton_launch_end_to_end() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("gl-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let steamapps = root.join("steamapps");
        let game = steamapps.join("common/Zero Hour");
        let compat = steamapps.join("compatdata/2732960");
        let docs = compat.join("pfx/drive_c/users/steamuser/Documents");

        fs::create_dir_all(game.join("Data/INI")).unwrap();
        fs::create_dir_all(&docs).unwrap();
        fs::write(steamapps.join("appmanifest_2732960.acf"), "\"installdir\" \"Zero Hour\"").unwrap();

        config::set_game_dir(game.clone());
        assert_eq!(config::game_dir(), game, "another test claimed the game folder first");

        // Mixed-case names, as a copy from a Windows install may have. Steam's
        // edition is known by its steam_api.dll.
        for name in ["Generals.exe", "BINKW32.DLL", "d3d8.dll", "Steam_api.dll"] {
            fs::write(game.join(name), "").unwrap();
        }
        fs::write(game.join("WindowZH.big"), "BIGF").unwrap();
        fs::write(game.join("INIZH.big"), "BIGF").unwrap();

        let mod_dir = game.join("GLM/Test Mod/1.0");
        fs::create_dir_all(mod_dir.join("data/ini")).unwrap();
        fs::write(mod_dir.join("data/ini/testmod.ini"), "; test").unwrap();
        fs::write(mod_dir.join("!TestMod.gib"), "BIGF and some more bytes").unwrap();
        // The launcher hides a .big that is not the game's under `.GLR` first.
        fs::write(mod_dir.join("!Plain.big"), "BIGF of the mod").unwrap();
        // Names that carry the suffix already, as in a packed game folder.
        for name in ["WindowZH.big.GLR", "..GLR"] {
            fs::write(mod_dir.join(name), "BIGF of the mod").unwrap();
        }
        // No archive itself, but in the place of the stash for the game's own.
        fs::write(mod_dir.join("INIZH.big.GLR"), "x").unwrap();
        // An engine manifest that is no such thing does not get the mod's
        // libraries linked in.
        fs::write(mod_dir.join(engine_package::MANIFEST), "{}").unwrap();
        fs::write(mod_dir.join("binkw32.dll"), "of the mod").unwrap();

        // Logs what it was given, then acts like the retail generals.exe stub:
        // leaves game.dat running and exits at once.
        let log = root.join("proton.log");
        let fake_proton = root.join("Proton Test");
        fs::create_dir_all(&fake_proton).unwrap();
        fs::write(
            fake_proton.join("proton"),
            format!(
                "#!/bin/bash\n\
                 {{ echo \"argv: $*\"; echo \"cwd: $(pwd)\"; echo \"STEAM_COMPAT_DATA_PATH=$STEAM_COMPAT_DATA_PATH\";\n\
                    echo \"SteamAppId=$SteamAppId\"; echo \"WINEDLLOVERRIDES=$WINEDLLOVERRIDES\";\n\
                    echo \"WINEDEBUG=$WINEDEBUG\"; echo \"FOO=$FOO\"; find . -type l | sort; }} > '{}'\n\
                 (exec -a 'C:\\Games\\Zero Hour\\game.dat' sleep 3) >/dev/null 2>&1 &\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(fake_proton.join("proton"), fs::Permissions::from_mode(0o755)).unwrap();

        let version = ModVersion {
            info: crate::model::ReposVersion {
                name: "Test Mod".into(),
                version: "1.0".into(),
                modification_type: ModificationType::Mod,
                ..Default::default()
            },
            is_selected: true,
            installed: true,
            ..Default::default()
        };
        // A patch goes in after the mod, so after its `INIZH.big.GLR`.
        let mut patch = version.clone();
        patch.info.name = "Test Patch".into();
        patch.info.dependence_name = "Test Mod".into();
        patch.info.modification_type = ModificationType::Patch;
        fs::create_dir_all(patch.folder_path()).unwrap();
        fs::write(patch.folder_path().join("INIZH.gib"), "BIGF of the patch").unwrap();
        let session = crate::tasks::session_info(Game::ZeroHour, false);

        prepare_game_files(&[version.clone(), patch.clone()], &session, 0, true, false, false);
        assert_eq!(fs::read_to_string(game.join("INIZH.big")).unwrap(), "BIGF of the patch");
        assert!(!gfs::is_symlink(&game.join("BINKW32.DLL")));

        // The mod's `data/ini` went into the game's `Data/INI`, not beside it.
        assert!(gfs::is_symlink(&game.join("Data/INI/testmod.ini")));
        assert!(!game.join("data").exists(), "a second, lower-case data folder was created");
        assert!(gfs::is_symlink(&game.join("!TestMod.big")));
        assert!(gfs::is_symlink(&game.join("!Plain.big")));
        assert!(gfs::is_symlink(&game.join("WindowZH.big")));

        let settings = ProtonSettings {
            proton: fake_proton.display().to_string(),
            env: "FOO=bar WINEDLLOVERRIDES=dxgi=b".into(),
            virtual_desktop: false,
            ..Default::default()
        };
        let started = Instant::now();
        run_game(std::slice::from_ref(&version), true, true, "-extra", None, &settings).unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(3),
            "returned before game.dat exited ({:?})",
            started.elapsed()
        );

        let logged = fs::read_to_string(&log).unwrap();
        let expect = |needle: &str| {
            assert!(logged.contains(needle), "proton log lacks {needle:?}:\n{logged}");
        };
        expect(&format!(
            "argv: waitforexitandrun {} -win -quickstart -noshellmap -extra",
            game.join("Generals.exe").display()
        ));
        expect(&format!("cwd: {}", game.display()));
        expect(&format!("STEAM_COMPAT_DATA_PATH={}", compat.display()));
        expect("SteamAppId=2732960");
        expect("WINEDLLOVERRIDES=binkw32,d3d8,steam_api=n,b;dxgi=b");
        expect("WINEDEBUG=-all");
        expect("FOO=bar");
        // The mod was still linked in while the game ran.
        expect("./Data/INI/testmod.ini");
        expect("./!TestMod.big");

        restore_game_folder();
        assert!(!game.join("Data/INI/testmod.ini").exists());
        assert!(!game.join("!TestMod.big").exists());
        // The game's own archive is back, and nothing was left beside the game.
        assert_eq!(fs::read_to_string(game.join("WindowZH.big")).unwrap(), "BIGF");
        assert_eq!(fs::read_to_string(game.join("INIZH.big")).unwrap(), "BIGF");
        assert_eq!(gfs::list_files(game.parent().unwrap()), Vec::<PathBuf>::new());
        assert!(!gfs::is_symlink(&game.with_file_name("Zero Hour.big")));

        assert_eq!(
            config::user_data_dir(Game::ZeroHour),
            docs.join("Command and Conquer Generals Zero Hour Data")
        );

        // Files and folders of a mod in the place of the game's own, or of
        // where those are kept meanwhile, cost the game nothing.
        for stock in ["MapsZH.big", "Data/Scripts/SkirmishScripts.scb", "Data/Scripts/Scripts.ini", "Maps/a.map"] {
            fs::create_dir_all(game.join(stock).parent().unwrap()).unwrap();
            fs::write(game.join(stock), format!("BIGF {stock}")).unwrap();
        }
        let hostile = [
            "MapsZH.big.GLR/x.txt",
            "Data/Scripts/SkirmishScripts.scb.GLR/x.txt",
            "Data/Scripts/Scripts.ini/x.txt",
            "Maps",
        ];
        for name in hostile {
            fs::create_dir_all(mod_dir.join(name).parent().unwrap()).unwrap();
            fs::write(mod_dir.join(name), "of the mod").unwrap();
        }
        fs::write(patch.folder_path().join("MapsZH.gib"), "BIGF of the patch").unwrap();
        let before = files_of_the_game(&game);
        for has_selected_mod in [true, false, true, false] {
            prepare_game_files(&[version.clone(), patch.clone()], &session, 0, has_selected_mod, false, false);
            restore_game_folder();
            assert_eq!(files_of_the_game(&game), before);
        }

        // An empty folder, as a mod leaves behind, is in nobody's way.
        fs::create_dir_all(game.join("Data/INI/Left.ini")).unwrap();
        fs::write(mod_dir.join("data/ini/Left.ini"), "; test").unwrap();
        prepare_game_files(std::slice::from_ref(&version), &session, 0, true, false, false);
        assert!(gfs::is_symlink(&game.join("Data/INI/Left.ini")));
        restore_game_folder();
        assert_eq!(files_of_the_game(&game), before);

        let _ = fs::remove_dir_all(&root);
    }

    /// A launch of a copy of the game outside Steam, on the launcher's own
    /// GE-Proton and runtime (stand-ins, already "downloaded" into a scratch
    /// data folder): run inside the runtime, in the launcher's prefix, with no
    /// Steam app id, and with the game's drive visible to the container.
    ///
    /// It claims the process-wide game folder and sets `XDG_DATA_HOME`, so it
    /// must run on its own:
    /// `cargo test game::launcher::tests::managed_proton_launch_end_to_end -- --ignored --exact`.
    #[cfg(unix)]
    #[test]
    #[ignore = "claims the process-wide game folder; run on its own with --ignored"]
    fn managed_proton_launch_end_to_end() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("gl-e2e-managed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let game = root.join("games/Zero Hour");
        let data = root.join("data");
        std::env::set_var("XDG_DATA_HOME", &data);
        let launcher_data = data.join("genlauncher");

        fs::create_dir_all(&game).unwrap();
        config::set_game_dir(game.clone());
        assert_eq!(config::game_dir(), game, "another test claimed the game folder first");
        for name in ["generals.exe", "binkw32.dll"] {
            fs::write(game.join(name), "").unwrap();
        }
        fs::write(game.join("WindowZH.big"), "BIGF").unwrap();

        // What a download leaves: GE-Proton asking for the sniper runtime,
        // the runtime, and the record of both.
        let log = root.join("run.log");
        let proton_dir = launcher_data.join("runtime/proton/GE-Proton-Test");
        let entry = launcher_data.join("runtime/steamrt-1628350/_v2-entry-point");
        fs::create_dir_all(&proton_dir).unwrap();
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(proton_dir.join("toolmanifest.vdf"), "\"manifest\"\n{\n \"require_tool_appid\" \"1628350\"\n}\n")
            .unwrap();
        fs::write(launcher_data.join("runtime/state.json"), r#"{"proton":"GE-Proton-Test","runtimes":{"1628350":"1"}}"#)
            .unwrap();
        // The runtime notes what it was asked, then runs what follows `--`.
        fs::write(
            &entry,
            format!("#!/bin/bash\necho \"runtime: $*\" > '{}'\nwhile [ \"$1\" != -- ]; do shift; done; shift\nexec \"$@\"\n", log.display()),
        )
        .unwrap();
        fs::write(
            proton_dir.join("proton"),
            format!(
                "#!/bin/bash\n\
                 {{ echo \"proton: $*\"; echo \"STEAM_COMPAT_DATA_PATH=$STEAM_COMPAT_DATA_PATH\";\n\
                    echo \"STEAM_COMPAT_CLIENT_INSTALL_PATH=$STEAM_COMPAT_CLIENT_INSTALL_PATH\";\n\
                    echo \"STEAM_COMPAT_MOUNTS=$STEAM_COMPAT_MOUNTS\"; echo \"SteamAppId=$SteamAppId\"; }} >> '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        for script in [&entry, &proton_dir.join("proton")] {
            fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let settings = ProtonSettings { virtual_desktop: false, ..Default::default() };
        // Automatic picks the launcher's own for a game outside Steam, and
        // there is nothing left to download.
        let ready = proton::ensure_ready(&settings, &|label, _, _| panic!("tried to download: {label}"));
        assert!(!ready.unwrap(), "something was downloaded");

        run_game(&[], true, false, "", None, &settings).unwrap();

        let logged = fs::read_to_string(&log).unwrap();
        let expect = |needle: &str| assert!(logged.contains(needle), "the log lacks {needle:?}:\n{logged}");
        expect(&format!("runtime: --verb=waitforexitandrun -- {}", proton_dir.join("proton").display()));
        expect(&format!("proton: waitforexitandrun {} -win", game.join("generals.exe").display()));
        expect(&format!("STEAM_COMPAT_DATA_PATH={}", launcher_data.join("prefix").display()));
        expect(&format!("STEAM_COMPAT_CLIENT_INSTALL_PATH={}", launcher_data.join("steam").display()));
        expect(&format!("STEAM_COMPAT_MOUNTS={}:", game.display()));
        expect("SteamAppId=0");

        // Options.ini goes into the launcher's prefix, as steamuser's.
        assert_eq!(
            config::user_data_dir(Game::ZeroHour),
            launcher_data.join("prefix/pfx/drive_c/users/steamuser/Documents/Command and Conquer Generals Zero Hour Data")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A game engine package, as *Zero Hour Reimagined* ships: an engine in
    /// `x64/` with its DLLs, a loose texture, and launch scripts. Installed,
    /// linked and started like a launch does: every file linked in, the
    /// engine's own DLLs preferred, and the engine started from the game
    /// folder with what its script set.
    ///
    /// It claims the process-wide game folder, so it must run on its own:
    /// `cargo test game::launcher::tests::engine_package_launch_end_to_end -- --ignored --exact`.
    #[cfg(unix)]
    #[test]
    #[ignore = "claims the process-wide game folder; run on its own with --ignored"]
    fn engine_package_launch_end_to_end() {
        use crate::game::engine_package;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("gl-e2e-engine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let game = root.join("Zero Hour");
        fs::create_dir_all(&game).unwrap();
        config::set_game_dir(game.clone());
        assert_eq!(config::game_dir(), game, "another test claimed the game folder first");
        fs::write(game.join("generals.exe"), "").unwrap();
        fs::write(game.join("WindowZH.big"), "BIGF").unwrap();
        // The skirmish AI, which the game ships as a loose file.
        fs::create_dir_all(game.join("Data/Scripts")).unwrap();
        fs::write(game.join("Data/Scripts/SkirmishScripts.scb"), "stock ai").unwrap();

        let package_dir = game.join("GLM/Reimagined/1.0.0");
        fs::create_dir_all(package_dir.join("x64")).unwrap();
        fs::create_dir_all(package_dir.join("Art/Textures")).unwrap();
        let mut engine = vec![0u8; 1_200_000];
        engine.extend_from_slice(b"CommandButton ObjectCreationList PlayerTemplate");
        fs::write(package_dir.join("x64/generalszh64.exe"), engine).unwrap();
        fs::write(package_dir.join("x64/d3d8.dll"), "dxvk").unwrap();
        fs::write(package_dir.join("Art/Textures/ModIntroLogo.tga"), "tga").unwrap();
        fs::write(
            package_dir.join("Play-Original.bat"),
            "@echo off\r\ncd /d \"%~dp0\"\r\nset GENERALS_GFX=d3d8\r\n\"%~dp0x64\\generalszh64.exe\" -useCwd %*\r\n",
        )
        .unwrap();
        let package = engine_package::mark(&package_dir, &[game.join("generals.exe")]).unwrap().expect("a package");

        let log = root.join("proton.log");
        let fake_proton = root.join("Proton Test");
        fs::create_dir_all(&fake_proton).unwrap();
        fs::write(
            fake_proton.join("proton"),
            format!(
                "#!/bin/bash\n\
                 {{ echo \"argv: $*\"; echo \"cwd: $(pwd)\"; echo \"GENERALS_GFX=$GENERALS_GFX\";\n\
                    echo \"WINEDLLOVERRIDES=$WINEDLLOVERRIDES\"; echo \"ai: $(cat Data/Scripts/SkirmishScripts.scb)\";\n\
                    find . -type l | sort; }} > '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(fake_proton.join("proton"), fs::Permissions::from_mode(0o755)).unwrap();

        let version = ModVersion {
            info: crate::model::ReposVersion {
                name: "Reimagined".into(),
                version: "1.0.0".into(),
                modification_type: ModificationType::Mod,
                ..Default::default()
            },
            is_selected: true,
            installed: true,
            ..Default::default()
        };
        let session = crate::tasks::session_info(Game::ZeroHour, false);
        // As the app asks for an engine package: the game's own data.
        prepare_game_files(std::slice::from_ref(&version), &session, 0, false, false, false);

        let profile = package.profile();
        let start = EngineStart { exe: package.executable.clone(), args: profile.args.clone(), env: profile.env.clone() };
        let settings = ProtonSettings {
            proton: fake_proton.display().to_string(),
            virtual_desktop: false,
            ..Default::default()
        };
        run_game(std::slice::from_ref(&version), true, false, "", Some(&start), &settings).unwrap();

        let logged = fs::read_to_string(&log).unwrap();
        let expect = |needle: &str| assert!(logged.contains(needle), "proton log lacks {needle:?}:\n{logged}");
        expect(&format!("argv: waitforexitandrun {} -useCwd -win", game.join("x64/generalszh64.exe").display()));
        expect(&format!("cwd: {}", game.display()));
        expect("GENERALS_GFX=d3d8");
        // The game's skirmish AI was there for it.
        expect("ai: stock ai");
        // The engine's own DXVK, not Wine's.
        expect("WINEDLLOVERRIDES=d3d8=n,b");
        // Its executable and DLL were linked in with everything else, the
        // record of the package was not.
        expect("./x64/generalszh64.exe");
        expect("./x64/d3d8.dll");
        expect("./Art/Textures/ModIntroLogo.tga");
        assert!(!logged.contains(engine_package::MANIFEST), "{logged}");

        restore_game_folder();
        assert!(!game.join("x64/generalszh64.exe").exists());
        assert!(!game.join("Art/Textures/ModIntroLogo.tga").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_the_options_resolution() {
        assert_eq!(parse_resolution("1920×1080"), Some((1920, 1080)));
        assert_eq!(parse_resolution(""), None);
        assert_eq!(parse_resolution("wide×tall"), None);
    }

    #[test]
    fn integrity_check_fails_on_a_missing_data_file() {
        let files = vec![RemoteFileInfo {
            file_name: "definitely/missing.ini".into(),
            hash: "0".into(),
            size: 0,
        }];
        assert!(!mod_files_are_correct(&files));
    }
}
