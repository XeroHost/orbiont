use crate::State;
use crate::api::instance::CONFIG_FILE_EXTENSIONS;
use crate::api::instance::GameOptionsPackSource;
use crate::event::emit::loading_try_for_each_concurrent;
use crate::install::{
    InstallErrorContext, InstallJobEventKind, InstallPhaseDetails,
    InstallPhaseId, InstallProgress, InstallProgressReporter,
    InstallProgressSecondary,
};
use crate::pack::install_from::{
    EnvType, PackFile, PackFileHash, set_instance_information,
};
use crate::state::instances::ContentSourceKind;
use crate::state::instances::commands::{
    ContentOrigin, InstallContent, install_stored_file,
};
use crate::state::{
    CachedEntry, CachedFile, EditInstance, InstanceInstallStage, SideType,
};
use crate::util::fetch::{
    DownloadMeta, DownloadReason, FetchProgressFn, fetch_content_file,
};
use crate::util::io;
use async_zip::base::read::seek::ZipFileReader as SeekZipFileReader;
use async_zip::base::read::{WithEntry, ZipEntryReader};
use async_zip::tokio::read::fs::ZipFileReader as FsZipFileReader;
use futures::StreamExt;
use path_util::SafeRelativeUtf8UnixPathBuf;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::install_from::{CreatePack, CreatePackFile, PackFormat};
use crate::data::ProjectType;
use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

type ExtractProgressFn<'a> = dyn FnMut(u64) -> Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'a>>
    + Send
    + 'a;
type HashProgressFn<'a> = dyn FnMut(u64) -> crate::Result<()> + Send + 'a;
const MODPACK_CONTENT_DOWNLOAD_CONCURRENCY: usize = 4;
const MRPACK_WARNING_IGNORED_EXTENSIONS: &[&str] = &["rpo"];

// CurseForge manifests supply SHA-1 rather than SHA-512. Verify that hash
// while downloading to staging; the downloader computes SHA-512 for the store.
async fn download_sha1_pack_file(
    project: &PackFile,
    semaphore: &crate::util::fetch::FetchSemaphore,
    pool: &sqlx::SqlitePool,
    download_meta: Option<&DownloadMeta>,
    progress: Option<&mut FetchProgressFn<'_>>,
    staging: &Path,
    client: &reqwest::Client,
) -> crate::Result<crate::util::fetch::DownloadedFile> {
    let hash = project.hashes.get(&PackFileHash::Sha1).ok_or_else(|| {
        crate::state::content_store::input(
            "Content download is missing a SHA-512 or SHA-1 hash",
        )
    })?;
    let hash = hash.to_ascii_lowercase();
    crate::state::content_store::validate_digest(&hash, 40)?;
    if project
        .downloads
        .iter()
        .any(|url| crate::orbiont::downloads::is_facade_url(url))
    {
        let (project_id, file_id) = project
            .downloads
            .iter()
            .find_map(|url| crate::orbiont::downloads::download_ids(url))
            .ok_or_else(|| {
                crate::state::content_store::input(
                    "Invalid CurseForge facade download route",
                )
            })?;
        if project.downloads.len() != 1 {
            return Err(crate::state::content_store::input(
                "CurseForge files cannot use alternate download mirrors",
            ));
        }
        let name = project.path.as_str().rsplit('/').next().unwrap_or("");
        let file = crate::orbiont::downloads::download_pack_file(
            project_id,
            file_id,
            name,
            &hash,
            project.file_size as u64,
            progress,
            staging,
        )
        .await?;
        verify_declared_sha512(project, &file)?;
        return Ok(file);
    }
    let file = crate::util::fetch::fetch_file_mirrors_in_with_client(
        &project
            .downloads
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        Some(&hash),
        download_meta,
        None,
        semaphore,
        pool,
        progress,
        Some(staging),
        client,
    )
    .await?;
    if file.size != project.file_size as u64 {
        return Err(crate::state::content_store::input(
            "Modpack content has the wrong file size",
        ));
    }
    Ok(file)
}

fn verify_declared_sha512(
    project: &PackFile,
    file: &crate::util::fetch::DownloadedFile,
) -> crate::Result<()> {
    if let Some(expected) = project.hashes.get(&PackFileHash::Sha512) {
        let expected = expected.to_ascii_lowercase();
        crate::state::content_store::validate_digest(&expected, 128)?;
        if file.sha512 != expected {
            return Err(crate::ErrorKind::HashError(
                expected,
                file.sha512.clone(),
            )
            .into());
        }
    }
    Ok(())
}

fn is_ignored_mrpack_warning_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            CONFIG_FILE_EXTENSIONS
                .iter()
                .chain(MRPACK_WARNING_IGNORED_EXTENSIONS)
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

#[derive(Clone)]
struct ModpackContentInstallContext {
    instance_id: String,
    instance_path: String,
    instance_full_path: PathBuf,
    download_meta: DownloadMeta,
    pack_version_id: Option<String>,
    pack_project_id: Option<String>,
    reporter: InstallProgressReporter,
    modpack_details: InstallPhaseDetails,
    content_progress: Arc<AtomicU64>,
    content_bytes_progress: Arc<AtomicU64>,
    active_download_bytes: Arc<Mutex<HashMap<String, u64>>>,
    file_infos_by_hash: Arc<HashMap<String, CachedFile>>,
    num_files: usize,
    content_total_bytes: u64,
}

impl ModpackContentInstallContext {
    async fn mark_downloaded(
        &self,
        file_size: u64,
        event: InstallJobEventKind,
    ) -> crate::Result<()> {
        let current = self.content_progress.fetch_add(1, Ordering::Relaxed) + 1;
        let current_bytes = self
            .content_bytes_progress
            .fetch_add(file_size, Ordering::Relaxed)
            + file_size;

        self.reporter
            .update_with_events(
                InstallPhaseId::DownloadingContent,
                Some(InstallProgress {
                    current,
                    total: self.num_files as u64,
                    secondary: (self.content_total_bytes > 0).then_some(
                        InstallProgressSecondary {
                            current: current_bytes
                                .min(self.content_total_bytes),
                            total: self.content_total_bytes,
                        },
                    ),
                }),
                self.modpack_details.clone(),
                vec![event],
            )
            .await
    }

    async fn remove_active_download(&self, path: &str) {
        let mut active_download_bytes = self.active_download_bytes.lock().await;
        active_download_bytes.remove(path);
    }

    async fn update_active_download(
        &self,
        path: String,
        downloaded: u64,
    ) -> u64 {
        let mut active_download_bytes = self.active_download_bytes.lock().await;
        active_download_bytes.insert(path, downloaded);
        active_download_bytes.values().sum::<u64>()
    }
}

enum MrpackZipReader {
    Memory(async_zip::tokio::read::seek::ZipFileReader<Cursor<bytes::Bytes>>),
    // Local imports stay on disk so large .mrpacks do not have to fit in memory.
    File(FsZipFileReader),
}

pub(crate) async fn get_optifine_reference(
    file: &CreatePackFile,
) -> crate::Result<Option<crate::optifine::OptifineReference>> {
    let mut reader = MrpackZipReader::new(file).await?;
    let pack = reader.read_manifest().await?;
    if let Some(reference) = &pack.optifine {
        let loader = if pack.dependencies.len() == 1 {
            crate::data::ModLoader::Vanilla
        } else {
            crate::data::ModLoader::Forge
        };
        reference.check_compatibility(
            pack.dependencies
                .get(&super::install_from::PackDependency::Minecraft)
                .map(String::as_str)
                .unwrap_or(""),
            loader,
        )?;
    }
    Ok(pack.optifine)
}

