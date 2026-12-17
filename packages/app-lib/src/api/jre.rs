//! Authentication flow interface
use crate::event::emit::{emit_loading, init_loading};
use crate::install::{
    InstallErrorContext, InstallJavaStep, InstallPhaseDetails, InstallPhaseId,
    InstallProgress, InstallProgressReporter,
};
use crate::state::JavaVersion;
use crate::util::fetch::{
    FetchProgressFn, fetch_advanced, fetch_advanced_with_progress, fetch_json,
};
use bytes::Bytes;
use dashmap::DashMap;
use reqwest::Method;
use serde::Deserialize;
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use sysinfo::{MemoryRefreshKind, RefreshKind};

use crate::util::io;
use crate::util::jre::extract_java_version;
use crate::{
    ErrorKind, LoadingBarType, State,
    util::jre::{self},
};

pub async fn get_java_versions() -> crate::Result<DashMap<u32, JavaVersion>> {
    let state = State::get().await?;

    JavaVersion::get_all(&state.pool).await
}

pub async fn set_java_version(java_version: JavaVersion) -> crate::Result<()> {
    let state = State::get().await?;
    let _runtime_lease = state.content_store.runtime_cache_lock.read().await;
    java_version.upsert(&state.pool).await?;
    Ok(())
}

// Searches for jres on the system given a java version (ex: 1.8, 1.17, 1.18)
// Allow higher allows for versions higher than the given version to be returned ('at least')
pub async fn find_filtered_jres(
    java_version: Option<u32>,
) -> crate::Result<Vec<JavaVersion>> {
    let jres = jre::get_all_jre().await?;

    // Filter out JREs that are not 1.17 or higher
    Ok(if let Some(java_version) = java_version {
        jres.into_iter()
            .filter(|jre| {
                let jre_version = extract_java_version(&jre.version);
                if let Ok(jre_version) = jre_version {
                    jre_version == java_version
                } else {
                    false
                }
            })
            .collect()
    } else {
        jres
    })
}

pub async fn auto_install_java(java_version: u32) -> crate::Result<PathBuf> {
    auto_install_java_with_loading(java_version, true).await
}

pub async fn auto_install_java_with_loading(
    java_version: u32,
    show_loading: bool,
) -> crate::Result<PathBuf> {
    auto_install_java_inner(java_version, show_loading, None).await
}

pub async fn auto_install_java_with_reporter(
    java_version: u32,
    reporter: InstallProgressReporter,
) -> crate::Result<PathBuf> {
    auto_install_java_inner(java_version, false, Some(reporter)).await
}

const JAVA_INSTALL_STEPS: u64 = 4;
const JAVA_DOWNLOAD_PROGRESS_MIN_BYTES: u64 = 256 * 1024;

async fn update_java_install_progress(
    reporter: Option<&InstallProgressReporter>,
    java_version: u32,
    step: InstallJavaStep,
    progress: Option<InstallProgress>,
) -> crate::Result<()> {
    if let Some(reporter) = reporter {
        reporter
            .update(
                InstallPhaseId::PreparingJava,
                progress,
                InstallPhaseDetails::Java {
                    major_version: java_version,
                    step,
                },
            )
            .await?;
    }

    Ok(())
}

fn java_step_progress(current: u64) -> InstallProgress {
    InstallProgress {
        current,
        total: JAVA_INSTALL_STEPS,
        secondary: None,
    }
}

fn java_archive_type(os: &str) -> &'static str {
    if os == "linux" { "tar.gz" } else { "zip" }
}

fn java_input_error(message: impl Into<String>) -> crate::Error {
    ErrorKind::InputError(message.into()).into()
}

static JAVA_INSTALL_LOCK: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

const INCOMPLETE_INSTALL_MARKER: &str = ".orbiont-incomplete";

#[cfg(any(not(target_os = "macos"), test))]
fn java_executable(install_dir: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        install_dir
            .join("Contents")
            .join("Home")
            .join("bin")
            .join("java")
    }

    #[cfg(not(target_os = "macos"))]
    {
        install_dir.join("bin").join(jre::JAVA_BIN)
    }
}

/// Resolves Java within an extracted macOS package.
///
/// Most Azul packages place `Contents/Home/bin/java` directly inside the package directory,
/// while Java 16 and 18 nest it inside a bundle such as `zulu-16.jre/Contents/Home/bin/java`.
/// Prefers the direct layout, otherwise requires exactly one matching `.jre` bundle.
#[cfg(any(target_os = "macos", test))]
fn macos_java_executable(install_dir: &Path) -> crate::Result<PathBuf> {
    let direct = install_dir.join("Contents/Home/bin/java");
    if direct.is_file() {
        return Ok(direct);
    }

    let entries = std::fs::read_dir(install_dir)
        .map_err(|err| io::IOError::with_path(err, install_dir))?;
    let mut candidate = None;
    for entry in entries {
        let entry =
            entry.map_err(|err| io::IOError::with_path(err, install_dir))?;
        let bundle = entry.path();
        if bundle
            .extension()
            .is_some_and(|extension| extension == "jre")
            && bundle.is_dir()
        {
            let java = bundle.join("Contents/Home/bin/java");
            if java.is_file() {
                if candidate.is_some() {
                    return Err(java_input_error(
                        "Java archive contains multiple Java runtime bundles",
                    ));
                }
                candidate = Some(java);
            }
        }
    }
    candidate.ok_or_else(|| {
        java_input_error(
            "Java archive does not contain the expected executable",
        )
    })
}

