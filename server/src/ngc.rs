use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use bukospeak_maxine::{Architecture, Kind, LICENSES, LINUX_RUNTIME, Platform, WINDOWS_RUNTIME};
use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;

use crate::downloads::{Source, compress};

const API: &str = "https://api.ngc.nvidia.com/v2/org/nvidia/team/maxine";

const VERSION: &str = "3.0.0";

const WINDOWS_SDK: &str = "maxine_windows_audio_effects_sdk";
const LINUX_SDK: &str = "maxine_linux_audio_effects_sdk";
const LINUX_SDK_ROOT: &str = "Audio_Effects_SDK/";

const STALLED: Duration = Duration::from_secs(60);

pub struct Ngc {
    key: String,
    agent: ureq::Agent,
}

impl Ngc {
    pub fn new(key: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(STALLED))
            .timeout_recv_response(Some(STALLED))
            .timeout_per_read(Some(STALLED))
            .build()
            .new_agent();
        Self { key, agent }
    }

    fn files(&self, version: &str) -> anyhow::Result<Vec<Remote>> {
        let listing: Listing = self
            .agent
            .get(format!("{API}/{version}/files"))
            .header("Authorization", format!("Bearer {}", self.key))
            .call()
            .and_then(|mut response| response.body_mut().read_json())
            .with_context(|| format!("listing NGC's {version}"))?;
        // NGC lists each file's MD5 as a file of its own.
        let files = listing.model_files.into_iter().chain(listing.recipe_files).filter(|file| !file.path.ends_with(".md5"));
        Ok(files.map(|file| Remote { version: version.to_owned(), ..file }).collect())
    }

    fn fetch<T>(
        &self,
        file: &Remote,
        done: &mut u64,
        total: u64,
        progress: &dyn Fn(u64, u64),
        read: impl FnOnce(&mut dyn Read) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let what = || format!("downloading {} of NGC's {}", file.path, file.version);
        // NGC redirects to storage the key isn't for; ureq leaves the Authorization out there.
        let mut response = self
            .agent
            .get(format!("{API}/{}/files/{}", file.version, file.path))
            .header("Authorization", format!("Bearer {}", self.key))
            .call()
            .with_context(what)?;
        let mut counted = Counted { inner: response.body_mut().as_reader(), hasher: Sha256::new(), file_bytes: 0, done, total, progress };
        let value = read(&mut counted).with_context(what)?;
        let digest = BASE64.encode(counted.hasher.finalize());
        anyhow::ensure!(
            counted.file_bytes == file.size && digest == file.sha256,
            "{} of NGC's {} came other than listed",
            file.path,
            file.version
        );
        Ok(value)
    }

    fn prepare_windows(&self, architecture: Architecture, folder: &Path, progress: &dyn Fn(u64, u64)) -> anyhow::Result<()> {
        let mut wanted = Vec::new();
        for kind in Kind::ALL {
            let model = format!("models/afx_win_{}/versions/{VERSION}", kind.name());
            let feature = Path::new("features").join(kind.feature());
            for file in self.files(&format!("{model}_dynamic_library"))? {
                wanted.push((feature.join("bin").join(&file.path), file));
            }
            for file in self.files(&format!("{model}_models_48k_{}", architecture.name()))? {
                wanted.push((feature.join("models").join(architecture.name()).join(&file.path), file));
            }
        }
        let licenses = format!("models/afx_win_{}/versions/{VERSION}_license", Kind::DereverbDenoiser.name());
        for file in self.files(&licenses)? {
            wanted.push((Path::new(LICENSES).join(&file.path), file));
        }
        let sdk = self.files(&format!("resources/{WINDOWS_SDK}/versions/{VERSION}"))?;
        let [sdk] = &sdk[..] else { anyhow::bail!("NGC lists {} files for the SDK, not one", sdk.len()) };

        let total = sdk.size + wanted.iter().map(|(_, file)| file.size).sum::<u64>();
        let mut done = 0;
        progress(done, total);
        for (path, file) in &wanted {
            self.fetch(file, &mut done, total, progress, |read| Ok(compress(read, &folder.join(path))?))?;
        }

        let archive = Removed(folder.with_extension("sdk.zip"));
        self.fetch(sdk, &mut done, total, progress, |read| Ok(io::copy(read, &mut fs::File::create(&archive.0)?)?))?;
        let mut archive = zip::ZipArchive::new(fs::File::open(&archive.0)?).context("opening the SDK")?;
        for path in WINDOWS_RUNTIME {
            // zip checks each file's CRC as it is read to the end.
            let mut file = archive.by_name(path).with_context(|| format!("the SDK has no {path}"))?;
            compress(&mut file, &folder.join(path)).with_context(|| format!("unpacking {path} from the SDK"))?;
        }
        Ok(())
    }

    fn prepare_linux(&self, architecture: Architecture, folder: &Path, progress: &dyn Fn(u64, u64)) -> anyhow::Result<()> {
        let mut models = Vec::new();
        let mut feature_libs = Vec::new();
        for kind in Kind::ALL {
            let package = format!("models/afx_{}/versions/{VERSION}", kind.linux_package());
            let libs = self.files(&format!("{package}-lib"))?;
            let [lib] = &libs[..] else { anyhow::bail!("NGC lists {} files for {}'s library, not one", libs.len(), kind.name()) };
            feature_libs.push((kind, lib.clone()));

            let prefix = format!("{}_48k_", kind.name());
            let version = format!("{package}-48k-sm{}", architecture.sm());
            let mut matches: Vec<Remote> =
                self.files(&version)?.into_iter().filter(|file| file.path.starts_with(&prefix) && file.path.ends_with(".trtpkg")).collect();
            let [model] = matches.as_mut_slice() else {
                anyhow::bail!("NGC lists {} models matching {prefix}*.trtpkg in {version}, not one", matches.len());
            };
            let dest = Path::new("features").join(kind.feature()).join("models").join(architecture.name()).join(kind.model());
            models.push((dest, model.clone()));
        }
        let sdk = self.files(&format!("resources/{LINUX_SDK}/versions/{VERSION}"))?;
        let [sdk] = &sdk[..] else { anyhow::bail!("NGC lists {} files for the Linux SDK, not one", sdk.len()) };

        let total =
            sdk.size + models.iter().map(|(_, file)| file.size).sum::<u64>() + feature_libs.iter().map(|(_, file)| file.size).sum::<u64>();
        let mut done = 0;
        progress(done, total);

        for (path, file) in &models {
            self.fetch(file, &mut done, total, progress, |read| Ok(compress(read, &folder.join(path))?))?;
        }
        for (kind, file) in &feature_libs {
            self.fetch(file, &mut done, total, progress, |read| unpack_linux_feature(read, *kind, folder))?;
        }
        self.fetch(sdk, &mut done, total, progress, |read| unpack_linux_sdk(read, folder))?;
        Ok(())
    }
}

