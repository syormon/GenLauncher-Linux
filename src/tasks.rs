//! Background work and the messages it sends back to the UI thread.
//!
//! Every long-running operation the WPF build ran with `async void` or
//! `Task.Run` lives here. The UI never blocks: it drains [`Bg`] messages once
//! per frame and updates its own state.

use futures_util::StreamExt;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use crate::config::{self, Game, SessionInfo};
use crate::game::mod_archive::InstallReport;
use crate::game::{self, launcher, stock_files};
use crate::model::repos::{ReposModsData, VulkanData};
use crate::model::{ModVersion, ModificationType, ReposVersion, ProtonSettings};
use crate::net::download::{Cancel, DownloadEvent, DownloadResult, ModKey};
use crate::net::{self, download, manifests};
use crate::state::{self, Store};
use crate::util::fs as gfs;

/// A message from a worker to the UI.
pub enum Bg {
    /// Splash-screen status line.
    InitStatus(String),
    /// Start-up finished; the store is ready to use.
    InitDone(Box<Store>),
    /// A mod's logo was downloaded to this path.
    ImageReady(PathBuf),
    /// Progress or completion of a modification download.
    Download(DownloadEvent),
    /// Patch/addon/executable manifests for one mod arrived.
    ModDetails { mod_name: String, versions: Vec<ReposVersion> },
    /// A mod the user picked in the "add mod" dialog was resolved.
    ModAdded { version: Box<ReposVersion>, extras: Vec<ReposVersion> },
    /// Patches and addons for the base game arrived.
    OriginalGameExtras(Vec<ReposVersion>),
    /// Progress while files are being added by hand: what is happening, and
    /// how far through it is when that can be known.
    ManualAddProgress { label: String, fraction: Option<f32> },
    /// Files were unpacked into the mod store by hand; rescan is needed.
    /// `archives` are the archives that were installed, so the user can be
    /// offered their deletion; it is empty when the install failed. `banner`
    /// is where the mod's own banner was saved, if it brought one.
    ManualAddDone {
        error: Option<String>,
        archives: Vec<PathBuf>,
        report: InstallReport,
        banner: Option<PathBuf>,
    },
    /// Progress of the side-bar download (the Vulkan layer).
    SideProgress { label: String, total: Option<u64>, read: u64 },
    /// The side-bar download finished.
    SideDone { error: Option<String> },
    /// The pre-launch integrity check and file linking finished.
    GamePrepared { world_builder: bool, ok: bool },
    /// The game or World Builder exited.
    GameFinished { world_builder: bool, played_long_enough: bool, error: Option<String> },
    /// Something the user should see as a modal error.
    Error { title: String, message: String },
}

// ---------------------------------------------------------------------------
// Start-up
// ---------------------------------------------------------------------------

/// Everything `InitWindow.PrepareLauncher` did, off the UI thread.
pub async fn initialize(game: Game, tx: Sender<Bg>, skip_network: std::sync::Arc<tokio::sync::Notify>) {
    let status = |text: &str| {
        let _ = tx.send(Bg::InitStatus(text.to_owned()));
    };

    status(&crate::i18n::tr("Preparing"));

    // -- local housekeeping ------------------------------------------------
    let local = tokio::task::spawn_blocking(prepare_local_folders).await;
    if let Err(e) = local {
        log::error!("local preparation panicked: {e}");
    }

    let mut store = Store::new(game);
    store.game_mode = game;

    let store = tokio::task::spawn_blocking(move || {
        store.purge_advertising();
        store.refresh_local_modifications();
        store
    })
    .await;

    let mut store = match store {
        Ok(s) => s,
        Err(e) => {
            log::error!("scanning the mod folder panicked: {e}");
            Store::new(game)
        }
    };

    // -- network -----------------------------------------------------------
    // Only mods the user already has are refreshed at start-up. The user can
    // stop waiting for the network (a VPN that stalls connections can hold
    // every request to its timeout), and the launcher then starts offline.
    let installed: Vec<String> =
        store.data.modifications.iter().map(|m| m.name().to_ascii_lowercase()).collect();
    let selected = store.selected_mod_name();
    let fetched =
        fetch_unless_skipped(game.repos_url(), &installed, selected.as_deref(), &status, &skip_network).await;
    let logos = match fetched {
        Some(fetched) => apply_startup_data(&mut store, fetched),
        None => {
            store.connected = false;
            Vec::new()
        }
    };

    // Registering repository versions can resurrect folders that no longer
    // exist, so reconcile with disk once more.
    let mut store = tokio::task::spawn_blocking(move || {
        store.refresh_local_modifications();
        store
    })
    .await
    .unwrap_or_else(|_| Store::new(game));

    if !store.data.modifications.is_empty() {
        store.data.first_start = false;
    }

    let _ = tx.send(Bg::InitDone(Box::new(store)));

    // Logos are only artwork: they arrive after the window is up, each one
    // shown as it lands.
    download_logos(logos, &tx).await;
}

/// What start-up reads from the repository, before any of it touches the store.
struct StartupData {
    index: ReposModsData,
    vulkan: Option<VulkanData>,
    /// Manifests of the installed mods, then of the executables not tied to a mod.
    versions: Vec<ReposVersion>,
    /// The selected mod's patches, add-ons and executables.
    details: Option<(String, Vec<ReposVersion>)>,
}

