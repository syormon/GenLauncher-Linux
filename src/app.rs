//! The application object: state, the background-message pump, and the
//! multi-step launch flow. The drawing lives in [`crate::ui`].

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};

use crate::config::{self, Game, SessionInfo};
use crate::game::custom_engine::{self, CustomEngine};
use crate::game::engine_package::EnginePackage;
use crate::game::options::GameOptions;
use crate::game::gentool;
use crate::i18n;
use crate::model::colors::Palette;
use crate::model::{compare_versions, EngineChoice, GameModification, ModVersion, ModificationType};
use crate::net::download::{Cancel, DownloadEvent, ModKey};
use crate::state::Store;
use crate::tasks::{self, Bg};
use crate::ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Mods,
    Patches,
    Addons,
    Exes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKind {
    Info,
    Warning,
    Error,
}

/// What a dialog's confirm button should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogId {
    /// Dismiss only.
    Acknowledge,
    ApplyDefaults { world_builder: bool },
    ConfirmUpdates { world_builder: bool },
    ConfirmDeprecated { world_builder: bool },
    ConfirmIntegrity { world_builder: bool },
    SyncSystemTime { key: ModKey },
    DownloadDeprecated { key: ModKey },
    /// Delete the archives a mod was just installed from.
    DeleteArchives { files: Vec<std::path::PathBuf> },
    /// The selected mod ships its own game engine: which one should run?
    ChooseEngine,
}

/// Which button of a dialog was pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Confirm,
    /// The second choice of a three-way dialog.
    Alternate,
    Cancel,
}

pub struct Dialog {
    pub id: DialogId,
    pub kind: DialogKind,
    pub title: String,
    pub message: String,
    pub confirm_label: String,
    pub cancel_label: String,
    /// A second way to go ahead, between confirm and cancel.
    pub alternate_label: Option<String>,
    /// `false` for a plain acknowledgement with a single OK button.
    pub has_choice: bool,
}

impl Dialog {
    pub fn error(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            id: DialogId::Acknowledge,
            kind: DialogKind::Error,
            title: title.into(),
            message: message.into(),
            confirm_label: i18n::tr("Ok"),
            cancel_label: i18n::tr("Cancel"),
            alternate_label: None,
            has_choice: false,
        }
    }

    pub fn info(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self { kind: DialogKind::Info, ..Self::error(title, message) }
    }

    pub fn confirm(
        id: DialogId,
        title: impl Into<String>,
        message: impl Into<String>,
        confirm_label: impl Into<String>,
    ) -> Self {
        Self {
            id,
            kind: DialogKind::Warning,
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            cancel_label: i18n::tr("Cancel"),
            alternate_label: None,
            has_choice: true,
        }
    }
}

/// What the "add mod from files" progress bar shows.
#[derive(Debug, Clone, PartialEq)]
pub struct AddProgress {
    pub label: String,
    /// `None` while the step cannot say how far along it is.
    pub fraction: Option<f32>,
}

/// Live state of one modification download.
pub struct DownloadState {
    pub cancel: Cancel,
    pub fraction: f32,
    pub message: String,
}

/// The right-hand progress bar. Only the Vulkan layer uses it now.
#[derive(Default)]
pub struct SideBarDownload {
    pub active: bool,
    pub fraction: f32,
    pub message: String,
}

/// How long start-up waits for the network before the splash offers to start
/// offline.
const OFFER_OFFLINE_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

pub enum Phase {
    Initializing { status: String },
    Ready,
}

pub struct GenLauncherApp {
    runtime: tokio::runtime::Runtime,
    pub tx: Sender<Bg>,
    rx: Receiver<Bg>,

    pub phase: Phase,
    /// When the launcher started, so the splash can offer to stop waiting.
    started: std::time::Instant,
    /// Tells start-up to stop waiting for the network and start offline.
    skip_network: std::sync::Arc<tokio::sync::Notify>,
    /// The user clicked "Continue offline" on the splash.
    chose_offline: std::cell::Cell<bool>,
    pub store: Store,
    pub session: SessionInfo,
    pub palette: Palette,
    pub default_palette: Palette,

    pub tab: Tab,
    pub images: ui::images::ImageCache,

    pub downloads: HashMap<ModKey, DownloadState>,
    pub side: SideBarDownload,

    pub dialog: Option<Dialog>,
    /// Errors queued while a dialog is already up.
    pending_dialogs: Vec<Dialog>,

    pub busy: bool,
    /// The size in pixels of the monitor the launcher is on, once the window
    /// system has said. The recommended game resolution.
    screen_size: Option<(u32, u32)>,
    /// The launch under way was asked for with "Launch vanilla": the game with
    /// nothing selected applied. Set when a game launch is requested and
    /// cleared when the game exits.
    vanilla_launch: bool,
    /// Progress of an "add mod from files" install, while one is running.
    pub add_progress: Option<AddProgress>,
    pub game_running: bool,
    pub world_builder_running: bool,

    pub options: Option<ui::options_view::OptionsState>,
    pub add_mod: Option<ui::dialogs::AddModState>,
    pub manual_add: Option<ui::dialogs::ManualAddState>,

    /// What each mod version's folder holds by way of its own game engine,
    /// worked out at most once per run: it means reading all of a mod's INI.
    engine_cache: HashMap<std::path::PathBuf, Option<CustomEngine>>,
    /// Version folders that are, or are not, game engine packages. Cards ask
    /// every frame, so the answer is read from disk once.
    engine_packages: std::cell::RefCell<HashMap<std::path::PathBuf, Option<EnginePackage>>>,

    /// Mod whose support button should pulse after a good session.
    pub thank_you_for: Option<ModKey>,

    quit_requested: bool,
}

impl GenLauncherApp {
    pub fn new(cc: &eframe::CreationContext<'_>, game: Game) -> Self {
        // Workers send on `tx` and know nothing about egui. Each message is
        // passed on with a repaint request, because egui only runs when asked:
        // without one, a message would sit unread until the next mouse move,
        // or indefinitely while the window is minimised behind the game.
        let (tx, from_workers) = channel::<Bg>();
        let (to_ui, rx) = channel::<Bg>();
        let waker = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            while let Ok(message) = from_workers.recv() {
                if to_ui.send(message).is_err() {
                    break;
                }
                waker.request_repaint();
            }
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let palette = Palette::for_game(game);

        let init_tx = tx.clone();
        let ctx = cc.egui_ctx.clone();
        let skip_network = std::sync::Arc::new(tokio::sync::Notify::new());
        let skip = skip_network.clone();
        runtime.spawn(async move {
            tasks::initialize(game, init_tx, skip).await;
            ctx.request_repaint();
        });

        ui::theme::apply(&cc.egui_ctx, &palette);

        Self {
            runtime,
            tx,
            rx,
            phase: Phase::Initializing { status: i18n::tr("Preparing") },
            started: std::time::Instant::now(),
            skip_network,
            chose_offline: Default::default(),
            store: Store::new(game),
            session: tasks::session_info(game, false),
            palette,
            default_palette: palette,
            tab: Tab::Mods,
            images: ui::images::ImageCache::default(),
            downloads: HashMap::new(),
            side: SideBarDownload::default(),
            dialog: None,
            pending_dialogs: Vec::new(),
            busy: false,
            screen_size: None,
            vanilla_launch: false,
            add_progress: None,
            game_running: false,
            world_builder_running: false,
            options: None,
            add_mod: None,
            manual_add: None,
            engine_cache: HashMap::new(),
            engine_packages: Default::default(),
            thank_you_for: None,
            quit_requested: false,
        }
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.runtime
    }

