//! The command line: downloads a mod's files into a folder and nothing else.
//!
//! It uses the same repository and download engines as the launcher, but needs
//! no game folder, links nothing and starts nothing, so it also works where the
//! game cannot run. Mod archives are stored as `.big`, ready to be loaded.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::config::{self, Game};
use crate::folder::{self, Folder};
use crate::game::{big, symlinks};
use crate::model::repos::ModAddonsAndPatchesRawData;
use crate::model::{ModVersion, ReposVersion};
use crate::net::download::{self, Cancel, DownloadEvent};
use crate::net::{manifests, s3};
use crate::util::fs as gfs;

const USAGE: &str = "\
Downloads the files of a mod into a folder, without needing or starting the game.

Usage:
  genlauncher list <game> [text]
  genlauncher install <game> <mod> --to <folder> [options]

Games: zerohour (or zh), generals

Options:
  --to <folder>     Where the mod's files go: a folder of its own, or a copy of the game
  --patch <name>    Also install this patch of the mod
  --addon <name>    Also install this add-on of the mod; can be repeated
  --replace         Replace files that are in the way and were not installed by this command
  --dry-run         Only show what would be downloaded

Names may be shortened as long as only one fits. Running the same command again updates or
repairs the files; another mod takes the place of the last one. Files that this command did
not install are never deleted.
";

/// Whether the arguments are for the command line. Anything else is the
/// launcher's own argument, a game folder.
pub fn is_command(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("list" | "install" | "help" | "--help" | "-h" | "--version" | "-V")
    )
}

/// Runs a command and returns the exit code.
pub fn run(args: &[String]) -> i32 {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("error")).init();
    crate::i18n::set_language("en");

    let command = match parse(args) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("Error: {e:#}\n\n{USAGE}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    let result = match command {
        Command::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Command::Version => {
            println!("genlauncher {}", config::VERSION);
            Ok(())
        }
        Command::List { game, text } => runtime.block_on(list(game, &text)),
        Command::Install(options) => runtime.block_on(install(options)),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    }
}

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    List { game: Game, text: String },
    Install(Install),
}

#[derive(Debug, PartialEq)]
struct Install {
    game: Game,
    name: String,
    to: PathBuf,
    patch: Option<String>,
    addons: Vec<String>,
    replace: bool,
    dry_run: bool,
}

fn parse(args: &[String]) -> Result<Command> {
    if args.is_empty()
        || args
            .iter()
            .any(|a| matches!(a.as_str(), "help" | "--help" | "-h"))
    {
        return Ok(Command::Help);
    }
    let game = || match args.get(1).map(|a| a.to_lowercase()).as_deref() {
        Some("zerohour" | "zh") => Ok(Game::ZeroHour),
        Some("generals") => Ok(Game::Generals),
        Some(other) => Err(anyhow!("'{other}' is not a game")),
        None => Err(anyhow!("which game?")),
    };
    match args[0].as_str() {
        "--version" | "-V" => Ok(Command::Version),
        "list" => Ok(Command::List {
            game: game()?,
            text: args[2.min(args.len())..].join(" "),
        }),
        "install" => {
            let game = game()?;
            let (mut name, mut to, mut patch) = (None, None, None);
            let (mut addons, mut replace, mut dry_run) = (Vec::new(), false, false);
            let mut rest = args[2..].iter();
            while let Some(arg) = rest.next() {
                let mut value = || {
                    rest.next()
                        .filter(|v| !v.is_empty())
                        .cloned()
                        .with_context(|| format!("{arg} needs a value"))
                };
                match arg.as_str() {
                    "--to" => to = Some(value()?),
                    "--patch" => patch = Some(value()?),
                    "--addon" => addons.push(value()?),
                    "--replace" => replace = true,
                    "--dry-run" => dry_run = true,
                    option if option.starts_with("--") => bail!("'{option}' is not an option"),
                    _ if name.is_none() => name = Some(arg.clone()),
                    extra => bail!("what is '{extra}'? A name with spaces needs quotes"),
                }
            }
            let to = to.context("install where? Name a folder with --to")?;
            let to = std::path::absolute(&to)
                .with_context(|| format!("'{to}' is not a usable folder"))?;
            if to.file_name().is_none() {
                bail!("'{}' is not a usable folder", to.display());
            }
            let name = name.context("which mod?")?;
            Ok(Command::Install(Install {
                game,
                name,
                to,
                patch,
                addons,
                replace,
                dry_run,
            }))
        }
        other => bail!("'{other}' is not a command"),
    }
}