impl MrpackZipReader {
    async fn new(file: &CreatePackFile) -> crate::Result<Self> {
        match file {
            CreatePackFile::Bytes(bytes) => crate::util::archive::preflight(
                &mut std::io::Cursor::new(bytes.as_ref()),
            )?,
            CreatePackFile::Downloaded(file) => {
                crate::util::archive::preflight_file(file.path())?
            }
            CreatePackFile::Path(path) => {
                crate::util::archive::preflight_file(path)?
            }
        }
        match file {
            CreatePackFile::Bytes(file) => Ok(Self::Memory(
                SeekZipFileReader::with_tokio(Cursor::new(file.clone()))
                    .await
                    .map_err(|_| {
                        crate::Error::from(crate::ErrorKind::InputError(
                            "Failed to read input modpack zip".to_string(),
                        ))
                    })?,
            )),
            CreatePackFile::Downloaded(file) => {
                Ok(Self::File(FsZipFileReader::new(file.path()).await?))
            }
            CreatePackFile::Path(path) => Ok(Self::File(
                FsZipFileReader::new(path).await.map_err(|_| {
                    crate::Error::from(crate::ErrorKind::InputError(
                        "Failed to read input modpack zip".to_string(),
                    ))
                })?,
            )),
        }
    }

    fn file(&self) -> &async_zip::ZipFile {
        match self {
            Self::Memory(reader) => reader.file(),
            Self::File(reader) => reader.file(),
        }
    }

    fn manifest_index(&self) -> crate::Result<(usize, bool)> {
        let mut total = 0;
        if self.file().entries().len()
            > crate::util::archive::MAX_ARCHIVE_ENTRIES
        {
            return Err(crate::state::content_store::input(
                "Too many archive entries",
            ));
        }
        for entry in self.file().entries() {
            crate::util::archive::validate_entry(
                entry.filename().as_str()?,
                entry.uncompressed_size(),
                &mut total,
            )?;
        }
        let indices = self
            .file()
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let name = entry.filename().as_str().ok()?;
                matches!(
                    name,
                    "modrinth.index.json" | super::orbpack::INDEX_NAME
                )
                .then_some((index, name == super::orbpack::INDEX_NAME))
            })
            .collect::<Vec<_>>();
        if indices.len() != 1 {
            return Err(crate::state::content_store::input(
                "Modpack must contain exactly one supported manifest",
            ));
        }
        Ok(indices[0])
    }

    async fn read_manifest(&mut self) -> crate::Result<PackFormat> {
        let (index, orbpack) = self.manifest_index()?;
        let manifest = self.read_entry_to_string(index).await?;
        if orbpack {
            serde_json::from_str::<super::orbpack::OrbpackManifest>(&manifest)?
                .into_pack_format()
        } else {
            Ok(serde_json::from_str(&manifest)?)
        }
    }

    async fn read_entry_to_string(
        &mut self,
        index: usize,
    ) -> crate::Result<String> {
        async fn bounded<R: futures_lite::io::AsyncBufRead + Unpin>(
            mut reader: ZipEntryReader<'_, R, WithEntry<'_>>,
        ) -> crate::Result<String> {
            let limit = crate::util::archive::MAX_MANIFEST_BYTES;
            if reader.entry().uncompressed_size() > limit {
                return Err(crate::state::content_store::input(
                    "Modpack manifest exceeds its size limit",
                ));
            }
            let expected_crc = reader.entry().crc32();
            let mut bytes = Vec::new();
            let mut buffer = vec![0; 64 * 1024].into_boxed_slice();
            loop {
                let amount = futures_lite::io::AsyncReadExt::read(
                    &mut reader,
                    &mut buffer,
                )
                .await?;
                if amount == 0 {
                    break;
                }
                if bytes.len() as u64 + amount as u64 > limit {
                    return Err(crate::state::content_store::input(
                        "Modpack manifest exceeds its size limit",
                    ));
                }
                bytes.extend_from_slice(&buffer[..amount]);
            }
            if reader.compute_hash() != expected_crc {
                return Err(async_zip::error::ZipError::CRC32CheckError.into());
            }
            String::from_utf8(bytes).map_err(|_| {
                crate::state::content_store::input(
                    "Modpack manifest is not UTF-8",
                )
            })
        }
        match self {
            Self::Memory(reader) => {
                bounded(reader.reader_with_entry(index).await?).await
            }
            Self::File(reader) => {
                bounded(reader.reader_with_entry(index).await?).await
            }
        }
    }

    async fn hash_entry(
        &mut self,
        index: usize,
        progress: Option<&mut HashProgressFn<'_>>,
    ) -> crate::Result<(u64, String)> {
        match self {
            Self::Memory(reader) => {
                hash_zip_entry(reader.reader_with_entry(index).await?, progress)
                    .await
            }
            Self::File(reader) => {
                hash_zip_entry(reader.reader_with_entry(index).await?, progress)
                    .await
            }
        }
    }

    async fn extract_entry(
        &mut self,
        index: usize,
        path: &Path,
        semaphore: &crate::util::fetch::IoSemaphore,
        progress: Option<&mut ExtractProgressFn<'_>>,
    ) -> crate::Result<(u64, String)> {
        match self {
            Self::Memory(reader) => {
                extract_zip_entry(
                    reader.reader_with_entry(index).await?,
                    path,
                    semaphore,
                    progress,
                )
                .await
            }
            Self::File(reader) => {
                extract_zip_entry(
                    reader.reader_with_entry(index).await?,
                    path,
                    semaphore,
                    progress,
                )
                .await
            }
        }
    }
}

async fn hash_zip_entry<R>(
    mut reader: ZipEntryReader<'_, R, WithEntry<'_>>,
    mut progress: Option<&mut HashProgressFn<'_>>,
) -> crate::Result<(u64, String)>
where
    R: futures_lite::io::AsyncBufRead + Unpin,
{
    let expected_crc32 = reader.entry().crc32();
    let mut hasher = sha1_smol::Sha1::new();
    let mut size = 0;
    let mut buffer = vec![0; 262144];

    loop {
        let bytes_read =
            futures_lite::io::AsyncReadExt::read(&mut reader, &mut buffer)
                .await?;
        if bytes_read == 0 {
            break;
        }

        if size + bytes_read as u64 > crate::util::archive::MAX_ENTRY_BYTES
            || size + bytes_read as u64 > reader.entry().uncompressed_size()
        {
            return Err(crate::state::content_store::input(
                "ZIP entry exceeds its decompression limit",
            ));
        }
        hasher.update(&buffer[..bytes_read]);
        size += bytes_read as u64;
        if let Some(progress) = progress.as_mut() {
            progress(bytes_read as u64)?;
        }
    }

    if reader.compute_hash() != expected_crc32 {
        return Err(async_zip::error::ZipError::CRC32CheckError.into());
    }

    Ok((size, hasher.digest().to_string()))
}