    /// Has start-up taken long enough that the splash should offer to go on
    /// without the network?
    pub fn offer_offline_start(&self) -> bool {
        self.started.elapsed() >= OFFER_OFFLINE_AFTER
    }

    /// Stop waiting for the network: start-up goes on offline.
    pub fn start_offline(&self) {
        self.chose_offline.set(true);
        self.skip_network.notify_one();
    }

    /// Running offline because the user chose to on the splash. Not when
    /// start-up finished online just as they clicked.
    pub fn offline_by_choice(&self) -> bool {
        self.chose_offline.get() && !self.store.connected
    }

    // -- dialogs ----------------------------------------------------------

    pub fn show_dialog(&mut self, dialog: Dialog) {
        if self.dialog.is_none() {
            self.dialog = Some(dialog);
        } else {
            self.pending_dialogs.push(dialog);
        }
    }

    /// Act on the user's answer to the dialog currently on screen.
    pub fn answer_dialog(&mut self, answer: Answer) {
        let Some(dialog) = self.dialog.take() else { return };
        self.dialog = self.pending_dialogs.pop();
        let confirmed = answer == Answer::Confirm;

        match dialog.id {
            DialogId::Acknowledge => {}

            DialogId::ApplyDefaults { world_builder } => {
                if confirmed {
                    self.apply_default_options();
                }
                self.store.data.first_start = false;
                self.advance_launch(world_builder, LaunchStep::CheckUpdates);
            }

            DialogId::ConfirmUpdates { world_builder } => {
                if confirmed {
                    self.advance_launch(world_builder, LaunchStep::CheckDeprecated);
                }
            }

            DialogId::ConfirmDeprecated { world_builder } => {
                if confirmed {
                    self.advance_launch(world_builder, LaunchStep::CheckEngine);
                }
            }

            DialogId::ChooseEngine => {
                let choice = match answer {
                    Answer::Confirm => EngineChoice::Own,
                    Answer::Alternate => EngineChoice::Standard,
                    // Nothing is remembered, so the next launch asks again.
                    Answer::Cancel => return,
                };
                if let Some(name) = self.store.selected_mod_name() {
                    self.set_engine_choice(&name, choice);
                }
                self.advance_launch(false, LaunchStep::CheckIntegrity);
            }

            DialogId::ConfirmIntegrity { world_builder } => {
                self.start_launch(world_builder, confirmed);
            }

            DialogId::SyncSystemTime { key } => {
                if confirmed {
                    // Setting the clock needs privileges we do not ask for;
                    // point at the OS setting instead of failing silently.
                    self.show_dialog(Dialog::error(
                        i18n::tr("CantSync"),
                        i18n::tr("SyncManually"),
                    ));
                }
                self.downloads.remove(&key);
            }

            DialogId::DownloadDeprecated { key } => {
                if confirmed {
                    self.begin_download(&key);
                }
            }

            DialogId::DeleteArchives { files } => {
                if confirmed {
                    self.delete_archives(&files);
                }
            }
        }
    }

    /// After a mod was installed from archives: say what happened and ask
    /// whether the originals, now redundant, should go.
    fn offer_to_delete_archives(
        &mut self,
        archives: Vec<std::path::PathBuf>,
        report: &crate::game::mod_archive::InstallReport,
    ) {
        // The title already says the mod was added; the body only adds what
        // is new: anything left out, and the question.
        let mut message = String::new();
        if let Some(package) = &report.engine {
            let profiles: Vec<&str> = package.profiles.iter().map(|p| p.name.as_str()).collect();
            message.push_str(&i18n::trf(
                "EnginePackageDetected",
                &[&package.executable, &package.profile().name, &profiles.join(", ")],
            ));
            message.push_str("\n\n");
        }
        if report.skipped_files > 0 {
            message.push_str(&i18n::trf(
                "ArchiveSkipped",
                &[
                    &report.skipped_files.to_string(),
                    &(report.skipped_bytes / 1_048_576).to_string(),
                ],
            ));
            message.push_str("\n\n");
        }

        let names: Vec<String> =
            archives.iter().map(|a| crate::util::fs::file_name_of(a)).collect();
        message.push_str(&i18n::trf("ArchiveDeleteQuestion", &[&names.join("\n")]));

        self.show_dialog(Dialog {
            kind: DialogKind::Info,
            cancel_label: i18n::tr("ArchiveKeep"),
            ..Dialog::confirm(
                DialogId::DeleteArchives { files: archives },
                i18n::tr("ArchiveAddedTitle"),
                message,
                i18n::tr("Delete"),
            )
        });
    }

    fn delete_archives(&mut self, files: &[std::path::PathBuf]) {
        let failures: Vec<String> = files
            .iter()
            .filter_map(|file| {
                std::fs::remove_file(file).err().map(|e| format!("{}: {e}", file.display()))
            })
            .collect();

        if !failures.is_empty() {
            self.show_dialog(Dialog::error(i18n::tr("OperationAborted"), failures.join("\n")));
        }
    }

    // -- theme ------------------------------------------------------------

    /// Re-theme the window for the selected mod, or back to the game default.
    pub fn refresh_theme(&mut self, ctx: &egui::Context) {
        let mut palette = self.default_palette;

        // A mod may ship its own palette; the launcher itself draws flat, so
        // only the colours are taken from it.
        if let Some(selected) = self.store.selected_mod() {
            if let Some(colors) = &selected.latest.info.colors_information {
                palette = palette.with_overrides(colors);
            }
        }

        if palette != self.palette {
            self.palette = palette;
            ui::theme::apply(ctx, &palette);
        }
    }

    // -- background messages ----------------------------------------------

    pub fn pump_messages(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.rx.try_recv() {
            self.handle_message(message, ctx);
        }
    }

