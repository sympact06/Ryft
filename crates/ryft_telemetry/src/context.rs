//! What a session runs on. Events don't repeat it: it travels once per
//! session, so events recorded before an update stay with the old version.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::event::Semver;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Context {
    pub app_version: Semver,
    pub os: Os,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<MajorMinor>,
    pub arch: Arch,
    pub install_kind: InstallKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<Locale>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_version: Option<MajorMinor>,
}

impl Context {
    /// Reads the operating system and locale; git's version follows once
    /// git is found.
    pub fn detect(app_version: Semver, install_kind: InstallKind) -> Context {
        Context {
            app_version,
            os: Os::current(),
            os_version: sysinfo::System::os_version()
                .as_deref()
                .and_then(MajorMinor::parse),
            arch: Arch::current(),
            install_kind,
            locale: sys_locale::get_locale().as_deref().and_then(Locale::parse),
            git_version: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Macos,
    Windows,
    Linux,
    Other,
}

impl Os {
    pub fn current() -> Os {
        match std::env::consts::OS {
            "macos" => Os::Macos,
            "windows" => Os::Windows,
            "linux" => Os::Linux,
            _ => Os::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    Aarch64,
    X86_64,
    Other,
}

impl Arch {
    pub fn current() -> Arch {
        match std::env::consts::ARCH {
            "aarch64" => Arch::Aarch64,
            "x86_64" => Arch::X86_64,
            _ => Arch::Other,
        }
    }
}

/// How the running copy was installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    /// A macOS `.app` bundle, which updates itself.
    MacBundle,
    /// Any other release build, such as a Windows or Linux executable.
    Standalone,
    /// A debug build, sending only when `RYFT_TELEMETRY=1`.
    Development,
}

/// A version reduced to `major.minor`, such as `26.1` or `2.47`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MajorMinor {
    pub major: u32,
    pub minor: u32,
}

impl MajorMinor {
    /// Reads the first `major[.minor]` in `text`, so `git version 2.47.1
    /// (Apple Git-154)` gives `2.47`.
    pub fn parse(text: &str) -> Option<MajorMinor> {
        let start = text.find(|character: char| character.is_ascii_digit())?;
        let mut numbers = text[start..]
            .split(|character: char| !character.is_ascii_digit())
            .take(2);
        let major = numbers.next()?.parse().ok()?;
        let minor = numbers
            .next()
            .filter(|_| text[start..].contains('.'))
            .and_then(|minor| minor.parse().ok())
            .unwrap_or(0);
        Some(MajorMinor { major, minor })
    }
}

impl fmt::Display for MajorMinor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)
    }
}

impl Serialize for MajorMinor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for MajorMinor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        MajorMinor::parse(&text).ok_or_else(|| de::Error::custom("not a version"))
    }
}

/// A language with an optional region, such as `nl-NL` or `en`; scripts
/// and extensions are dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locale(String);

impl Locale {
    pub fn parse(text: &str) -> Option<Locale> {
        let text = text.split(['.', '@']).next()?;
        let mut parts = text.split(['-', '_']);
        let language = parts.next()?;
        if !(2..=3).contains(&language.len())
            || !language
                .chars()
                .all(|character| character.is_ascii_alphabetic())
        {
            return None;
        }
        let language = language.to_ascii_lowercase();
        let region = parts.find(|part| {
            (part.len() == 2
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphabetic()))
                || (part.len() == 3 && part.chars().all(|character| character.is_ascii_digit()))
        });
        Some(Locale(match region {
            Some(region) => format!("{language}-{}", region.to_ascii_uppercase()),
            None => language,
        }))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for Locale {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Locale {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Locale::parse(&text).ok_or_else(|| de::Error::custom("not a locale"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_locales_are_reduced() {
        let git = MajorMinor::parse("git version 2.47.1 (Apple Git-154)").unwrap();
        assert_eq!(git.to_string(), "2.47");
        assert_eq!(MajorMinor::parse("26.1").unwrap().to_string(), "26.1");
        assert_eq!(MajorMinor::parse("11").unwrap().to_string(), "11.0");
        assert_eq!(Locale::parse("nl-NL").unwrap().as_str(), "nl-NL");
        assert_eq!(Locale::parse("zh-Hans-CN").unwrap().as_str(), "zh-CN");
        assert_eq!(Locale::parse("en_US.UTF-8").unwrap().as_str(), "en-US");
        assert_eq!(Locale::parse("es-419").unwrap().as_str(), "es-419");
        assert_eq!(Locale::parse("C"), None);
    }
}