pub(crate) async fn get_external_files_from_mrpack(
    file: &CreatePackFile,
    mut progress: impl FnMut(u64, u64) -> crate::Result<()> + Send,
) -> crate::Result<Vec<String>> {
    let mut zip_reader = MrpackZipReader::new(file).await?;
    let pack = zip_reader.read_manifest().await?;
    let mut destinations = HashMap::<String, String>::new();
    for file in &pack.files {
        if file.env.as_ref().is_some_and(|env| {
            env.get(&EnvType::Client) == Some(&SideType::Unsupported)
        }) {
            continue;
        }
        let path = file.path.as_str();
        if crate::state::content_store::is_managed_content_path(path) {
            let canonical = path.trim_end_matches(".disabled").to_string();
            if let Some(previous) =
                destinations.insert(canonical, path.to_string())
            {
                return Err(crate::state::content_store::input(format!(
                    "Modpack content paths {previous} and {path} refer to the same file"
                )));
            }
        }
    }
    for entry in zip_reader.file().entries() {
        let name = entry.filename().as_str()?;
        let Some(path) = name
            .strip_prefix("overrides/")
            .or_else(|| name.strip_prefix("client-overrides/"))
        else {
            continue;
        };
        if crate::state::content_store::is_managed_content_path(path) {
            let canonical = path.trim_end_matches(".disabled").to_string();
            if let Some(previous) =
                destinations.insert(canonical, path.to_string())
            {
                // Overrides may replace the same physical path, but must not change its enabled form.
                if previous != path {
                    return Err(crate::state::content_store::input(format!(
                        "Modpack content paths {previous} and {path} refer to the same file"
                    )));
                }
            }
        }
    }

    let mut candidates = pack
        .files
        .into_iter()
        .filter_map(|file| {
            let path = file.path.as_str();
            if is_ignored_mrpack_warning_file(path) {
                return None;
            }
            let hash = file.hashes.get(&PackFileHash::Sha1)?.clone();
            let file_name = path.rsplit('/').next()?.to_string();
            Some((file_name, hash))
        })
        .collect::<Vec<_>>();

    let override_entries = zip_reader
        .file()
        .entries()
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let path = entry.filename().as_str().ok()?;
            let relative_path = external_override_relative_path(path)?;
            let file_name = relative_path.rsplit('/').next()?.to_string();
            Some((index, file_name, entry.uncompressed_size()))
        })
        .collect::<Vec<_>>();

    let total_bytes = override_entries
        .iter()
        .map(|(_, _, size)| size)
        .sum::<u64>();
    let min_delta = (total_bytes / 200).max(256 * 1024);
    let mut current_bytes = 0_u64;
    let mut last_reported_bytes = 0_u64;
    let mut report_progress = |bytes_read: u64| {
        current_bytes = current_bytes.saturating_add(bytes_read);
        if current_bytes >= total_bytes
            || current_bytes.saturating_sub(last_reported_bytes) < min_delta
        {
            return Ok(());
        }

        last_reported_bytes = current_bytes;
        progress(current_bytes.min(total_bytes), total_bytes)
    };

    for (index, file_name, _) in override_entries {
        let (_, hash) = zip_reader
            .hash_entry(index, Some(&mut report_progress))
            .await?;
        candidates.push((file_name, hash));
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let state = State::get().await?;
    let hashes = candidates
        .iter()
        .map(|(_, hash)| hash.as_str())
        .collect::<Vec<_>>();
    let recognized_hashes = match CachedEntry::get_file_many(
        &hashes,
        None,
        &state.pool,
        &state.api_semaphore,
    )
    .await
    {
        Ok(files) => files
            .into_iter()
            .map(|file| file.hash)
            .collect::<HashSet<_>>(),
        Err(err) => {
            tracing::warn!("Failed to look up files in imported mrpack: {err}");
            HashSet::new()
        }
    };

    let mut external_files = candidates
        .into_iter()
        .filter_map(|(file_name, hash)| {
            (!recognized_hashes.contains(&hash)).then_some(file_name)
        })
        .collect::<Vec<_>>();
    external_files.sort();
    external_files.dedup();
    Ok(external_files)
}

pub(crate) async fn get_external_file_hashing_size_from_mrpack(
    file: &CreatePackFile,
) -> crate::Result<u64> {
    let zip_reader = MrpackZipReader::new(file).await?;
    Ok(zip_reader
        .file()
        .entries()
        .iter()
        .filter_map(|entry| {
            let path = entry.filename().as_str().ok()?;
            external_override_relative_path(path)
                .map(|_| entry.uncompressed_size())
        })
        .sum())
}

fn external_override_relative_path(path: &str) -> Option<&str> {
    let relative_path = path
        .strip_prefix("overrides/")
        .or_else(|| path.strip_prefix("client-overrides/"))?;
    (!path.ends_with('/')
        && !is_ignored_mrpack_warning_file(relative_path)
        && ProjectType::get_from_parent_folder(relative_path).is_some())
    .then_some(relative_path)
}

fn is_supported_override_path(path: &str) -> bool {
    SafeRelativeUtf8UnixPathBuf::try_from(path.to_string()).is_ok()
        && path
            .strip_prefix("overrides/")
            .or_else(|| path.strip_prefix("client-overrides/"))
            .is_some_and(|relative_path| {
                crate::state::content_store::validate_relative(relative_path)
                    .is_ok()
            })
}

async fn extract_zip_entry<R>(
    mut reader: ZipEntryReader<'_, R, WithEntry<'_>>,
    path: &Path,
    semaphore: &crate::util::fetch::IoSemaphore,
    mut progress: Option<&mut ExtractProgressFn<'_>>,
) -> crate::Result<(u64, String)>
where
    R: futures_lite::io::AsyncBufRead + Unpin,
{
    let _permit = semaphore.0.acquire().await?;

    if let Some(parent) = path.parent() {
        io::create_dir_all(parent).await?;
    }

    let parent = path.parent().ok_or_else(|| {
        io::IOError::from(std::io::Error::other(
            "could not get parent directory for temporary file",
        ))
    })?;
    let temp_path = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| io::IOError::with_path(e, parent))?
        .into_temp_path();

    // Only replace the profile file after the ZIP entry has passed its CRC check.
    let expected_crc32 = reader.entry().crc32();
    let mut file = tokio::fs::File::create(&temp_path)
        .await
        .map_err(|e| io::IOError::with_path(e, &temp_path))?;
    let mut hasher = sha1_smol::Sha1::new();
    let mut size = 0;
    let mut buffer = vec![0; 262144];

    loop {
        let bytes_read =
            futures_lite::io::AsyncReadExt::read(&mut reader, &mut buffer)
                .await?;
        if bytes_read == 0 {
            break;
        }

        if size + bytes_read as u64 > crate::util::archive::MAX_ENTRY_BYTES
            || size + bytes_read as u64 > reader.entry().uncompressed_size()
        {
            return Err(crate::state::content_store::input(
                "ZIP entry exceeds its decompression limit",
            ));
        }
        file.write_all(&buffer[..bytes_read])
            .await
            .map_err(|e| io::IOError::with_path(e, &temp_path))?;
        if size + bytes_read as u64 > crate::util::archive::MAX_ENTRY_BYTES
            || size + bytes_read as u64 > reader.entry().uncompressed_size()
        {
            return Err(crate::state::content_store::input(
                "ZIP entry exceeds its decompression limit",
            ));
        }
        hasher.update(&buffer[..bytes_read]);
        size += bytes_read as u64;
        if let Some(progress) = progress.as_mut() {
            progress(bytes_read as u64).await?;
        }
    }

    file.flush()
        .await
        .map_err(|e| io::IOError::with_path(e, &temp_path))?;
    drop(file);

    if reader.compute_hash() != expected_crc32 {
        return Err(async_zip::error::ZipError::CRC32CheckError.into());
    }

    temp_path.persist(path).map_err(|e| {
        let tempfile::PathPersistError { error, .. } = e;
        io::IOError::with_path(error, path)
    })?;

    Ok((size, hasher.digest().to_string()))
}

