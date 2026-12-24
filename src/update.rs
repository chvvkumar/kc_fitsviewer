//! Update check: one request a day for the release list, and a status-line flag when a newer
//! version is out. Nothing is downloaded or installed.
//! Only versions that pass the strict parser leave this module: no text of the response is ever
//! shown, stored or opened. The release page address is built here from the parsed version.

pub use crate::version::{Channel, Version};
use std::time::Duration;

/// Version of this build: `KCFITS_VERSION` at build time, else the package version.
pub const VERSION: &str = env!("KCFITS_VERSION");
/// GitHub owner and repository of the releases.
const REPO: &str = "chvvkumar/kc_fitsviewer";
/// Seconds between checks.
pub const INTERVAL: u64 = 24 * 3600;
/// Seconds until the next attempt after a failed check.
pub const RETRY: u64 = 3600;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY: u64 = 1 << 20;

/// The running version. The build script validated it, so it always parses.
pub fn running() -> Version {
    Version::parse(VERSION).expect("the build script checks the version")
}

/// Channel to follow: the `update_channel` setting when valid, else the channel of the running
/// build. The flag is true for a setting that is set but not a channel name.
pub fn effective_channel(setting: &str, running: &Version) -> (Channel, bool) {
    match Channel::parse(setting) {
        Some(c) => (c, false),
        None => (running.channel(), !setting.is_empty()),
    }
}

/// Whether a check is due. A stored time in the future (clock set back) counts as due.
pub fn due(now: u64, checked: u64) -> bool {
    checked > now || now - checked >= INTERVAL
}

/// `update_checked` to store after a failed check, so the next one is `RETRY` away.
pub fn after_failure(now: u64) -> u64 {
    now.saturating_sub(INTERVAL - RETRY)
}

/// Newest version among release tags (`v` + version) that `channel` may see. Tags that do not
/// parse are dropped.
pub fn newest<'a>(tags: impl IntoIterator<Item = &'a str>, channel: Channel) -> Option<Version> {
    tags.into_iter()
        .filter_map(|t| Version::parse(t.strip_prefix('v')?))
        .filter(|v| channel.sees(v.channel()))
        .max()
}

/// The update to flag: the stored `update_found` when it parses, is visible to `channel` and is
/// newer than the running version.
pub fn pending(found: &str, channel: Channel, running: &Version) -> Option<Version> {
    Version::parse(found).filter(|v| channel.sees(v.channel()) && v > running)
}

/// Page of a release. The only variable part is a parsed version.
pub fn release_url(v: &Version) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{v}")
}

/// Tag names of the releases in the API's answer, drafts left out; None when it is not a list.
pub fn tag_names(releases: &serde_json::Value) -> Option<Vec<&str>> {
    let list = releases.as_array()?;
    Some(list.iter().filter(|r| r["draft"].as_bool() != Some(true)).filter_map(|r| r["tag_name"].as_str()).collect())
}

/// The one function that uses the network: one GET for the newest 30 releases, with the OS TLS
/// stack. It sends the two headers below and nothing that identifies the user or the machine.
// Limitation: a proxy named in the environment (HTTPS_PROXY, ALL_PROXY) is used, a system proxy
// set only in the OS settings is not.
fn fetch() -> Result<serde_json::Value, ureq::Error> {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(TIMEOUT))
        .user_agent(format!("kcfits/{VERSION}"))
        .accept("application/vnd.github+json")
        .build()
        .new_agent();
    let mut response = agent.get(format!("https://api.github.com/repos/{REPO}/releases?per_page=30")).call()?;
    // With no redirects followed a 3xx arrives as a plain response.
    if response.status() != 200 {
        return Err(ureq::Error::StatusCode(response.status().as_u16()));
    }
    response.body_mut().with_config().limit(MAX_BODY).read_json()
}