/// Extracts a Java archive into place unless a complete, working copy of the
/// same package is already installed.
///
/// A marker file inside the package directory flags an extraction in progress,
/// so an install interrupted by a crash or a full disk is never reused.
async fn install_java_archive(
    file: Bytes,
    archive_type: &'static str,
    directory_name: &str,
    java_versions_dir: &Path,
) -> crate::Result<PathBuf> {
    io::create_dir_all(java_versions_dir).await?;
    let install_dir = java_versions_dir.join(directory_name);
    let marker = install_dir.join(INCOMPLETE_INSTALL_MARKER);
    let _install_guard = JAVA_INSTALL_LOCK.lock().await;
    if !marker.exists()
        && let Ok(java_path) = installed_java_executable(&install_dir)
        && jre::check_java_at_filepath(&java_path).await.is_ok()
    {
        return Ok(java_path);
    }
    if install_dir.exists() {
        io::remove_dir_all(&install_dir).await?;
    }

    io::create_dir_all(&install_dir).await?;
    io::write(&marker, b"").await?;
    let result = extract_java_archive(
        file,
        archive_type,
        directory_name,
        java_versions_dir,
        &install_dir,
    )
    .await;
    match result {
        Ok(java_path) => {
            io::remove_file(&marker).await?;
            Ok(java_path)
        }
        Err(err) => {
            if let Err(cleanup_err) = io::remove_dir_all(&install_dir).await {
                tracing::warn!(
                    "Failed to remove incomplete Java install at {}: {cleanup_err}",
                    install_dir.display()
                );
            }
            Err(err)
        }
    }
}

/// Extracts a Java archive into `java_versions_dir`, after checking that every
/// entry lies inside `directory_name` so no other installed package is touched.
async fn extract_java_archive(
    file: Bytes,
    archive_type: &'static str,
    directory_name: &str,
    java_versions_dir: &Path,
    install_dir: &Path,
) -> crate::Result<PathBuf> {
    let target = java_versions_dir.to_path_buf();
    let directory_name = directory_name.to_string();
    tokio::task::spawn_blocking(move || {
        if archive_type == "tar.gz" {
            extract_tar_gz(file.as_ref(), &target, &directory_name)
        } else {
            let mut archive = zip::ZipArchive::new(std::io::Cursor::new(file))
                .map_err(|error| {
                    java_input_error(format!(
                        "Failed to read java zip: {error}"
                    ))
                })?;
            for index in 0..archive.len() {
                let entry = archive.by_index_raw(index).map_err(|error| {
                    java_input_error(format!(
                        "Failed to read java zip: {error}"
                    ))
                })?;
                let path = entry.enclosed_name().ok_or_else(|| {
                    java_input_error(
                        "Java archive contains an entry with an unsafe path",
                    )
                })?;
                ensure_entry_in_package(&path, &directory_name)?;
            }
            archive.extract(&target).map_err(|error| {
                java_input_error(format!("Failed to extract java zip: {error}"))
            })?;
            Ok(())
        }
    })
    .await??;

    installed_java_executable(install_dir)
}

fn extract_tar_gz(
    compressed: &[u8],
    target: &Path,
    directory_name: &str,
) -> crate::Result<()> {
    visit_tar_gz(compressed, |entry, _| {
        ensure_entry_in_package(&entry.path, directory_name)?;
        match entry.entry_type {
            b'2' => {
                let link = entry.link_name.as_ref().ok_or_else(|| {
                    java_input_error(format!(
                        "Java archive symlink {} has no target",
                        entry.path.display()
                    ))
                })?;
                validate_symlink_target(&entry.path, link, directory_name)?;
            }
            b'1' => {
                let link = entry.link_name.as_ref().ok_or_else(|| {
                    java_input_error(format!(
                        "Java archive hard link {} has no target",
                        entry.path.display()
                    ))
                })?;
                ensure_entry_in_package(link, directory_name)?;
            }
            _ => {}
        }
        Ok(())
    })?;
    visit_tar_gz(compressed, |entry, data| {
        extract_tar_entry(entry, data, target, directory_name)
    })
}

struct TarEntry {
    path: PathBuf,
    link_name: Option<PathBuf>,
    size: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: u32,
    entry_type: u8,
}

