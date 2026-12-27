//! Invitations to servers made with Fogat (`orbiont://join/...`).
//!
//! A link carries either a name below `xero.lol`, whose server is asked for
//! the rest, or the whole invitation. Both can be written by anybody, so only
//! what has the right form passes, the mods can only come from Modrinth and
//! nothing is installed until the player agrees.
//!
//! What it needs becomes an `.mrpack`, so it installs, updates and rolls back
//! through the one native modpack installer. The file is named after the
//! server: that is how its instance is found the next time.

use crate::State;
use crate::state::{
    CachedEntry, InstanceInstallStage, InstanceLink, InstanceMetadata, Project,
    SideType, Version,
};
use async_zip::tokio::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DOMAIN: &str = "xero.lol";
const FILES: &str = "https://cdn.modrinth.com/";
const MOST_MODS: usize = 1000;
const LONGEST_TEXT: usize = 80;
const LONGEST_LINK: usize = 64 * 1024;
const LONGEST_ANSWER: usize = 256 * 1024;

/// What the server says about itself. The same as in Fogat.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
struct Invitation {
    name: String,
    kind: String,
    version: String,
    loader: Option<String>,
    java: Option<String>,
    mods: Vec<String>,
    others: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Name(String),
    Whole(Invitation),
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct InvitedMod {
    pub title: String,
    pub icon_url: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct InvitedInstance {
    pub id: String,
    pub name: String,
    /// It already has what the server asks for.
    pub ready: bool,
}

/// What the player is shown before agreeing.
#[derive(Serialize, Debug)]
pub struct InvitationPreview {
    pub name: String,
    pub address: String,
    pub game_version: String,
    pub loader: Option<String>,
    pub loader_version: Option<String>,
    pub mods: Vec<InvitedMod>,
    /// Mods that are not on Modrinth, by name.
    pub others: Vec<String>,
    /// How many are no longer on Modrinth.
    pub gone: usize,
    pub pack_path: PathBuf,
    pub instance: Option<InvitedInstance>,
}

fn input(message: impl Into<String>) -> crate::Error {
    crate::ErrorKind::InputError(message.into()).into()
}

/// Without line breaks, marks that change the direction of the text or others
/// that are not seen.
fn text(raw: &str) -> String {
    let seen = |c: &char| {
        !c.is_control()
            && !matches!(*c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    let clean: String = raw.chars().filter(seen).take(LONGEST_TEXT).collect();
    clean.trim().to_string()
}

fn is_version(raw: &str) -> bool {
    (1..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+_".contains(&c))
}

fn is_address(raw: &str) -> bool {
    (1..=260).contains(&raw.len())
        && raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))
}

fn is_modrinth_id(raw: &str) -> bool {
    (6..=16).contains(&raw.len())
        && raw.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn is_name(raw: &str) -> bool {
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let bytes = raw.as_bytes();
    (3..=24).contains(&bytes.len())
        && bytes.iter().all(|c| edge(*c) || *c == b'-')
        && edge(bytes[0])
        && edge(bytes[bytes.len() - 1])
}

/// How modpacks call each loader; nothing for the servers that any game can
/// join as it is.
fn loader_key(kind: &str) -> crate::Result<Option<&'static str>> {
    Ok(match kind {
        "Vanilla" | "Paper" | "Purpur" | "Soulshale" => None,
        "Fabric" => Some("fabric-loader"),
        "Quilt" => Some("quilt-loader"),
        "Forge" => Some("forge"),
        "NeoForge" => Some("neoforge"),
        _ => {
            return Err(input("This invitation is not for Minecraft Java"));
        }
    })
}

impl Invitation {
    fn tidy(mut self) -> crate::Result<Self> {
        let loader = loader_key(&self.kind)?;
        if !is_version(&self.version) {
            return Err(input("This invitation is not valid"));
        }
        self.name = text(&self.name);
        self.loader = self.loader.filter(|version| is_version(version));
        self.java = self.java.filter(|address| is_address(address));
        if loader.is_none() {
            // Those servers only have plugins, which are never the player's.
            self.loader = None;
            self.mods.clear();
            self.others.clear();
        } else if self.loader.is_none() {
            return Err(input(format!(
                "This invitation does not say which version of {} the server uses",
                self.kind
            )));
        }
        let mut seen = HashSet::new();
        self.mods
            .retain(|id| is_modrinth_id(id) && seen.insert(id.clone()));
        self.mods.truncate(MOST_MODS);
        self.others.truncate(MOST_MODS);
        self.others = self
            .others
            .iter()
            .map(|other| text(other))
            .filter(|other| !other.is_empty())
            .collect();
        Ok(self)
    }
}

fn read_link(link: &str) -> crate::Result<Source> {
    let incomplete = || input("This invitation link is incomplete");
    if link.len() > LONGEST_LINK {
        return Err(incomplete());
    }
    let link = urlencoding::decode(link).map_err(|_| incomplete())?;
    let link = link.trim_end_matches('/');
    if is_name(link) {
        return Ok(Source::Name(link.to_string()));
    }
    let data = link.strip_prefix('=').ok_or_else(incomplete)?;
    let data = URL_SAFE_NO_PAD
        .decode(data.trim_end_matches('='))
        .map_err(|_| incomplete())?;
    let invitation: Invitation =
        serde_json::from_slice(&data).map_err(|_| incomplete())?;
    Ok(Source::Whole(invitation.tidy()?))
}

/// Whether a link is worth opening, before asking anybody.
pub(crate) fn check_link(link: &str) -> crate::Result<()> {
    read_link(link).map(|_| ())
}

/// Nothing when its server is off or does not share an invitation.
async fn ask(name: &str) -> crate::Result<Option<Invitation>> {
    let client = reqwest::Client::builder()
        .user_agent(crate::launcher_user_agent())
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut answer = client
        .get(format!("https://{name}.{DOMAIN}/invite.json"))
        .send()
        .await?;
    if answer.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !answer.status().is_success() {
        return Err(input(format!(
            "The server of the invitation answered {}",
            answer.status()
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        if body.len() + chunk.len() > LONGEST_ANSWER {
            return Err(input("This invitation is not valid"));
        }
        body.extend_from_slice(&chunk);
    }
    let invitation: Invitation = serde_json::from_slice(&body)
        .map_err(|_| input("This invitation is not valid"))?;
    Ok(Some(invitation.tidy()?))
}

/// The file that identifies the server. Nobody but `xero.lol` can speak for a
/// name below it, so a whole invitation never takes the place of one.
fn pack_name(source_name: Option<&str>, address: &str) -> String {
    match source_name {
        Some(name) => format!("{name}.{DOMAIN}.mrpack"),
        None => {
            let plain: String = address
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            format!("invitation-{}.mrpack", plain.to_ascii_lowercase())
        }
    }
}

struct Pack {
    index: serde_json::Value,
    mods: Vec<InvitedMod>,
    gone: usize,
}

/// The `modrinth.index.json` of an invitation, without its version.
fn make_pack(
    invitation: &Invitation,
    title: &str,
    versions: &[Version],
    projects: &HashMap<String, Project>,
) -> crate::Result<Pack> {
    let mut files = Vec::new();
    let mut mods = Vec::new();
    let mut paths = HashSet::new();
    let mut gone = 0;
    for id in &invitation.mods {
        let Some(version) = versions.iter().find(|version| version.id == *id)
        else {
            gone += 1;
            continue;
        };
        let project = projects.get(&version.project_id);
        // These would not even open in a player's game.
        if project
            .is_some_and(|p| matches!(p.client_side, SideType::Unsupported))
        {
            continue;
        }
        let file = version
            .files
            .iter()
            .find(|file| file.primary)
            .or_else(|| version.files.first());
        let Some(file) = file.filter(|file| {
            file.url.starts_with(FILES)
                && file.filename.ends_with(".jar")
                && file.filename.len() <= 200
                && !file
                    .filename
                    .contains(|c: char| c.is_control() || "/\\:".contains(c))
                && file.hashes.contains_key("sha1")
                && file.hashes.contains_key("sha512")
        }) else {
            gone += 1;
            continue;
        };
        if !paths.insert(file.filename.to_lowercase()) {
            continue;
        }
        let title = project.map(|p| text(&p.title)).unwrap_or_default();
        mods.push(InvitedMod {
            title: if title.is_empty() {
                text(&file.filename)
            } else {
                title
            },
            icon_url: project
                .and_then(|p| p.icon_url.clone())
                .filter(|url| url.starts_with(FILES)),
        });
        files.push(json!({
            "path": format!("mods/{}", file.filename),
            "hashes": {
                "sha1": file.hashes["sha1"],
                "sha512": file.hashes["sha512"],
            },
            "env": { "client": "required", "server": "required" },
            "downloads": [file.url],
            "fileSize": file.size,
        }));
    }
    // The order of the server's folder must not look like a change.
    files.sort_by_key(|file| file["path"].as_str().map(str::to_string));
    mods.sort_by_key(|one| one.title.to_lowercase());

    let mut dependencies = serde_json::Map::new();
    dependencies.insert("minecraft".into(), invitation.version.clone().into());
    if let (Some(key), Some(version)) =
        (loader_key(&invitation.kind)?, &invitation.loader)
    {
        dependencies.insert(key.into(), version.clone().into());
    }
    Ok(Pack {
        index: json!({
            "game": "minecraft",
            "formatVersion": 1,
            "name": title,
            "files": files,
            "dependencies": dependencies,
        }),
        mods,
        gone,
    })
}

/// What changes when the player has to install something else.
async fn version_of(index: &serde_json::Value) -> crate::Result<String> {
    let needed = json!([index["files"], index["dependencies"]]);
    let hash =
        crate::util::fetch::sha1_async(serde_json::to_vec(&needed)?.into())
            .await?;
    Ok(hash.chars().take(12).collect())
}

/// Each version has its folder: a job that is retried finds the file that the
/// player agreed to.
async fn write_pack(
    index: &serde_json::Value,
    root: &Path,
    version: &str,
    name: &str,
) -> crate::Result<PathBuf> {
    let dir = root.join(version);
    crate::util::io::create_dir_all(&dir).await?;
    let output = dir.join(name);
    let (file, temporary) = tempfile::NamedTempFile::new_in(&dir)?.into_parts();
    let mut writer = ZipFileWriter::with_tokio(tokio::fs::File::from_std(file));
    writer
        .write_entry_whole(
            ZipEntryBuilder::new(
                "modrinth.index.json".to_string().into(),
                Compression::Deflate,
            ),
            &serde_json::to_vec_pretty(index)?,
        )
        .await?;
    writer.close().await?.into_inner().sync_all().await?;
    temporary.persist(&output).map_err(|error| {
        crate::util::io::IOError::with_path(error.error, &output)
    })?;
    Ok(output)
}

fn find_instance(
    instances: Vec<InstanceMetadata>,
    pack: &str,
    version: &str,
) -> Option<InvitedInstance> {
    let mut found: Vec<InvitedInstance> = instances
        .into_iter()
        .filter_map(|one| {
            let InstanceLink::ImportedModpack {
                filename: Some(filename),
                version_number,
                ..
            } = &one.link
            else {
                return None;
            };
            (filename == pack).then(|| InvitedInstance {
                ready: version_number.as_deref() == Some(version)
                    && one.instance.install_stage
                        == InstanceInstallStage::Installed,
                id: one.instance.id.clone(),
                name: one.instance.name.clone(),
            })
        })
        .collect();
    let ready = found.iter().position(|one| one.ready).unwrap_or(0);
    (!found.is_empty()).then(|| found.swap_remove(ready))
}

/// Reads an invitation and prepares its modpack, without installing anything.
/// Nothing when the server is off or its owner no longer shares it.
#[tracing::instrument(skip_all)]
pub async fn open(link: &str) -> crate::Result<Option<InvitationPreview>> {
    let (invitation, own_name) = match read_link(link)? {
        Source::Whole(invitation) => (invitation, None),
        Source::Name(name) => match ask(&name).await? {
            Some(invitation) => (invitation, Some(name)),
            None => return Ok(None),
        },
    };
    // Whatever the server says, the address is the one of the link.
    let address = match &own_name {
        Some(name) => {
            invitation.java.as_ref().map(|_| format!("{name}.{DOMAIN}"))
        }
        None => invitation.java.clone(),
    }
    .ok_or_else(|| input("This invitation has no address to join"))?;
    let title = if invitation.name.is_empty() {
        address.clone()
    } else {
        invitation.name.clone()
    };

    let state = State::get().await?;
    let ids: Vec<&str> = invitation.mods.iter().map(String::as_str).collect();
    let versions = if ids.is_empty() {
        Vec::new()
    } else {
        CachedEntry::get_version_many(
            &ids,
            None,
            &state.pool,
            &state.api_semaphore,
        )
        .await?
    };
    let ids: HashSet<&str> =
        versions.iter().map(|v| v.project_id.as_str()).collect();
    let projects = if ids.is_empty() {
        Vec::new()
    } else {
        CachedEntry::get_project_many(
            &ids.into_iter().collect::<Vec<_>>(),
            None,
            &state.pool,
            &state.api_semaphore,
        )
        .await?
    };
    let projects = projects.into_iter().map(|p| (p.id.clone(), p)).collect();

    let mut pack = make_pack(&invitation, &title, &versions, &projects)?;
    let version = version_of(&pack.index).await?;
    pack.index["versionId"] = version.clone().into();
    let file = pack_name(own_name.as_deref(), &address);
    let root = state.directories.caches_dir().join("orbiont-invitations");
    let pack_path = write_pack(&pack.index, &root, &version, &file).await?;
    let instances = crate::state::list_instances(&state.pool).await?;

    Ok(Some(InvitationPreview {
        name: title,
        address,
        game_version: invitation.version,
        loader: invitation.loader.as_ref().map(|_| invitation.kind.clone()),
        loader_version: invitation.loader,
        mods: pack.mods,
        others: invitation.others,
        gone: pack.gone,
        pack_path,
        instance: find_instance(instances, &file, &version),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invitation() -> Invitation {
        serde_json::from_value(json!({
            "name": "  My\n \u{202e}server ",
            "kind": "Fabric",
            "version": "1.21.1",
            "loader": "0.16.9",
            "java": "mine.example.com:25570",
            "bedrock": "ignored",
            "mods": ["AANobbMI", "../../x", "AANobbMI", "BBBBBBBB", "CCCCCCCC"],
            "others": ["\u{200b}", "Private mod"],
        }))
        .unwrap()
    }

    fn whole(invitation: serde_json::Value) -> String {
        format!("={}", URL_SAFE_NO_PAD.encode(invitation.to_string()))
    }

    fn version(id: &str, project: &str, url: &str, name: &str) -> Version {
        serde_json::from_value(json!({
            "id": id, "project_id": project, "author_id": "a",
            "featured": false, "name": "n", "version_number": "1",
            "changelog_url": null, "date_published": "2026-01-01T00:00:00Z",
            "downloads": 1, "version_type": "release",
            "files": [{
                "hashes": { "sha1": "1".repeat(40), "sha512": "2".repeat(128) },
                "url": url, "filename": name, "primary": true, "size": 5,
                "file_type": null
            }],
            "dependencies": [], "game_versions": [], "loaders": []
        }))
        .unwrap()
    }

    #[test]
    fn links_are_a_name_or_a_whole_invitation() {
        assert_eq!(
            read_link("mine-2/").unwrap(),
            Source::Name("mine-2".into())
        );
        for bad in [
            "",
            "-mine",
            "Mine",
            "a",
            "mine.evil.com",
            "mine/../x",
            "=!!",
            "=e30",
            "mine@evil",
            "mine%2Fx",
        ] {
            assert!(read_link(bad).is_err(), "{bad}");
        }
        let raw = json!({ "kind": "Paper", "version": "1.21.1",
            "java": "a.example.com", "mods": ["AANobbMI"] });
        let link = whole(raw);
        let Source::Whole(read) = read_link(&link.replace('=', "%3D")).unwrap()
        else {
            panic!("not whole");
        };
        assert!(read.mods.is_empty() && read.loader.is_none());
        for (kind, version) in
            [("Bedrock", "1.21"), ("Bank", "1.21"), ("Paper", "1 \"x")]
        {
            let link = whole(json!({ "kind": kind, "version": version }));
            assert!(read_link(&link).is_err());
        }
    }

    #[test]
    fn only_what_has_the_right_form_passes() {
        let clean = invitation().tidy().unwrap();
        assert_eq!(clean.name, "My server");
        assert_eq!(clean.mods, ["AANobbMI", "BBBBBBBB", "CCCCCCCC"]);
        assert_eq!(clean.others, ["Private mod"]);
        let mut unknown = invitation();
        unknown.loader = Some("0.16\"".into());
        assert!(unknown.tidy().is_err());
    }

    #[tokio::test]
    async fn the_pack_only_has_files_from_modrinth() {
        let clean = invitation().tidy().unwrap();
        let good = "https://cdn.modrinth.com/data/a.jar";
        let versions = [
            version("BBBBBBBB", "p2", "https://example.com/b.jar", "b.jar"),
            version("AANobbMI", "p1", good, "a.jar"),
        ];
        let pack =
            make_pack(&clean, "My server", &versions, &HashMap::new()).unwrap();
        assert_eq!(pack.gone, 2);
        assert_eq!(pack.mods.len(), 1);
        assert_eq!(pack.index["files"].as_array().unwrap().len(), 1);
        assert_eq!(pack.index["files"][0]["path"], "mods/a.jar");
        assert_eq!(pack.index["dependencies"]["fabric-loader"], "0.16.9");
        let climbing = [version("AANobbMI", "p1", good, "../a.jar")];
        let none = make_pack(&clean, "x", &climbing, &HashMap::new()).unwrap();
        assert!(none.mods.is_empty());

        // The name is not a reason to update.
        let same =
            make_pack(&clean, "Other", &versions, &HashMap::new()).unwrap();
        assert_eq!(
            version_of(&pack.index).await.unwrap(),
            version_of(&same.index).await.unwrap()
        );
        assert_ne!(
            version_of(&pack.index).await.unwrap(),
            version_of(&none.index).await.unwrap()
        );
    }

    #[tokio::test]
    async fn the_installer_reads_the_pack() {
        let clean = invitation().tidy().unwrap();
        let versions = [version(
            "AANobbMI",
            "p1",
            "https://cdn.modrinth.com/data/a.jar",
            "a.jar",
        )];
        let mut pack =
            make_pack(&clean, "My server", &versions, &HashMap::new()).unwrap();
        pack.index["versionId"] = "abc".into();
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            let path = write_pack(&pack.index, dir.path(), "abc", "m.mrpack")
                .await
                .unwrap();
            let mut zip =
                zip::ZipArchive::new(std::fs::File::open(path).unwrap())
                    .unwrap();
            let read: crate::api::pack::install_from::PackFormat =
                serde_json::from_reader(
                    zip.by_name("modrinth.index.json").unwrap(),
                )
                .unwrap();
            assert_eq!(read.version_id, "abc");
            assert_eq!(read.files.len(), 1);
        }
    }

    #[test]
    fn a_whole_invitation_never_speaks_for_a_name() {
        assert_eq!(
            pack_name(Some("mine"), "mine.xero.lol"),
            "mine.xero.lol.mrpack"
        );
        assert_eq!(
            pack_name(None, "mine.xero.lol"),
            "invitation-mine-xero-lol.mrpack"
        );
    }

    // The app starts its events in another way.
    #[cfg(not(feature = "tauri"))]
    async fn finished(job: crate::install::InstallJobSnapshot) -> String {
        for _ in 0..900 {
            let id = job.job_id.parse().unwrap();
            let now = crate::install::get_job(id).await.unwrap();
            if now.status.is_finished() {
                assert_eq!(
                    now.status,
                    crate::install::InstallJobStatus::Succeeded,
                    "{:?}",
                    now.error
                );
                // Its instance is let go a moment after saying so.
                tokio::time::sleep(Duration::from_secs(1)).await;
                return now.instance_id.unwrap();
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        panic!("the installation did not end");
    }

    /// Installs Minecraft and real mods in `THESEUS_CONFIG_DIR`, a folder of
    /// its own without instances: `cargo test -p theseus -- --ignored invitation`.
    #[cfg(not(feature = "tauri"))]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads Minecraft"]
    async fn a_real_invitation_installs_and_updates() {
        use crate::pack::install_from::CreatePackLocation::FromFile;
        assert!(std::env::var("THESEUS_CONFIG_DIR").is_ok());
        crate::install_crypto_provider();
        crate::EventState::init().await.unwrap();
        State::init("orbiont-test".into()).await.unwrap();
        let first: Vec<String> = std::env::var("INVITED_MODS")
            .unwrap()
            .split(',')
            .map(str::to_string)
            .collect();
        let link = |mods: &[String]| {
            whole(json!({ "name": "Test", "kind": "Fabric",
                "version": "1.21.1", "loader": "0.16.9",
                "java": "test.example.com", "mods": mods }))
        };
        let seen = open(&link(&first)).await.unwrap().unwrap();
        assert!(seen.instance.is_none() && seen.gone == 0);
        assert_eq!(seen.mods.len(), first.len());
        let location = FromFile {
            path: seen.pack_path,
        };
        let id = finished(
            crate::install::create_modpack_instance(location, None)
                .await
                .unwrap(),
        )
        .await;
        let mods = crate::api::instance::get_full_path(&id)
            .await
            .unwrap()
            .join("mods");
        let count = || std::fs::read_dir(&mods).unwrap().count();
        assert_eq!(count(), first.len());
        std::fs::write(mods.join("mine.jar"), "mine").unwrap();

        let again = open(&link(&first)).await.unwrap().unwrap();
        let instance = again.instance.unwrap();
        assert!(instance.ready && instance.id == id);
        assert_eq!(instance.name, "Test");

        // The server took one out: it goes, and the player's own one stays.
        let less = open(&link(&first[1..])).await.unwrap().unwrap();
        let instance = less.instance.unwrap();
        assert!(!instance.ready && instance.id == id);
        let location = FromFile {
            path: less.pack_path,
        };
        finished(
            crate::install::install_pack_to_existing_instance(
                id.clone(),
                location,
                None,
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(count(), first.len());
        assert!(mods.join("mine.jar").exists());
        let last = open(&link(&first[1..])).await.unwrap().unwrap();
        assert!(last.instance.unwrap().ready);
    }
}