pub(crate) fn install_zipped_mrpack_files_with_reporter(
    create_pack: CreatePack,
    ignore_lock: bool,
    reason: DownloadReason,
    reporter: InstallProgressReporter,
) -> impl Future<Output = crate::Result<String>> + Send + 'static {
    Box::pin(install_zipped_mrpack_files_with_reporter_inner(
        create_pack,
        ignore_lock,
        reason,
        reporter,
    ))
}

async fn install_zipped_mrpack_files_with_reporter_inner(
    create_pack: CreatePack,
    ignore_lock: bool,
    reason: DownloadReason,
    reporter: InstallProgressReporter,
) -> crate::Result<String> {
    let state = &State::get().await?;

    let file = create_pack.file;
    let description = create_pack.description.clone();
    let icon = create_pack.description.icon;
    let project_id = create_pack.description.project_id;
    let version_id = create_pack.description.version_id;
    let instance_id = create_pack.description.instance_id;
    let mut icon_exists = icon.is_some();
    let source_path = pack_source_path(&file);

    reporter
        .set_context(
            InstallErrorContext::new("read modpack archive")
                .maybe_project_id(project_id.clone())
                .maybe_version_id(version_id.clone())
                .source_path(source_path.clone())
                .build(),
        )
        .await?;
    let mut zip_reader = MrpackZipReader::new(&file).await?;
    let instance_full_path =
        crate::api::instance::get_full_path(&instance_id).await?;
    let modpack_details = InstallPhaseDetails::Modpack {
        project_id: project_id.clone(),
        version_id: version_id.clone(),
        title: description.override_title.clone(),
    };
    reporter
        .update(
            InstallPhaseId::ReadingPackManifest,
            None,
            modpack_details.clone(),
        )
        .await?;
    reporter
        .set_context(
            InstallErrorContext::new("read modpack manifest")
                .maybe_project_id(project_id.clone())
                .maybe_version_id(version_id.clone())
                .source_path(source_path.clone())
                .entry_path(if zip_reader.manifest_index()?.1 {
                    super::orbpack::INDEX_NAME
                } else {
                    "modrinth.index.json"
                })
                .build(),
        )
        .await?;

    let pack = zip_reader.read_manifest().await?;
    if &*pack.game != "minecraft" {
        return Err(crate::ErrorKind::InputError(
            "Pack does not support Minecraft".to_string(),
        )
        .into());
    }

    reporter
        .update(InstallPhaseId::ResolvingPack, None, modpack_details.clone())
        .await?;

    if !icon_exists {
        let icon_entry =
            zip_reader.file().entries().iter().enumerate().find_map(
                |(index, entry)| {
                    matches!(
                        entry.filename().as_str(),
                        Ok("icon.png"
                            | "overrides/icon.png"
                            | "client-overrides/icon.png")
                    )
                    .then_some(index)
                },
            );

        if let Some(icon_entry) = icon_entry {
            let icon_path = instance_full_path.join("icon.png");
            zip_reader
                .extract_entry(
                    icon_entry,
                    &icon_path,
                    &state.io_semaphore,
                    None,
                )
                .await?;
            crate::api::instance::edit_icon(&instance_id, Some(&icon_path))
                .await?;
            icon_exists = true;
        }
    }

    // Cache the modpack file hashes for later filtering of user-added content
    // Includes both manifest file hashes and computed hashes for override files
    if let Some(ref version_id) = version_id {
        let mut file_hashes: Vec<String> = pack
            .files
            .iter()
            .filter_map(|f| f.hashes.get(&PackFileHash::Sha1).cloned())
            .collect();

        // Also hash files from overrides folders (these aren't in modrinth.index.json)
        let override_entries: Vec<usize> = zip_reader
            .file()
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let filename = entry.filename().as_str().ok()?;
                let is_override = (filename.starts_with("overrides/")
                    || filename.starts_with("client-overrides/")
                    || filename.starts_with("server-overrides/"))
                    && !filename.ends_with('/');
                is_override.then_some(index)
            })
            .collect();

        for index in override_entries {
            let (_, hash) = zip_reader.hash_entry(index, None).await?;
            file_hashes.push(hash);
        }

        let project_ids: Vec<String> = pack
            .files
            .iter()
            .filter_map(|f| {
                f.downloads.iter().find_map(|url| {
                    let parts: Vec<&str> = url.split('/').collect();
                    let data_idx = parts.iter().position(|&p| p == "data")?;
                    parts.get(data_idx + 1).map(|s| s.to_string())
                })
            })
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();

        tracing::info!(
            "Caching {} modpack file hashes and {} project IDs for version {}",
            file_hashes.len(),
            project_ids.len(),
            version_id
        );
        CachedEntry::cache_modpack_files(
            version_id,
            file_hashes,
            project_ids,
            &state.pool,
        )
        .await?;
    } else {
        tracing::warn!(
            "No version_id available, skipping modpack file hash caching"
        );
    }

    set_instance_information(
        instance_id.clone(),
        &description,
        &pack.name,
        Some(&pack.version_id),
        &pack.dependencies,
        ignore_lock,
    )
    .await?;

    let metadata =
        crate::api::instance::get(&instance_id)
            .await?
            .ok_or_else(|| {
                crate::ErrorKind::InputError(format!(
                    "Unknown instance {instance_id}"
                ))
            })?;
    let instance_path = metadata.instance.path.clone();
    let download_meta = DownloadMeta {
        reason,
        game_version: metadata.applied_content_set.game_version.clone(),
        loader: metadata.applied_content_set.loader.as_str().to_string(),
        dependent_on: version_id.clone(),
    };

    let num_files = pack.files.len();
    let content_total_bytes = pack
        .files
        .iter()
        .map(|file| file.file_size as u64)
        .sum::<u64>();
    reporter
        .update_with_events(
            InstallPhaseId::DownloadingContent,
            Some(InstallProgress {
                current: 0,
                total: num_files as u64,
                secondary: (content_total_bytes > 0).then_some(
                    InstallProgressSecondary {
                        current: 0,
                        total: content_total_bytes,
                    },
                ),
            }),
            modpack_details.clone(),
            vec![InstallJobEventKind::ContentDownloadStarted {
                files: num_files as u64,
                bytes: (content_total_bytes > 0).then_some(content_total_bytes),
            }],
        )
        .await?;
    let content_progress = Arc::new(AtomicU64::new(0));
    let content_bytes_progress = Arc::new(AtomicU64::new(0));
    let active_download_bytes =
        Arc::new(Mutex::new(HashMap::<String, u64>::new()));
    let file_info_hashes = pack
        .files
        .iter()
        .filter_map(|file| {
            file.hashes.get(&PackFileHash::Sha1).map(String::as_str)
        })
        .collect::<Vec<_>>();
    let file_infos_by_hash = Arc::new(
        CachedEntry::get_file_many(
            &file_info_hashes,
            None,
            &state.pool,
            &state.api_semaphore,
        )
        .await?
        .into_iter()
        .map(|file| (file.hash.clone(), file))
        .collect::<HashMap<_, _>>(),
    );
    let content_context = ModpackContentInstallContext {
        instance_id: instance_id.clone(),
        instance_path: instance_path.clone(),
        instance_full_path: instance_full_path.clone(),
        download_meta,
        pack_version_id: version_id.clone(),
        pack_project_id: project_id.clone(),
        reporter: reporter.clone(),
        modpack_details: modpack_details.clone(),
        content_progress,
        content_bytes_progress,
        active_download_bytes,
        file_infos_by_hash,
        num_files,
        content_total_bytes,
    };
    loading_try_for_each_concurrent(
        futures::stream::iter(pack.files).map(Ok::<PackFile, crate::Error>),
        Some(MODPACK_CONTENT_DOWNLOAD_CONCURRENCY),
        None,
        70.0,
        num_files,
        None,
        |project| {
            let content_context = content_context.clone();
            async move {
                let project_size = project.file_size as u64;
                let project_path = project.path.as_str().to_string();
                let target_path = content_context
                    .instance_full_path
                    .join(project.path.as_str());

                //TODO: Future update: prompt user for optional files in a modpack
                if let Some(env) = project.env.as_ref()
                    && env
                        .get(&EnvType::Client)
                        .is_some_and(|x| x == &SideType::Unsupported)
                {
                    content_context
                        .mark_downloaded(
                            project_size,
                            InstallJobEventKind::ContentFileSkipped {
                                path: project_path,
                                reason: "unsupported on client".to_string(),
                            },
                        )
                        .await?;
                    return Ok(());
                }

                let context =
                    InstallErrorContext::new("download modpack content file")
                        .maybe_project_id(
                            content_context.pack_project_id.clone(),
                        )
                        .maybe_version_id(
                            content_context.pack_version_id.clone(),
                        )
                        .file_path(project_path.clone())
                        .target_path(target_path.display().to_string())
                        .urls(project.downloads.clone())
                        .maybe_expected_hash(
                            project.hashes.get(&PackFileHash::Sha1).cloned(),
                        )
                        .expected_size(project_size)
                        .build();
                content_context
                    .reporter
                    .set_transient_context(context.clone())
                    .await?;

                let progress_key = project_path.clone();
                let progress_context = content_context.clone();
                let min_download_progress_delta =
                    (project_size / 200).max(256 * 1024);
                let mut last_reported_downloaded = 0_u64;
                let mut report_download_progress = move |downloaded: u64,
                                                         _total_size: u64|
                      -> Pin<
                    Box<dyn Future<Output = crate::Result<()>> + Send>,
                > {
                    if downloaded < project_size
                        && downloaded.saturating_sub(last_reported_downloaded)
                            < min_download_progress_delta
                    {
                        return Box::pin(async { Ok(()) });
                    }

                    last_reported_downloaded = downloaded;
                    let progress_context = progress_context.clone();
                    let progress_key = progress_key.clone();
                    Box::pin(async move {
                        let active_bytes = progress_context
                            .update_active_download(progress_key, downloaded)
                            .await;
                        let current_bytes = progress_context
                            .content_bytes_progress
                            .load(Ordering::Relaxed)
                            .saturating_add(active_bytes)
                            .min(progress_context.content_total_bytes);
                        progress_context
                            .reporter
                            .update(
                                InstallPhaseId::DownloadingContent,
                                Some(InstallProgress {
                                    current: progress_context
                                        .content_progress
                                        .load(Ordering::Relaxed),
                                    total: progress_context.num_files as u64,
                                    secondary: (progress_context
                                        .content_total_bytes
                                        > 0)
                                    .then_some(InstallProgressSecondary {
                                        current: current_bytes,
                                        total: progress_context
                                            .content_total_bytes,
                                    }),
                                }),
                                progress_context.modpack_details.clone(),
                            )
                            .await?;
                        Ok(())
                    })
                };
                let progress =
                    &mut report_download_progress as &mut FetchProgressFn<'_>;
                let download_result = if project
                    .hashes
                    .contains_key(&PackFileHash::Sha512)
                    && !project.downloads.iter().any(|url| {
                        crate::orbiont::downloads::is_facade_url(url)
                    }) {
                    fetch_content_file(
                        state,
                        &project
                            .downloads
                            .iter()
                            .map(|x| &**x)
                            .collect::<Vec<&str>>(),
                        project
                            .hashes
                            .get(&PackFileHash::Sha512)
                            .map(String::as_str),
                        Some(project_size),
                        Some(&content_context.download_meta),
                        Some(progress),
                    )
                    .await
                } else {
                    download_sha1_pack_file(
                        &project,
                        &state.fetch_semaphore,
                        &state.pool,
                        Some(&content_context.download_meta),
                        Some(progress),
                        &state.directories.store_staging_dir(),
                        &crate::util::fetch::REQWEST_CLIENT,
                    )
                    .await
                };
                let file = match download_result {
                    Ok(file) => {
                        content_context
                            .remove_active_download(&project_path)
                            .await;
                        file
                    }
                    Err(error) => {
                        content_context
                            .remove_active_download(&project_path)
                            .await;
                        content_context
                            .reporter
                            .persist_failure_context(context)
                            .await;
                        return Err(error);
                    }
                };
                let downloaded_bytes = if file.reused { 0 } else { file.size };

                if crate::state::content_store::is_managed_content_path(
                    &project_path,
                ) {
                    let project_type =
                        ProjectType::get_from_parent_folder(&project_path)
                            .ok_or_else(|| {
                                crate::state::content_store::input(
                                    "Unsupported content path",
                                )
                            })?;
                    let file_info =
                        project.hashes.get(&PackFileHash::Sha1).and_then(
                            |hash| content_context.file_infos_by_hash.get(hash),
                        );
                    let stored_file = file.store_file(state).await?;
                    content_context
                        .reporter
                        .preserve_failure_context(
                            context.clone(),
                            install_stored_file(
                                &content_context.instance_id,
                                InstallContent {
                                    requested_path: &project_path,
                                    stored_file: &stored_file,
                                    project_type,
                                    source_kind: modpack_source_kind(
                                        content_context
                                            .pack_version_id
                                            .as_deref(),
                                    ),
                                    origin: file_info.map(|file| {
                                        ContentOrigin {
                                            project_id: &file.project_id,
                                            version_id: &file.version_id,
                                        }
                                    }),
                                    enabled_override: None,
                                    previous_path: None,
                                },
                                state,
                            )
                            .await,
                        )
                        .await?;
                } else {
                    let destination = state
                        .content_store
                        .instance_path(
                            &content_context.instance_path,
                            &project_path,
                        )
                        .await?;
                    content_context
                        .reporter
                        .preserve_failure_context(
                            context.clone(),
                            file.copy_to(&destination, &state.io_semaphore)
                                .await,
                        )
                        .await?;
                }

                content_context
                    .mark_downloaded(
                        project_size,
                        InstallJobEventKind::ContentFileCompleted {
                            path: project_path,
                            bytes: downloaded_bytes,
                            reused: file.reused,
                        },
                    )
                    .await?;
                Ok(())
            }
        },
    )
    .await?;

    let has_override =
        |path: &str| {
            zip_reader.file().entries().iter().any(|file| {
                file.filename().as_str().unwrap_or_default() == path
            })
        };
    let has_client_options_override =
        has_override("client-overrides/options.txt");
    let has_options_override = has_override("overrides/options.txt");
    let has_client_yosbr_options_override =
        has_override("client-overrides/config/yosbr/options.txt");
    let has_yosbr_options_override =
        has_override("overrides/config/yosbr/options.txt");
    let override_file_entries = zip_reader
        .file()
        .entries()
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let filename = file.filename().as_str().unwrap_or_default();
            let is_override = (filename.starts_with("overrides/")
                || filename.starts_with("client-overrides/"))
                && !filename.ends_with('/');
            let shadowed_game_options = has_client_options_override
                && filename == "overrides/options.txt";
            let shadowed_yosbr_options = has_client_yosbr_options_override
                && filename == "overrides/config/yosbr/options.txt";
            let unsupported_path =
                is_override && !is_supported_override_path(filename);
            if unsupported_path {
                tracing::warn!(
                    "Skipping modpack override with an unsupported path: {filename}"
                );
            }
            (is_override
                && !shadowed_game_options
                && !shadowed_yosbr_options
                && !unsupported_path)
                .then(|| (index, file.clone()))
        })
        .collect::<Vec<_>>();
    let override_total_bytes = override_file_entries
        .iter()
        .map(|(_, file)| file.uncompressed_size())
        .sum::<u64>();
    let has_servers_override = override_file_entries.iter().any(|(_, file)| {
        let filename = file.filename().as_str().unwrap_or_default();
        filename == "overrides/servers.dat"
            || filename == "client-overrides/servers.dat"
    });
    let game_options_override_source = if has_client_options_override {
        Some(GameOptionsPackSource::ClientOverrides)
    } else if has_options_override {
        Some(GameOptionsPackSource::Overrides)
    } else if has_client_yosbr_options_override {
        Some(GameOptionsPackSource::ClientOverridesYosbr)
    } else if has_yosbr_options_override {
        Some(GameOptionsPackSource::OverridesYosbr)
    } else {
        None
    };
    let progress = (override_total_bytes > 0).then_some(InstallProgress {
        current: 0,
        total: override_total_bytes,
        secondary: None,
    });
    reporter
        .update(
            InstallPhaseId::ExtractingOverrides,
            progress,
            modpack_details.clone(),
        )
        .await?;

    let extracted_override_bytes = Arc::new(AtomicU64::new(0));
    let mut last_reported_override_bytes = 0_u64;
    let reporter_for_overrides = reporter.clone();
    let details_for_overrides = modpack_details.clone();
    let mut report_override_progress = |bytes_read: u64| -> Pin<
        Box<dyn Future<Output = crate::Result<()>> + Send>,
    > {
        let current = extracted_override_bytes
            .fetch_add(bytes_read, Ordering::Relaxed)
            + bytes_read;
        let min_delta = (override_total_bytes / 200).max(256 * 1024);
        if current < override_total_bytes
            && current.saturating_sub(last_reported_override_bytes) < min_delta
        {
            return Box::pin(async { Ok(()) });
        }

        last_reported_override_bytes = current;
        let reporter = reporter_for_overrides.clone();
        let details = details_for_overrides.clone();
        Box::pin(async move {
            reporter
                .update(
                    InstallPhaseId::ExtractingOverrides,
                    Some(InstallProgress {
                        current: current.min(override_total_bytes),
                        total: override_total_bytes,
                        secondary: None,
                    }),
                    details,
                )
                .await?;
            Ok(())
        })
    };

    for (index, file) in override_file_entries {
        let relative_override_file_path =
            SafeRelativeUtf8UnixPathBuf::try_from(
                file.filename().as_str().unwrap().to_string(),
            )?;
        let relative_override_file_path = relative_override_file_path
			.strip_prefix("overrides")
			.or_else(|_| relative_override_file_path.strip_prefix("client-overrides"))
            .map_err(|_| {
                crate::Error::from(crate::ErrorKind::OtherError(
                    format!("Failed to strip override prefix from override file path: {relative_override_file_path}")
                ))
            })?;

        let managed = crate::state::content_store::is_managed_content_path(
            relative_override_file_path.as_str(),
        );
        let temporary = if managed {
            let (file, path) = state.content_store.temporary().await?;
            drop(file);
            Some(path)
        } else {
            None
        };
        let path = match &temporary {
            Some(path) => path.to_path_buf(),
            None => {
                state
                    .content_store
                    .instance_path(
                        &instance_path,
                        relative_override_file_path.as_str(),
                    )
                    .await?
            }
        };
        let override_context =
            InstallErrorContext::new("extract modpack override")
                .maybe_project_id(project_id.clone())
                .maybe_version_id(version_id.clone())
                .source_path(source_path.clone())
                .entry_path(file.filename().as_str().unwrap_or_default())
                .target_path(path.display().to_string())
                .build();
        reporter
            .set_transient_context(override_context.clone())
            .await?;
        let extract_result = if override_total_bytes > 0 {
            let progress =
                &mut report_override_progress as &mut ExtractProgressFn<'_>;
            zip_reader
                .extract_entry(
                    index,
                    &path,
                    &state.io_semaphore,
                    Some(progress),
                )
                .await
        } else {
            zip_reader
                .extract_entry(index, &path, &state.io_semaphore, None)
                .await
        };
        let (size, hash) = reporter
            .preserve_failure_context(override_context, extract_result)
            .await?;
        let modified_at_ns =
            crate::state::file_modified_at_ns(&io::metadata(&path).await?)?;

        {
            let _permit = state.install_db_semaphore.acquire().await?;
            let record_context =
                InstallErrorContext::new("record modpack override")
                    .maybe_project_id(project_id.clone())
                    .maybe_version_id(version_id.clone())
                    .source_path(source_path.clone())
                    .entry_path(file.filename().as_str().unwrap_or_default())
                    .target_path(path.display().to_string())
                    .build();
            reporter
                .preserve_failure_context(
                    record_context.clone(),
                    crate::state::cache_file_hash_metadata(
                        &instance_path,
                        relative_override_file_path.as_str(),
                        size,
                        modified_at_ns,
                        hash.clone(),
                        ProjectType::get_from_parent_folder(
                            relative_override_file_path.as_str(),
                        ),
                        None,
                        &state.pool,
                    )
                    .await,
                )
                .await?;

            if managed
                && let Some(project_type) = ProjectType::get_from_parent_folder(
                    relative_override_file_path.as_str(),
                )
            {
                let stored_file = state.content_store.store_file(&path).await?;
                reporter
                    .preserve_failure_context(
                        record_context,
                        install_stored_file(
                            &instance_id,
                            InstallContent {
                                requested_path: relative_override_file_path
                                    .as_str(),
                                stored_file: &stored_file,
                                project_type,
                                source_kind: modpack_source_kind(
                                    version_id.as_deref(),
                                ),
                                origin: None,
                                enabled_override: None,
                                previous_path: None,
                            },
                            state,
                        )
                        .await,
                    )
                    .await?;
            }
        }
    }

    if has_servers_override {
        crate::api::instance::synced_servers::capture_modpack_servers(
            &instance_id,
        )
        .await?;
    } else {
        crate::api::instance::synced_servers::clear_modpack_servers(
            &instance_id,
        )
        .await?;
    }
    if let Err(error) = crate::api::instance::capture_game_options_pack_base(
        &instance_id,
        game_options_override_source,
    )
    .await
    {
        tracing::warn!(
            "The modpack was installed, but its options.txt could not be captured for game-settings sync: {error}"
        );
    }
    crate::api::instance::reconcile_instance_after_pack_update(&instance_id)
        .await?;

    // If the icon doesn't exist, we expect icon.png to be a potential icon.
    // If it doesn't exist, and an override to icon.png exists, cache and use that
    let potential_icon = instance_full_path.join("icon.png");
    if !icon_exists && potential_icon.exists() {
        crate::api::instance::edit_icon(&instance_id, Some(&potential_icon))
            .await?;
    }

    if let Some(reference) = &pack.optifine {
        reference.check_compatibility(
            &metadata.applied_content_set.game_version,
            metadata.applied_content_set.loader,
        )?;
        crate::optifine::require_cached(reference).await?;
    }
    crate::optifine::write_reference(
        &instance_full_path,
        pack.optifine.as_ref(),
    )
    .await?;
    crate::launcher::install_minecraft_for_instance_id_with_reporter(
        &instance_id,
        false,
        Some(reporter.clone()),
    )
    .await?;
    reporter.clear_context().await?;

    Ok::<String, crate::Error>(instance_id.clone())
}

