//! Update check: one request a day for the newest release, and a status-line flag when a newer
//! version is out. Nothing is downloaded or installed.
//! Only parsed versions leave this module: no text of the response is ever returned, shown,
//! stored or opened. The release page address is built here from the parsed version.

use crate::settings::Settings;
pub use crate::version::{Channel, Version};
use std::time::Duration;

/// Version of this build: `KCFITS_VERSION` at build time, else the package version.
pub const VERSION: &str = env!("KCFITS_VERSION");
/// GitHub owner and repository of the releases.
const REPO: &str = "chvvkumar/kc_fitsviewer";
/// Seconds between checks.
pub const INTERVAL: u64 = 24 * 3600;
/// Seconds until the next attempt after a check that brought no answer.
pub const RETRY: u64 = 3600;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY: u64 = 4 << 20;

/// A check that brought no usable answer. It carries nothing of the response.
#[derive(Debug, PartialEq)]
pub struct Failed;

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

/// `update_checked` of an attempt without an answer, so the next one is `RETRY` away.
pub fn after_failure(now: u64) -> u64 {
    now.saturating_sub(INTERVAL - RETRY)
}

/// Whether to start a check now. A start is recorded in `s` at once as an attempt without an
/// answer, so a viewer closed before the answer does not ask again at every start; the caller
/// saves `s`. An answer then sets `update_checked` to its own time.
pub fn begin(s: &mut Settings, now: u64) -> bool {
    let start = s.update_check && due(now, s.update_checked);
    if start {
        s.update_checked = after_failure(now);
    }
    start
}

/// The update to flag: `found` when `channel` may see it and it is newer than the running version.
pub fn pending(found: Option<Version>, channel: Channel, running: &Version) -> Option<Version> {
    found.filter(|v| channel.sees(v.channel()) && v > running)
}

/// The update the settings ask to flag at start. `update_check = false` switches the flag off too.
pub fn flag(s: &Settings, running: &Version) -> Option<Version> {
    pending(s.update_found.filter(|_| s.update_check), effective_channel(&s.update_channel, running).0, running)
}

/// `update_found` after a check answered `found`: the newer of it and the stored version, each
/// only while it is an update for this build. The answer never lowers a stored update, because the
/// release list is a window that pre-releases can push a stable release out of.
// Limitation: a withdrawn release stays flagged until a newer one is out.
pub fn merged(stored: Option<Version>, found: Option<Version>, channel: Channel, running: &Version) -> Option<Version> {
    pending(stored, channel, running).max(pending(found, channel, running))
}

/// Page of a release. The only variable part is a parsed version.
pub fn release_url(v: &Version) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{v}")
}

/// The one address a check asks. Stable: the latest release, which GitHub picks among releases
/// that are neither pre-release nor draft, however many pre-releases came after it. Beta and
/// alpha: the newest 100 releases, the most one request returns.
// Limitation: on beta, more than 100 alpha releases after the newest beta or stable hide it.
fn endpoint(channel: Channel) -> String {
    match channel {
        Channel::Stable => format!("https://api.github.com/repos/{REPO}/releases/latest"),
        Channel::Beta | Channel::Alpha => format!("https://api.github.com/repos/{REPO}/releases?per_page=100"),
    }
}

/// Tag names of releases, drafts left out.
fn tag_names(releases: &[serde_json::Value]) -> impl Iterator<Item = &str> {
    releases.iter().filter(|r| r["draft"].as_bool() != Some(true)).filter_map(|r| r["tag_name"].as_str())
}

/// Newest version among release tags (`v` + version) that `channel` may see. Tags that do not
/// parse are dropped.
fn newest<'a>(tags: impl IntoIterator<Item = &'a str>, channel: Channel) -> Option<Version> {
    tags.into_iter()
        .filter_map(|t| Version::parse(t.strip_prefix('v')?))
        .filter(|v| channel.sees(v.channel()))
        .max()
}