impl Source for Ngc {
    fn offers(&self, name: &str) -> anyhow::Result<Option<String>> {
        Ok(Platform::of_download(name).map(|_| VERSION.to_owned()))
    }

    fn prepare(&self, name: &str, folder: &Path, progress: &dyn Fn(u64, u64)) -> anyhow::Result<()> {
        let (platform, architecture) = Platform::of_download(name).context("no such download")?;
        match platform {
            Platform::Windows => self.prepare_windows(architecture, folder, progress),
            Platform::Linux => self.prepare_linux(architecture, folder, progress),
        }
    }
}

fn unpack_linux_feature(read: &mut dyn Read, kind: Kind, folder: &Path) -> anyhow::Result<()> {
    let library_name = format!("libnv_audiofx_{}.so", kind.name());
    let expected = format!("lib/{library_name}");
    let mut found = false;
    unpack_tar_gz(read, |path, entry| {
        if matches_soname(path, &expected) {
            compress(entry, &folder.join("nvafx/lib").join(&library_name))?;
            found = true;
        } else if kind == Kind::DereverbDenoiser
            && let Some(license) = path.strip_prefix("licenses/")
            && !license.is_empty()
            && !license.contains('/')
        {
            compress(entry, &folder.join(LICENSES).join(license))?;
        }
        Ok(())
    })?;
    anyhow::ensure!(found, "feature archive for {} has no {expected}", kind.name());
    Ok(())
}

