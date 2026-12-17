//! Checks on an unpacked Soloist executable before it becomes `current`.
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

/// Spotify's Apple Developer team, which signs the macOS builds. A macro, so
/// `concat!` can build the other constants from it.
#[cfg(target_os = "macos")]
macro_rules! spotify_team {
    () => {
        "2FNC3A47ZF"
    };
}

#[cfg(target_os = "macos")]
pub const SPOTIFY_TEAM_ID: &str = spotify_team!();

/// What vouches for an installed build on this system. Spotify publishes no
/// signature or checksum for the Linux archives, so only HTTPS covers them.
#[cfg(target_os = "macos")]
pub const VERIFIED_BY: &str = concat!("apple-developer-id:", spotify_team!());
#[cfg(not(target_os = "macos"))]
pub const VERIFIED_BY: &str = "https-only";

const SMOKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct BuildInfo {
    pub version: String,
    /// The build time in Unix seconds, which starts the 90-day lifetime.
    pub built_at: Option<u64>,
}

/// Reads `soloist 2.0.0.2 build 1796342530 (20261204) (...)`.
pub fn parse_version(output: &str) -> Option<BuildInfo> {
    let mut words = output.lines().next()?.split_whitespace();
    if words.next()? != "soloist" {
        return None;
    }
    let version = words.next()?;
    if version.len() > 32
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_+".contains(&byte))
    {
        return None;
    }
    let built_at = match (words.next(), words.next()) {
        (Some("build"), Some(stamp)) => stamp.parse().ok(),
        _ => None,
    };
    Some(BuildInfo {
        version: version.to_string(),
        built_at,
    })
}

/// Runs `soloist --version`: a build that cannot even print its version on
/// this machine must not replace one that works.
pub async fn smoke(binary: &Path) -> Result<BuildInfo> {
    let run = tokio::process::Command::new(binary)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(SMOKE_TIMEOUT, run)
        .await
        .map_err(|_| anyhow::anyhow!("`soloist --version` did not finish"))?
        .context("could not run the downloaded Soloist")?;
    if !output.status.success() {
        bail!("`soloist --version` failed with {}", output.status);
    }
    let printed = [output.stdout, output.stderr].concat();
    let printed = String::from_utf8_lossy(&printed[..printed.len().min(4096)]).into_owned();
    parse_version(&printed).context("the downloaded executable did not print a Soloist version")
}

pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// The value of the single `TeamIdentifier=` line of `codesign -dvv`. An
/// unsigned or ad-hoc signed file prints `not set`; two such lines are a
/// forgery attempt, so both give `None`.
#[cfg(target_os = "macos")]
fn team_identifier(details: &str) -> Option<&str> {
    let mut teams = details
        .lines()
        .filter_map(|line| line.strip_prefix("TeamIdentifier="));
    let team = teams.next()?;
    let well_formed = team.len() == 10 && team.bytes().all(|byte| byte.is_ascii_alphanumeric());
    (well_formed && teams.next().is_none()).then_some(team)
}

