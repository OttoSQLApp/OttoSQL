//! The copy of OttoSQL that's running, and putting a new version in its place:
//! Velopack's part of updating (the packages, and the updater inside each copy).
//!
//! Velopack would check and install by itself; it isn't let to. It's asked for
//! two things: to keep a package, whose SHA-256 it's given from the signed file,
//! and to start its updater on that package as OttoSQL quits, after the package
//! has been checked against the signed file once more.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use semver::Version;
use sha2::{Digest, Sha256};
use velopack::bundle::Manifest;
use velopack::locator::{LocationContext, VelopackLocator, VelopackLocatorConfig, auto_locate_app_manifest};
use velopack::sources::{NoneSource, UpdateSource};
use velopack::{Error, UpdateInfo, UpdateManager, VelopackAsset, VelopackAssetFeed};

use super::fetch::Failed;
use super::signed::Package;

/// Why this copy can't be replaced where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stuck {
    /// Opened straight from the .dmg.
    DiskImage,
    /// macOS runs an app that was downloaded and never moved from a temporary place.
    NotMoved,
    /// In a folder this user can't change.
    Folder(PathBuf),
}

/// Downloads a package to a path it's given.
pub type Download = Arc<dyn Fn(&Path) -> Result<(), Failed> + Send + Sync>;

/// Putting versions in, for this copy of OttoSQL. A trait, so that tests can
/// watch what's asked of it.
pub trait Installer: Send + Sync {
    /// Which packages are this copy's: osx, win, linux-x64 or linux-arm64. None
    /// for one built from source, which has no updater.
    fn channel(&self) -> Option<String>;
    /// The version that's installed.
    fn version(&self) -> Option<Version>;
    /// What keeps this copy from being replaced, if anything does.
    fn stuck(&self) -> Option<Stuck>;
    /// Whether the package is here, whole and as it was signed.
    fn holds(&self, package: &Package) -> bool;
    /// Downloads the package and keeps it, once it's what was signed.
    fn keep(&self, version: &Version, package: &Package, download: Download) -> Result<(), Failed>;
    /// Starts the updater, which waits for OttoSQL to quit, puts the package in
    /// its place, and opens it again if asked to.
    fn put_in(&self, version: &Version, package: &Package, reopen: bool) -> Result<(), String>;
}

/// Whether the file at `path` is the package that was signed.
pub fn is_what_was_signed(path: &Path, package: &Package) -> bool {
    let Ok(mut file) = fs::File::open(path) else { return false };
    if !file.metadata().is_ok_and(|m| m.is_file() && m.len() == package.size) {
        return false;
    }
    let mut hash = Sha256::new();
    let mut piece = vec![0; 1 << 20];
    loop {
        match file.read(&mut piece) {
            Ok(0) => break,
            Ok(n) => hash.update(&piece[..n]),
            Err(_) => return false,
        }
    }
    let hash: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    hash.eq_ignore_ascii_case(&package.sha256)
}

/// Where Velopack's parts of this copy are. None for a copy built from source.
pub fn locate() -> Option<VelopackLocatorConfig> {
    let found = auto_locate_app_manifest(LocationContext::FromCurrentExe).ok()?;
    let programs = found.get_current_bin_dir();
    let manifest = [programs.join("sq.version"), programs.join("../Resources/sq.version")]
        .into_iter()
        .find(|path| path.exists())?;
    let packages = if cfg!(target_os = "linux") {
        // Velopack's own is under /var/tmp, where another user of this computer could have made
        // the folder first, and changed the package after it's been checked.
        let dirs = directories::ProjectDirs::from("com", "ottosql", "ottosql")?;
        dirs.cache_dir().join("updates")
    } else {
        found.get_packages_dir()
    };
    #[cfg(target_os = "linux")]
    let root = found.get_appimage_path();
    #[cfg(not(target_os = "linux"))]
    let root = found.get_root_dir();
    Some(VelopackLocatorConfig {
        RootAppDir: root,
        UpdateExePath: found.get_update_path(),
        PackagesDir: packages,
        ManifestPath: manifest,
        CurrentBinaryDir: programs,
        IsPortable: found.get_is_portable(),
    })
}

/// This copy of OttoSQL, as Velopack installed it.
pub struct Velopack {
    paths: Option<VelopackLocatorConfig>,
    locator: Option<VelopackLocator>,
}

impl Velopack {
    pub fn here() -> Self {
        Self::at(locate())
    }

    /// A copy whose parts are there: for tests, in a folder of theirs.
    pub fn at(paths: Option<VelopackLocatorConfig>) -> Self {
        let locator = paths.as_ref().and_then(|paths| VelopackLocator::new(paths).ok());
        Self { paths, locator }
    }