fn unpack_linux_sdk(read: &mut dyn Read, folder: &Path) -> anyhow::Result<()> {
    let mut found = HashSet::new();
    unpack_tar_gz(read, |path, entry| {
        let Some(path) = path.strip_prefix(LINUX_SDK_ROOT) else { return Ok(()) };
        if let Some(&target) = LINUX_RUNTIME.iter().find(|&&target| matches_soname(path, target)) {
            compress(entry, &folder.join(target)).with_context(|| format!("unpacking {target} from the Linux SDK"))?;
            found.insert(target);
        } else if path == "external/ThirdPartyLicenses.txt" {
            compress(entry, &folder.join(LICENSES).join("ThirdPartyLicenses.txt"))?;
        }
        Ok(())
    })?;
    for target in LINUX_RUNTIME {
        anyhow::ensure!(found.contains(target), "the Linux SDK has no {target}");
    }
    Ok(())
}

fn unpack_tar_gz(read: &mut dyn Read, mut handle: impl FnMut(&str, &mut dyn Read) -> anyhow::Result<()>) -> anyhow::Result<()> {
    {
        let mut archive = Archive::new(GzDecoder::new(&mut *read));
        for entry in archive.entries()? {
            let mut entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let raw = entry.path()?.into_owned();
            let Some(path) = raw.to_str() else { continue };
            let path = path.strip_prefix("./").unwrap_or(path);
            handle(path, &mut entry)?;
        }
    }
    // Tar stops at its end-of-archive blocks; drain the rest so the download's digest sees every byte.
    io::copy(read, &mut io::sink())?;
    Ok(())
}

fn matches_soname(path: &str, target: &str) -> bool {
    path == target || path.strip_prefix(target).is_some_and(|rest| rest.starts_with('.'))
}

#[derive(Clone, Deserialize)]
struct Remote {
    #[serde(skip)]
    version: String,
    path: String,
    #[serde(rename = "sizeInBytes")]
    size: u64,
    #[serde(rename = "sha256_base64")]
    sha256: String,
}

#[derive(Deserialize)]
struct Listing {
    #[serde(rename = "modelFiles", default)]
    model_files: Vec<Remote>,
    #[serde(rename = "recipeFiles", default)]
    recipe_files: Vec<Remote>,
}

struct Counted<'a, R> {
    inner: R,
    hasher: Sha256,
    file_bytes: u64,
    done: &'a mut u64,
    total: u64,
    progress: &'a dyn Fn(u64, u64),
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..read]);
        self.file_bytes += read as u64;
        *self.done += read as u64;
        (self.progress)(*self.done, self.total);
        Ok(read)
    }
}