/// [`fetch_startup_data`], unless `skip` is notified first: then `None`, as
/// for no network at all.
async fn fetch_unless_skipped(
    repos_url: &str,
    installed: &[String],
    selected: Option<&str>,
    status: &impl Fn(&str),
    skip: &tokio::sync::Notify,
) -> Option<StartupData> {
    tokio::select! {
        fetched = fetch_startup_data(repos_url, installed, selected, status) => fetched,
        () = skip.notified() => {
            log::info!("start-up stopped waiting for the network");
            None
        }
    }
}
/// The repository index and the manifests start-up needs, fetched in
/// parallel. `None` when the index cannot be read: the launcher is offline.
async fn fetch_startup_data(
    repos_url: &str,
    installed: &[String],
    selected: Option<&str>,
    status: &impl Fn(&str),
) -> Option<StartupData> {
    status("Reading repository index...");
    let index = match manifests::fetch_repos_index(repos_url).await {
        Ok(index) => index,
        Err(e) => {
            log::warn!("cannot read the repository index: {e:#}");
            return None;
        }
    };

    let mods = index.mod_datas.iter().filter(|m| installed.contains(&m.mod_name.to_ascii_lowercase()));
    // Executables that are not tied to a mod are always offered.
    let executables = index.executables.iter().filter(|e| e.dependency_name.is_empty());
    let links: Vec<(String, bool)> = mods
        .map(|m| (m.mod_link.clone(), false))
        .chain(executables.map(|e| (e.mod_link.clone(), true)))
        .collect();

    let total = links.len();
    let manifests = async {
        let mut versions = Vec::with_capacity(total);
        let mut done = 0;
        let mut fetches = futures_util::stream::iter(links)
            .map(|(link, executable)| async move {
                let result = manifests::fetch_modification(&link).await;
                (result, link, executable)
            })
            .buffered(manifests::PARALLEL_FETCHES);
        while let Some((result, link, executable)) = fetches.next().await {
            done += 1;
            status(&format!("Updating mods ({done}/{total})..."));
            match result {
                Ok(mut version) => {
                    if executable {
                        version.modification_type = ModificationType::Executable;
                        if version.dependence_name.is_empty() {
                            version.dependence_name = config::ORIGINAL_GAME_ALIAS.to_owned();
                        }
                    }
                    versions.push(version);
                }
                Err(e) => log::warn!("skipping {link}: {e:#}"),
            }
        }
        versions
    };

    let snapshot = StoreSnapshot { index };
    let vulkan = async {
        let url = &snapshot.index.vulkan_repos_data;
        if url.is_empty() { None } else { manifests::fetch_vulkan_data(url).await.ok() }
    };
    let details = async {
        let name = selected?;
        Some((name.to_owned(), snapshot.fetch_details(name).await))
    };

    let (versions, vulkan, details) = futures_util::join!(manifests, vulkan, details);
    Some(StartupData { index: snapshot.index, vulkan, versions, details })
}

/// Put what start-up fetched into the store. Returns the logos to download.
fn apply_startup_data(store: &mut Store, data: StartupData) -> Vec<(String, PathBuf)> {
    store.connected = true;
    store.repos.mod_names = data.index.mod_datas.iter().map(|m| m.mod_name.clone()).collect();
    store.repos.vulkan = data.vulkan;

    let logos = data
        .versions
        .iter()
        .filter(|v| v.modification_type != ModificationType::Executable)
        .filter(|v| !v.ui_image_source_link.is_empty())
        .map(|v| (v.ui_image_source_link.clone(), config::mod_image_path(&v.name, &v.version)))
        .filter(|(_, path)| !path.exists())
        .collect();

    for version in data.versions {
        store.add_repos_version(version);
    }
    store.repos.index = data.index;

    if let Some((selected, extras)) = data.details {
        store.repos.mark_details_loaded(&selected);
        for version in extras {
            store.add_repos_version(version);
        }
    }
    logos
}

/// Download logos in parallel, telling the UI about each one that lands so
/// it replaces the placeholder.
async fn download_logos(logos: Vec<(String, PathBuf)>, tx: &Sender<Bg>) {
    let mut downloads = futures_util::stream::iter(logos)
        .map(|(url, path)| async move {
            let (dir, name) = (path.parent()?.to_path_buf(), gfs::file_name_of(&path));
            match net::download_file_if_missing(&url, &dir, &name).await {
                Ok(()) => Some(path),
                Err(e) => {
                    log::debug!("no logo from {url}: {e:#}");
                    None
                }
            }
        })
        .buffer_unordered(manifests::PARALLEL_FETCHES);
    while let Some(result) = downloads.next().await {
        if let Some(path) = result {
            let _ = tx.send(Bg::ImageReady(path));
        }
    }
}

fn prepare_local_folders() {
    if let Err(e) = state::create_launcher_folder() {
        log::warn!("cannot create the launcher folder: {e}");
    }

    for folder in [config::MODS_FOLDER, config::VULKAN_DLLS_FOLDER_NAME] {
        let path = config::game_path(folder);
        if let Err(e) = std::fs::create_dir_all(&path) {
            log::warn!("cannot create {}: {e}", path.display());
        }
    }

    migrate_old_mods_folder();

    // Undo anything a previous run left behind before touching the folder.
    launcher::restore_game_folder();
    launcher::delete_temp_folders(config::game_dir());
    delete_old_launcher_binary();
    shadow_conflicting_dlls();

    let images = config::game_path(config::LAUNCHER_FOLDER)
        .join(config::LAUNCHER_IMAGE_SUBFOLDER);
    let _ = std::fs::create_dir_all(&images);

    extract_placeholder_image();
    let _ = game::gentool::extract_default_cfg();
}

/// Move a pre-1.0 `GenLauncherModifications/` store into `GLM/`.
fn migrate_old_mods_folder() {
    let old = config::game_path(config::MODS_FOLDER_OLD);
    if !old.is_dir() {
        return;
    }
    let new = config::game_path(config::MODS_FOLDER);

    let Ok(entries) = std::fs::read_dir(&old) else { return };
    for entry in entries.flatten() {
        let target = new.join(entry.file_name());
        if target.exists() {
            continue;
        }
        let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            gfs::move_dir(&entry.path(), &target)
        } else {
            gfs::move_file(&entry.path(), &target)
        };
        if let Err(e) = result {
            log::warn!("could not migrate {}: {e}", entry.path().display());
        }
    }
    let _ = std::fs::remove_dir(&old);
}

