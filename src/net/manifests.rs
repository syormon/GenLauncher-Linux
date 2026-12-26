//! Fetching and parsing the YAML manifests published on GitHub.
//! Port of `GitHubYamlReader` and `GitHubMainDataReader`.

use anyhow::{ensure, Context, Result};
use std::time::Duration;

use super::CLIENT;
use crate::model::repos::{ReposModsData, VulkanData};
use crate::model::ReposVersion;
use crate::util::fs as gfs;

/// Manifests are a few kilobytes: one that takes longer than this is stuck.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);

async fn fetch_yaml<T: serde::de::DeserializeOwned>(url: &str) -> Result<T> {
    let text = CLIENT
        .get(url)
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?
        .error_for_status()
        .with_context(|| format!("requesting {url}"))?
        .text()
        .await?;

    serde_yaml_ng::from_str(&text).with_context(|| format!("parsing manifest at {url}"))
}

/// The top-level index that lists every mod, executable and advert.
pub async fn fetch_repos_index(url: &str) -> Result<ReposModsData> {
    fetch_yaml(url).await
}

/// A single modification's manifest.
pub async fn fetch_modification(url: &str) -> Result<ReposVersion> {
    let version = fetch_yaml(url).await?;
    refuse_escaping_names(&version).with_context(|| format!("refusing manifest at {url}"))?;
    Ok(version)
}

/// These become folders in the game folder, and the path of a file in one, so
/// a manifest must not be able to point them anywhere else.
fn refuse_escaping_names(version: &ReposVersion) -> Result<()> {
    let ReposVersion { name, version, dependence_name, executable_file_name, .. } = version;
    ensure!(gfs::is_folder_name(name), "Name {name:?} is not a folder name");
    ensure!(gfs::is_folder_name(version), "Version {version:?} is not a folder name");
    ensure!(
        dependence_name.is_empty() || gfs::is_folder_name(dependence_name),
        "DependenceName {dependence_name:?} is not a folder name"
    );
    ensure!(
        gfs::stays_inside(executable_file_name),
        "ExecutableFileName {executable_file_name:?} is outside the modification's folder"
    );
    Ok(())
}

/// The Vulkan layer's version manifest.
pub async fn fetch_vulkan_data(url: &str) -> Result<VulkanData> {
    fetch_yaml(url).await
}