    fn handle_message(&mut self, message: Bg, ctx: &egui::Context) {
        match message {
            Bg::InitStatus(status) => {
                if let Phase::Initializing { status: slot } = &mut self.phase {
                    *slot = status;
                }
            }

            Bg::InitDone(store) => {
                self.store = *store;
                self.session = tasks::session_info(self.store.game_mode, self.store.connected);
                self.on_ready(ctx);
            }

            Bg::ImageReady(path) => self.images.invalidate(&path),

            Bg::Download(event) => self.handle_download_event(event),

            Bg::ModDetails { mod_name, versions } => {
                self.store.repos.mark_details_loaded(&mod_name);
                for version in versions {
                    self.store.add_repos_version(version);
                }
                self.store.refresh_local_modifications();
                self.busy = false;
            }

            Bg::OriginalGameExtras(versions) => {
                self.store.repos.mark_details_loaded(config::ORIGINAL_GAME_ALIAS);
                for version in versions {
                    self.store.add_repos_version(version);
                }
                self.store.refresh_local_modifications();
                self.busy = false;
            }

            Bg::ModAdded { version, extras } => {
                let name = version.name.clone();
                self.store.add_repos_version(*version);
                for extra in extras {
                    self.store.add_repos_version(extra);
                }
                self.store.repos.mark_details_loaded(&name);

                // A newly added mod goes to the top of the list.
                if let Some(index) = self
                    .store
                    .data
                    .modifications
                    .iter()
                    .position(|m| m.name().eq_ignore_ascii_case(&name))
                {
                    let entry = self.store.data.modifications.remove(index);
                    self.store.data.modifications.insert(0, entry);
                    self.renumber_mods();
                }

                self.store.refresh_local_modifications();
                self.busy = false;
            }

            Bg::ManualAddProgress { label, fraction } => {
                self.add_progress = Some(AddProgress { label, fraction });
            }

            Bg::ManualAddDone { error, archives, report, banner } => {
                self.busy = false;
                self.add_progress = None;
                // What was installed may have become, or stopped being, an
                // engine package.
                self.engine_packages.borrow_mut().clear();
                self.engine_cache.clear();
                // Replacing the artwork of a version added before.
                if let Some(banner) = banner {
                    self.images.invalidate(&banner);
                }
                self.store.refresh_local_modifications();
                self.renumber_mods();
                if let Some(error) = error {
                    self.show_dialog(Dialog::error(i18n::tr("OperationAborted"), error));
                } else if !archives.is_empty() {
                    self.offer_to_delete_archives(archives, &report);
                }
            }

            Bg::SideProgress { label, total, read } => {
                let fraction = total
                    .filter(|t| *t > 0)
                    .map(|t| (read as f32 / t as f32).clamp(0.0, 1.0))
                    .unwrap_or(0.0);
                self.side.active = true;
                self.side.fraction = fraction;
                self.side.message = side_progress_text(&label, total, read);
            }

            Bg::SideDone { error } => {
                self.side.active = false;
                self.side.fraction = 0.0;
                self.side.message = match error {
                    Some(error) => format!("{}{error}", i18n::tr("Error")),
                    None => String::new(),
                };
                // A GE-Proton download changes what the options screen reports.
                if let Some(options) = &mut self.options {
                    options.refresh_proton_status();
                }
            }

            Bg::GamePrepared { world_builder, ok } => {
                self.busy = false;
                if ok && !world_builder && self.store.data.hide_launcher_after_game_start {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if !ok {
                    self.game_running = false;
                    self.world_builder_running = false;
                    let _ = world_builder;
                    self.show_dialog(Dialog::error(
                        i18n::tr("FilesCorrupted"),
                        i18n::tr("Reinstall"),
                    ));
                }
            }

            Bg::GameFinished { world_builder, played_long_enough, error } => {
                self.busy = false;
                if !world_builder && self.store.data.hide_launcher_after_game_start {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                // A vanilla session played no mod, so there is none to thank.
                let played_a_mod = !self.is_vanilla(world_builder);
                if world_builder {
                    self.world_builder_running = false;
                } else {
                    self.game_running = false;
                    self.vanilla_launch = false;
                }

                if let Some(error) = error {
                    self.show_dialog(Dialog::error(i18n::tr("LaunchAborted"), error));
                } else if played_long_enough && played_a_mod {
                    self.thank_you_for =
                        self.store.selected_mod_name().map(|n| ModKey::new(ModificationType::Mod, &n));
                }

                self.store.refresh_local_modifications();
                self.store.save();
            }

            Bg::Error { title, message } => {
                self.busy = false;
                self.show_dialog(Dialog::error(title, message));
            }
        }
    }

    fn on_ready(&mut self, ctx: &egui::Context) {
        self.phase = Phase::Ready;

        self.sort_mods_by_saved_order();
        self.update_launch_count();
        self.refresh_theme(ctx);

        // Someone who chose to go offline needs no telling they are.
        if !self.store.connected && !self.offline_by_choice() {
            self.show_dialog(Dialog::info(
                i18n::tr("NoConnection"),
                i18n::tr("CannotConnect"),
            ));
        }
    }

    /// Kept only so the count in an existing config keeps ticking over.
    fn update_launch_count(&mut self) {
        self.store.data.launches_count = self.store.data.launches_count.saturating_add(1);
    }

    pub fn renumber_mods(&mut self) {
        for (index, modification) in self.store.data.modifications.iter_mut().enumerate() {
            modification.number_in_list = index as i32;
        }
    }

    // -- downloads --------------------------------------------------------

    fn handle_download_event(&mut self, event: DownloadEvent) {
        match event {
            DownloadEvent::Progress { key, total, read, percent, file } => {
                let Some(state) = self.downloads.get_mut(&key) else { return };
                state.fraction = percent.map(|p| (p / 100.0) as f32).unwrap_or(0.0);

                let megabytes = |b: u64| (b / 1_048_576).to_string();
                state.message = match (percent, total, file) {
                    (Some(p), _, _) if p >= 100.0 => i18n::tr("UnpackingPreparing"),
                    (_, Some(total), Some(file)) => i18n::trf(
                        "Download",
                        &[&file, &megabytes(read), &megabytes(total)],
                    ),
                    (_, Some(total), None) => i18n::trf(
                        "DownloadInProgress",
                        &[&megabytes(read), &megabytes(total)],
                    ),
                    _ => format!("{} MB", megabytes(read)),
                };
            }

            DownloadEvent::Message { key, text } => {
                if let Some(state) = self.downloads.get_mut(&key) {
                    state.message = text;
                }
            }

            DownloadEvent::Done { key, result } => {
                self.downloads.remove(&key);

                if result.canceled {
                    self.store.refresh_local_modifications();
                    return;
                }

                if result.crashed || result.timed_out {
                    self.show_dialog(Dialog::error(
                        i18n::tr("Error"),
                        result.message,
                    ));
                    self.store.refresh_local_modifications();
                    return;
                }

                self.on_download_succeeded(&key);
            }
        }
    }

    fn on_download_succeeded(&mut self, key: &ModKey) {
        if self.store.data.auto_delete_old_versions {
            self.delete_outdated_versions(key);
        }

        self.store.refresh_local_modifications();

        // Select the version that was just installed.
        if let Some(modification) = self.store.modification_mut(key.kind, &key.name) {
            if let Some(newest) =
                modification.versions_ordered().into_iter().rfind(|v| v.installed)
            {
                let version = newest.version().to_owned();
                for v in &mut modification.versions {
                    v.is_selected = v.info.version == version;
                }
                modification.latest.installed = true;
            }
        }

        self.store.save();
    }

    fn delete_outdated_versions(&mut self, key: &ModKey) {
        let Some(modification) = self.store.modification(key.kind, &key.name) else { return };
        let Some(latest) = modification.latest_version().map(|v| v.version().to_owned()) else {
            return;
        };

        let stale: Vec<ModVersion> = modification
            .versions
            .iter()
            .filter(|v| v.version() != latest)
            .cloned()
            .collect();

        for version in stale {
            if let Err(e) = self.store.delete_version(&version) {
                log::warn!("could not delete {} {}: {e:#}", version.name(), version.version());
            }
        }
    }

    /// The Update/Install button was pressed on a row.
    pub fn request_download(&mut self, key: ModKey) {
        log::info!("download requested for {:?} {}", key.kind, key.name);
        if self.downloads.contains_key(&key) {
            // Pressing it again means stop.
            if let Some(state) = self.downloads.get(&key) {
                state.cancel.cancel();
            }
            return;
        }

        let Some(modification) = self.store.modification(key.kind, &key.name) else { return };

        if modification.latest.info.deprecated {
            let message = i18n::trf("Deprecated", &[modification.name()]);
            self.show_dialog(Dialog::confirm(
                DialogId::DownloadDeprecated { key },
                i18n::tr("Compatibility"),
                message,
                i18n::tr("Continue"),
            ));
            return;
        }

        self.begin_download(&key);
    }

    fn begin_download(&mut self, key: &ModKey) {
        let Some(modification) = self.store.modification(key.kind, &key.name) else {
            log::warn!("no modification named {} to download", key.name);
            return;
        };
        let Some(latest) = modification.latest_version().cloned() else {
            log::warn!("{} has no version to download", key.name);
            return;
        };
        log::info!(
            "starting download of {} {} (s3 bucket {:?})",
            latest.name(),
            latest.version(),
            latest.info.s3_bucket_name
        );

        let uses_s3 =
            !latest.info.s3_host_link.is_empty() && !latest.info.s3_folder_name.is_empty();

        // S3 requests are signed, so a skewed clock makes every one fail.
        if uses_s3 && tasks::system_time_is_out_of_sync() {
            log::warn!("system clock looks out of sync; S3 signatures would be rejected");
            self.show_dialog(Dialog::confirm(
                DialogId::SyncSystemTime { key: key.clone() },
                i18n::tr("OutOfSync"),
                i18n::tr("SyncTime"),
                i18n::tr("SyncNow"),
            ));
            return;
        }

        let previous_folder = modification
            .latest_installed_version()
            .filter(|v| !v.same_identity(&latest))
            .map(|v| v.folder_path());

        let cancel = Cancel::new();
        self.downloads.insert(
            key.clone(),
            DownloadState {
                cancel: cancel.clone(),
                fraction: 0.0,
                message: i18n::tr("Preparing"),
            },
        );

        tasks::spawn_download(
            &self.runtime,
            latest,
            previous_folder,
            self.tx.clone(),
            cancel,
        );
    }

    /// Stop every addon/patch/exe download, as switching mods does in C#.
    pub fn cancel_dependent_downloads(&mut self) {
        for (key, state) in &self.downloads {
            if key.kind != ModificationType::Mod {
                state.cancel.cancel();
            }
        }
    }

    // -- shutdown ----------------------------------------------------------

    pub fn quit_requested(&self) -> bool {
        self.quit_requested
    }

    /// True while a game or World Builder started from here is still running.
    pub fn launch_in_progress(&self) -> bool {
        self.game_running || self.world_builder_running
    }

    /// Quit, unless a game is still running: exiting restores the game folder,
    /// which would pull the mod's files out from under it.
    pub fn request_quit(&mut self) {
        if self.launch_in_progress() {
            self.show_dialog(Dialog::info(i18n::tr("GameStillRunning"), i18n::tr("CloseWhileRunning")));
            return;
        }
        self.quit_requested = true;
    }

    // -- options ----------------------------------------------------------

    pub fn apply_default_options(&mut self) {
        match GameOptions::load(self.session.game_mode) {
            Ok(mut options) => {
                if let Err(e) = options.apply_defaults(self.screen_size.unwrap_or(FALLBACK_SCREEN)) {
                    log::warn!("could not write Options.ini: {e:#}");
                }
            }
            Err(e) => log::warn!("could not read Options.ini: {e:#}"),
        }

        let data = &mut self.store.data;
        data.modded_exe = true;
        data.camera_height = 0;
        data.auto_update_gentool = true;
        data.check_mod_files = true;
        data.ask_before_check = true;
        data.windowed = true;
        data.use_vulkan = false;
        data.first_start = false;

        if let Err(e) = gentool::set_recommended_window_options() {
            log::warn!("could not update d3d8.cfg: {e:#}");
        }
        self.store.save();
    }

    // -- launch flow -------------------------------------------------------

    /// Entry point for the LAUNCH GAME and WORLD BUILDER buttons.
    /// Launch the game as it shipped: no mod, patch, add-on or chosen
    /// executable, whatever is selected, and without changing the selection.
    /// GenTool is still used, as are the display settings.
    pub fn request_vanilla_launch(&mut self) {
        if self.game_running {
            self.show_dialog(Dialog::error(
                i18n::tr("LaunchAborted"),
                i18n::tr("GameRunning"),
            ));
            return;
        }

        self.vanilla_launch = true;
        self.advance_launch(false, LaunchStep::Validate);
    }

    pub fn request_launch(&mut self, world_builder: bool) {
        if world_builder && self.world_builder_running {
            self.show_dialog(Dialog::error(
                i18n::tr("LaunchAborted"),
                i18n::tr("WorldBuilderRunning"),
            ));
            return;
        }
        if !world_builder && self.game_running {
            self.show_dialog(Dialog::error(
                i18n::tr("LaunchAborted"),
                i18n::tr("GameRunning"),
            ));
            return;
        }

        // World Builder runs beside the game and must not disturb its state.
        if !world_builder {
            self.vanilla_launch = false;
        }
        self.advance_launch(world_builder, LaunchStep::Validate);
    }

    /// True for the steps of a "Launch vanilla" request.
    fn is_vanilla(&self, world_builder: bool) -> bool {
        self.vanilla_launch && !world_builder
    }

    fn advance_launch(&mut self, world_builder: bool, step: LaunchStep) {
        match step {
            LaunchStep::Validate => {
                // Vanilla uses nothing that is selected, so there is nothing
                // selected to validate.
                if !self.is_vanilla(world_builder) {
                    if let Some(error) = self.validate_launch(world_builder) {
                        self.show_dialog(error);
                        return;
                    }
                }
                self.advance_launch(world_builder, LaunchStep::FirstRun);
            }

            LaunchStep::FirstRun => {
                // Only the game offers the first-run defaults prompt.
                if !world_builder && self.store.data.first_start {
                    self.show_dialog(Dialog::confirm(
                        DialogId::ApplyDefaults { world_builder },
                        i18n::tr("FirstRun"),
                        i18n::tr("ApplyDefaultSettings"),
                        i18n::tr("Apply"),
                    ));
                    return;
                }
                self.advance_launch(world_builder, LaunchStep::CheckUpdates);
            }

            LaunchStep::CheckUpdates => {
                // Every check from here on is about the selected mods.
                if self.is_vanilla(world_builder) {
                    self.start_launch(world_builder, false);
                    return;
                }
                if let Some(message) = self.pending_update_message() {
                    self.show_dialog(Dialog::confirm(
                        DialogId::ConfirmUpdates { world_builder },
                        i18n::tr("ModificationsWithUpdate"),
                        message,
                        i18n::tr("Continue"),
                    ));
                    return;
                }
                self.advance_launch(world_builder, LaunchStep::CheckDeprecated);
            }

            LaunchStep::CheckDeprecated => {
                if let Some(message) = self.deprecated_message() {
                    self.show_dialog(Dialog::confirm(
                        DialogId::ConfirmDeprecated { world_builder },
                        i18n::tr("Compatibility"),
                        message,
                        i18n::tr("Continue"),
                    ));
                    return;
                }
                self.advance_launch(world_builder, LaunchStep::CheckEngine);
            }

            LaunchStep::CheckEngine => {
                // World Builder is the game's own tool; this is about the game.
                if !world_builder {
                    if let Some(question) = self.engine_question() {
                        self.show_dialog(question);
                        return;
                    }
                }
                self.advance_launch(world_builder, LaunchStep::CheckIntegrity);
            }

            LaunchStep::CheckIntegrity => {
                if !self.integrity_check_possible() {
                    self.start_launch(world_builder, false);
                    return;
                }
                if !self.store.data.ask_before_check {
                    self.start_launch(world_builder, true);
                    return;
                }
                self.show_dialog(Dialog::confirm(
                    DialogId::ConfirmIntegrity { world_builder },
                    i18n::tr("CheckIntegrety"),
                    i18n::tr("TakeLongTime"),
                    i18n::tr("CheckFiles"),
                ));
            }
        }
    }

    /// The blocking checks that abort a launch outright.
    fn validate_launch(&self, world_builder: bool) -> Option<Dialog> {
        let aborted = i18n::tr("LaunchAborted");

        // Nothing may still be downloading.
        for key in self.downloads.keys() {
            let involved = match key.kind {
                ModificationType::Mod => self
                    .store
                    .selected_mod_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&key.name)),
                _ => self
                    .store
                    .active_versions()
                    .iter()
                    .any(|v| v.name().eq_ignore_ascii_case(&key.name)),
            };
            if involved {
                return Some(Dialog::error(
                    aborted,
                    i18n::trf("InstallInProgress", &[&key.name]),
                ));
            }
        }

        // Everything selected must actually be on disk.
        for version in self.store.active_versions() {
            if !version.installed {
                return Some(Dialog::error(
                    aborted,
                    i18n::trf("NotInstalled", &[version.name()]),
                ));
            }
        }

        // At most one executable may claim the game (or World Builder) slot.
        let claimants = self
            .store
            .selected_exe_versions()
            .iter()
            .filter(|v| {
                if world_builder {
                    v.info.replaces_original_wb_file
                } else {
                    v.info.replaces_original_game_file
                }
            })
            .count();

        if claimants > 1 {
            let key = if world_builder { "MoreThanOneWBExe" } else { "MoreThanOneGameExe" };
            return Some(Dialog::error(aborted, i18n::tr(key)));
        }

        None
    }