fn tar_read_error(error: std::io::Error) -> crate::Error {
    java_input_error(format!("Failed to read java tar.gz: {error}"))
}

fn read_tar_block<R: Read>(
    reader: &mut R,
    block: &mut [u8; 512],
) -> std::io::Result<bool> {
    let mut read = 0;
    while read < block.len() {
        match reader.read(&mut block[read..]) {
            Ok(0) if read == 0 => return Ok(false),
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated tar archive",
                ));
            }
            Ok(bytes) => read += bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

fn skip_tar_padding<R: Read>(reader: &mut R, size: u64) -> std::io::Result<()> {
    let padding = (512 - (size % 512)) % 512;
    if padding != 0 {
        let mut buffer = [0_u8; 512];
        reader.read_exact(&mut buffer[..padding as usize])?;
    }
    Ok(())
}

fn read_tar_metadata<R: Read>(
    reader: &mut R,
    size: u64,
) -> std::io::Result<Vec<u8>> {
    if size > 8 * 1024 * 1024 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Java archive metadata is too large",
        ));
    }
    let mut data = vec![0_u8; size as usize];
    reader.read_exact(&mut data)?;
    skip_tar_padding(reader, size)?;
    Ok(data)
}

fn parse_tar_number(field: &[u8]) -> Option<u64> {
    if field.is_empty() {
        return Some(0);
    }
    if field[0] & 0x80 != 0 {
        let mut value = u64::from(field[0] & 0x7f);
        for byte in &field[1..] {
            value = value.checked_mul(256)?.checked_add(u64::from(*byte))?;
        }
        return Some(value);
    }
    let mut value = 0_u64;
    let mut seen = false;
    for byte in field {
        match *byte {
            b' ' | 0 => {
                if seen {
                    break;
                }
            }
            b'0'..=b'7' => {
                seen = true;
                value = value
                    .checked_mul(8)?
                    .checked_add(u64::from(*byte - b'0'))?;
            }
            _ => return None,
        }
    }
    Some(value)
}

fn tar_field_bytes(field: &[u8]) -> Vec<u8> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    let mut bytes = &field[..end];
    while let Some((last, rest)) = bytes.split_last() {
        if *last == b' ' || *last == b'\n' {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes.to_vec()
}

fn decode_tar_long(data: &[u8]) -> PathBuf {
    let end = data
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(data.len());
    PathBuf::from(String::from_utf8_lossy(&data[..end]).into_owned())
}

fn parse_pax_header(
    data: &[u8],
    path: &mut Option<PathBuf>,
    link: &mut Option<PathBuf>,
    size: &mut Option<u64>,
) -> crate::Result<()> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|byte| *byte == b' ') else {
            return Err(java_input_error("Invalid Java tar.gz pax header"));
        };
        let length = std::str::from_utf8(&rest[..space])
            .ok()
            .and_then(|length| length.parse::<usize>().ok())
            .filter(|length| *length > space + 1 && *length <= rest.len())
            .ok_or_else(|| {
                java_input_error("Invalid Java tar.gz pax header")
            })?;
        let record = &rest[space + 1..length];
        let record = if record.last() == Some(&b'\n') {
            &record[..record.len() - 1]
        } else {
            record
        };
        if let Some(equal) = record.iter().position(|byte| *byte == b'=') {
            let key = &record[..equal];
            let value = &record[equal + 1..];
            match key {
                b"path" => {
                    *path = Some(PathBuf::from(
                        String::from_utf8_lossy(value).into_owned(),
                    ));
                }
                b"linkpath" => {
                    *link = Some(PathBuf::from(
                        String::from_utf8_lossy(value).into_owned(),
                    ));
                }
                b"size" => {
                    let parsed = std::str::from_utf8(value)
                        .ok()
                        .and_then(|value| value.parse::<u64>().ok())
                        .ok_or_else(|| {
                            java_input_error("Invalid Java tar.gz pax size")
                        })?;
                    *size = Some(parsed);
                }
                _ => {}
            }
        }
        rest = &rest[length..];
    }
    Ok(())
}