fn pack_source_path(file: &CreatePackFile) -> String {
    match file {
        CreatePackFile::Bytes(_) => "downloaded mrpack bytes".to_string(),
        CreatePackFile::Downloaded(_) => "downloaded mrpack file".to_string(),
        CreatePackFile::Path(path) => path.display().to_string(),
    }
}

fn modpack_source_kind(version_id: Option<&str>) -> ContentSourceKind {
    if version_id.is_some() {
        ContentSourceKind::ModrinthModpack
    } else {
        ContentSourceKind::ImportedModpack
    }
}

/// Instance-relative paths installing or removing this pack can write: its
/// manifest files, its overrides and the instance icon.
pub(crate) async fn mrpack_instance_paths(
    mrpack_file: &CreatePackFile,
) -> crate::Result<Vec<String>> {
    let mut zip_reader = MrpackZipReader::new(mrpack_file).await?;
    let pack: PackFormat = zip_reader.read_manifest().await?;

    let mut paths = vec!["icon.png".to_string()];
    paths.extend(pack.files.iter().filter_map(|file| {
        let path = file.path.as_str();
        crate::state::content_store::validate_relative(path)
            .is_ok()
            .then(|| path.to_string())
    }));
    for entry in zip_reader.file().entries() {
        let Ok(filename) = entry.filename().as_str() else {
            continue;
        };
        if filename.ends_with('/') {
            continue;
        }
        let Some(relative) = filename
            .strip_prefix("overrides/")
            .or_else(|| filename.strip_prefix("client-overrides/"))
        else {
            continue;
        };
        if let Ok(relative) =
            SafeRelativeUtf8UnixPathBuf::try_from(relative.to_string())
            && crate::state::content_store::validate_relative(relative.as_str())
                .is_ok()
        {
            paths.push(relative.to_string());
        }
    }

    Ok(paths)
}