async fn list(game: Game, text: &str) -> Result<()> {
    let index = manifests::fetch_repos_index(game.repos_url()).await?;
    let text = text.to_lowercase();
    let mods: Vec<&ModAddonsAndPatchesRawData> = index
        .mod_datas
        .iter()
        .filter(|m| m.mod_name.to_lowercase().contains(&text))
        .collect();
    if mods.is_empty() {
        eprintln!("Nothing found.");
    }

    for raw in mods {
        let Some(version) = manifests::fetch_modifications(std::slice::from_ref(&raw.mod_link))
            .await
            .pop()
        else {
            println!("{}  (not available)", raw.mod_name);
            continue;
        };
        println!("{}  {}", raw.mod_name, version.version);
        for (kind, links) in [("patch", &raw.mod_patches), ("add-on", &raw.mod_addons)] {
            for part in manifests::fetch_modifications(links).await {
                println!("  {kind:<6}  {}  {}", part.name, part.version);
            }
        }
    }
    Ok(())
}

async fn install(options: Install) -> Result<()> {
    let index = manifests::fetch_repos_index(options.game.repos_url()).await?;
    let raw = find("mod", &options.name, &index.mod_datas, |m| &m.mod_name)?;

    // Later parts win over earlier ones, as when the launcher links them.
    let mut parts = vec![manifests::fetch_modification(&raw.mod_link)
        .await
        .with_context(|| format!("'{}' is not available", raw.mod_name))?];
    if let Some(name) = &options.patch {
        let patches = manifests::fetch_modifications(&raw.mod_patches).await;
        parts.push(find("patch", name, &patches, |p| &p.name)?.clone());
    }
    if !options.addons.is_empty() {
        let addons = manifests::fetch_modifications(&raw.mod_addons).await;
        for name in &options.addons {
            parts.push(find("add-on", name, &addons, |a| &a.name)?.clone());
        }
    }

    let contents = parts
        .iter()
        .map(|p| format!("{} {}", p.name, p.version))
        .collect::<Vec<_>>()
        .join(" + ");
    println!("{}\n  {contents}", options.to.display());
    let mut folder = Folder::open(&options.to)?;
    if folder.contents() == contents && folder.is_intact() {
        println!("Everything is up to date.");
        return Ok(());
    }
    if !folder.contents().is_empty() && folder.contents() != contents {
        println!("  replaces {}", folder.contents());
    }
    for part in &parts {
        check(part).await?;
    }
    if options.dry_run {
        return Ok(());
    }

    // Beside the folder, so that nothing in it changes until everything is
    // there. It stays after a failure, and the next run continues from it.
    let downloads = downloads_folder(&options.to);
    config::set_game_dir(downloads.clone());
    let previous = (!folder.is_empty()).then(|| options.to.clone());
    let mut wanted = BTreeMap::new();
    for part in parts {
        let version = ModVersion::from(part);
        if !version.folder_path().exists() {
            fetch(&version, previous.clone()).await?;
        }
        collect(&version.folder_path(), &mut wanted)?;
    }
    if wanted.is_empty() {
        bail!("the download has no files for the game");
    }

    let in_the_way = folder.in_the_way(&wanted);
    if !in_the_way.is_empty() && !options.replace {
        bail!(
            "this command did not install these files and would replace them ({} in all): {}. \
             Nothing was changed. Use --replace to replace them",
            in_the_way.len(),
            in_the_way
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    folder.install(&contents, &wanted)?;
    if let Err(e) = std::fs::remove_dir_all(&downloads) {
        eprintln!("Could not delete {}: {e}", downloads.display());
    }
    println!("Installed {} files.", wanted.len());
    Ok(())
}

/// The item `text` names: exactly, or as a part that fits only one.
fn find<'a, T>(
    kind: &str,
    text: &str,
    items: &'a [T],
    name: impl Fn(&T) -> &String,
) -> Result<&'a T> {
    let text = text.to_lowercase();
    if let Some(item) = items.iter().find(|i| name(i).to_lowercase() == text) {
        return Ok(item);
    }
    let close: Vec<&T> = items
        .iter()
        .filter(|i| name(i).to_lowercase().contains(&text))
        .collect();
    match close[..] {
        [] => bail!("there is no {kind} named '{text}'; the list command shows them all"),
        [item] => Ok(item),
        _ => {
            let names: Vec<&str> = close.iter().map(|i| name(i).as_str()).collect();
            bail!("'{text}' could be any of these: {}", names.join(", "))
        }
    }
}