fn visit_tar_gz(
    compressed: &[u8],
    mut visit: impl FnMut(&TarEntry, &mut dyn Read) -> crate::Result<()>,
) -> crate::Result<()> {
    let decoder = flate2::read::GzDecoder::new(compressed);
    let mut reader = std::io::BufReader::new(decoder);
    let mut pending_path: Option<PathBuf> = None;
    let mut pending_link: Option<PathBuf> = None;
    let mut pending_size: Option<u64> = None;
    let mut pending_long_name: Option<Vec<u8>> = None;
    let mut pending_long_link: Option<Vec<u8>> = None;
    loop {
        let mut header = [0_u8; 512];
        if !read_tar_block(&mut reader, &mut header).map_err(tar_read_error)? {
            break;
        }
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let expected_checksum = parse_tar_number(&header[148..156])
            .ok_or_else(|| {
                java_input_error("Invalid Java tar.gz header checksum")
            })?;
        let calculated_checksum = header
            .iter()
            .enumerate()
            .map(|(index, byte)| {
                if (148..156).contains(&index) {
                    u64::from(b' ')
                } else {
                    u64::from(*byte)
                }
            })
            .sum::<u64>();
        if calculated_checksum != expected_checksum {
            return Err(java_input_error(
                "Invalid Java tar.gz header checksum",
            ));
        }
        let entry_type = header[156];
        let raw_size =
            parse_tar_number(&header[124..136]).ok_or_else(|| {
                java_input_error("Invalid Java tar.gz entry size")
            })?;
        if matches!(entry_type, b'x' | b'g' | b'L' | b'K') {
            let data = read_tar_metadata(&mut reader, raw_size)
                .map_err(tar_read_error)?;
            match entry_type {
                b'x' => parse_pax_header(
                    &data,
                    &mut pending_path,
                    &mut pending_link,
                    &mut pending_size,
                )?,
                b'g' => {}
                b'L' => pending_long_name = Some(data),
                b'K' => pending_long_link = Some(data),
                _ => {}
            }
            continue;
        }
        let header_name = tar_field_bytes(&header[0..100]);
        let header_prefix = if &header[257..263] == b"ustar\0".as_slice() {
            tar_field_bytes(&header[345..500])
        } else {
            Vec::new()
        };
        let header_link = tar_field_bytes(&header[157..257]);
        let mode =
            u32::try_from(parse_tar_number(&header[100..108]).unwrap_or(0o644))
                .unwrap_or(0o644);
        let pax_path = pending_path.take();
        let pax_link = pending_link.take();
        let pax_size = pending_size.take();
        let long_name = pending_long_name.take();
        let long_link = pending_long_link.take();
        let path = pax_path
            .or_else(|| long_name.map(|data| decode_tar_long(&data)))
            .unwrap_or_else(|| {
                let name = String::from_utf8_lossy(&header_name).into_owned();
                if header_prefix.is_empty() {
                    PathBuf::from(name)
                } else {
                    PathBuf::from(format!(
                        "{}/{}",
                        String::from_utf8_lossy(&header_prefix),
                        name
                    ))
                }
            });
        let link_name = pax_link
            .or_else(|| long_link.map(|data| decode_tar_long(&data)))
            .or_else(|| {
                if header_link.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(
                        String::from_utf8_lossy(&header_link).into_owned(),
                    ))
                }
            });
        let size = pax_size.unwrap_or(raw_size);
        let entry = TarEntry {
            path,
            link_name,
            size,
            mode,
            entry_type,
        };
        {
            let mut data = (&mut reader).take(size);
            visit(&entry, &mut data)?;
            let mut sink = std::io::sink();
            std::io::copy(&mut data, &mut sink).map_err(tar_read_error)?;
        }
        skip_tar_padding(&mut reader, size).map_err(tar_read_error)?;
    }
    Ok(())
}

fn ensure_entry_in_package(
    path: &Path,
    directory_name: &str,
) -> crate::Result<()> {
    let mut components = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir));
    match components.next() {
        None => return Ok(()),
        Some(Component::Normal(first)) if first == directory_name => {}
        _ => {
            return Err(java_input_error(format!(
                "Java archive entry {} is outside the {directory_name} package",
                path.display()
            )));
        }
    }
    if components.any(|component| !matches!(component, Component::Normal(_))) {
        return Err(java_input_error(format!(
            "Java archive entry {} is outside the {directory_name} package",
            path.display()
        )));
    }
    Ok(())
}

fn validate_symlink_target(
    entry_path: &Path,
    link_name: &Path,
    directory_name: &str,
) -> crate::Result<()> {
    let mut resolved: Vec<std::ffi::OsString> = entry_path
        .parent()
        .into_iter()
        .flat_map(|parent| parent.components())
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect();
    for component in link_name.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => {
                resolved.push(name.to_os_string());
            }
            Component::ParentDir => {
                if resolved.len() <= 1 {
                    return Err(java_input_error(format!(
                        "Java archive symlink {} points outside the {directory_name} package",
                        entry_path.display()
                    )));
                }
                resolved.pop();
            }
            _ => {
                return Err(java_input_error(format!(
                    "Java archive symlink {} has an unsafe target {}",
                    entry_path.display(),
                    link_name.display()
                )));
            }
        }
    }
    if resolved.is_empty()
        || resolved[0].as_os_str() != std::ffi::OsStr::new(directory_name)
    {
        return Err(java_input_error(format!(
            "Java archive symlink {} points outside the {directory_name} package",
            entry_path.display()
        )));
    }
    Ok(())
}

