//! The file each release carries for OttoSQL to read, `OttoSQL-update.json`: its
//! version, each system's package with its size and SHA-256, and the changelog,
//! signed with OttoSQL's key (minisign, Ed25519). Velopack checks a package
//! against checksums that come from the same place as the package; this is what
//! says who made them.
//!
//! The signature is over the text of the release, kept as text inside the file,
//! so what's read is to the byte what was signed. Nothing in it is looked at
//! before the signature holds.

use std::collections::BTreeMap;

use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;

/// The file's name in a release.
pub const FILE: &str = "OttoSQL-update.json";

/// No package is this big; one that says so is a mistake.
const LARGEST: u64 = 2_000_000_000;

/// The keys whose signature OttoSQL accepts: the one releases are signed with,
/// and the spare, for if that one is lost. Their private halves are never here.
#[derive(Clone)]
pub struct Keys(Vec<PublicKey>);

impl Keys {
    /// The keys OttoSQL is built with. None until they're made
    /// (publish/update-keys.sh), and then no update is accepted.
    pub fn built_in() -> Self {
        // Only for trying updates on this computer: a build that's told so takes the trial's
        // key in place of OttoSQL's. No release build is (publish/update-trial.sh).
        if let Some(trial) = option_env!("OTTOSQL_TRIAL_UPDATE_KEY") {
            return Self::of(&[trial]);
        }
        Self::of(&[
            include_str!("../../assets/update-keys/main.pub"),
            include_str!("../../assets/update-keys/spare.pub"),
        ])
    }

    /// From the text of minisign's `.pub` files, or the key alone. What isn't a key is left out.
    pub fn of(texts: &[&str]) -> Self {
        let key = |text: &&str| {
            PublicKey::decode(text.trim()).or_else(|_| PublicKey::from_base64(text.trim())).ok()
        };
        Self(texts.iter().filter_map(key).collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether one of them signed `text`.
    fn signed(&self, text: &str, signature: &str) -> bool {
        // Not the kind minisign made before 2021, which signs the text itself, not its hash.
        let legacy = false;
        Signature::decode(signature).is_ok_and(|signature| {
            self.0.iter().any(|key| key.verify(text.as_bytes(), &signature, legacy).is_ok())
        })
    }
}

/// The file: the release, as the text that was signed, and minisign's signature of it.
#[derive(Deserialize)]
struct Envelope {
    release: String,
    signature: String,
}

/// What a release says of itself, once its signature has held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// The package for each of Velopack's channels: osx, win, linux-x64, linux-arm64.
    pub packages: BTreeMap<String, Package>,
    /// `CHANGELOG.md`, as of this release.
    pub changes: String,
}

/// A package: the file in the release, how big it is and its SHA-256.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Package {
    pub file: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Deserialize)]
struct Said {
    app: String,
    version: String,
    packages: BTreeMap<String, Package>,
    #[serde(default)]
    changes: String,
}

/// Why a file wasn't taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// It has the right form, but none of OttoSQL's keys signed it.
    Signature,
    /// It isn't such a file, or says something OttoSQL can't use.
    Form,
}

/// The release a file is for, if one of `keys` signed it.
pub fn open(file: &str, keys: &Keys) -> Result<Release, Wrong> {
    let envelope: Envelope = serde_json::from_str(file).map_err(|_| Wrong::Form)?;
    if !keys.signed(&envelope.release, &envelope.signature) {
        return Err(Wrong::Signature);
    }
    let said: Said = serde_json::from_str(&envelope.release).map_err(|_| Wrong::Form)?;
    let version = Version::parse(&said.version).map_err(|_| Wrong::Form)?;
    // The key could sign other things one day; those aren't updates.
    if said.app != crate::APP_NAME || !said.packages.values().all(Package::usable) {
        return Err(Wrong::Form);
    }
    Ok(Release { version, packages: said.packages, changes: said.changes })
}

impl Package {
    /// Its name is a file's alone, no way into another folder; and it has a
    /// size and a SHA-256.
    fn usable(&self) -> bool {
        let named = self.file.ends_with(".nupkg")
            && !self.file.starts_with('.')
            && self.file.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        let hashed = self.sha256.len() == 64 && self.sha256.chars().all(|c| c.is_ascii_hexdigit());
        named && hashed && (1..=LARGEST).contains(&self.size)
    }
}