/// The same choice as `tasks::spawn_download` makes.
fn is_on_s3(part: &ReposVersion) -> bool {
    !part.s3_host_link.is_empty() && !part.s3_folder_name.is_empty()
}

/// Says how much there is to download, and refuses names that would lead out
/// of the folders they belong in.
async fn check(part: &ReposVersion) -> Result<()> {
    for name in [&part.name, &part.version, &part.dependence_name] {
        if name.contains(['/', '\\', ':']) || matches!(name.as_str(), "." | "..") {
            bail!("'{name}' is not a usable name");
        }
    }
    if is_on_s3(part) {
        let files = s3::list_mod_files(part).await?;
        for file in &files {
            folder::relative(&file.file_name)?;
        }
        let bytes = files.iter().map(|f| f.size).sum();
        println!("  {}: {} files, {}", part.name, files.len(), size(bytes));
    } else if part.simple_download_link.is_empty() {
        bail!("'{}' has nothing to download", part.name);
    } else {
        println!("  {}: one download, size not known", part.name);
    }
    Ok(())
}

fn downloads_folder(to: &Path) -> PathBuf {
    to.with_file_name(format!(".{}.genlauncher-download", gfs::file_name_of(to)))
}

/// Downloads one mod, patch or add-on into its folder below the game folder.
async fn fetch(version: &ModVersion, previous: Option<PathBuf>) -> Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let name = version.name().to_owned();
    let printer = std::thread::spawn(move || show_progress(&name, &rx));
    let result = if is_on_s3(&version.info) {
        download::s3_multi_file(version.clone(), previous, tx, Cancel::new()).await
    } else {
        download::http_single_file(version.clone(), tx, Cancel::new()).await
    };
    let _ = printer.join();
    if result.crashed || result.timed_out || result.canceled {
        bail!("cannot download '{}': {}", version.name(), result.message);
    }
    Ok(())
}

/// One line that keeps changing on a terminal; otherwise only the messages.
fn show_progress(name: &str, events: &std::sync::mpsc::Receiver<DownloadEvent>) {
    let live = std::io::stderr().is_terminal();
    let mut last = String::new();
    for event in events {
        match event {
            DownloadEvent::Progress { total, read, .. } if live => {
                let total = total
                    .map(|t| format!(" of {}", size(t)))
                    .unwrap_or_default();
                eprint!("\r\x1b[K{name}: {}{total}", size(read));
                let _ = std::io::stderr().flush();
            }
            DownloadEvent::Message { text, .. } if text != last => {
                eprintln!("{}{name}: {text}", if live { "\r\x1b[K" } else { "" });
                last = text;
            }
            _ => {}
        }
    }
    if live {
        eprintln!();
    }
}