fn ensure_no_symlink_components(
    target: &Path,
    path: &Path,
) -> crate::Result<()> {
    let mut current = target.to_path_buf();
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        current.push(name);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(java_input_error(format!(
                    "Java archive entry {} conflicts with a symbolic link",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(error) => {
                return Err(io::IOError::with_path(error, &current).into());
            }
        }
    }
    Ok(())
}

fn extract_tar_entry(
    entry: &TarEntry,
    data: &mut dyn Read,
    target: &Path,
    directory_name: &str,
) -> crate::Result<()> {
    ensure_entry_in_package(&entry.path, directory_name)?;
    ensure_no_symlink_components(target, &entry.path)?;
    let destination = target.join(&entry.path);
    match entry.entry_type {
        b'\0' | b'0' => {
            let Some(parent) = destination.parent() else {
                return Err(java_input_error(
                    "Invalid Java archive entry path",
                ));
            };
            std::fs::create_dir_all(parent)
                .map_err(|error| io::IOError::with_path(error, parent))?;
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&destination)
                .map_err(|error| io::IOError::with_path(error, &destination))?;
            let copied = std::io::copy(data, &mut output)
                .map_err(|error| io::IOError::with_path(error, &destination))?;
            if copied != entry.size {
                return Err(java_input_error(format!(
                    "Truncated Java archive entry {}",
                    entry.path.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    &destination,
                    std::fs::Permissions::from_mode(entry.mode & 0o777),
                )
                .map_err(|error| io::IOError::with_path(error, &destination))?;
            }
        }
        b'5' => {
            std::fs::create_dir_all(&destination)
                .map_err(|error| io::IOError::with_path(error, &destination))?;
        }
        b'2' => {
            let Some(link_name) = entry.link_name.as_ref() else {
                return Err(java_input_error(format!(
                    "Java archive symlink {} has no target",
                    entry.path.display()
                )));
            };
            validate_symlink_target(&entry.path, link_name, directory_name)?;
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| io::IOError::with_path(error, parent))?;
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(link_name, &destination).map_err(
                    |error| io::IOError::with_path(error, &destination),
                )?;
            }
            #[cfg(not(unix))]
            {
                let _ = link_name;
                return Err(java_input_error(
                    "Java archive contains a symbolic link",
                ));
            }
        }
        b'1' => {
            let Some(link_name) = entry.link_name.as_ref() else {
                return Err(java_input_error(format!(
                    "Java archive hard link {} has no target",
                    entry.path.display()
                )));
            };
            ensure_entry_in_package(link_name, directory_name)?;
            ensure_no_symlink_components(target, link_name)?;
            let source = target.join(link_name);
            let metadata = std::fs::symlink_metadata(&source)
                .map_err(|error| io::IOError::with_path(error, &source))?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(java_input_error(format!(
                    "Java archive hard link {} has an invalid target {}",
                    entry.path.display(),
                    link_name.display()
                )));
            }
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| io::IOError::with_path(error, parent))?;
            }
            std::fs::hard_link(&source, &destination)
                .map_err(|error| io::IOError::with_path(error, &destination))?;
        }
        _ => {}
    }
    Ok(())
}

fn installed_java_executable(install_dir: &Path) -> crate::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    let java = macos_java_executable(install_dir)?;
    #[cfg(not(target_os = "macos"))]
    let java = java_executable(install_dir);
    if !java.is_file() {
        return Err(java_input_error(
            "Java archive does not contain the expected executable",
        ));
    }
    Ok(java)
}

