//! The next Riff release, as GitHub publishes it, seen by the current and the next version.

use player_releases::{Repo, Version, parse_latest_response, parse_version};

/// Body of `GET /repos/{owner}/{repo}/releases/latest`. `tests/test_release.py` renders this
/// same template and compares it with the prepared release and the packaged file names.
const RESPONSE: &str = include_str!("data/upgrade.json");

#[test]
fn next_release_updates_the_old_version_and_not_itself() {
    let old = parse_version(env!("CARGO_PKG_VERSION")).unwrap();
    let new = Version::new(old.major, old.minor + 1, 0);
    check_upgrade(old, new);
}

#[test]
fn current_release_upgrades_the_previous_version_in_the_changelog() {
    let mut releases = include_str!("../CHANGELOG.md")
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .filter_map(|name| parse_version(name).ok());
    let current = releases.next().expect("missing current release");
    let previous = releases.next().expect("missing previous release");
    assert_eq!(current.to_string(), env!("CARGO_PKG_VERSION"));
    check_upgrade(previous, current);
}

fn check_upgrade(old: Version, new: Version) {
    let repo = Repo::parse("test/riff").unwrap();
    let body = RESPONSE.replace("{version}", &new.to_string());
    let template: serde_json::Value = serde_json::from_str(RESPONSE).unwrap();
    let installers: Vec<_> = template["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| asset["name"].as_str().unwrap())
        .filter(|name| *name != "SHA256SUMS")
        .collect();
    assert_eq!(installers.len(), 5);

    for installer in installers {
        let check = |current: &Version| {
            parse_latest_response(&repo, current, 200, body.as_bytes(), Some(installer)).unwrap()
        };
        let update = check(&old).unwrap_or_else(|| panic!("{old} must see {new}: {installer}"));
        assert_eq!(update.version, new);
        assert_eq!(update.tag, format!("v{new}"));
        assert_eq!(update.notes, "- Новый звук\n- Новый вид");
        assert_eq!(
            update.release_url,
            format!("https://github.com/test/riff/releases/tag/v{new}")
        );
        let name = installer.replace("{version}", &new.to_string());
        assert_eq!(
            update.installer_url.unwrap(),
            format!("https://github.com/test/riff/releases/download/v{new}/{name}")
        );
        assert!(
            check(&new).is_none(),
            "{new} must ignore itself: {installer}"
        );
    }
}