/// Adds the files of a downloaded version to `wanted`, under the names the game
/// loads. Programs and libraries are left out, as when the launcher links a mod.
fn collect(folder: &Path, wanted: &mut BTreeMap<String, PathBuf>) -> Result<()> {
    let mut files = Vec::new();
    gfs::visit_files(folder, &mut |file| files.push(file.to_owned()));
    files.retain(|f| !symlinks::EXCEPT_EXTENSIONS.contains(&gfs::extension_of(f).as_str()));
    for file in files {
        let name = file.strip_prefix(folder)?.to_owned();
        let name = if big::is_big_archive(&file) {
            gfs::change_extension(&name, "big")
        } else {
            name
        };
        wanted.insert(folder::relative(&name.to_string_lossy())?, file);
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    match bytes {
        1_000_000_000.. => format!("{:.1} GB", bytes as f64 / 1e9),
        1_000_000.. => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} KB", bytes as f64 / 1e3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Command> {
        parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_game_folder_is_still_the_launchers_argument() {
        let is = |arg: &str| is_command(&[arg.to_owned()]);
        assert!(is("install") && is("list") && is("--help"));
        assert!(!is("/games/Zero Hour") && !is("ZeroHour") && !is_command(&[]));
    }

    #[test]
    fn reads_commands() {
        assert_eq!(parsed(&["install", "zh", "--help"]).unwrap(), Command::Help);
        assert_eq!(
            parsed(&["list", "generals"]).unwrap(),
            Command::List {
                game: Game::Generals,
                text: String::new()
            }
        );
        let Command::Install(i) = parsed(&[
            "install",
            "ZH",
            "rise of the reds",
            "--addon",
            "a",
            "--to",
            "mods/rotr",
            "--addon",
            "b",
            "--patch",
            "p",
        ])
        .unwrap() else {
            panic!("not an installation");
        };
        assert_eq!(
            (i.game, i.name.as_str(), i.patch.as_deref()),
            (Game::ZeroHour, "rise of the reds", Some("p"))
        );
        assert_eq!(i.addons, ["a", "b"]);
        assert!(i.to.is_absolute() && i.to.ends_with("mods/rotr") && !i.replace && !i.dry_run);
        assert_eq!(
            downloads_folder(&i.to),
            i.to.with_file_name(".rotr.genlauncher-download")
        );
    }

    #[test]
    fn refuses_unclear_commands() {
        for args in [
            &["list"][..],
            &["list", "bfme"],
            &["install", "zh", "--to", "x"],
            &["install", "zh", "contra"],
            &["install", "zh", "contra", "--to"],
            &["install", "zh", "contra", "--to", "/"],
            &["install", "zh", "rise", "of", "--to", "x"],
            &["install", "zh", "contra", "--to", "x", "--force"],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn finds_by_a_part_of_the_name_that_fits_only_one() {
        let names =
            ["Contra", "Contra X", "C&C Shockwave", "Shockwave Chaos Mod"].map(str::to_owned);
        let found = |text| find("mod", text, &names, |n| n).map(String::as_str);
        assert_eq!(found("contra").unwrap(), "Contra");
        assert_eq!(found("chaos").unwrap(), "Shockwave Chaos Mod");
        assert!(found("shockwave")
            .unwrap_err()
            .to_string()
            .contains("C&C Shockwave, Shockwave Chaos Mod"));
        assert!(found("rotr").is_err());
    }

    #[test]
    fn collects_what_the_game_loads_and_later_parts_win() {
        let dir = std::env::temp_dir().join(format!("gl-cli-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, bytes: &[u8]| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write("mod/!Mod.gib", b"BIGF mod");
        write("mod/Data/Scripts/a.scb", b"script");
        write("mod/notes.gib", b"no archive");
        write("mod/modded.exe", b"MZ");
        write("mod/d3d8.DLL", b"MZ");
        write("addon/!mod.gib", b"BIG4 addon");

        let mut wanted = BTreeMap::new();
        collect(&dir.join("mod"), &mut wanted).unwrap();
        collect(&dir.join("addon"), &mut wanted).unwrap();
        assert_eq!(
            wanted.keys().collect::<Vec<_>>(),
            ["!mod.big", "data/scripts/a.scb", "notes.gib"]
        );
        assert_eq!(wanted["!mod.big"], dir.join("addon/!mod.gib"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_names_that_lead_elsewhere() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for name in ["..", "../..", r"a\b", "c:"] {
            let part = ReposVersion {
                name: name.into(),
                simple_download_link: "https://example.invalid".into(),
                ..Default::default()
            };
            assert!(runtime.block_on(check(&part)).is_err(), "{name}");
        }
    }
}