/// Fails unless Apple's `codesign` accepts the signature as an intact
/// Developer ID signature by Spotify's team.
#[cfg(target_os = "macos")]
pub fn platform_signature(binary: &Path) -> Result<()> {
    const CODESIGN: &str = "/usr/bin/codesign";
    // Chains to Apple's root through a Developer ID certificate of the team;
    // a self-signed certificate that only names the team does not pass.
    const REQUIREMENT: &str = concat!(
        "-R=anchor apple generic",
        " and certificate 1[field.1.2.840.113635.100.6.2.6] exists",
        " and certificate leaf[field.1.2.840.113635.100.6.1.13] exists",
        " and certificate leaf[subject.OU] = \"",
        spotify_team!(),
        "\"",
    );
    let verified = std::process::Command::new(CODESIGN)
        .args(["--verify", "--strict", "--deep", REQUIREMENT])
        .arg(binary)
        .output()
        .context("could not run /usr/bin/codesign")?;
    if !verified.status.success() {
        bail!(
            "the Soloist code signature is not valid: {}",
            String::from_utf8_lossy(&verified.stderr).trim()
        );
    }
    let details = std::process::Command::new(CODESIGN)
        .arg("-dvv")
        .arg(binary)
        .output()
        .context("could not run /usr/bin/codesign")?;
    if !details.status.success()
        || team_identifier(&String::from_utf8_lossy(&details.stderr)) != Some(SPOTIFY_TEAM_ID)
    {
        bail!("the Soloist executable is not signed by Spotify (team {SPOTIFY_TEAM_ID})");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn platform_signature(_binary: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_line_gives_the_version_and_the_build_time() {
        let line = "soloist 2.0.0.2 build 1796342530 (20261204) (g9ed23c064a) (macos/aarch64)\n";
        assert_eq!(
            parse_version(line),
            Some(BuildInfo {
                version: "2.0.0.2".into(),
                built_at: Some(1_796_342_530),
            })
        );
        assert_eq!(parse_version("soloist 2.1").unwrap().built_at, None);
        assert_eq!(
            parse_version("soloist 2.1 build soon").unwrap().built_at,
            None
        );
        for junk in ["", "librespot 1.0", "soloist", "soloist $(reboot)"] {
            assert_eq!(parse_version(junk), None, "{junk}");
        }
    }

    #[test]
    fn a_hostile_version_line_names_no_version_or_no_build_time() {
        assert!(parse_version(&format!("soloist {}", "1".repeat(32))).is_some());
        for junk in [
            format!("soloist {}", "1".repeat(33)),
            "soloist 2.1/../../etc".into(),
            "soloist 2.1\u{0}".into(),
            "soloist wersja-ą".into(),
            "soloist \"2.1\"".into(),
            "\nsoloist 2.1".into(),
            " ".into(),
        ] {
            assert_eq!(parse_version(&junk), None, "{junk:?}");
        }
        for stamp in ["-1", "1.5", "0x10", "18446744073709551616", "１２３"] {
            let line = format!("soloist 2.1 build {stamp}");
            assert_eq!(parse_version(&line).unwrap().built_at, None, "{stamp}");
        }
        assert_eq!(
            parse_version("soloist 2.1 build 18446744073709551615")
                .unwrap()
                .built_at,
            Some(u64::MAX)
        );
        assert_eq!(parse_version("soloist 2.1 built 5").unwrap().built_at, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_one_exact_team_identifier_line_names_the_signer() {
        let spotify = "Executable=/tmp/soloist\nIdentifier=com.spotify.soloist\n\
            Authority=Developer ID Application: Spotify (2FNC3A47ZF)\n\
            Authority=Developer ID Certification Authority\nAuthority=Apple Root CA\n\
            TeamIdentifier=2FNC3A47ZF\nSealed Resources=none\n";
        assert_eq!(team_identifier(spotify), Some(SPOTIFY_TEAM_ID));
        assert_eq!(
            team_identifier("Identifier=a\nTeamIdentifier=not set\n"),
            None,
            "an ad-hoc signature has no team"
        );
        assert_eq!(
            team_identifier("TeamIdentifier=ABCDE12345\n"),
            Some("ABCDE12345")
        );
        assert_eq!(
            team_identifier("Identifier=TeamIdentifier=2FNC3A47ZF\nTeamIdentifier=not set\n"),
            None,
            "the team is not read from another field"
        );
        assert_eq!(
            team_identifier("TeamIdentifier=ABCDE12345\nTeamIdentifier=2FNC3A47ZF\n"),
            None,
            "two team lines are refused"
        );
        assert_eq!(team_identifier("TeamIdentifier=2FNC3A47ZF evil\n"), None);
        assert_eq!(team_identifier(""), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_unsigned_file_fails_the_signature_check() {
        let root = crate::private::test_dir("codesign");
        let file = root.join("soloist");
        std::fs::write(&file, b"#!/bin/sh\necho not signed\n").unwrap();
        assert!(platform_signature(&file).is_err());
        assert!(platform_signature(&root.join("missing")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