    fn manager(&self, source: impl UpdateSource + 'static) -> Result<UpdateManager, Error> {
        let paths = self.paths.clone().ok_or_else(|| Error::NotInstalled("built from source".into()))?;
        UpdateManager::new(source, None, Some(paths))
    }

    fn path(&self, package: &Package) -> Option<PathBuf> {
        Some(self.locator.as_ref()?.get_packages_dir().join(&package.file))
    }
}

/// The package as Velopack describes one.
fn asset(version: &Version, package: &Package) -> VelopackAsset {
    VelopackAsset {
        PackageId: crate::APP_NAME.into(),
        Version: version.to_string(),
        Type: "Full".into(),
        FileName: package.file.clone(),
        SHA256: package.sha256.clone(),
        Size: package.size,
        ..Default::default()
    }
}

impl Installer for Velopack {
    fn channel(&self) -> Option<String> {
        self.locator.as_ref().map(VelopackLocator::get_manifest_channel)
    }

    fn version(&self) -> Option<Version> {
        self.locator.as_ref().map(VelopackLocator::get_manifest_version)
    }

    fn stuck(&self) -> Option<Stuck> {
        let copy = &self.paths.as_ref()?.RootAppDir;
        if cfg!(windows) {
            // Its installer puts it in a folder of the user's own.
            return None;
        }
        if cfg!(target_os = "macos") {
            if copy.to_string_lossy().contains("/AppTranslocation/") {
                return Some(Stuck::NotMoved);
            }
            if copy.starts_with("/Volumes") && !can_change(copy) {
                return Some(Stuck::DiskImage);
            }
        }
        let folder = copy.parent()?;
        (!can_change(folder) || !can_change(copy)).then(|| Stuck::Folder(folder.to_path_buf()))
    }

    fn holds(&self, package: &Package) -> bool {
        self.path(package).is_some_and(|path| is_what_was_signed(&path, package))
    }

    fn keep(&self, version: &Version, package: &Package, download: Download) -> Result<(), Failed> {
        let not_kept = |why: String| Failed::Disk(why);
        let path = self.path(package).ok_or_else(|| not_kept("this copy was built from source".into()))?;
        if let Some(folder) = path.parent() {
            own_folder(folder).map_err(|e| not_kept(e.to_string()))?;
        }
        if path.exists() {
            if is_what_was_signed(&path, package) {
                return Ok(());
            }
            // Velopack takes a package that's there already as it is.
            fs::remove_file(&path).map_err(|e| not_kept(e.to_string()))?;
        }
        let failed = Arc::new(Mutex::new(None));
        let source = Ours { download, failed: failed.clone() };
        let update = UpdateInfo { TargetFullRelease: asset(version, package), ..Default::default() };
        let result = self.manager(source).and_then(|manager| manager.download_updates(&update, None));
        if let Some(why) = failed.lock().expect("download").take() {
            return Err(why);
        }
        match result {
            Ok(()) if is_what_was_signed(&path, package) => Ok(()),
            Ok(()) | Err(Error::ChecksumInvalid(..) | Error::SizeInvalid(..)) => {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(path.with_extension("partial"));
                Err(Failed::NotWhatWasSigned)
            }
            Err(e) => Err(not_kept(e.to_string())),
        }
    }

    fn put_in(&self, version: &Version, package: &Package, reopen: bool) -> Result<(), String> {
        let manager = self.manager(NoneSource {}).map_err(|e| e.to_string())?;
        // As it quits, nothing's to pop up over what comes next; at Restart now, it may ask.
        let silent = !reopen;
        manager
            .wait_exit_then_apply_updates(asset(version, package), silent, reopen, [""; 0])
            .map_err(|e| e.to_string())
    }
}

/// Velopack's idea of a place to download from: the download itself is OttoSQL's.
struct Ours {
    download: Download,
    /// Why it failed, in OttoSQL's words.
    failed: Arc<Mutex<Option<Failed>>>,
}

impl UpdateSource for Ours {
    /// Never asked: which version is newest comes from the signed file.
    fn get_release_feed(&self, _: &str, _: &Manifest, _: &str) -> Result<VelopackAssetFeed, Error> {
        Ok(VelopackAssetFeed::default())
    }

    fn download_release_entry(
        &self,
        _: &VelopackAsset,
        to: &Path,
        _: Option<Sender<i16>>,
    ) -> Result<(), Error> {
        (self.download)(to).map_err(|why| {
            let _ = fs::remove_file(to);
            let said = why.to_string();
            *self.failed.lock().expect("download") = Some(why);
            Error::Other(said)
        })
    }
}

/// Makes the folder packages are kept in, for this user alone.
fn own_folder(folder: &Path) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Whether this user may change what's at `path`: false on a disk that's read-only too.
#[cfg(unix)]
fn can_change(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: a path ending in a zero byte, which `access` only reads.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn can_change(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}