/// Remove the renamed binary left over from a self-update.
fn delete_old_launcher_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = PathBuf::from(format!("{}Old", exe.display()));
        let _ = std::fs::remove_file(old);
    }
    // A crash inside the game leaves this behind and breaks the next launch.
    let _ = std::fs::remove_file(config::game_path("dbghelp.dll"));
}

/// Graphics wrappers in the game folder fight with the ones we link in.
fn shadow_conflicting_dlls() {
    for name in ["d3d8x.dll", "d3d9.dll", "d3d10core.dll", "d3d11.dll"] {
        let path = config::game_path(name);
        if path.exists() && !gfs::is_symlink(&path) {
            let target = config::game_path(format!("{name}{}", config::REPLACE_SUFFIX));
            let _ = std::fs::remove_file(&target);
            let _ = gfs::move_file(&path, &target);
        }
    }
}

const UAM_ZH: &[u8] = include_bytes!("../assets/images/uamZH.jpg");
const UAM_GEN: &[u8] = include_bytes!("../assets/images/uamG.jpg");

/// The stock artwork shown for a mod that has none of its own.
fn extract_placeholder_image() {
    let path = placeholder_image_path();
    if path.exists() {
        return;
    }
    let bytes = match detect_game().unwrap_or(Game::ZeroHour) {
        Game::ZeroHour => UAM_ZH,
        Game::Generals => UAM_GEN,
    };
    let _ = std::fs::write(path, bytes);
}

pub fn placeholder_image_path() -> PathBuf {
    config::game_path(config::LAUNCHER_FOLDER).join("uam.jpg")
}

/// Which game is installed here? Decided by the window archive present.
pub fn detect_game() -> Option<Game> {
    let has = |name: &str| {
        config::game_path(name).exists()
            || config::game_path(format!("{name}{}", config::REPLACE_SUFFIX)).exists()
    };
    if has("WindowZH.big") {
        Some(Game::ZeroHour)
    } else if has("Window.big") {
        Some(Game::Generals)
    } else {
        None
    }
}

pub fn session_info(game: Game, connected: bool) -> SessionInfo {
    SessionInfo { connected, game_mode: game, game_files: stock_files::for_game(game) }
}

/// Download a mod's logo and custom background, once each.
async fn download_images(version: &ReposVersion) {
    let folder = config::game_path(config::LAUNCHER_FOLDER)
        .join(config::LAUNCHER_IMAGE_SUBFOLDER)
        .join(gfs::sanitize_file_name(&version.name));

    if !version.ui_image_source_link.is_empty() {
        let _ = net::download_file_if_missing(
            &version.ui_image_source_link,
            &folder,
            &version.version,
        )
        .await;
    }
}

/// Load patches/addons/executables for `mod_name` in the background.
pub fn spawn_mod_details(
    runtime: &tokio::runtime::Runtime,
    store_snapshot: StoreSnapshot,
    mod_name: String,
    tx: Sender<Bg>,
) {
    runtime.spawn(async move {
        let versions = store_snapshot.fetch_details(&mod_name).await;
        let _ = tx.send(Bg::ModDetails { mod_name, versions });
    });
}

/// The slice of repository data a detail fetch needs, owned so it can cross
/// threads without borrowing the store.
pub struct StoreSnapshot {
    pub index: crate::model::repos::ReposModsData,
}

impl StoreSnapshot {
    pub fn of(store: &Store) -> Self {
        Self { index: store.repos.index.clone() }
    }

    async fn fetch_details(&self, mod_name: &str) -> Vec<ReposVersion> {
        let Some(raw) =
            self.index.mod_datas.iter().find(|m| m.mod_name.eq_ignore_ascii_case(mod_name))
        else {
            return Vec::new();
        };

        let mut versions = Vec::new();
        for (urls, kind) in [
            (raw.mod_patches.clone(), ModificationType::Patch),
            (raw.mod_addons.clone(), ModificationType::Addon),
        ] {
            for mut version in manifests::fetch_modifications(&urls).await {
                version.modification_type = kind;
                if version.dependence_name.is_empty() {
                    version.dependence_name = mod_name.to_owned();
                }
                versions.push(version);
            }
        }

        let exe_links: Vec<String> = self
            .index
            .executables
            .iter()
            .filter(|e| e.dependency_name.eq_ignore_ascii_case(mod_name))
            .map(|e| e.mod_link.clone())
            .collect();

        for mut version in manifests::fetch_modifications(&exe_links).await {
            version.modification_type = ModificationType::Executable;
            if version.dependence_name.is_empty() {
                version.dependence_name = mod_name.to_owned();
            }
            versions.push(version);
        }

        versions
    }

    async fn fetch_original_game_extras(&self) -> Vec<ReposVersion> {
        let mut versions = Vec::new();
        for (urls, kind) in [
            (self.index.original_game_patches.clone(), ModificationType::Patch),
            (self.index.original_game_addons.clone(), ModificationType::Addon),
        ] {
            for mut version in manifests::fetch_modifications(&urls).await {
                version.modification_type = kind;
                version.dependence_name = config::ORIGINAL_GAME_ALIAS.to_owned();
                versions.push(version);
            }
        }
        versions
    }
}

/// Load the base game's own patches and addons.
pub fn spawn_original_game_extras(
    runtime: &tokio::runtime::Runtime,
    snapshot: StoreSnapshot,
    tx: Sender<Bg>,
) {
    runtime.spawn(async move {
        let versions = snapshot.fetch_original_game_extras().await;
        let _ = tx.send(Bg::OriginalGameExtras(versions));
    });
}