async fn auto_install_java_inner(
    java_version: u32,
    show_loading: bool,
    reporter: Option<InstallProgressReporter>,
) -> crate::Result<PathBuf> {
    let state = State::get().await?;
    let _runtime_lease = state.content_store.runtime_cache_lock.read().await;

    let loading_bar = if show_loading {
        Some(
            init_loading(
                LoadingBarType::JavaDownload {
                    version: java_version,
                },
                100.0,
                "Downloading java version",
            )
            .await?,
        )
    } else {
        None
    };

    #[derive(Deserialize)]
    struct Package {
        pub download_url: String,
        pub name: PathBuf,
    }

    if let Some(loading_bar) = &loading_bar {
        emit_loading(loading_bar, 0.0, Some("Fetching java version"))?;
    }
    update_java_install_progress(
        reporter.as_ref(),
        java_version,
        InstallJavaStep::FetchingMetadata,
        Some(java_step_progress(1)),
    )
    .await?;
    let archive_type = java_archive_type(std::env::consts::OS);
    let metadata_url = format!(
        "https://api.azul.com/metadata/v1/zulu/packages?arch={}&java_version={}&os={}&archive_type={}&javafx_bundled=false&java_package_type=jre&page_size=1",
        std::env::consts::ARCH,
        java_version,
        std::env::consts::OS,
        archive_type,
    );
    if let Some(reporter) = &reporter {
        reporter
            .set_context(
                InstallErrorContext::new("fetch Java package metadata")
                    .urls(vec![metadata_url.clone()])
                    .java_version(java_version)
                    .os(std::env::consts::OS)
                    .arch(std::env::consts::ARCH)
                    .build(),
            )
            .await?;
    }
    let packages = fetch_json::<Vec<Package>>(
        Method::GET,
        &metadata_url,
        None,
        None,
        None,
        &state.fetch_semaphore,
        &state.pool,
    )
    .await?;
    if let Some(loading_bar) = &loading_bar {
        emit_loading(loading_bar, 10.0, Some("Downloading java version"))?;
    }

    if let Some(download) = packages.first() {
        if let Some(reporter) = &reporter {
            reporter
                .set_context(
                    InstallErrorContext::new("download Java archive")
                        .urls(vec![download.download_url.clone()])
                        .file_path(download.name.display().to_string())
                        .java_version(java_version)
                        .os(std::env::consts::OS)
                        .arch(std::env::consts::ARCH)
                        .build(),
                )
                .await?;
        }
        update_java_install_progress(
            reporter.as_ref(),
            java_version,
            InstallJavaStep::Downloading,
            None,
        )
        .await?;
        let file = if reporter.is_some() {
            let mut last_reported_bytes = 0_u64;
            let download_reporter = reporter.clone();
            let mut progress = move |current: u64,
                                     total: u64|
                  -> Pin<
                Box<dyn Future<Output = crate::Result<()>> + Send>,
            > {
                let min_delta =
                    (total / 200).max(JAVA_DOWNLOAD_PROGRESS_MIN_BYTES);
                if current < total
                    && current.saturating_sub(last_reported_bytes) < min_delta
                {
                    return Box::pin(async { Ok(()) });
                }

                last_reported_bytes = current;
                let reporter = download_reporter.clone();
                Box::pin(async move {
                    update_java_install_progress(
                        reporter.as_ref(),
                        java_version,
                        InstallJavaStep::Downloading,
                        Some(InstallProgress {
                            current,
                            total,
                            secondary: None,
                        }),
                    )
                    .await
                })
            };

            fetch_advanced_with_progress(
                Method::GET,
                &download.download_url,
                None,
                None,
                None,
                None,
                loading_bar.as_ref().map(|loading_bar| (loading_bar, 80.0)),
                None,
                &state.fetch_semaphore,
                &state.pool,
                Some(&mut progress as &mut FetchProgressFn<'_>),
            )
            .await?
        } else {
            fetch_advanced(
                Method::GET,
                &download.download_url,
                None,
                None,
                None,
                None,
                loading_bar.as_ref().map(|loading_bar| (loading_bar, 80.0)),
                None,
                &state.fetch_semaphore,
                &state.pool,
            )
            .await?
        };

        let path = state.directories.java_versions_dir();

        if let Some(reporter) = &reporter {
            reporter
                .set_context(
                    InstallErrorContext::new("read Java archive")
                        .urls(vec![download.download_url.clone()])
                        .file_path(download.name.display().to_string())
                        .target_path(path.display().to_string())
                        .java_version(java_version)
                        .os(std::env::consts::OS)
                        .arch(std::env::consts::ARCH)
                        .build(),
                )
                .await?;
        }
        let directory_name = download
            .name
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| {
                name.strip_suffix(format!(".{archive_type}").as_str())
            })
            .filter(|dir| {
                !dir.contains(['\\', ':'])
                    && matches!(
                        Path::new(dir).components().next(),
                        Some(Component::Normal(_))
                    )
            })
            .ok_or_else(|| {
                java_input_error("invalid Java archive directory")
            })?;

        if let Some(loading_bar) = &loading_bar {
            emit_loading(loading_bar, 0.0, Some("Extracting java"))?;
        }
        update_java_install_progress(
            reporter.as_ref(),
            java_version,
            InstallJavaStep::Extracting,
            Some(java_step_progress(3)),
        )
        .await?;
        if let Some(reporter) = &reporter {
            reporter
                .set_context(
                    InstallErrorContext::new("extract Java archive")
                        .urls(vec![download.download_url.clone()])
                        .file_path(download.name.display().to_string())
                        .target_path(path.display().to_string())
                        .java_version(java_version)
                        .os(std::env::consts::OS)
                        .arch(std::env::consts::ARCH)
                        .build(),
                )
                .await?;
        }
        let java_path =
            install_java_archive(file, archive_type, directory_name, &path)
                .await?;
        if let Some(loading_bar) = &loading_bar {
            emit_loading(loading_bar, 10.0, Some("Done extracting java"))?;
        }

        Ok(java_path)
    } else {
        Err(crate::ErrorKind::LauncherError(format!(
                    "No Java Version found for Java version {}, OS {}, and Architecture {}",
                    java_version, std::env::consts::OS, std::env::consts::ARCH,
                )).into())
    }
}

// Validates JRE at a given at a given path
pub async fn check_jre(path: PathBuf) -> crate::Result<JavaVersion> {
    jre::check_java_at_filepath(&path).await
}