    /// Message naming the first selected modification with an uninstalled update.
    fn pending_update_message(&self) -> Option<String> {
        let mut candidates: Vec<&crate::model::GameModification> = Vec::new();
        candidates.extend(self.store.selected_mod());
        candidates.extend(self.store.selected_patch());
        candidates.extend(self.store.addons_for_selected_mod().into_iter().filter(|m| m.is_selected()));

        for modification in candidates {
            if let Some(latest) = modification.latest_version() {
                if !latest.installed {
                    return Some(i18n::trf("UninstalledUpdate", &[latest.name()]));
                }
            }
        }
        None
    }

    fn deprecated_message(&self) -> Option<String> {
        if let Some(patch) = self.store.selected_patch() {
            if patch.latest.info.deprecated {
                return Some(i18n::trf("Deprecated", &[patch.name()]));
            }
        }
        for addon in self.store.addons_for_selected_mod().into_iter().filter(|m| m.is_selected()) {
            if addon.latest.info.deprecated {
                return Some(i18n::trf("Deprecated", &[addon.name()]));
            }
        }
        None
    }

    /// Can the repository tell us what the installed files should look like?
    fn integrity_check_possible(&self) -> bool {
        if !self.store.data.check_mod_files || !self.store.connected {
            return false;
        }
        self.store
            .selected_mod_version()
            .is_some_and(|v| !v.info.s3_host_link.is_empty() && !v.info.s3_bucket_name.is_empty())
    }