/// Resolve a mod the user picked from the "add mod" dialog, then its extras.
pub fn spawn_add_mod(
    runtime: &tokio::runtime::Runtime,
    snapshot: StoreSnapshot,
    mod_name: String,
    tx: Sender<Bg>,
) {
    runtime.spawn(async move {
        let Some(entry) =
            snapshot.index.mod_datas.iter().find(|m| m.mod_name.eq_ignore_ascii_case(&mod_name))
        else {
            let _ = tx.send(Bg::Error {
                title: crate::i18n::tr("OperationAborted"),
                message: format!("{mod_name} is not in the repository"),
            });
            return;
        };

        match manifests::fetch_modification(&entry.mod_link).await {
            Ok(version) => {
                download_images(&version).await;
                let extras = snapshot.fetch_details(&version.name).await;
                let _ = tx.send(Bg::ModAdded { version: Box::new(version), extras });
            }
            Err(e) => {
                let _ = tx.send(Bg::Error {
                    title: crate::i18n::tr("OperationAborted"),
                    message: format!("{e:#}"),
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Modification downloads
// ---------------------------------------------------------------------------

/// Start downloading a modification, picking the engine its manifest implies.
pub fn spawn_download(
    runtime: &tokio::runtime::Runtime,
    version: ModVersion,
    previous_version_folder: Option<PathBuf>,
    tx: Sender<Bg>,
    cancel: Cancel,
) {
    let use_s3 =
        !version.info.s3_host_link.is_empty() && !version.info.s3_folder_name.is_empty();

    let key = ModKey::of(&version);
    let (event_tx, event_rx) = std::sync::mpsc::channel::<DownloadEvent>();

    // Forward engine events onto the single UI channel.
    let forward_tx = tx.clone();
    std::thread::spawn(move || {
        while let Ok(event) = event_rx.recv() {
            if forward_tx.send(Bg::Download(event)).is_err() {
                break;
            }
        }
    });

    runtime.spawn(async move {
        let result: DownloadResult = if use_s3 {
            download::s3_multi_file(version, previous_version_folder, event_tx.clone(), cancel)
                .await
        } else {
            download::http_single_file(version, event_tx.clone(), cancel).await
        };
        let _ = event_tx.send(DownloadEvent::Done { key, result });
    });
}

/// Check whether the system clock is far enough off to break S3 signatures.
pub fn system_time_is_out_of_sync() -> bool {
    crate::util::ntp::is_system_time_out_of_sync()
}

// ---------------------------------------------------------------------------
// Launching the game
// ---------------------------------------------------------------------------

pub struct LaunchRequest {
    pub world_builder: bool,
    pub versions: Vec<ModVersion>,
    pub session: SessionInfo,
    pub camera_height: i32,
    pub has_selected_mod: bool,
    pub check_files: bool,
    pub windowed: bool,
    pub quick_start: bool,
    pub game_params: String,
    pub use_vulkan: bool,
    pub gentool_auto_update: bool,
    /// The repository's modded game executable, to download if needed and run
    /// in place of the stock one ("Use modded exe files").
    pub modded_exe: Option<ModVersion>,
    /// The selected mod's own game engine (a file in its folder), when the
    /// user chose to run it instead of the standard one.
    pub custom_engine: Option<String>,
    /// The game engine package selected in place of a mod, to start instead
    /// of the game's engine.
    pub engine_package: Option<game::engine_package::EnginePackage>,
    /// Set when the repository advertises a Vulkan layer, so the launch can
    /// refresh it before starting the game.
    pub vulkan: Option<VulkanData>,
    /// How Proton runs the game off Windows.
    pub proton: ProtonSettings,
}

/// Verify, link, run, unlink. Runs on its own thread; the game call blocks.
///
/// A panic on this thread must still report back: the UI treats the game as
/// running, and refuses to close, until it hears `GameFinished`.
pub fn spawn_launch(request: LaunchRequest, tx: Sender<Bg>) {
    std::thread::spawn(move || {
        let world_builder = request.world_builder;
        let panic_tx = tx.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || run_launch(request, tx)));
        if let Err(panic) = outcome {
            let reason = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            log::error!("the launch thread panicked: {reason}");
            launcher::restore_game_folder();
            let _ = panic_tx.send(Bg::GameFinished {
                world_builder,
                played_long_enough: false,
                error: Some(format!("The launch failed unexpectedly: {reason}")),
            });
        }
    });
}

fn run_launch(request: LaunchRequest, tx: Sender<Bg>) {
    let LaunchRequest {
        world_builder,
        versions,
        session,
        camera_height,
        has_selected_mod,
        check_files,
        windowed,
        quick_start,
        game_params,
        use_vulkan,
        gentool_auto_update,
        modded_exe,
        custom_engine,
        engine_package,
        vulkan,
        proton,
    } = request;

    if cfg!(not(windows)) {
        // Before anything is linked into the game folder, so a failure here
        // leaves nothing to undo. The first launch downloads GE-Proton.
        if let Err(e) = prepare_proton(&proton, &tx) {
            let _ = tx.send(Bg::GameFinished {
                world_builder,
                played_long_enough: false,
                error: Some(format!("{e:#}")),
            });
            return;
        }

        // A prefix Proton has not created yet has no `Options.ini`, and the
        // game crashes on start without one; this writes the stock file.
        if let Err(e) = game::options::GameOptions::load(session.game_mode) {
            log::warn!("could not prepare Options.ini: {e:#}");
        }
    }

    let mut versions = versions;
    if let Some(exe) = modded_exe {
        match ensure_executable(&exe, session.connected, &tx) {
            Ok(()) => versions.push(exe),
            Err(e) => log::warn!("running the stock executable: {e:#}"),
        }
    }

    // The integrity check needs the mod linked in, then unlinked again.
    if check_files && session.connected {
        if let Some(mod_version) =
            versions.iter().find(|v| v.kind() == ModificationType::Mod).cloned()
        {
            let ok = verify_mod_files(&mod_version, &session, has_selected_mod);
            launcher::restore_game_folder();
            if !ok {
                let _ = tx.send(Bg::GamePrepared { world_builder, ok: false });
                return;
            }
        }
    }

    launcher::prepare_game_files(
        &versions,
        &session,
        camera_height,
        has_selected_mod,
        true,
        false,
    );

    // The mod's own engine goes in last, over the game's. Failing here must
    // stop the launch: the user asked for this engine, and quietly starting
    // the standard one would just reproduce the crash they are avoiding.
    let mut engine_exe = None;
    if let Some(file) = custom_engine.filter(|_| !world_builder) {
        let linked = versions
            .iter()
            .find(|v| v.kind() == ModificationType::Mod)
            .ok_or_else(|| anyhow::anyhow!("no mod is selected"))
            .and_then(|mod_version| launcher::link_custom_engine(mod_version, &file));
        match linked {
            Ok(exe) => engine_exe = Some(launcher::EngineStart { exe, ..Default::default() }),
            Err(e) => {
                launcher::restore_game_folder();
                let _ = tx.send(Bg::GameFinished {
                    world_builder,
                    played_long_enough: false,
                    error: Some(format!("{e:#}")),
                });
                return;
            }
        }
    }

    // An engine package was linked in with the rest of its files above.
    if let Some(package) = engine_package.filter(|_| !world_builder) {
        if !config::game_path(&package.executable).is_file() {
            launcher::restore_game_folder();
            let _ = tx.send(Bg::GameFinished {
                world_builder,
                played_long_enough: false,
                error: Some(format!("{} is no longer in the engine's folder", package.executable)),
            });
            return;
        }
        let profile = package.profile();
        engine_exe = Some(launcher::EngineStart {
            exe: package.executable.clone(),
            args: profile.args.clone(),
            env: profile.env.clone(),
        });
    }

    let _ = tx.send(Bg::GamePrepared { world_builder, ok: true });

    if !world_builder {
        if gentool_auto_update {
            if session.connected {
                update_gentool(&tx);
            }
        } else {
            // Restoring the folder after the last run put it back.
            game::gentool::shadow_dll();
        }
    }

    // The Vulkan layer is refreshed and linked in after the mod files are
    // in place, exactly where `CheckAndUpdateVulkan` sat in the C# build.
    if use_vulkan && !world_builder {
        update_vulkan_layer(session.connected, vulkan.as_ref(), &tx);
        game::vulkan::create_symlinks(gentool_auto_update);
    }

    let result = if world_builder {
        launcher::run_world_builder(&versions, &proton).map(|()| false)
    } else {
        launcher::run_game(&versions, windowed, quick_start, &game_params, engine_exe.as_ref(), &proton)
            .map(|o| o.played_long_enough)
    };

    launcher::restore_game_folder();

    match result {
        Ok(played_long_enough) => {
            let _ = tx.send(Bg::GameFinished {
                world_builder,
                played_long_enough,
                error: None,
            });
        }
        Err(e) => {
            let _ = tx.send(Bg::GameFinished {
                world_builder,
                played_long_enough: false,
                error: Some(format!("{e:#}")),
            });
        }
    }

}

/// Fetch a newer Vulkan layer if the repository has one. Runs on the launch
/// thread so the game only starts once the DLLs are in place.
fn update_vulkan_layer(connected: bool, vulkan: Option<&VulkanData>, tx: &Sender<Bg>) {
    let folder = game::vulkan::folder();
    let _ = std::fs::create_dir_all(&folder);

    if !connected {
        return;
    }
    let Some(vulkan) = vulkan else { return };
    if !game::vulkan::is_outdated(Some(vulkan)) {
        return;
    }

    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return;
    };

    let progress_tx = tx.clone();
    let result = runtime.block_on(download::simple_file(
        &vulkan.download_link,
        &folder,
        true,
        move |total, read| {
            let _ = progress_tx.send(Bg::SideProgress {
                label: "Vulkan".to_owned(),
                total,
                read,
            });
        },
    ));

    let error = result.err().map(|e| format!("{e:#}"));
    let _ = tx.send(Bg::SideDone { error });
}

/// Download whatever the chosen Proton still needs, showing it on the side
/// progress bar.
fn prepare_proton(proton: &crate::model::ProtonSettings, tx: &Sender<Bg>) -> anyhow::Result<()> {
    let progress_tx = tx.clone();
    let result = game::proton::ensure_ready(proton, &|label, total, read| {
        let _ = progress_tx.send(Bg::SideProgress { label: label.to_owned(), total, read });
    });
    if !matches!(result, Ok(false)) {
        let error = result.as_ref().err().map(|e| format!("Proton: {e:#}"));
        let _ = tx.send(Bg::SideDone { error });
    }
    result.map(|_| ())
}

/// Bring the managed GE-Proton up to date, on the side progress bar.
pub fn spawn_proton_update(tx: Sender<Bg>) {
    std::thread::spawn(move || {
        let progress_tx = tx.clone();
        let result = game::proton::update_managed(&|label, total, read| {
            let _ = progress_tx.send(Bg::SideProgress { label: label.to_owned(), total, read });
        });
        if let Err(e) = &result {
            log::warn!("could not update GE-Proton: {e:#}");
        }
        let _ = tx.send(Bg::SideDone { error: result.err().map(|e| format!("GE-Proton: {e:#}")) });
    });
}

/// Download an executable from the repository unless it is already on disk.
fn ensure_executable(exe: &ModVersion, connected: bool, tx: &Sender<Bg>) -> anyhow::Result<()> {
    let folder = exe.folder_path();
    let file = gfs::resolve_case_insensitive(&folder, exe.info.executable_file_name.as_ref());
    if file.is_file() {
        return Ok(());
    }
    anyhow::ensure!(connected, "{} is not downloaded and the launcher is offline", exe.name());
    anyhow::ensure!(!exe.info.simple_download_link.is_empty(), "{} has no download link", exe.name());

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let progress_tx = tx.clone();
    let label = exe.name().to_owned();
    let result = runtime.block_on(download::simple_file(
        &exe.info.simple_download_link,
        &folder,
        true,
        move |total, read| {
            let _ = progress_tx.send(Bg::SideProgress { label: label.clone(), total, read });
        },
    ));
    let _ = tx.send(Bg::SideDone { error: result.as_ref().err().map(|e| format!("{e:#}")) });
    result?;

    anyhow::ensure!(file.is_file(), "the {} download has no {}", exe.name(), file.display());
    Ok(())
}

/// Install GenTool's `d3d8.dll`, or replace it when gentool.net has a newer
/// one. An unreachable site just leaves the current copy in place.
fn update_gentool(tx: &Sender<Bg>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return;
    };
    let latest = match runtime.block_on(net::gentool::latest_version()) {
        Ok(latest) => latest,
        Err(e) => {
            log::warn!("cannot check for GenTool updates: {e:#}");
            return;
        }
    };
    if !game::gentool::is_outdated(game::gentool::current_version(), &latest) {
        return;
    }

    let staging = config::game_path(config::LAUNCHER_FOLDER).join("GenTool");
    let _ = std::fs::remove_dir_all(&staging);

    let progress_tx = tx.clone();
    let result = runtime
        .block_on(download::simple_file(
            &game::gentool::download_link(&latest),
            &staging,
            true,
            move |total, read| {
                let _ = progress_tx.send(Bg::SideProgress { label: "GenTool".to_owned(), total, read });
            },
        ))
        .and_then(|_| game::gentool::install_dll_from(&staging));
    let _ = std::fs::remove_dir_all(&staging);

    if let Err(e) = &result {
        log::warn!("could not install GenTool {latest}: {e:#}");
    }
    let _ = tx.send(Bg::SideDone { error: result.err().map(|e| format!("GenTool: {e:#}")) });
}

/// Link just the mod, compare its files against the repository, and report.
fn verify_mod_files(
    mod_version: &ModVersion,
    session: &SessionInfo,
    has_selected_mod: bool,
) -> bool {
    if mod_version.info.s3_host_link.is_empty() || mod_version.info.s3_bucket_name.is_empty() {
        return true;
    }

    launcher::prepare_game_files(
        std::slice::from_ref(mod_version),
        session,
        0,
        has_selected_mod,
        false,
        true,
    );

    // A listing we cannot fetch must not block the launch.
    let listing = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|rt| rt.block_on(net::s3::list_mod_files(&mod_version.info)).ok());

    match listing {
        Some(files) => launcher::mod_files_are_correct(&files),
        None => true,
    }
}

/// Install the files the user picked into the mod store, unpacking archives.
/// With `banner_target`, a banner image among them is saved there as the
/// mod's artwork.
pub fn spawn_manual_add(
    runtime: &tokio::runtime::Runtime,
    files: Vec<PathBuf>,
    target_relative: String,
    banner_target: Option<PathBuf>,
    known_engines: Option<Vec<PathBuf>>,
    game: Game,
    tx: Sender<Bg>,
) {
    runtime.spawn_blocking(move || {
        let target = config::game_path(&target_relative);
        // Extraction reports every few kilobytes. Only what changes the bar
        // is passed on: a new label, or a new whole percent.
        let progress_tx = tx.clone();
        let shown = std::sync::Mutex::new((String::new(), None::<i32>));
        let progress = move |label: String, fraction: Option<f32>| {
            let percent = fraction.map(|f| (f * 100.0) as i32);
            let mut shown = shown.lock().unwrap_or_else(|e| e.into_inner());
            if shown.0 != label || shown.1 != percent {
                *shown = (label.clone(), percent);
                let _ = progress_tx.send(Bg::ManualAddProgress { label, fraction });
            }
        };

        let installed =
            install_files(&files, &target, game, banner_target.as_deref(), known_engines.as_deref(), &progress);
        let message = match installed {
            Ok(report) => Bg::ManualAddDone {
                error: None,
                archives: files
                    .into_iter()
                    .filter(|f| crate::util::archive::is_supported_archive(f))
                    .collect(),
                banner: banner_target.filter(|_| report.artwork.is_some()),
                report,
            },
            Err(e) => Bg::ManualAddDone {
                error: Some(format!("{e:#}")),
                archives: Vec::new(),
                report: InstallReport::default(),
                banner: None,
            },
        };
        let _ = tx.send(message);
    });
}

/// Port of `ModificationsFileHandler.ExtractModificationFromFiles`. Archives
/// are unpacked straight from where they are, never copied first.
///
/// With `banner_target`, the mod's card picture is saved there: the first
/// banner image found, in an archive or picked directly, which is not
/// installed with the mod. Without a banner, the first bitmap found is used
/// instead, and is installed as well. Without either, nothing is saved and
/// the card keeps the stock picture.
///
/// With `known_engines`, what was installed is checked for being a game engine
/// package (see [`game::engine_package`]): an engine other than those.
fn install_files(
    files: &[PathBuf],
    target: &std::path::Path,
    game: Game,
    banner_target: Option<&std::path::Path>,
    known_engines: Option<&[PathBuf]>,
    progress: &dyn Fn(String, Option<f32>),
) -> anyhow::Result<InstallReport> {
    use game::mod_archive::{Artwork, ArtworkKind, Stage};

    let mut report = InstallReport::default();

    for (index, file) in files.iter().enumerate() {
        // With several files picked, say which one this is.
        let which = if files.len() > 1 {
            format!("[{}/{}] ", index + 1, files.len())
        } else {
            String::new()
        };
        // Only until a banner turns up: nothing beats the first one.
        let want_artwork = banner_target.is_some() && !report.has_banner();

        if want_artwork && game::mod_archive::is_banner(file) {
            progress(format!("{which}{}", gfs::file_name_of(file)), None);
            report.offer(Some(Artwork::read(ArtworkKind::Banner, file)?));
            continue;
        }

        if crate::util::archive::is_supported_archive(file) {
            let staged = |stage: Stage, fraction: Option<f32>| {
                progress(
                    format!("{which}{}/{}  {}", stage.number(), Stage::COUNT, stage.label()),
                    fraction,
                );
            };
            report.merge(&game::mod_archive::install(file, target, game, want_artwork, &staged)?);
            continue;
        }

        if want_artwork && game::mod_archive::is_bitmap(file) {
            report.offer(Some(Artwork::read(ArtworkKind::Bitmap, file)?));
        }

        progress(format!("{which}{}", gfs::file_name_of(file)), None);
        std::fs::create_dir_all(target)?;
        let copied = target.join(gfs::file_name_of(file));
        if !copied.exists() {
            std::fs::copy(file, &copied)?;
        }
        if gfs::extension_of(&copied) == "big" {
            // Stored as .gib so the game only sees it once it is linked in.
            let gib = gfs::change_extension(&copied, "gib");
            let _ = std::fs::remove_file(&gib);
            gfs::move_file(&copied, &gib)?;
        }
    }

    if let (Some(to), Some(artwork)) = (banner_target, &report.artwork) {
        // The mod is in; a picture that cannot be saved only costs the card
        // its artwork.
        if let Err(e) = game::mod_archive::save_artwork(&artwork.bytes, to) {
            log::warn!("could not save the mod's picture to {}: {e}", to.display());
            report.artwork = None;
        }
    }

    match known_engines {
        Some(known) => report.engine = game::engine_package::mark(target, known)?,
        None => game::engine_package::discard_manifest(target)?,
    }
    Ok(report)
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A repository on localhost. `/index.yaml` lists mods `m0`..`m{mods-1}`
    /// and one executable; every other path is that manifest, sent after
    /// `delay`. With `stall`, connections are accepted and never answered,
    /// as a network that swallows traffic does.
    async fn repository(mods: usize, delay: Duration, stall: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let index = {
            let mut yaml = String::from("modDatas:\n");
            for n in 0..mods {
                yaml += &format!("- ModName: m{n}\n  ModLink: {base}/m{n}.yaml\n");
            }
            yaml += &format!("executables:\n- ModName: exe\n  ModLink: {base}/exe.yaml\n  DependencyName: ''\n");
            yaml
        };

        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let index = index.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let length = socket.read(&mut request).await.unwrap_or(0);
                    if stall {
                        tokio::time::sleep(Duration::from_secs(600)).await;
                        return;
                    }
                    let request = String::from_utf8_lossy(&request[..length]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let body = match path.trim_start_matches('/').strip_suffix(".yaml") {
                        Some("index") => index,
                        Some(name) => {
                            tokio::time::sleep(delay).await;
                            format!("Name: {name}\nVersion: '1'\n")
                        }
                        None => String::new(),
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("{base}/index.yaml")
    }

    #[tokio::test]
    async fn start_up_fetches_manifests_at_once_and_keeps_their_order() {
        let delay = Duration::from_millis(400);
        let url = repository(8, delay, false).await;
        let installed: Vec<String> = (0..8).map(|n| format!("m{n}")).collect();

        let started = Instant::now();
        let data = fetch_startup_data(&url, &installed, None, &|_: &str| {}).await.expect("online");
        let took = started.elapsed();

        // One after another, the nine manifests would take 3.6 s.
        assert!(took < delay * 4, "took {took:?}");
        let names: Vec<&str> = data.versions.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7", "exe"]);
        let exe = data.versions.last().unwrap();
        assert_eq!(exe.modification_type, ModificationType::Executable);
        assert_eq!(exe.dependence_name, config::ORIGINAL_GAME_ALIAS);
    }

    #[tokio::test]
    async fn start_up_stops_waiting_for_a_network_that_never_answers() {
        let url = repository(1, Duration::ZERO, true).await;
        let skip = std::sync::Arc::new(tokio::sync::Notify::new());
        let user = skip.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            user.notify_one();
        });

        let started = Instant::now();
        let fetched = fetch_unless_skipped(&url, &[], None, &|_: &str| {}, &skip).await;

        assert!(fetched.is_none(), "skipping means starting offline");
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn an_addon_from_files_cannot_bring_an_engine_manifest() {
        use game::engine_package::{is_package, MANIFEST};

        let dir = std::env::temp_dir().join(format!("gl-tasks-manifest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let files = [dir.join(MANIFEST), dir.join("!Mod.big")];
        for file in &files {
            fs::write(file, b"BIGF").unwrap();
        }

        let addon = dir.join("GLM/My Mod/Addons/HUD/1.0");
        install_files(&files, &addon, Game::ZeroHour, None, None, &|_, _| {}).unwrap();
        assert!(!is_package(&addon));
        assert!(addon.join("!Mod.gib").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_picked_banner_becomes_the_artwork_not_a_mod_file() {
        let dir = std::env::temp_dir().join(format!("gl-tasks-banner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let picked = dir.join("picked");
        fs::create_dir_all(&picked).unwrap();
        fs::write(picked.join("!Mod.big"), b"BIGF").unwrap();
        image::RgbImage::new(10, 2).save(picked.join("Banner.png")).unwrap();
        image::RgbImage::new(20, 4).save(picked.join("banner.jpg")).unwrap();

        let target = dir.join("GLM/My Mod/1.0");
        let artwork = dir.join("LauncherImages/My Mod/1.0");
        let files = vec![picked.join("Banner.png"), picked.join("!Mod.big"), picked.join("banner.jpg")];
        let report = install_files(&files, &target, Game::ZeroHour, Some(&artwork), None, &|_, _| {}).unwrap();

        assert!(report.has_banner());
        // The first banner picked wins; the second is installed like any file.
        assert_eq!(fs::read(&artwork).unwrap(), fs::read(picked.join("Banner.png")).unwrap());
        assert!(!target.join("Banner.png").exists());
        assert!(target.join("banner.jpg").exists());
        assert!(target.join("!Mod.gib").exists());
        // The user's own files are left where they were.
        assert!(picked.join("Banner.png").exists());

        // Without a place for artwork (a patch or addon), it is just a file.
        let addon = dir.join("GLM/My Mod/Addons/HUD/1.0");
        let report = install_files(&files[..1], &addon, Game::ZeroHour, None, None, &|_, _| {}).unwrap();
        assert!(report.artwork.is_none());
        assert!(addon.join("Banner.png").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_picked_bitmap_is_the_artwork_only_without_a_banner() {
        let dir = std::env::temp_dir().join(format!("gl-tasks-bitmap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let picked = dir.join("picked");
        fs::create_dir_all(&picked).unwrap();
        fs::write(picked.join("!Mod.big"), b"BIGF").unwrap();
        image::RgbImage::new(30, 20).save(picked.join("Install_Final.bmp")).unwrap();
        image::RgbImage::new(10, 2).save(picked.join("banner.png")).unwrap();
        let bitmap = picked.join("Install_Final.bmp");
        let banner = picked.join("banner.png");

        // A bitmap alone is used, and still installed: it may be a game file.
        let target = dir.join("GLM/A/1.0");
        let artwork = dir.join("LauncherImages/A/1.0");
        install_files(&[bitmap.clone(), picked.join("!Mod.big")], &target, Game::ZeroHour, Some(&artwork), None, &|_, _| {})
            .unwrap();
        assert_eq!(fs::read(&artwork).unwrap(), fs::read(&bitmap).unwrap());
        assert!(target.join("Install_Final.bmp").exists());

        // A banner picked after it still wins.
        let target = dir.join("GLM/B/1.0");
        let artwork = dir.join("LauncherImages/B/1.0");
        install_files(&[bitmap.clone(), banner.clone()], &target, Game::ZeroHour, Some(&artwork), None, &|_, _| {})
            .unwrap();
        assert_eq!(fs::read(&artwork).unwrap(), fs::read(&banner).unwrap());

        // Neither: nothing is saved, so the card keeps the stock picture.
        let target = dir.join("GLM/C/1.0");
        let artwork = dir.join("LauncherImages/C/1.0");
        let report =
            install_files(&[picked.join("!Mod.big")], &target, Game::ZeroHour, Some(&artwork), None, &|_, _| {}).unwrap();
        assert!(report.artwork.is_none());
        assert!(!artwork.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A real game engine package, added from its archive as the launcher
    /// does, into a scratch game folder, then linked in for a launch. Give
    /// the archive in `GL_ENGINE_PACKAGE` (e.g. `ZeroHourReimagined_1.0.0.zip`,
    /// which holds one package per game) and run on its own:
    /// `cargo test tasks::tests::installs_a_real_engine_package -- --ignored --exact`.
    #[test]
    #[ignore = "needs an engine package archive in GL_ENGINE_PACKAGE, and claims the game folder"]
    fn installs_a_real_engine_package() {
        let Some(archive) = std::env::var_os("GL_ENGINE_PACKAGE").map(PathBuf::from) else {
            eprintln!("GL_ENGINE_PACKAGE is not set; nothing to test");
            return;
        };
        let root = std::env::temp_dir().join(format!("gl-real-engine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let game = root.join("Zero Hour");
        fs::create_dir_all(&game).unwrap();
        config::set_game_dir(game.clone());
        assert_eq!(config::game_dir(), game, "another test claimed the game folder first");
        for name in ["generals.exe", "game.dat"] {
            fs::write(game.join(name), "stock").unwrap();
        }
        fs::write(game.join("INIZH.big"), "BIGF").unwrap();
        let known = vec![game.join("generals.exe"), game.join("game.dat")];

        for (mode, engine) in [(Game::ZeroHour, "x64/generalszh64.exe"), (Game::Generals, "x64/generalsv64.exe")] {
            let target = game.join(format!("GLM/Reimagined {mode:?}/1.0.0"));
            let report = install_files(std::slice::from_ref(&archive), &target, mode, None, Some(&known), &|_, _| {}).unwrap();
            let package = report.engine.expect("an engine package");
            eprintln!("{mode:?}: {package:#?}");
            assert_eq!(package.executable, engine);
            assert_eq!(package.profile().args, ["-useCwd"]);
            assert!(package.profile().env.is_empty(), "the plain start is the default");
            let original = package.profiles.iter().find(|p| p.name == "Original").expect("Play-Original");
            assert!(original.env.contains(&("GENERALS_ORIGINAL".to_owned(), "1".to_owned())));
            // The engine's DLLs and textures are in, the scripts are not.
            assert!(target.join("x64/d3d8.dll").is_file());
            assert!(target.join("Art/Textures/ModIntroLogo.tga").is_file());
            assert!(!target.join("Play-Updated.bat").exists());
        }

        let version = ModVersion {
            info: ReposVersion {
                name: "Reimagined ZeroHour".into(),
                version: "1.0.0".into(),
                modification_type: ModificationType::Mod,
                ..Default::default()
            },
            is_selected: true,
            installed: true,
            ..Default::default()
        };
        launcher::prepare_game_files(std::slice::from_ref(&version), &session_info(Game::ZeroHour, false), 0, true, false, false);
        for linked in ["x64/generalszh64.exe", "x64/avcodec-62.dll", "Art/Textures/exscorch01.dds"] {
            assert!(gfs::is_symlink(&game.join(linked)), "{linked} is not linked in");
        }
        assert!(!game.join(game::engine_package::MANIFEST).exists());

        launcher::restore_game_folder();
        assert!(!game.join("x64/generalszh64.exe").exists());
        let _ = fs::remove_dir_all(&root);
    }
}
