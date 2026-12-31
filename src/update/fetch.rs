//! What updates ask of GitHub: the newest release's signed file, once a day at
//! most, and a package once it's wanted. Nothing says who's asking: no ID, no
//! cookie, and not even OttoSQL's version.

use std::fmt;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, Response, StatusCode, Url};
use semver::Version;

use super::signed::{self, Package};

/// OttoSQL's releases, for people: every version, its changes and its downloads.
pub const RELEASES: &str = "https://github.com/OttoSQLApp/OttoSQL/releases";
/// Where something wrong with one is reported.
pub const ISSUES: &str = "https://github.com/OttoSQLApp/OttoSQL/issues";

const REPOSITORY: &str = "https://github.com/OttoSQLApp/OttoSQL";
/// The signed file is a few kilobytes; the changelog in it grows, but never to this.
const LARGEST_FILE: usize = 1_000_000;

/// Where releases come from.
pub struct Source {
    http: Client,
    base: String,
}

/// Why something didn't come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failed {
    /// No answer: no internet, or GitHub's down.
    Unreachable,
    /// It isn't there: no release yet, or one without the file.
    NotThere,
    /// GitHub answered with an error of its own.
    Answered(u16),
    /// It stopped before the end.
    CutShort,
    /// What came isn't what was signed: another size, or another SHA-256.
    NotWhatWasSigned,
    /// What came isn't the file it should be.
    Unreadable,
    /// It couldn't be kept on this computer.
    Disk(String),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failed::Unreachable => {
                f.write_str("Couldn't reach GitHub. Check your internet connection and try again.")
            }
            Failed::NotThere => {
                f.write_str("GitHub has no update file for the newest release. Try again later.")
            }
            Failed::Answered(status) => {
                write!(f, "GitHub answered with an error ({status}). Try again later.")
            }
            Failed::CutShort => f.write_str("The download stopped before the end. Try again."),
            Failed::NotWhatWasSigned => f.write_str("What came isn't what was signed."),
            Failed::Unreadable => {
                f.write_str("Couldn't read the newest release's update file. Try again later.")
            }
            Failed::Disk(why) => write!(f, "Couldn't save the download: {why}"),
        }
    }
}

impl Source {
    pub fn github() -> Self {
        // As for the trial's key (signed::Keys::built_in): never in a release build.
        Self::at(option_env!("OTTOSQL_TRIAL_UPDATES_FROM").unwrap_or(REPOSITORY))
    }

    /// Releases kept elsewhere, laid out as GitHub's are: for tests, a local server.
    pub fn at(base: &str) -> Self {
        let base = base.trim_end_matches('/').to_owned();
        let secure = base.starts_with("https://");
        // TLS through ring, as the AI's requests have it; it may be installed already.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = Client::builder()
            .user_agent(crate::APP_NAME)
            .connect_timeout(Duration::from_secs(15))
            // Between one piece and the next: a big download may take long, a stuck one doesn't.
            .read_timeout(Duration::from_secs(30))
            .https_only(secure)
            // GitHub hands downloads to a server of its own.
            .redirect(Policy::custom(move |attempt| {
                let first = attempt.previous().first().and_then(Url::host_str).map(str::to_owned);
                let to = attempt.url().host_str().unwrap_or_default();
                let known = first.as_deref() == Some(to) || (secure && githubs(to));
                if known && attempt.previous().len() < 10 { attempt.follow() } else { attempt.stop() }
            }))
            .build()
            .expect("the HTTP client builds");
        Self { http, base }
    }

    async fn ask(&self, url: String) -> Result<Response, Failed> {
        let answer = self.http.get(url).send().await.map_err(|_| Failed::Unreachable)?;
        match answer.status() {
            StatusCode::OK => Ok(answer),
            StatusCode::NOT_FOUND => Err(Failed::NotThere),
            status => Err(Failed::Answered(status.as_u16())),
        }
    }

    /// The newest release's signed file, as it came.
    pub async fn latest(&self) -> Result<String, Failed> {
        let mut answer = self.ask(format!("{}/releases/latest/download/{}", self.base, signed::FILE)).await?;
        let mut text = Vec::new();
        while let Some(piece) = answer.chunk().await.map_err(|_| Failed::CutShort)? {
            if text.len() + piece.len() > LARGEST_FILE {
                return Err(Failed::Unreadable);
            }
            text.extend_from_slice(&piece);
        }
        String::from_utf8(text).map_err(|_| Failed::Unreadable)
    }

    /// Downloads a version's package to `path`, and says how much has come as
    /// it does. `go_on` is asked between pieces. Never more than was signed for is kept.
    pub async fn package(
        &self,
        version: &Version,
        package: &Package,
        path: &Path,
        got: &(dyn Fn(u64) + Sync),
        go_on: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), Failed> {
        let disk = |e: std::io::Error| Failed::Disk(e.to_string());
        let mut answer =
            self.ask(format!("{}/releases/download/v{version}/{}", self.base, package.file)).await?;
        let mut file = std::fs::File::create(path).map_err(disk)?;
        let mut size = 0;
        while let Some(piece) = answer.chunk().await.map_err(|_| Failed::CutShort)? {
            size += piece.len() as u64;
            if size > package.size {
                return Err(Failed::NotWhatWasSigned);
            }
            if !go_on() {
                return Err(Failed::CutShort);
            }
            file.write_all(&piece).map_err(disk)?;
            got(size);
        }
        file.sync_all().map_err(disk)?;
        if size < package.size { Err(Failed::CutShort) } else { Ok(()) }
    }
}

/// GitHub's own servers, which its downloads come from.
fn githubs(host: &str) -> bool {
    host == "github.com" || host.ends_with(".github.com") || host.ends_with(".githubusercontent.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_githubs_own_servers_are_followed_to() {
        for host in ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"] {
            assert!(githubs(host), "{host}");
        }
        for host in ["", "githubusercontent.com.example.com", "evilgithub.com", "example.com", "github.io"] {
            assert!(!githubs(host), "{host}");
        }
    }
}