#[tracing::instrument(skip(mrpack_file))]

pub async fn remove_all_related_files(
    instance_id: String,
    mrpack_file: CreatePackFile,
) -> crate::Result<()> {
    // Updates can remove files from a locally imported or downloaded pack, so share the same reader path.
    let mut zip_reader = MrpackZipReader::new(&mrpack_file).await?;

    let pack = zip_reader.read_manifest().await?;

    if &*pack.game != "minecraft" {
        return Err(crate::ErrorKind::InputError(
            "Pack does not support Minecraft".to_string(),
        )
        .into());
    }

    crate::api::instance::edit(
        &instance_id,
        EditInstance {
            install_stage: Some(InstanceInstallStage::PackInstalling),
            ..EditInstance::default()
        },
    )
    .await?;

    // First, remove all modrinth projects by their version hashes
    // Remove all modrinth projects by their version hashes
    // We need to do a fetch to get the project ids from Modrinth
    let state = State::get().await?;
    let metadata =
        crate::api::instance::get(&instance_id)
            .await?
            .ok_or_else(|| {
                crate::ErrorKind::InputError(format!(
                    "Unknown instance {instance_id}"
                ))
            })?;
    let instance_full_path =
        crate::api::instance::get_full_path(&instance_id).await?;
    let all_hashes = pack
        .files
        .iter()
        .filter_map(|f| Some(f.hashes.get(&PackFileHash::Sha1)?.clone()))
        .collect::<Vec<_>>();

    // First, get project info by hash
    let file_infos = CachedEntry::get_file_many(
        &all_hashes.iter().map(|x| &**x).collect::<Vec<_>>(),
        None,
        &state.pool,
        &state.api_semaphore,
    )
    .await?;

    let to_remove = file_infos
        .into_iter()
        .map(|p| p.project_id)
        .collect::<Vec<_>>();

    for file in crate::state::instances::commands::list_project_files(
        &metadata.instance.id,
        &state,
    )
    .await?
    {
        if let Some(project_id) = &file.project_id
            && to_remove.contains(project_id)
        {
            crate::state::instances::commands::remove_project(
                &metadata.instance.id,
                &file.relative_path,
                &state,
            )
            .await?;
        }
    }

    // Iterate over all Modrinth project file paths in the json, and remove them
    // (There should be few, but this removes any files the .mrpack intended as Modrinth projects but were unrecognized)
    for file in pack.files {
        if crate::state::content_store::is_managed_content_path(
            file.path.as_str(),
        ) {
            crate::state::instances::commands::remove_project(
                &instance_id,
                file.path.as_str(),
                &state,
            )
            .await?;
            continue;
        }
        match io::remove_file(instance_full_path.join(file.path.as_str())).await
        {
            Ok(_) => (),
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }

    // Iterate over each 'overrides' file and remove it
    let override_file_entries =
        zip_reader.file().entries().iter().filter(|file| {
            let filename = file.filename().as_str().unwrap_or_default();
            (filename.starts_with("overrides/")
                || filename.starts_with("client-overrides/"))
                && !filename.ends_with('/')
                && is_supported_override_path(filename)
        });

    for file in override_file_entries {
        let relative_override_file_path =
            SafeRelativeUtf8UnixPathBuf::try_from(
                file.filename().as_str().unwrap().to_string(),
            )?;
        let relative_override_file_path = relative_override_file_path
            .strip_prefix("overrides")
            .or_else(|_| relative_override_file_path.strip_prefix("client-overrides"))
            .map_err(|_| {
                crate::Error::from(crate::ErrorKind::OtherError(
                    format!("Failed to strip override prefix from override file path: {relative_override_file_path}")
				))
			})?;
        if relative_override_file_path.as_str() == "options.txt" {
            continue;
        }
        if crate::state::content_store::is_managed_content_path(
            relative_override_file_path.as_str(),
        ) {
            crate::state::instances::commands::remove_project(
                &instance_id,
                relative_override_file_path.as_str(),
                &state,
            )
            .await?;
            continue;
        }

        // Remove this file if a corresponding one exists in the filesystem
        match io::remove_file(
            instance_full_path.join(relative_override_file_path.as_str()),
        )
        .await
        {
            Ok(_) => (),
            Err(err) if err.kind() == ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }

    Ok(())
}

#[cfg(test)]
mod orbpack_tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn oversized_manifest_rejected_before_decompression() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("oversized.mrpack");
        let mut zip =
            zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        zip.start_file(
            "modrinth.index.json",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated),
        )
        .unwrap();
        let block = vec![b' '; 64 * 1024].into_boxed_slice();
        for _ in 0..128 {
            zip.write_all(&block).unwrap();
        }
        zip.write_all(b" ").unwrap();
        zip.finish().unwrap();
        let mut reader = MrpackZipReader::new(&CreatePackFile::Path(path))
            .await
            .unwrap();
        assert!(
            reader
                .read_manifest()
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("size limit")
        );
    }
    #[tokio::test]
    async fn curseforge_sha1_files_are_verified_and_staged_with_sha512() {
        crate::install_crypto_provider();
        use sha2::{Digest, Sha512};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let content = b"required CurseForge mod";
        let altered = b"tampered CurseForge mod";
        assert_eq!(content.len(), altered.len());
        let listener =
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mod.jar", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for body in [content, altered, altered, altered] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 2048];
                let mut headers = Vec::new();
                while !headers.windows(4).any(|value| value == b"\r\n\r\n") {
                    let amount = socket.read(&mut request).await.unwrap();
                    assert!(amount > 0, "request closed before HTTP headers");
                    headers.extend_from_slice(&request[..amount]);
                    assert!(headers.len() <= 16 * 1024);
                }
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                socket.write_all(body).await.unwrap();
            }
        });
        // This is the same SHA-1-only shape emitted by the CurseForge converter.
        let mut project: PackFile = serde_json::from_value(serde_json::json!({
            "path": "mods/required.jar",
            "hashes": { "sha1": sha1_smol::Sha1::from(content.as_slice()).digest().to_string().to_ascii_uppercase() },
            "downloads": [url],
            "fileSize": content.len(),
        }))
        .unwrap();
        assert!(!project.hashes.contains_key(&PackFileHash::Sha512));
        let pool = sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let semaphore =
            crate::util::fetch::FetchSemaphore(tokio::sync::Semaphore::new(1));
        let staging = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let downloaded = download_sha1_pack_file(
            &project,
            &semaphore,
            &pool,
            None,
            None,
            staging.path(),
            &client,
        )
        .await
        .unwrap();
        assert_eq!(tokio::fs::read(downloaded.path()).await.unwrap(), content);
        assert_eq!(downloaded.sha512, format!("{:x}", Sha512::digest(content)));
        project.hashes.insert(PackFileHash::Sha512, "0".repeat(128));
        assert!(verify_declared_sha512(&project, &downloaded).is_err());
        project
            .hashes
            .insert(PackFileHash::Sha512, downloaded.sha512.clone());
        assert!(verify_declared_sha512(&project, &downloaded).is_ok());
        project.hashes.remove(&PackFileHash::Sha512);
        let staged = downloaded.into_staged().unwrap();
        assert_eq!(staged.path.parent(), Some(staging.path()));
        drop(staged);

        let error = download_sha1_pack_file(
            &project,
            &semaphore,
            &pool,
            None,
            None,
            staging.path(),
            &client,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error.raw.as_ref(),
            crate::ErrorKind::HashError(_, _)
        ));
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

        project.hashes.clear();
        assert!(
            download_sha1_pack_file(
                &project,
                &semaphore,
                &pool,
                None,
                None,
                staging.path(),
                &client,
            )
            .await
            .is_err()
        );
        project.hashes.insert(PackFileHash::Sha1, "invalid".into());
        assert!(
            download_sha1_pack_file(
                &project,
                &semaphore,
                &pool,
                None,
                None,
                staging.path(),
                &client,
            )
            .await
            .is_err()
        );
    }

    fn archive(manifests: &[(&str, &str)]) -> CreatePackFile {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in manifests {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        zip.start_file(
            "overrides/config/settings.txt",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"settings").unwrap();
        CreatePackFile::Bytes(bytes::Bytes::from(
            zip.finish().unwrap().into_inner(),
        ))
    }

    #[tokio::test]
    async fn native_reader_accepts_orbpack_and_preserves_mrpack_imports() {
        let orb = r#"{"format":"orbiont","formatVersion":1,"name":"Orb pack","version":"2.0","description":"Description","gameVersion":"1.21.1","loader":"fabric","loaderVersion":"0.16.0"}"#;
        let mr = r#"{"game":"minecraft","formatVersion":1,"versionId":"1.0","name":"MR pack","files":[],"dependencies":{"minecraft":"1.21.1"}}"#;
        for (index, manifest, expected_name) in [
            (super::super::orbpack::INDEX_NAME, orb, "Orb pack"),
            ("modrinth.index.json", mr, "MR pack"),
        ] {
            let file = archive(&[(index, manifest)]);
            let mut reader = MrpackZipReader::new(&file).await.unwrap();
            let pack = reader.read_manifest().await.unwrap();
            assert_eq!(pack.name, expected_name);
            assert_eq!(
                pack.dependencies
                    [&crate::pack::install_from::PackDependency::Minecraft],
                "1.21.1"
            );
            assert_eq!(
                reader.read_entry_to_string(1).await.unwrap(),
                "settings"
            );
        }
        let file = archive(&[
            (super::super::orbpack::INDEX_NAME, orb),
            ("modrinth.index.json", mr),
        ]);
        assert!(
            MrpackZipReader::new(&file)
                .await
                .unwrap()
                .read_manifest()
                .await
                .is_err()
        );
        let invalid = orb.replace("\"formatVersion\":1", "\"formatVersion\":2");
        let file = archive(&[(super::super::orbpack::INDEX_NAME, &invalid)]);
        assert!(
            MrpackZipReader::new(&file)
                .await
                .unwrap()
                .read_manifest()
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn mrpack_instance_paths_include_manifest_overrides_and_icon() {
        let mr = r#"{"game":"minecraft","formatVersion":1,"versionId":"1.0","name":"MR pack","files":[],"dependencies":{"minecraft":"1.21.1"}}"#;
        let file = archive(&[("modrinth.index.json", mr)]);
        let paths = mrpack_instance_paths(&file).await.unwrap();
        assert!(paths.iter().any(|path| path == "icon.png"));
        assert!(paths.iter().any(|path| path == "config/settings.txt"));
    }

    #[test]
    fn rejects_override_paths_that_cannot_be_installed() {
        for path in [
            "overrides/config/example.toml",
            "client-overrides/options.txt",
            "overrides/.cache/resourcefullib/README.txt",
        ] {
            assert!(is_supported_override_path(path), "{path}");
        }
        for path in [
            "overrides/CON.txt",
            "client-overrides/config/aux.json",
            "overrides/config/trailing.",
            "overrides/config/trailing ",
            "overrides/config/a:b.txt",
            "overrides/config\\example.toml",
            "overrides/../escape.txt",
        ] {
            assert!(!is_supported_override_path(path), "{path}");
        }
    }
}