/// Fetch many manifests, skipping the ones that fail — a single broken mod
/// manifest must never stop the launcher from starting.
/// Several are fetched at once, and the result keeps the order of `urls`.
pub async fn fetch_modifications(urls: &[String]) -> Vec<ReposVersion> {
    use futures_util::StreamExt;

    // Owned URLs: a future borrowing them could not be sent across threads.
    let mut fetches = futures_util::stream::iter(urls.to_vec())
        .map(|url| async move {
            let result = fetch_modification(&url).await;
            (url, result)
        })
        .buffered(PARALLEL_FETCHES);

    let mut result = Vec::with_capacity(urls.len());
    while let Some((url, fetched)) = fetches.next().await {
        match fetched {
            Ok(m) => result.push(m),
            Err(e) => log::warn!("skipping manifest {url}: {e:#}"),
        }
    }
    result
}
/// How many manifests are fetched at once.
pub const PARALLEL_FETCHES: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModificationType;

    #[test]
    fn parses_a_real_mod_manifest() {
        let yaml = r#"
ModificationType: Mod
Name: Rise of the Reds
Version: 1.87 Public Build 2.0
SimpleDownloadLink: https://onedrive.live.com/embed?cid=A
UIImageSourceLink: https://i.imgur.com/FNgEp6t.png
DiscordLink: https://discord.gg/REcbv37
ModDBLink: https://www.moddb.com/mods/rise-of-the-reds
NewsLink: https://www.moddb.com/mods/rise-of-the-reds/articles
DependenceName: ''
S3HostLink: gen.insave.ovh:9000
S3BucketName: rotr
S3FolderName: rotr-individual-files
S3HostPublicKey: ''
S3HostSecretKey: ''
"#;
        let m: ReposVersion = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(m.name, "Rise of the Reds");
        assert_eq!(m.modification_type, ModificationType::Mod);
        assert_eq!(m.s3_bucket_name, "rotr");
        assert_eq!(m.mod_db_link, "https://www.moddb.com/mods/rise-of-the-reds");
        assert!(m.dependence_name.is_empty());
    }

    /// What becomes of a manifest that has `value` for `field`, and is
    /// otherwise in order.
    async fn fetch_with(field: &str, value: &str) -> Result<ReposVersion> {
        let mut manifest = std::collections::BTreeMap::from([("Name", "ROTR"), ("Version", "1.87")]);
        manifest.insert(field, value);
        let host = crate::net::serve(serde_yaml_ng::to_string(&manifest).unwrap());
        fetch_modification(&format!("http://{host}/mod.yaml")).await
    }

    #[tokio::test]
    async fn a_manifest_that_names_a_path_outside_the_mods_folder_is_refused() {
        for field in ["Name", "Version", "DependenceName"] {
            // The last few stay inside the launcher's folder, but name the
            // folder of another mod, or of all of them.
            for value in ["../../escape", "..", "/etc", "..\\escape", "C:", "Other/1.0", ".", ".. "] {
                let error = match fetch_with(field, value).await {
                    Ok(_) => panic!("{field} {value:?} was accepted"),
                    Err(error) => format!("{error:#}"),
                };
                assert!(error.contains(&format!("{field} {value:?}")), "{field} {value:?}: {error}");
            }
        }
        for value in ["../../escape.exe", "/usr/bin/escape", "bin\\..\\..\\escape.exe", "C:\\escape.exe"] {
            let error = match fetch_with("ExecutableFileName", value).await {
                Ok(_) => panic!("ExecutableFileName {value:?} was accepted"),
                Err(error) => format!("{error:#}"),
            };
            assert!(error.contains(&format!("ExecutableFileName {value:?}")), "{value:?}: {error}");
        }
        // Without these, a mod's folder would be the one that holds others.
        assert!(fetch_with("Name", "").await.is_err());
        assert!(fetch_with("Version", "").await.is_err());
    }

    #[tokio::test]
    async fn a_manifest_with_ordinary_names_is_accepted() {
        for (field, value) in [
            ("Name", "Do you like GenLauncher?"),
            ("Name", "...And Justice (v1..2)"),
            ("Version", "1.87 Public Build 2.0"),
            ("DependenceName", ""),
            ("DependenceName", "Rise of the Reds"),
            ("ExecutableFileName", ""),
            ("ExecutableFileName", "modded.exe"),
            ("ExecutableFileName", "bin/modded.exe"),
        ] {
            if let Err(error) = fetch_with(field, value).await {
                panic!("{field} {value:?} was refused: {error:#}");
            }
        }
    }

    #[test]
    fn parses_the_repository_index() {
        let yaml = r#"
modDatas:
- ModName: Contra
  ModLink: https://example.invalid/ctr.yaml
  ModPatches: []
  ModAddons:
  - https://example.invalid/ctr-hd.yaml
globalAddonsData: []
originalGameAddons: []
originalGamePatches: []
executables:
- ModName: moddedExecutable
  ModLink: https://example.invalid/modded.yaml
  DependencyName: ""
AdvData:
- ModName: Do you like GenLauncher?
  ModLink: https://example.invalid/adv.yaml
  ImagesData:
  - https://example.invalid/1.jpg
LauncherVersion: 1.0.1.0
DownloadLink: https://example.invalid/GenLauncher.zip
VulkanReposData: https://example.invalid/vulkan.yaml
"#;
        let index: ReposModsData = serde_yaml_ng::from_str(yaml).unwrap();
        assert_eq!(index.launcher_version, "1.0.1.0");
        assert_eq!(index.mod_datas.len(), 1);
        assert_eq!(index.mod_datas[0].mod_addons.len(), 1);
        assert_eq!(index.executables[0].mod_name, "moddedExecutable");
        assert_eq!(index.adv_data[0].images_data.len(), 1);
    }
}