/// Reads the answer of `endpoint(channel)`: one release with a tag for stable, a list otherwise.
/// Another shape is a failed check.
fn read(channel: Channel, answer: &serde_json::Value) -> Result<Option<Version>, Failed> {
    let releases = match (channel, answer) {
        (Channel::Stable, serde_json::Value::Object(_)) if answer["tag_name"].is_string() => std::slice::from_ref(answer),
        (Channel::Beta | Channel::Alpha, serde_json::Value::Array(list)) => list.as_slice(),
        _ => return Err(Failed),
    };
    Ok(newest(tag_names(releases), channel))
}

/// Fixed limits of the request: OS TLS stack and root store, https only, no redirects, 10 s in
/// all, and the two headers that are sent. Nothing identifies the user or the machine.
// Limitation: only a proxy named in the environment is used (ALL_PROXY, HTTPS_PROXY, HTTP_PROXY,
// upper or lower case, with NO_PROXY honoured); one set only in the OS settings is not.
fn config() -> ureq::config::Config {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // Without the OS roots named here this TLS stack has no roots at all and the request fails.
    let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(TIMEOUT))
        .user_agent(format!("kcfits/{VERSION}"))
        .accept("application/vnd.github+json")
        .build()
}

/// The one function that uses the network: a single GET.
fn fetch(url: &str) -> Result<serde_json::Value, ureq::Error> {
    let mut response = config().new_agent().get(url).call()?;
    // With no redirects followed a 3xx arrives as a plain response.
    if response.status() != 200 {
        return Err(ureq::Error::StatusCode(response.status().as_u16()));
    }
    response.body_mut().with_config().limit(MAX_BODY).read_json()
}