struct Removed(PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "removing a file");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    #[test]
    fn a_file_counts_toward_the_download_and_is_hashed_as_it_comes() {
        let progress = std::cell::Cell::new((0, 0));
        let mut done = 10;
        let set = |done, total| progress.set((done, total));
        let mut counted = Counted { inner: &b"abc"[..], hasher: Sha256::new(), file_bytes: 0, done: &mut done, total: 20, progress: &set };
        io::copy(&mut counted, &mut io::sink()).unwrap();
        assert_eq!(counted.file_bytes, 3);
        assert_eq!(BASE64.encode(counted.hasher.finalize()), "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=");
        assert_eq!(progress.get(), (13, 20));
    }

    #[test]
    fn soname_matching_picks_versioned_files_without_confusing_siblings() {
        assert!(matches_soname("external/cuda/lib/libcublas.so.12.8.4.1", "external/cuda/lib/libcublas.so.12"));
        assert!(!matches_soname("external/cuda/lib/libcublasLt.so.12.8.4.1", "external/cuda/lib/libcublas.so.12"));
        assert!(!matches_soname("external/cuda/lib/libnvinfer_plugin.so.10.9.0", "external/cuda/lib/libnvinfer.so.10"));
        assert!(matches_soname("nvafx/lib/libnv_audiofx.so.3.0.0", "nvafx/lib/libnv_audiofx.so"));
    }

    fn tar_gz(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            for (path, content) in entries {
                let mut header = tar::Header::new_gnu();
                match content {
                    Some(bytes) => {
                        header.set_entry_type(tar::EntryType::Regular);
                        header.set_size(bytes.len() as u64);
                        header.set_mode(0o644);
                        header.set_cksum();
                        builder.append_data(&mut header, path, *bytes).unwrap();
                    }
                    None => {
                        header.set_entry_type(tar::EntryType::Symlink);
                        header.set_size(0);
                        header.set_mode(0o777);
                        header.set_cksum();
                        builder.append_link(&mut header, path, "target").unwrap();
                    }
                }
            }
            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    #[test]
    fn linux_sdk_unpacking_installs_versioned_libraries_by_soname_and_skips_symlinks() {
        let mut entries: Vec<(String, Option<&[u8]>)> = LINUX_RUNTIME
            .iter()
            .flat_map(|target| {
                [(format!("./Audio_Effects_SDK/{target}"), None), (format!("./Audio_Effects_SDK/{target}.9.9"), Some(target.as_bytes()))]
            })
            .collect();
        entries.push(("./Audio_Effects_SDK/external/cuda/lib/libcudnn.so.9.7.1".into(), Some(b"unused")));
        entries.push(("./Audio_Effects_SDK/external/ThirdPartyLicenses.txt".into(), Some(b"third-party")));
        let refs: Vec<(&str, Option<&[u8]>)> = entries.iter().map(|(path, data)| (path.as_str(), *data)).collect();
        let archive = tar_gz(&refs);

        let folder = std::env::temp_dir().join(format!("bukospeak-ngc-sdk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut cursor = archive.as_slice();
        unpack_linux_sdk(&mut cursor, &folder).unwrap();
        assert!(cursor.is_empty());

        for target in LINUX_RUNTIME {
            let unpacked = zstd::stream::decode_all(fs::File::open(folder.join(target)).unwrap()).unwrap();
            assert_eq!(unpacked, target.as_bytes());
        }
        let license = zstd::stream::decode_all(fs::File::open(folder.join(LICENSES).join("ThirdPartyLicenses.txt")).unwrap()).unwrap();
        assert_eq!(license, b"third-party");
        assert!(!folder.join("external/cuda/lib/libcudnn.so.9").exists());
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn linux_feature_unpacking_picks_only_the_requested_effect_library() {
        let archive = tar_gz(&[
            ("lib/libnv_audiofx_studio_voice_low_latency.so", None),
            ("lib/libnv_audiofx_studio_voice_low_latency.so.3.0.0", Some(b"low-latency")),
            ("lib/libnv_audiofx_studio_voice_high_quality.so.3.0.0", Some(b"high-quality")),
            ("licenses/NVIDIA Software License Agreement.pdf", Some(b"license")),
        ]);

        let folder = std::env::temp_dir().join(format!("bukospeak-ngc-feat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let mut cursor = archive.as_slice();
        unpack_linux_feature(&mut cursor, Kind::StudioVoiceLowLatency, &folder).unwrap();
        assert!(cursor.is_empty());

        let unpacked =
            zstd::stream::decode_all(fs::File::open(folder.join("nvafx/lib/libnv_audiofx_studio_voice_low_latency.so")).unwrap()).unwrap();
        assert_eq!(unpacked, b"low-latency");
        assert!(!folder.join("nvafx/lib/libnv_audiofx_studio_voice_high_quality.so").exists());
        let _ = fs::remove_dir_all(&folder);
    }
}