    fn start_launch(&mut self, world_builder: bool, check_files: bool) {
        let vanilla = self.is_vanilla(world_builder);
        let LaunchSet { versions, has_selected_mod, gentool } = launch_set(&self.store, vanilla);
        if versions.is_empty() && has_selected_mod {
            return;
        }

        // A game engine package is played instead of a mod, on its own engine.
        let engine_package = if world_builder || vanilla { None } else { self.selected_engine_package() };
        // A mod's own engine takes the place of the launcher's modded one.
        let custom_engine = if world_builder || vanilla || engine_package.is_some() {
            None
        } else {
            self.custom_engine_for_launch()
        };
        let has_selected_mod = replaces_game_data(has_selected_mod, engine_package.as_ref());
        let modded_exe = if world_builder || custom_engine.is_some() || engine_package.is_some() {
            None
        } else {
            self.modded_exe_for(&versions)
        };

        self.busy = true;
        if world_builder {
            self.world_builder_running = true;
        } else {
            self.game_running = true;
            self.store.data.first_start = false;
        }
        self.store.save();

        tasks::spawn_launch(
            tasks::LaunchRequest {
                world_builder,
                versions,
                session: self.session.clone(),
                camera_height: self.store.data.camera_height,
                has_selected_mod,
                check_files,
                windowed: self.store.data.windowed,
                quick_start: self.store.data.quick_start,
                game_params: self.store.data.game_params.clone(),
                use_vulkan: self.store.data.use_vulkan,
                gentool_auto_update: gentool,
                modded_exe,
                custom_engine,
                engine_package,
                vulkan: self.store.repos.vulkan.clone(),
                proton: self.store.data.proton.clone(),
            },
            self.tx.clone(),
        );
    }