/// Asks GitHub once: the newest version `channel` may see, None when there is no such release.
/// An error is any failure of the request or an answer of another shape; the text is for logs
/// and tests only.
pub fn check(channel: Channel) -> Result<Option<Version>, String> {
    let releases = fetch().map_err(|e| e.to_string())?;
    let tags = tag_names(&releases).ok_or("the answer is not a list")?;
    Ok(newest(tags, channel))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Channel::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn newest_visible_tag() {
        let tags = [
            "v1.0.0", "v1.1.0", "v1.2.0-beta.1", "v1.2.0-beta.2.alpha.3", "v1.2.0-beta.2.alpha.1", "1.9.0", "V1.9.0", "v1.9", "vv1.9.0",
            "v9.0.0-rc1", "nightly", "", "v1.9.0 ", "v01.9.0", "v2.0.0/../../x", "v2.0.0?x=1", "<script>", "v1.0.1",
        ];
        let pick = |c| newest(tags, c).map(|v| v.to_string());
        assert_eq!(pick(Stable).as_deref(), Some("1.1.0"));
        assert_eq!(pick(Beta).as_deref(), Some("1.2.0-beta.1"));
        assert_eq!(pick(Alpha).as_deref(), Some("1.2.0-beta.2.alpha.3"));
        assert_eq!(newest(["v1.2.0-beta.1", "junk"], Stable), None);
        assert_eq!(newest([], Alpha), None);
        // A stable release outranks its own pre-releases on every channel.
        assert_eq!(newest(["v1.2.0-beta.9.alpha.9", "v1.2.0", "v1.2.0-beta.9"], Alpha), Some(v("1.2.0")));
    }

    #[test]
    fn pending_needs_a_visible_newer_version() {
        let run = v("1.0.0");
        assert_eq!(pending("1.0.1", Stable, &run), Some(v("1.0.1")));
        assert_eq!(pending("1.0.0", Stable, &run), None, "the same version: the user updated");
        assert_eq!(pending("0.9.0", Stable, &run), None);
        assert_eq!(pending("1.1.0-beta.1", Stable, &run), None, "left the beta channel");
        assert_eq!(pending("1.1.0-beta.1", Beta, &run), Some(v("1.1.0-beta.1")));
        assert_eq!(pending("1.1.0-beta.1.alpha.1", Beta, &run), None);
        assert_eq!(pending("1.1.0-beta.1.alpha.1", Alpha, &run), Some(v("1.1.0-beta.1.alpha.1")));
        assert_eq!(pending("1.0.0", Beta, &v("1.0.0-beta.3")), Some(run), "stable after its betas");
        for junk in ["", "v1.0.1", "1.0.1 ", "9", "9.9.9-rc1", "https://example.com"] {
            assert_eq!(pending(junk, Alpha, &run), None, "{junk:?}");
        }
    }

    #[test]
    fn channel_setting_falls_back_to_the_build() {
        assert_eq!(effective_channel("", &v("1.0.0")), (Stable, false));
        assert_eq!(effective_channel("", &v("1.0.0-beta.1")), (Beta, false));
        assert_eq!(effective_channel("", &v("1.0.0-beta.1.alpha.1")), (Alpha, false));
        assert_eq!(effective_channel("alpha", &v("1.0.0")), (Alpha, false));
        assert_eq!(effective_channel("stable", &v("1.0.0-beta.1")), (Stable, false));
        assert_eq!(effective_channel("nightly", &v("1.0.0-beta.1")), (Beta, true));
        assert_eq!(effective_channel("Beta", &v("1.0.0")), (Stable, true));
    }

    #[test]
    fn schedule() {
        let now = 1_800_000_000;
        assert!(due(now, 0), "never checked");
        assert!(due(now, now - INTERVAL) && !due(now, now - INTERVAL + 1) && !due(now, now));
        assert!(due(now, now + 5), "stored time is in the future");
        let failed = after_failure(now);
        assert!(!due(now + RETRY - 1, failed) && due(now + RETRY, failed));
        assert_eq!(after_failure(10), 0);
    }

    #[test]
    fn release_page() {
        assert_eq!(release_url(&v("1.2.3")), "https://github.com/chvvkumar/kc_fitsviewer/releases/tag/v1.2.3");
        assert_eq!(release_url(&v("2.0.0-beta.1.alpha.4")), "https://github.com/chvvkumar/kc_fitsviewer/releases/tag/v2.0.0-beta.1.alpha.4");
        assert!(pending(VERSION, Alpha, &running()).is_none() && running().to_string() == VERSION);
    }

    #[test]
    fn api_answer() {
        let json = r#"[
            {"tag_name": "v0.3.0-beta.1", "draft": false, "prerelease": true, "html_url": "https://example.com/evil", "name": "x"},
            {"tag_name": "v0.4.0", "draft": true},
            {"tag_name": "v0.2.0", "draft": false, "body": "notes"},
            {"tag_name": "v0.2.1"},
            {"tag_name": 7},
            {"name": "no tag"},
            "text",
            {"tag_name": "release-1"}
        ]"#;
        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let tags = tag_names(&value).unwrap();
        assert_eq!(tags, ["v0.3.0-beta.1", "v0.2.0", "v0.2.1", "release-1"]);
        assert_eq!(newest(tags.iter().copied(), Stable), Some(v("0.2.1")));
        assert_eq!(newest(tags, Beta), Some(v("0.3.0-beta.1")));
        let not_a_list: serde_json::Value = serde_json::from_str(r#"{"message": "API rate limit exceeded"}"#).unwrap();
        assert_eq!(tag_names(&not_a_list), None);
    }
}