// Test JRE at a given path
pub async fn test_jre(
    path: PathBuf,
    major_version: u32,
) -> crate::Result<bool> {
    let jre = match jre::check_java_at_filepath(&path).await {
        Ok(jre) => jre,
        Err(e) => {
            tracing::warn!("Invalid Java at {}: {e}", path.display());
            return Ok(false);
        }
    };
    let version = extract_java_version(&jre.version)?;
    tracing::info!(
        "Expected Java version {major_version}, and found {version} at {}",
        path.display()
    );
    Ok(version == major_version)
}

fn system_memory_bytes() -> u64 {
    sysinfo::System::new_with_specifics(
        RefreshKind::nothing()
            .with_memory(MemoryRefreshKind::nothing().with_ram()),
    )
    .total_memory()
}

/// Recommended default max heap (MiB) for new instances based on system RAM.
pub fn default_memory_max_mb() -> u32 {
    const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;
    let system_gib = system_memory_bytes() / BYTES_PER_GIB;

    if system_gib < 8 {
        1024 * 2
    } else if system_gib >= 24 {
        1024 * 6
    } else {
        1024 * 4
    }
}

// Gets maximum memory in KiB.
pub async fn get_max_memory() -> crate::Result<u64> {
    Ok(system_memory_bytes() / 1024)
}

#[cfg(test)]
mod tests {
    use super::java_archive_type;
    #[cfg(unix)]
    use super::{
        INCOMPLETE_INSTALL_MARKER, install_java_archive, java_executable,
    };
    #[cfg(unix)]
    use bytes::Bytes;
    #[cfg(unix)]
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::path::Path;

    #[test]
    fn linux_uses_tarballs_and_other_platforms_zips() {
        assert_eq!(java_archive_type("linux"), "tar.gz");
        assert_eq!(java_archive_type("windows"), "zip");
        assert_eq!(java_archive_type("macos"), "zip");
    }

    #[test]
    fn resolves_macos_java_layouts() {
        for relative in [
            "Contents/Home/bin/java",
            "zulu-16.jre/Contents/Home/bin/java",
            "zulu-18.jre/Contents/Home/bin/java",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let java = dir.path().join(relative);
            std::fs::create_dir_all(java.parent().unwrap()).unwrap();
            std::fs::write(&java, b"java").unwrap();
            assert_eq!(super::macos_java_executable(dir.path()).unwrap(), java);
        }
    }