    // -- a mod's own game engine --------------------------------------------

    /// The engines the launcher would otherwise run: the game's own files and
    /// the repository's modded executable. A mod's engine is "custom" only if
    /// it differs from all of these.
    pub fn known_engines(&self) -> Vec<std::path::PathBuf> {
        let mut known = vec![config::game_path("generals.exe"), config::game_path("game.dat")];
        known.extend(
            self.store
                .data
                .exes
                .iter()
                .filter(|m| m.name().eq_ignore_ascii_case(config::MODDED_EXE_NAME))
                .flat_map(|m| m.versions.iter())
                .map(|v| v.folder_path().join(&v.info.executable_file_name)),
        );
        known
    }

    /// True when the user picked a replacement game executable on the Exes
    /// tab. That is already an explicit choice of engine; do not second-guess it.
    fn game_executable_replaced(&self) -> bool {
        self.store
            .active_versions()
            .iter()
            .any(|v| v.kind() == ModificationType::Executable && v.info.replaces_original_game_file)
    }

    fn detected_engine(&mut self, version: &ModVersion) -> Option<CustomEngine> {
        let folder = version.folder_path();
        if !self.engine_cache.contains_key(&folder) {
            let found = custom_engine::detect(&folder, &self.known_engines());
            if let Some(engine) = &found {
                log::info!(
                    "{} {} ships its own engine {} (evidence: {:?})",
                    version.name(),
                    version.version(),
                    engine.file,
                    engine.evidence
                );
            }
            self.engine_cache.insert(folder.clone(), found);
        }
        self.engine_cache.get(&folder).cloned().flatten()
    }

    /// The question to put before launching, if the selected mod ships its
    /// own engine and the user has not said which one to use.
    fn engine_question(&mut self) -> Option<Dialog> {
        let version = self.store.selected_mod_version()?.clone();
        // An engine package has one engine, so there is nothing to ask.
        if !version.engine.is_ask() || self.game_executable_replaced() || self.engine_package(&version).is_some() {
            return None;
        }
        let engine = self.detected_engine(&version)?;

        let mut message = i18n::trf("EngineDetected", &[version.name(), &engine.file]);
        message.push_str("\n\n");
        if engine.evidence.is_empty() {
            message.push_str(&i18n::tr("EngineNoEvidence"));
        } else {
            const SHOWN: usize = 5;
            let mut names = engine.evidence.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
            if engine.evidence.len() > SHOWN {
                names.push_str(", ...");
            }
            message.push_str(&i18n::trf(
                "EngineEvidence",
                &[&engine.evidence.len().to_string(), &names],
            ));
        }
        message.push_str("\n\n");
        message.push_str(&i18n::tr("EngineWarning"));
        message.push_str("\n\n");
        message.push_str(&i18n::tr("EngineRemembered"));

        Some(Dialog {
            alternate_label: Some(i18n::tr("EngineUseStandard")),
            cancel_label: i18n::tr("EngineDoNotLaunch"),
            ..Dialog::confirm(
                DialogId::ChooseEngine,
                i18n::tr("EngineTitle"),
                message,
                i18n::tr("EngineUseOwn"),
            )
        })
    }

    /// The engine package installed as `version`, if it is one. Read from its
    /// folder once, then remembered.
    pub fn engine_package(&self, version: &ModVersion) -> Option<EnginePackage> {
        let folder = version.folder_path();
        self.engine_packages
            .borrow_mut()
            .entry(folder)
            .or_insert_with_key(|folder| EnginePackage::read(folder))
            .clone()
    }

    fn selected_engine_package(&self) -> Option<EnginePackage> {
        self.engine_package(self.store.selected_mod_version()?)
    }

    /// Start an engine package with another of its launch profiles from now on.
    pub fn set_engine_profile(&mut self, name: &str, profile: usize) {
        let Some(version) = self
            .store
            .modification(ModificationType::Mod, name)
            .and_then(|m| m.versions.iter().find(|v| v.is_selected))
            .cloned()
        else {
            return;
        };
        let Some(mut package) = self.engine_package(&version) else { return };
        if profile >= package.profiles.len() {
            return;
        }
        package.selected = profile;
        if let Err(e) = package.write(&version.folder_path()) {
            self.show_dialog(Dialog::error(i18n::tr("Error"), format!("{e:#}")));
        }
        self.engine_packages.borrow_mut().remove(&version.folder_path());
    }

    /// The engine file to start the selected mod with, when the user chose
    /// the mod's own and it is still there.
    fn custom_engine_for_launch(&self) -> Option<String> {
        let version = self.store.selected_mod_version()?;
        if version.engine != EngineChoice::Own || self.game_executable_replaced() {
            return None;
        }
        let found = custom_engine::find(&version.folder_path(), &self.known_engines());
        if found.is_none() {
            log::warn!(
                "{} is set to use its own engine, but none is in its folder; using the standard one",
                version.name()
            );
        }
        found
    }

    /// Remember which engine to start a mod with. Applies to the version in
    /// use, since the engine is a file of that version.
    pub fn set_engine_choice(&mut self, name: &str, choice: EngineChoice) {
        let Some(modification) = self.store.modification_mut(ModificationType::Mod, name) else {
            return;
        };
        if let Some(version) = modification.versions.iter_mut().find(|v| v.is_selected) {
            version.engine = choice;
        }
        // The aggregate record merges its versions' fields; keep it in step
        // so a later merge does not bring an old answer back.
        modification.latest.engine = choice;
        self.store.save();
    }

