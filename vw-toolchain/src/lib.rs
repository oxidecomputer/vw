// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! Which vendor toolchain, at which release, a workspace builds with.
//!
//! ```toml
//! [toolchain]
//! name = "vivado"
//! version = "2026.2"
//! ```
//!
//! A workspace says this in `vw.toml`, so it travels with the branch: one
//! that has moved to a new release and one that has not each get the
//! toolchain they were written against.
//!
//! The one definition is shared by everything that has to agree about it —
//! the configuration loader, the client, the service that picks an image and
//! the worker that checks what it actually started. What is specific to a
//! vendor is a [`ToolchainName`]; supporting another means adding a variant
//! there and following the compiler.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A vendor toolchain vw knows how to build with.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ToolchainName {
    /// AMD Vivado.
    Vivado,
}

impl ToolchainName {
    pub const ALL: [ToolchainName; 1] = [Self::Vivado];

    /// How it is spelled in `vw.toml` and in an image's name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Vivado => "vivado",
        }
    }
}

impl fmt::Display for ToolchainName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A toolchain release, as its vendor numbers it: `2025.1`, `2025.1.1`.
///
/// Always numbers separated by dots, checked on the way in. It becomes part
/// of an image's name, where a `.` has to be written `-`, and restricting it
/// to numbers is what makes that reversible.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct ToolchainVersion(String);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "'{0}' is not a toolchain version; expected numbers separated by dots, \
     like 2025.1"
)]
pub struct InvalidVersion(String);

impl ToolchainVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ToolchainVersion {
    type Error = InvalidVersion;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let numeric = |part: &str| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
        };
        // More than one component, so a year on its own is a mistake rather
        // than a release nobody will ever publish an image for.
        if value.contains('.') && value.split('.').all(numeric) {
            Ok(Self(value))
        } else {
            Err(InvalidVersion(value))
        }
    }
}

impl From<ToolchainVersion> for String {
    fn from(value: ToolchainVersion) -> Self {
        value.0
    }
}

impl std::str::FromStr for ToolchainVersion {
    type Err = InvalidVersion;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.to_owned().try_into()
    }
}

impl fmt::Display for ToolchainVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A vendor toolchain at a particular release.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    /// Which vendor's.
    pub name: ToolchainName,
    /// Which release of it.
    pub version: ToolchainVersion,
}

/// What a workspace that names no toolchain gets: Vivado 2025.1.
///
/// A fixed answer rather than "the newest there is". Every workspace, client
/// and image from before toolchains could be named was on this release, so it
/// is what their silence means — and it must go on meaning that, or
/// publishing a new release would move all of them at once.
impl Default for Toolchain {
    fn default() -> Self {
        Self {
            name: ToolchainName::Vivado,
            version: ToolchainVersion(String::from("2025.1")),
        }
    }
}

impl fmt::Display for Toolchain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.version)
    }
}

/// The fewest digits a build stamp has: a date, `20260917`. Longer than any
/// component of a version, which is what tells the two apart.
const MIN_STAMP: usize = 8;

impl Toolchain {
    /// The toolchain a cloud image carries, going by its name.
    ///
    /// Images are named `vw-<toolchain>-<version>-<build stamp>`, with the
    /// version's dots written as hyphens because an Oxide name cannot hold a
    /// dot: `vw-vivado-2026-2-20261224204600`. The names are an interface
    /// with `vw-cloud-images`, which publishes them.
    ///
    /// Vivado images from before the version was in the name have only the
    /// stamp, and are [`Toolchain::default`].
    ///
    /// Parsed rather than matched by prefix, because `vw-vivado-2025-1-` is
    /// also how an image of 2025.1.1 starts. `None` for anything that is not
    /// a toolchain image, `vw-base-vivado-2025-1` included: that is what one
    /// is built from, and has no agent on it.
    pub fn of_image(image: &str) -> Option<Self> {
        let rest = image.strip_prefix("vw-")?;
        let (name, rest) = ToolchainName::ALL.into_iter().find_map(|name| {
            let rest = rest.strip_prefix(name.as_str())?.strip_prefix('-')?;
            Some((name, rest))
        })?;

        let (version, stamp) = match rest.rsplit_once('-') {
            Some((version, stamp)) => (Some(version), stamp),
            None => (None, rest),
        };
        if stamp.len() < MIN_STAMP || !stamp.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }

        match version {
            Some(version) => Some(Self {
                name,
                version: version.replace('-', ".").try_into().ok()?,
            }),
            None => {
                let before = Self::default();
                (name == before.name).then_some(before)
            }
        }
    }

    /// Whether a tool reporting itself as `reported` is this toolchain.
    ///
    /// An update to a release counts as the release: a Vivado 2025.1 install
    /// with the first update applied still lives in `2025.1` and calls itself
    /// `2025.1.1`. The reverse does not hold — a workspace that asks for the
    /// update needs it.
    pub fn is_satisfied_by(&self, reported: &str) -> bool {
        reported
            .strip_prefix(self.version.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn vivado(version: &str) -> Toolchain {
        Toolchain {
            name: ToolchainName::Vivado,
            version: version.parse().unwrap(),
        }
    }

    #[test]
    fn an_image_says_which_release_it_carries() {
        for (image, version) in [
            ("vw-vivado-2026-2-20261224204600", "2026.2"),
            ("vw-vivado-2025-1-20261224204600", "2025.1"),
            ("vw-vivado-2025-1-1-20261224204600", "2025.1.1"),
        ] {
            assert_eq!(Toolchain::of_image(image), Some(vivado(version)));
        }
    }

    /// Every image published before versions were in the name was 2025.1.
    #[test]
    fn an_image_with_no_release_in_its_name_is_the_default() {
        for image in ["vw-vivado-20260917123456", "vw-vivado-20260101"] {
            assert_eq!(Toolchain::of_image(image), Some(Toolchain::default()));
        }
    }

    #[test]
    fn other_images_carry_no_toolchain() {
        for image in [
            "vw-base-vivado-2025-1",
            "vw-base-vivado-2025-1-20261224204600",
            "vw-helios-20261224204600",
            "vw-artifact-20261224204600",
            "vw-vivado-2026-2",
            "vw-vivado-mine-20261224204600",
            "vw-vivado-",
            "ubuntu-24-04-20260108",
        ] {
            assert_eq!(Toolchain::of_image(image), None, "{image}");
        }
    }

    #[test]
    fn a_version_is_numbers_and_dots() {
        for good in ["2025.1", "2025.1.1", "24.3.1"] {
            assert!(good.parse::<ToolchainVersion>().is_ok(), "{good}");
        }
        for bad in ["", "2025", "2025.", ".1", "2025-1", "v2025.1", "latest"] {
            assert!(bad.parse::<ToolchainVersion>().is_err(), "{bad}");
        }
    }

    #[test]
    fn an_update_satisfies_its_release_and_nothing_else_does() {
        assert!(vivado("2025.1").is_satisfied_by("2025.1"));
        assert!(vivado("2025.1").is_satisfied_by("2025.1.1"));
        assert!(!vivado("2025.1").is_satisfied_by("2025.10"));
        assert!(!vivado("2025.1").is_satisfied_by("2026.2"));
        assert!(!vivado("2025.1.1").is_satisfied_by("2025.1"));
    }

    #[test]
    fn it_reads_out_of_toml() {
        let read: Toolchain =
            toml::from_str("name = \"vivado\"\nversion = \"2026.2\"").unwrap();
        assert_eq!(read, vivado("2026.2"));

        // A vendor vw does not support, a bare float, and a typo.
        for bad in [
            "name = \"quartus\"\nversion = \"24.3\"",
            "name = \"vivado\"\nversion = 2026.2",
            "name = \"vivado\"\nversion = \"2026.2\"\nverison = \"2025.1\"",
        ] {
            assert!(toml::from_str::<Toolchain>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn it_survives_the_wire() {
        let json = serde_json::to_string(&vivado("2026.2")).unwrap();
        assert_eq!(json, r#"{"name":"vivado","version":"2026.2"}"#);
        assert_eq!(
            serde_json::from_str::<Toolchain>(&json).unwrap(),
            vivado("2026.2")
        );
    }
}
