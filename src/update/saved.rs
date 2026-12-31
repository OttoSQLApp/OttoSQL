//! What updates remember from one launch to the next, `updates.json` beside the
//! connection library: when it last checked, and what it found.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// The version that ran last: a newer one running now has just been updated to.
    pub ran: Option<String>,
    /// When it last checked, and last had an answer, in seconds since 1970.
    pub asked: Option<i64>,
    pub answered: Option<i64>,
    /// The newest release's signed file, as it came, while that's newer than
    /// what's running. Its signature is checked again each time it's read.
    pub release: Option<String>,
    /// The version whose Download was pressed: it goes in whatever Settings says.
    pub approved: Option<String>,
}

impl Saved {
    /// What's in the file; nothing when there's none, or it can't be read:
    /// then OttoSQL only checks again sooner than it would have.
    pub fn read(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn write(&self, path: &Path) {
        let written = serde_json::to_string_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|json| crate::secrets::write_private(path, &json));
        if let Err(e) = written {
            eprintln!("OttoSQL: couldn't save {}: {e}", path.display());
        }
    }
}