    /// What a mod card's menu should offer about the engine: the stored
    /// choice, or `Ask` once a custom engine has been seen. `None` hides the
    /// entry, which is the case for nearly every mod.
    pub fn engine_menu_state(&self, modification: &GameModification) -> Option<EngineChoice> {
        let version = modification.versions.iter().find(|v| v.is_selected)?;
        if !version.engine.is_ask() {
            return Some(version.engine);
        }
        self.engine_cache
            .get(&version.folder_path())
            .is_some_and(Option::is_some)
            .then_some(EngineChoice::Ask)
    }

    /// The repository's modded executable, when "Use modded exe files" is on
    /// and nothing selected already replaces the game executable. The Steam
    /// edition's own executable stops at "Failed to fetch Steam App Name!".
    fn modded_exe_for(&self, versions: &[ModVersion]) -> Option<ModVersion> {
        let replaced = versions
            .iter()
            .any(|v| v.kind() == ModificationType::Executable && v.info.replaces_original_game_file);
        if !self.store.data.modded_exe || self.session.game_mode != Game::ZeroHour || replaced {
            return None;
        }
        self.store
            .data
            .exes
            .iter()
            .find(|m| m.name().eq_ignore_ascii_case(config::MODDED_EXE_NAME))
            .and_then(|m| m.latest_version())
            .filter(|v| v.info.replaces_original_game_file)
            .cloned()
    }

    // -- tab switching -----------------------------------------------------

    /// Switch tabs, pulling in repository data for the base game on demand.
    pub fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;

        let needs_base_game_data = matches!(tab, Tab::Patches | Tab::Addons | Tab::Exes)
            && self.store.selected_mod().is_none()
            && self.store.connected
            && !self.store.repos.details_loaded(config::ORIGINAL_GAME_ALIAS);

        if needs_base_game_data {
            self.busy = true;
            tasks::spawn_original_game_extras(
                &self.runtime,
                tasks::StoreSnapshot::of(&self.store),
                self.tx.clone(),
            );
        }
    }

    /// Select a mod row, loading its patches and addons the first time.
    pub fn select_mod(&mut self, name: &str, ctx: &egui::Context) {
        let already = self.store.selected_mod_name();
        if already.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)) {
            return;
        }

        self.cancel_dependent_downloads();
        self.store.unselect_all_mods();

        if let Some(modification) = self.store.modification_mut(ModificationType::Mod, name) {
            modification.set_selected(true);
            // Make sure exactly one version is marked, as the combo box implies.
            if !modification.versions.iter().any(|v| v.is_selected && v.installed) {
                if let Some(pick) = modification.display_version().map(|v| v.version().to_owned()) {
                    for v in &mut modification.versions {
                        v.is_selected = v.info.version == pick;
                    }
                }
            }
        }

        if self.store.connected && !self.store.repos.details_loaded(name) {
            self.busy = true;
            tasks::spawn_mod_details(
                &self.runtime,
                tasks::StoreSnapshot::of(&self.store),
                name.to_owned(),
                self.tx.clone(),
            );
        }

        self.refresh_theme(ctx);
        self.store.save();
    }

    pub fn deselect_mod(&mut self, ctx: &egui::Context) {
        self.cancel_dependent_downloads();
        self.store.unselect_all_mods();
        self.refresh_theme(ctx);
        self.store.save();
    }

    /// Reorder the mod list by drag and drop.
    pub fn move_mod(&mut self, from: usize, to: usize) {
        if reorder(&mut self.store.data.modifications, from, to) {
            self.renumber_mods();
            self.store.save();
        }
    }

    /// Mods in the order the user arranged them.
    pub fn ordered_mod_names(&self) -> Vec<String> {
        // `data.modifications` is kept in display order by `sort_mods_by_saved_order`,
        // so a row's position here is also its index in the vector. Drag-and-drop
        // relies on that.
        self.store.data.modifications.iter().map(|m| m.name().to_owned()).collect()
    }

    /// Put the stored list into the order the user last arranged it in.
    /// Called once the saved config has been loaded.
    fn sort_mods_by_saved_order(&mut self) {
        self.store.data.modifications.sort_by_key(|m| m.number_in_list);
        self.renumber_mods();
    }

    /// Delete one installed version from the version drop-down.
    pub fn delete_version(&mut self, kind: ModificationType, name: &str, version: &str) {
        let Some(modification) = self.store.modification(kind, name) else { return };
        let Some(target) =
            modification.versions.iter().find(|v| v.version() == version).cloned()
        else {
            return;
        };

        if let Err(e) = self.store.delete_version(&target) {
            self.show_dialog(Dialog::error(i18n::tr("OperationAborted"), format!("{e:#}")));
            return;
        }
        self.store.save();
    }

    /// Newest-first list of a modification's installed versions.
    pub fn installed_versions(&self, kind: ModificationType, name: &str) -> Vec<String> {
        self.store
            .modification(kind, name)
            .map(|m| {
                let mut versions: Vec<String> = m
                    .versions
                    .iter()
                    .filter(|v| v.installed)
                    .map(|v| v.version().to_owned())
                    .collect();
                versions.sort_by(|a, b| compare_versions(b, a));
                versions
            })
            .unwrap_or_default()
    }
}

/// Move the item at `from` so it lands on the slot the drop marker showed:
/// after `to` when dragging down, before `to` when dragging up.
///
/// Both directions reduce to "remove, then insert at `to`", because removing an
/// earlier element shifts everything after it down by one.
fn reorder<T>(items: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from == to || from >= items.len() || to >= items.len() {
        return false;
    }
    let entry = items.remove(from);
    items.insert(to.min(items.len()), entry);
    true
}

/// What a launch runs with.
struct LaunchSet {
    /// The mod, patch, add-ons and executables linked into the game folder.
    versions: Vec<ModVersion>,
    has_selected_mod: bool,
    /// Install or update GenTool before starting.
    gentool: bool,
}

/// Does the launch run a mod's data in place of the game's? Only then are the
/// game's loose scripts left hidden, for the mod's own to take over. An engine
/// package is selected like a mod but usually brings no data: it runs the
/// game's, and without the stock `SkirmishScripts.scb` the skirmish AI does
/// nothing.
fn replaces_game_data(has_selected_mod: bool, engine_package: Option<&EnginePackage>) -> bool {
    has_selected_mod && engine_package.is_none_or(|p| p.has_game_data)
}