/// Asks GitHub once: the newest version `channel` may see, None when there is no such release.
pub fn check(channel: Channel) -> Result<Option<Version>, Failed> {
    match fetch(&endpoint(channel)) {
        Ok(answer) => read(channel, &answer),
        // The latest-release address answers 404 while no stable release exists.
        Err(ureq::Error::StatusCode(404)) if channel == Channel::Stable => Ok(None),
        Err(_) => Err(Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Channel::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }
    fn json(s: &str) -> serde_json::Value {
        serde_json::from_str(s).unwrap()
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
        let p = |found: &str, c| pending(Version::parse(found), c, &run);
        assert_eq!(p("1.0.1", Stable), Some(v("1.0.1")));
        assert_eq!(p("1.0.0", Stable), None, "the same version: the user updated");
        assert_eq!(p("0.9.0", Stable), None);
        assert_eq!(p("1.1.0-beta.1", Stable), None, "left the beta channel");
        assert_eq!(p("1.1.0-beta.1", Beta), Some(v("1.1.0-beta.1")));
        assert_eq!(p("1.1.0-beta.1.alpha.1", Beta), None);
        assert_eq!(p("1.1.0-beta.1.alpha.1", Alpha), Some(v("1.1.0-beta.1.alpha.1")));
        assert_eq!(pending(Some(run), Beta, &v("1.0.0-beta.3")), Some(run), "stable after its betas");
        assert_eq!(pending(None, Alpha, &run), None);
    }

    /// The flag at start comes from the settings alone, and `update_check = false` hides it.
    #[test]
    fn flag_from_settings() {
        let run = v("1.0.0");
        let s = |found: &str, channel: &str, on| Settings { update_found: Version::parse(found), update_channel: channel.into(), update_check: on, ..Settings::default() };
        assert_eq!(flag(&s("1.1.0", "", true), &run), Some(v("1.1.0")));
        assert_eq!(flag(&s("1.1.0", "", false), &run), None, "switched off");
        assert_eq!(flag(&s("1.1.0-beta.1", "", true), &run), None, "not visible on the build's channel");
        assert_eq!(flag(&s("1.1.0-beta.1", "beta", true), &run), Some(v("1.1.0-beta.1")));
        assert_eq!(flag(&s("1.1.0-beta.1", "beta", false), &run), None);
        assert_eq!(flag(&s("1.1.0-beta.1", "nightly", true), &run), None, "a bad channel falls back to the build's");
        assert_eq!(flag(&s("1.0.0", "alpha", true), &run), None);
        assert_eq!(flag(&Settings::default(), &run), None);
    }

    /// An answer never lowers a stored update: it survives an answer of only older or invisible
    /// versions, and one with nothing at all.
    #[test]
    fn answer_never_downgrades() {
        let run = v("0.1.0");
        let m = |stored: &str, found: &str, c| merged(Version::parse(stored), Version::parse(found), c, &run).map(|v| v.to_string());
        // Stored newer stable; the list holds only pre-releases and an older stable.
        let list = json(r#"[{"tag_name": "v0.3.0-beta.2"}, {"tag_name": "v0.3.0-beta.1.alpha.4"}, {"tag_name": "v0.1.0"}]"#);
        let found = newest(tag_names(list.as_array().unwrap()), Stable);
        assert_eq!(found, Some(run));
        assert_eq!(merged(Some(v("0.2.0")), found, Stable, &run), Some(v("0.2.0")));
        assert_eq!(m("0.2.0", "", Stable).as_deref(), Some("0.2.0"), "empty answer");
        assert_eq!(m("0.2.0", "0.1.5", Stable).as_deref(), Some("0.2.0"), "older answer");
        assert_eq!(m("0.2.0", "0.3.0", Stable).as_deref(), Some("0.3.0"), "newer answer");
        assert_eq!(m("", "0.2.0", Stable).as_deref(), Some("0.2.0"));
        assert_eq!(m("0.2.0-beta.1", "0.1.5", Stable).as_deref(), Some("0.1.5"), "stored is no longer visible");
        assert_eq!(m("0.2.0-beta.1", "0.2.0-beta.1.alpha.1", Beta).as_deref(), Some("0.2.0-beta.1"));
        assert_eq!(m("0.1.0", "0.1.0", Stable), None, "neither is newer than this build");
        assert_eq!(m("0.0.9", "", Alpha), None);
        assert_eq!(m("", "", Alpha), None);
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

    /// A check starts only when switched on and due, and the start itself is recorded so the next
    /// one is an hour away even if no answer is ever stored.
    #[test]
    fn start_of_a_check() {
        let now = 1_800_000_000;
        let s = |on, checked| Settings { update_check: on, update_checked: checked, ..Settings::default() };
        for (name, mut set, start) in [
            ("switched off, never checked", s(false, 0), false),
            ("switched off, long ago", s(false, now - 10 * INTERVAL), false),
            ("not due", s(true, now - INTERVAL + 1), false),
            ("checked just now", s(true, now), false),
            ("never checked", s(true, 0), true),
            ("due", s(true, now - INTERVAL), true),
            ("clock set back a little", s(true, now + 1), true),
            ("stored time far in the future", s(true, u64::MAX), true),
        ] {
            let before = set.clone();
            assert_eq!(begin(&mut set, now), start, "{name}");
            let after = if start { Settings { update_checked: after_failure(now), ..before } } else { before };
            assert_eq!(set, after, "{name}");
            if start {
                assert!(!begin(&mut set, now) && !begin(&mut set, now + RETRY - 1), "{name}: no second start within the hour");
                assert!(begin(&mut set, now + RETRY), "{name}");
            }
        }
    }

    #[test]
    fn release_page() {
        assert_eq!(release_url(&v("1.2.3")), "https://github.com/chvvkumar/kc_fitsviewer/releases/tag/v1.2.3");
        assert_eq!(release_url(&v("2.0.0-beta.1.alpha.4")), "https://github.com/chvvkumar/kc_fitsviewer/releases/tag/v2.0.0-beta.1.alpha.4");
        assert!(pending(Some(running()), Alpha, &running()).is_none() && running().to_string() == VERSION);
    }

    /// Stable asks for the latest release, the other channels for the list.
    #[test]
    fn address_by_channel() {
        assert_eq!(endpoint(Stable), "https://api.github.com/repos/chvvkumar/kc_fitsviewer/releases/latest");
        for c in [Beta, Alpha] {
            assert_eq!(endpoint(c), "https://api.github.com/repos/chvvkumar/kc_fitsviewer/releases?per_page=100");
        }
    }

    #[test]
    fn request_limits() {
        use ureq::config::AutoHeaderValue;
        use ureq::tls::{RootCerts, TlsProvider};
        let c = config();
        let header = |h: &AutoHeaderValue| if let AutoHeaderValue::Provided(s) = h { s.to_string() } else { String::new() };
        assert!(c.https_only() && c.max_redirects() == 0);
        assert_eq!(c.timeouts().global, Some(Duration::from_secs(10)));
        assert_eq!((header(c.user_agent()), header(c.accept())), (format!("kcfits/{VERSION}"), "application/vnd.github+json".to_string()));
        assert_eq!(c.tls_config().provider(), TlsProvider::NativeTls);
        assert!(matches!(c.tls_config().root_certs(), RootCerts::PlatformVerifier) && !c.tls_config().disable_verification());
        assert_eq!(MAX_BODY, 4 * 1024 * 1024);
    }

    #[test]
    fn list_answer() {
        let list = json(
            r#"[
            {"tag_name": "v0.3.0-beta.1", "draft": false, "prerelease": true, "html_url": "https://example.com/evil", "name": "x"},
            {"tag_name": "v0.4.0", "draft": true},
            {"tag_name": "v0.2.0", "draft": false, "body": "notes"},
            {"tag_name": "v0.2.1"},
            {"tag_name": "v0.2.2", "draft": "true"},
            {"tag_name": "v0.2.3", "draft": 1},
            {"tag_name": 7},
            {"name": "no tag"},
            "text",
            {"tag_name": "release-1"}
        ]"#,
        );
        let tags: Vec<&str> = tag_names(list.as_array().unwrap()).collect();
        assert_eq!(tags, ["v0.3.0-beta.1", "v0.2.0", "v0.2.1", "v0.2.2", "v0.2.3", "release-1"], "only a true flag marks a draft");
        assert_eq!(read(Beta, &list), Ok(Some(v("0.3.0-beta.1"))));
        assert_eq!(read(Alpha, &list), Ok(Some(v("0.3.0-beta.1"))));
        assert_eq!(read(Alpha, &json("[]")), Ok(None));
        assert_eq!(read(Beta, &json(r#"[{"tag_name": "v0.3.0-beta.1.alpha.1"}, {"tag_name": "junk"}]"#)), Ok(None));
        // The list is not what the stable address answers, and an error object is no list.
        assert_eq!(read(Stable, &list), Err(Failed));
        for wrong in [r#"{"message": "API rate limit exceeded"}"#, r#"{"tag_name": "v9.0.0"}"#, "null", "7", r#""v9.0.0""#] {
            assert_eq!(read(Beta, &json(wrong)), Err(Failed), "{wrong}");
        }
    }

    #[test]
    fn latest_answer() {
        let one = |tag: &str| json(&format!(r#"{{"tag_name": {tag}, "draft": false, "prerelease": false, "html_url": "https://example.com/evil"}}"#));
        assert_eq!(read(Stable, &one(r#""v0.2.0""#)), Ok(Some(v("0.2.0"))));
        for nothing in [r#""v0.2.0-beta.1""#, r#""0.2.0""#, r#""v0.2.0/../x""#, r#""latest""#] {
            assert_eq!(read(Stable, &one(nothing)), Ok(None), "{nothing}");
        }
        assert_eq!(read(Stable, &json(r#"{"tag_name": "v0.2.0", "draft": true}"#)), Ok(None));
        for wrong in [r#"[{"tag_name": "v0.2.0"}]"#, "null", r#""v0.2.0""#, r#"{"message": "Not Found"}"#, r#"{"tag_name": 7}"#, r#"{"tag_name": null}"#] {
            assert_eq!(read(Stable, &json(wrong)), Err(Failed), "{wrong}");
        }
        assert_eq!(read(Alpha, &one(r#""v0.2.0""#)), Err(Failed));
    }
}