    #[test]
    fn rejects_missing_or_ambiguous_macos_java() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::macos_java_executable(dir.path()).is_err());
        for bundle in ["first.jre", "second.jre"] {
            let java = dir.path().join(bundle).join("Contents/Home/bin/java");
            std::fs::create_dir_all(java.parent().unwrap()).unwrap();
            std::fs::write(java, b"java").unwrap();
        }
        assert!(
            super::macos_java_executable(dir.path())
                .unwrap_err()
                .to_string()
                .contains("multiple")
        );
    }

    #[cfg(unix)]
    const PACKAGE: &str = "zulu-test";
    #[cfg(unix)]
    const WORKING_JAVA: &[u8] =
        b"#!/bin/sh\necho os.arch=aarch64\necho java.version=21.0.1\n";
    #[cfg(unix)]
    const BROKEN_JAVA: &[u8] = b"#!/bin/sh\nexit 1\n";

    #[cfg(unix)]
    fn java_entry() -> String {
        java_executable(Path::new(PACKAGE))
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(unix)]
    fn write_octal(field: &mut [u8], value: u64) {
        let width = field.len() - 1;
        let text = format!("{:0width$o}", value, width = width);
        field[..width].copy_from_slice(text.as_bytes());
        field[width] = 0;
    }

    #[cfg(unix)]
    fn tar_gz(path: &str, contents: &[u8]) -> Bytes {
        tar_gz_entries(&[(path, contents)])
    }

    #[cfg(unix)]
    fn tar_gz_entries(entries: &[(&str, &[u8])]) -> Bytes {
        let mut archive = Vec::new();
        for &(path, contents) in entries {
            let mut header = [0_u8; 512];
            let name = path.as_bytes();
            assert!(name.len() < 100);
            header[..name.len()].copy_from_slice(name);
            write_octal(&mut header[100..108], 0o755);
            write_octal(&mut header[124..136], contents.len() as u64);
            header[148..156].fill(b' ');
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let checksum: u32 =
                header.iter().map(|byte| u32::from(*byte)).sum();
            let checksum_text = format!("{checksum:06o}\0 ");
            header[148..156].copy_from_slice(checksum_text.as_bytes());
            archive.extend_from_slice(&header);
            archive.extend_from_slice(contents);
            let padding = (512 - contents.len() % 512) % 512;
            archive.extend(std::iter::repeat_n(0_u8, padding));
        }
        archive.extend_from_slice(&[0_u8; 1024]);
        let mut encoder = flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        );
        encoder.write_all(&archive).unwrap();
        Bytes::from(encoder.finish().unwrap())
    }

    #[cfg(unix)]
    fn zip_archive(path: &str, contents: &[u8]) -> Bytes {
        zip_entries(&[(path, contents)])
    }

    #[cfg(unix)]
    fn zip_entries(entries: &[(&str, &[u8])]) -> Bytes {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o755);
        for &(path, contents) in entries {
            writer.start_file(path, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        Bytes::from(writer.finish().unwrap().into_inner())
    }

    #[cfg(unix)]
    fn write_java(
        java_versions_dir: &Path,
        contents: &[u8],
    ) -> std::path::PathBuf {
        let java = java_executable(&java_versions_dir.join(PACKAGE));
        std::fs::create_dir_all(java.parent().unwrap()).unwrap();
        std::fs::write(&java, contents).unwrap();
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        java
    }

    #[cfg(unix)]
    fn assert_only_package_installed(java_versions_dir: &Path) {
        let entries = std::fs::read_dir(java_versions_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, [PACKAGE]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installs_archives_with_executable_java() {
        for (archive_type, file) in [
            ("tar.gz", tar_gz(&java_entry(), WORKING_JAVA)),
            ("zip", zip_archive(&java_entry(), WORKING_JAVA)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let java =
                install_java_archive(file, archive_type, PACKAGE, dir.path())
                    .await
                    .unwrap();
            assert_eq!(java, java_executable(&dir.path().join(PACKAGE)));
            assert_eq!(std::fs::read(&java).unwrap(), WORKING_JAVA);
            let mode = std::fs::metadata(&java).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0);
            assert_only_package_installed(dir.path());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broken_install_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let java = write_java(dir.path(), BROKEN_JAVA);
        let stale = dir.path().join(PACKAGE).join("stale.txt");
        std::fs::write(&stale, "stale").unwrap();
        let file = tar_gz(&java_entry(), WORKING_JAVA);
        install_java_archive(file, "tar.gz", PACKAGE, dir.path())
            .await
            .unwrap();
        assert_eq!(std::fs::read(java).unwrap(), WORKING_JAVA);
        assert!(!stale.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn working_install_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        write_java(dir.path(), WORKING_JAVA);
        let marker = dir.path().join(PACKAGE).join("in-use.txt");
        std::fs::write(&marker, "in use").unwrap();
        let file = tar_gz(&java_entry(), WORKING_JAVA);
        install_java_archive(file, "tar.gz", PACKAGE, dir.path())
            .await
            .unwrap();
        assert!(marker.exists());
        assert_only_package_installed(dir.path());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incomplete_install_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        write_java(dir.path(), WORKING_JAVA);
        let marker = dir.path().join(PACKAGE).join(INCOMPLETE_INSTALL_MARKER);
        std::fs::write(&marker, "").unwrap();
        let stale = dir.path().join(PACKAGE).join("stale.txt");
        std::fs::write(&stale, "stale").unwrap();
        let file = tar_gz(&java_entry(), WORKING_JAVA);
        install_java_archive(file, "tar.gz", PACKAGE, dir.path())
            .await
            .unwrap();
        assert!(!stale.exists());
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_extraction_leaves_no_partial_install() {
        let dir = tempfile::tempdir().unwrap();
        let file = tar_gz(&format!("{PACKAGE}/readme.txt"), b"no java here");
        install_java_archive(file, "tar.gz", PACKAGE, dir.path())
            .await
            .unwrap_err();
        assert!(!dir.path().join(PACKAGE).exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn entries_outside_package_are_rejected_before_writing() {
        let java = java_entry();
        let outside = "other-package/bin/java";
        for (archive_type, file) in [
            (
                "tar.gz",
                tar_gz_entries(&[
                    (&java, WORKING_JAVA),
                    (outside, BROKEN_JAVA),
                ]),
            ),
            (
                "zip",
                zip_entries(&[(&java, WORKING_JAVA), (outside, BROKEN_JAVA)]),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            install_java_archive(file, archive_type, PACKAGE, dir.path())
                .await
                .unwrap_err();
            assert!(!dir.path().join("other-package").exists());
            assert!(!dir.path().join(PACKAGE).exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parallel_installs_of_one_package_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let file = tar_gz(&java_entry(), WORKING_JAVA);
        let (first, second, third) = tokio::join!(
            install_java_archive(file.clone(), "tar.gz", PACKAGE, dir.path()),
            install_java_archive(file.clone(), "tar.gz", PACKAGE, dir.path()),
            install_java_archive(file, "tar.gz", PACKAGE, dir.path()),
        );
        let java = first.unwrap();
        assert_eq!(second.unwrap(), java);
        assert_eq!(third.unwrap(), java);
        assert_only_package_installed(dir.path());
    }
}