/// What to run: everything selected, or for a vanilla launch nothing at all.
///
/// Vanilla is the game as it shipped plus GenTool, which is there for the
/// quality-of-life fixes rather than as a mod; it is used even when the
/// GenTool option is off. The selection itself is only read, never changed.
fn launch_set(store: &Store, vanilla: bool) -> LaunchSet {
    if vanilla {
        LaunchSet { versions: Vec::new(), has_selected_mod: false, gentool: true }
    } else {
        LaunchSet {
            versions: store.active_versions(),
            has_selected_mod: store.selected_mod().is_some(),
            gentool: store.data.auto_update_gentool,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum LaunchStep {
    Validate,
    FirstRun,
    CheckUpdates,
    CheckDeprecated,
    CheckEngine,
    CheckIntegrity,
}

/// The side progress bar's text: what is downloading and how far it is, or,
/// for a step with no size such as unpacking, just what is happening.
fn side_progress_text(label: &str, total: Option<u64>, read: u64) -> String {
    let megabytes = |bytes: u64| (bytes / 1_048_576).to_string();
    match total {
        Some(total) => {
            let amount = i18n::trf("DownloadInProgress", &[&megabytes(read), &megabytes(total)]);
            if label.is_empty() { amount } else { format!("{label} · {amount}") }
        }
        None if read == 0 => label.to_owned(),
        None => format!("{label}: {} MB", megabytes(read)),
    }
}

/// The recommended resolution when the monitor's size is not known.
const FALLBACK_SCREEN: (u32, u32) = (1920, 1080);

impl GenLauncherApp {
    /// Remember the size of the monitor the launcher is on, so "Set
    /// recommended settings" picks its full resolution, ultrawide or not.
    pub fn note_screen_size(&mut self, ctx: &egui::Context) {
        let points = ctx.input(|i| i.viewport().monitor_size);
        if let Some(pixels) = points.and_then(|p| screen_pixels(p, ctx.pixels_per_point())) {
            if self.screen_size != Some(pixels) {
                log::info!("monitor is {}×{}", pixels.0, pixels.1);
                self.screen_size = Some(pixels);
            }
        }
    }
}

/// A monitor's size in pixels, from its size in egui points. `None` for a
/// size no monitor has, as some window systems report before they know.
fn screen_pixels(points: egui::Vec2, pixels_per_point: f32) -> Option<(u32, u32)> {
    let pixels = (points * pixels_per_point).round();
    (pixels.x >= 1.0 && pixels.y >= 1.0).then_some((pixels.x as u32, pixels.y as u32))
}

#[cfg(test)]
mod tests {
    use super::{launch_set, reorder, replaces_game_data, screen_pixels, EnginePackage};

    #[test]
    fn the_monitor_size_is_measured_in_pixels() {
        // An ultrawide at 100%, and at 125% where egui counts fewer points.
        assert_eq!(screen_pixels(egui::vec2(3440.0, 1440.0), 1.0), Some((3440, 1440)));
        assert_eq!(screen_pixels(egui::vec2(2752.0, 1152.0), 1.25), Some((3440, 1440)));
        // Rounding, not truncating, a size that does not divide evenly.
        assert_eq!(screen_pixels(egui::vec2(2293.333, 960.0), 1.5), Some((3440, 1440)));
        // Nothing known yet.
        assert_eq!(screen_pixels(egui::Vec2::ZERO, 1.0), None);
    }

    use crate::config::Game;
    use crate::model::{ModVersion, ModificationType, ReposVersion};
    use crate::state::Store;

    /// A store with a mod and one of its add-ons installed and selected.
    fn store_with_a_selection() -> Store {
        let installed = |name: &str, kind, dependence: &str| ModVersion {
            info: ReposVersion {
                name: name.into(),
                version: "1.0".into(),
                modification_type: kind,
                dependence_name: dependence.into(),
                ..Default::default()
            },
            installed: true,
            ..Default::default()
        };

        let mut store = Store::new(Game::ZeroHour);
        store.data.add_or_update(&installed("ROTR", ModificationType::Mod, ""));
        store.data.add_or_update(&installed("HUD", ModificationType::Addon, "ROTR"));
        store.data.modifications[0].set_selected(true);
        store.data.modifications[0].versions[0].is_selected = true;
        store.data.addons[0].set_selected(true);
        store.data.addons[0].versions[0].is_selected = true;
        store
    }

    #[test]
    fn a_normal_launch_runs_everything_selected() {
        let mut store = store_with_a_selection();

        store.data.auto_update_gentool = false;
        let set = launch_set(&store, false);
        let mut names: Vec<&str> = set.versions.iter().map(|v| v.name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["HUD", "ROTR"]);
        assert!(set.has_selected_mod);
        // GenTool follows its option.
        assert!(!set.gentool);

        store.data.auto_update_gentool = true;
        assert!(launch_set(&store, false).gentool);
    }

    #[test]
    fn an_engine_package_runs_on_the_games_own_data() {
        let mut package = EnginePackage {
            executable: "x64/generalszh64.exe".into(),
            profiles: vec![Default::default()],
            selected: 0,
            has_game_data: false,
        };
        assert!(replaces_game_data(true, None));
        assert!(!replaces_game_data(true, Some(&package)));
        assert!(!replaces_game_data(false, None));
        // One that brings its own data runs on it, as a mod does.
        package.has_game_data = true;
        assert!(replaces_game_data(true, Some(&package)));
    }

    #[test]
    fn a_vanilla_launch_runs_nothing_selected_but_keeps_gentool() {
        let mut store = store_with_a_selection();
        store.data.auto_update_gentool = false;

        let set = launch_set(&store, true);
        assert!(set.versions.is_empty(), "vanilla linked {:?}", set.versions.len());
        assert!(!set.has_selected_mod);
        // Even with the GenTool option off.
        assert!(set.gentool);

        // Asking for vanilla does not touch what is selected or the options.
        assert_eq!(store.selected_mod_name().as_deref(), Some("ROTR"));
        assert_eq!(store.active_versions().len(), 2);
        assert!(!store.data.auto_update_gentool);
    }

    fn order(from: usize, to: usize) -> Vec<&'static str> {
        let mut items = vec!["A", "B", "C", "D"];
        reorder(&mut items, from, to);
        items
    }

    #[test]
    fn dragging_down_lands_after_the_target() {
        assert_eq!(order(0, 1), vec!["B", "A", "C", "D"]);
        assert_eq!(order(0, 3), vec!["B", "C", "D", "A"]);
        assert_eq!(order(1, 2), vec!["A", "C", "B", "D"]);
    }

    #[test]
    fn dragging_up_lands_before_the_target() {
        assert_eq!(order(3, 0), vec!["D", "A", "B", "C"]);
        assert_eq!(order(2, 1), vec!["A", "C", "B", "D"]);
    }

    #[test]
    fn a_no_op_or_out_of_range_move_changes_nothing() {
        let mut items = vec!["A", "B"];
        assert!(!reorder(&mut items, 1, 1));
        assert!(!reorder(&mut items, 5, 0));
        assert!(!reorder(&mut items, 0, 5));
        assert_eq!(items, vec!["A", "B"]);
    }
}

