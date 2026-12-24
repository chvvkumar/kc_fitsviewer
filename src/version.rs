//! Version grammar shared by the build script and the update check. Only std: `build.rs`
//! compiles this file as well.
//! Grammar, exactly: `X.Y.Z` (stable), `X.Y.Z-beta.N`, `X.Y.Z-beta.N.alpha.M`. Numbers are decimal
//! without leading zeros. Nothing else parses.

/// Ordered by what a channel may see: each channel sees itself and the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    Stable,
    Beta,
    Alpha,
}

impl Channel {
    pub fn parse(s: &str) -> Option<Channel> {
        match s {
            "stable" => Some(Channel::Stable),
            "beta" => Some(Channel::Beta),
            "alpha" => Some(Channel::Alpha),
            _ => None,
        }
    }

    /// Whether a build on this channel is offered versions of channel `other`.
    pub fn sees(self, other: Channel) -> bool {
        other <= self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    /// Beta number and, for an alpha, its number; None is a stable version.
    pre: Option<(u64, Option<u64>)>,
}

fn number(s: &str) -> Option<u64> {
    // `parse` alone would accept a leading `+`.
    let plain = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    plain.then(|| s.parse().ok())?
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (s, None),
        };
        let mut it = core.split('.').map(number);
        let core = [it.next()??, it.next()??, it.next()??];
        if it.next().is_some() {
            return None;
        }
        let pre = match pre.map(|p| p.split('.').collect::<Vec<_>>()).as_deref() {
            None => None,
            Some(["beta", n]) => Some((number(n)?, None)),
            Some(["beta", n, "alpha", m]) => Some((number(n)?, Some(number(m)?))),
            Some(_) => return None,
        };
        Some(Version { core, pre })
    }

    pub fn channel(&self) -> Channel {
        match self.pre {
            None => Channel::Stable,
            Some((_, None)) => Channel::Beta,
            Some((_, Some(_))) => Channel::Alpha,
        }
    }

    /// `X.Y.Z` as written in `Cargo.toml`.
    pub fn core(&self) -> String {
        let [x, y, z] = self.core;
        format!("{x}.{y}.{z}")
    }
}

impl Ord for Version {
    /// Semver order: a pre-release sorts before its stable version, `beta.N` before `beta.N.alpha.M`.
    fn cmp(&self, other: &Version) -> std::cmp::Ordering {
        let key = |v: &Version| (v.core, v.pre.is_none(), v.pre);
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Version) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.core())?;
        match self.pre {
            None => Ok(()),
            Some((n, None)) => write!(f, "-beta.{n}"),
            Some((n, Some(m))) => write!(f, "-beta.{n}.alpha.{m}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar() {
        for good in ["0.1.0", "1.0.0", "10.20.30", "2.0.0-beta.0", "2.0.0-beta.12", "2.0.0-beta.1.alpha.2", "0.0.0-beta.0.alpha.0", "18446744073709551615.0.0"] {
            assert_eq!(Version::parse(good).map(|v| v.to_string()).as_deref(), Some(good), "{good}");
        }
        for bad in [
            "", "1", "1.0", "1.0.0.0", "v1.0.0", "1.0.0 ", " 1.0.0", "01.0.0", "1.00.0", "1.0.00", "+1.0.0", "1.-1.0", "1.0.x",
            "1..0", "1.0.0-", "1.0.0-rc1", "1.0.0-rc.1", "1.0.0-beta", "1.0.0-beta.", "1.0.0-beta.01", "1.0.0-beta.1.", "1.0.0-Beta.1",
            "1.0.0-alpha.1", "1.0.0-beta.1.alpha", "1.0.0-beta.1.alpha.01", "1.0.0-beta.1.alpha.1.2", "1.0.0-beta.1-alpha.1",
            "1.0.0-beta.1.beta.2", "1.0.0+build", "1.0.0-beta.1+b", "18446744073709551616.0.0", "1.0.0\n", "1.0.0/../x", "١.0.0",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn order() {
        let chain = ["1.0.0", "2.0.0-beta.0.alpha.1", "2.0.0-beta.1", "2.0.0-beta.1.alpha.1", "2.0.0-beta.2", "2.0.0", "2.0.1-beta.0", "2.1.0", "10.0.0"];
        let v: Vec<Version> = chain.iter().map(|s| Version::parse(s).unwrap()).collect();
        for (i, a) in v.iter().enumerate() {
            for (j, b) in v.iter().enumerate() {
                assert_eq!(a.cmp(b), i.cmp(&j), "{} vs {}", chain[i], chain[j]);
            }
        }
    }

    #[test]
    fn channels() {
        let ch = |s| Version::parse(s).unwrap().channel();
        assert_eq!((ch("1.2.3"), ch("1.2.3-beta.4"), ch("1.2.3-beta.4.alpha.5")), (Channel::Stable, Channel::Beta, Channel::Alpha));
        use Channel::*;
        let seen = |c: Channel| [Stable, Beta, Alpha].map(|o| c.sees(o));
        assert_eq!((seen(Stable), seen(Beta), seen(Alpha)), ([true, false, false], [true, true, false], [true, true, true]));
        assert_eq!((Channel::parse("stable"), Channel::parse("beta"), Channel::parse("alpha")), (Some(Stable), Some(Beta), Some(Alpha)));
        for bad in ["", "Stable", "nightly", " beta", "alpha "] {
            assert_eq!(Channel::parse(bad), None, "{bad:?}");
        }
    }
}
