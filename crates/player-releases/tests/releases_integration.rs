use std::time::Duration;

use player_releases::{
    CheckOptions, DEFAULT_MAX_NOTES_CHARS, Error, MAX_NOTES_CHARS_LIMIT, MAX_RESPONSE_BYTES, Repo,
    Version, check, check_with_options, expand_asset_template, parse_latest_response,
    parse_latest_response_with_limit, parse_version, sanitize_notes,
};

#[test]
fn validates_repo_slugs_strictly() {
    let valid = [
        ("owner/riff", "owner", "riff"),
        ("deezer-community/riff.rs", "deezer-community", "riff.rs"),
        ("org_1/app_2-client", "org_1", "app_2-client"),
        ("a/b", "a", "b"),
        ("A1/0.1_test", "A1", "0.1_test"),
    ];
    for (slug, expected_owner, expected_name) in valid {
        let repo = Repo::parse(slug).unwrap_or_else(|e| panic!("expected valid {slug}: {e}"));
        assert_eq!(repo.owner(), expected_owner);
        assert_eq!(repo.name(), expected_name);
        assert_eq!(repo.to_string(), slug);
        assert_eq!(
            repo.api_latest_release_url(),
            format!(
                "https://api.github.com/repos/{expected_owner}/{expected_name}/releases/latest"
            )
        );
    }

    let max_owner = "a".repeat(39);
    let max_name = "b".repeat(100);
    assert!(Repo::new(&max_owner, &max_name).is_ok());

    let too_long_owner = "a".repeat(40);
    let too_long_name = "b".repeat(101);
    assert_eq!(Repo::new(&too_long_owner, "riff"), Err(Error::InvalidRepo));
    assert_eq!(Repo::new("owner", &too_long_name), Err(Error::InvalidRepo));

    let invalid = [
        "",
        "owner",
        "owner/",
        "/riff",
        "/",
        "owner/riff/extra",
        "-owner/riff",
        "owner-/riff",
        "_owner/riff",
        "owner_/riff",
        "owner/.",
        "owner/..",
        "owner/foo..bar",
        "owner/riff.git",
        "owner/riff.GIT",
        "owner/.git",
        "owner/pul sar",
        " owner/riff",
        "owner/riff ",
        "owner/riff?per_page=100",
        "owner/riff#latest",
        "owner/riff%2f..",
        "owner\\riff",
        "https://github.com/owner/riff",
        "owner@github.com/riff",
        "владелец/пульсар",
        "owner/pul\0sar",
        "owner/pul\nsar",
    ];
    for bad in invalid {
        assert_eq!(
            Repo::parse(bad),
            Err(Error::InvalidRepo),
            "slug {bad:?} must be rejected"
        );
        // Must fail fast before any network activity.
        assert_eq!(check(bad, "0.1.0", None), Err(Error::InvalidRepo));
    }
}

#[test]
fn validates_current_version_and_fails_fast() {
    assert_eq!(parse_version("0.1.0").unwrap(), Version::new(0, 1, 0));
    assert_eq!(parse_version("v0.1.0").unwrap(), Version::new(0, 1, 0));
    assert_eq!(
        parse_version("1.2.3-rc.1").unwrap(),
        Version::parse("1.2.3-rc.1").unwrap()
    );

    let invalid = [
        "", "v", "0.1", "1", "v0.1", "vv0.1.0", "V0.1.0", "01.2.3", "0.01.3", " 0.1.0", "0.1.0 ",
        "latest", "0.1.0.0",
    ];
    for bad in invalid {
        assert_eq!(
            parse_version(bad),
            Err(Error::InvalidCurrentVersion),
            "version {bad:?} must be rejected"
        );
        assert_eq!(
            check("owner/riff", bad, None),
            Err(Error::InvalidCurrentVersion)
        );
    }
}

#[test]
fn validates_and_expands_asset_templates() {
    let ver = Version::new(0, 2, 0);
    assert_eq!(
        expand_asset_template("Riff_{version}_amd64.deb", &ver).unwrap(),
        "Riff_0.2.0_amd64.deb"
    );
    assert_eq!(
        expand_asset_template("Riff-v{version}-x86_64.AppImage", &ver).unwrap(),
        "Riff-v0.2.0-x86_64.AppImage"
    );
    assert_eq!(
        expand_asset_template("Riff_{version}_aarch64.dmg", &ver).unwrap(),
        "Riff_0.2.0_aarch64.dmg"
    );
    assert_eq!(
        expand_asset_template("Riff_{version}_x64-setup.exe", &ver).unwrap(),
        "Riff_0.2.0_x64-setup.exe"
    );
    assert_eq!(
        expand_asset_template("RiffSetup.msi", &ver).unwrap(),
        "RiffSetup.msi"
    );

    let invalid_templates = [
        "",
        "   ",
        "../Riff_{version}.deb",
        "linux/Riff_{version}.deb",
        "win\\Riff_{version}.exe",
        ".Riff_{version}.deb",
        "-Riff_{version}.deb",
        "Riff_{version}.deb.",
        "Riff..{version}.deb",
        "Riff_{VERSION}_amd64.deb",
        "Riff_{ver}_amd64.deb",
        "Riff_{arch}_{version}.deb",
        "Riff_{{version}}_amd64.deb",
        "Riff_{version_amd64.deb",
        "Riff_version}_amd64.deb",
        "Riff_{version} amd64.deb",
        "Riff_{version}_amd64.deb?token=abc",
        "Riff_{version}_amd64.deb#hash",
        "Riff_{version}%2famd64.deb",
        "https://evil.example/Riff_{version}.deb",
    ];
    for bad in invalid_templates {
        assert_eq!(
            expand_asset_template(bad, &ver),
            Err(Error::InvalidAssetTemplate),
            "template {bad:?} must be rejected"
        );
        assert_eq!(
            check("owner/riff", "0.1.0", Some(bad)),
            Err(Error::InvalidAssetTemplate)
        );
    }

    let oversized = format!("Riff_{}_amd64.deb", "a".repeat(120));
    assert_eq!(
        expand_asset_template(&oversized, &ver),
        Err(Error::InvalidAssetTemplate)
    );
}

#[test]
fn validates_check_options_before_network() {
    let bad_ua_cases = [
        "",
        " leading",
        "trailing ",
        "Riff\r\nAuthorization: Bearer secret",
        "Riff\0Agent",
        "Пульсар/0.1",
    ];
    for ua in bad_ua_cases {
        let opts = CheckOptions::new().with_user_agent(ua);
        assert!(matches!(
            check_with_options("owner/riff", "0.1.0", &opts),
            Err(Error::InvalidOptions(_))
        ));
    }

    let long_ua = "a".repeat(257);
    let opts = CheckOptions::new().with_user_agent(&long_ua);
    assert!(matches!(
        check_with_options("owner/riff", "0.1.0", &opts),
        Err(Error::InvalidOptions(_))
    ));

    let zero_timeout = CheckOptions::new().with_timeout(Duration::ZERO);
    assert!(matches!(
        check_with_options("owner/riff", "0.1.0", &zero_timeout),
        Err(Error::InvalidOptions(_))
    ));

    let excessive_timeout = CheckOptions::new().with_timeout(Duration::from_secs(301));
    assert!(matches!(
        check_with_options("owner/riff", "0.1.0", &excessive_timeout),
        Err(Error::InvalidOptions(_))
    ));

    let excessive_notes = CheckOptions::new().with_max_notes_chars(MAX_NOTES_CHARS_LIMIT + 1);
    assert!(matches!(
        check_with_options("owner/riff", "0.1.0", &excessive_notes),
        Err(Error::InvalidOptions(_))
    ));
}

#[test]
fn handles_http_statuses_404_403_429_and_others() {
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 1, 0);

    // 404 without releases -> Ok(None)
    assert_eq!(
        parse_latest_response(
            &repo,
            &current,
            404,
            br#"{"message":"Not Found","documentation_url":"https://docs.github.com/rest"}"#,
            Some("Riff_{version}_amd64.deb")
        ),
        Ok(None)
    );
    assert_eq!(
        parse_latest_response(&repo, &current, 404, b"", None),
        Ok(None)
    );

    // 403 Forbidden / unauthenticated rate limit
    let err_403 = parse_latest_response(
        &repo,
        &current,
        403,
        br#"{"message":"API rate limit exceeded"}"#,
        None,
    )
    .unwrap_err();
    assert_eq!(err_403, Error::Forbidden);
    assert!(err_403.is_rate_limited());
    assert_eq!(err_403.http_status(), Some(403));

    // 429 Too Many Requests
    let err_429 = parse_latest_response(&repo, &current, 429, b"", None).unwrap_err();
    assert_eq!(err_429, Error::RateLimited);
    assert!(err_429.is_rate_limited());
    assert_eq!(err_429.http_status(), Some(429));

    // Other unexpected statuses
    for code in [204, 301, 302, 400, 401, 500, 502, 503] {
        let err = parse_latest_response(&repo, &current, code, b"{}", None).unwrap_err();
        assert_eq!(err, Error::HttpStatus(code));
        assert!(!err.is_rate_limited());
        assert_eq!(err.http_status(), Some(code));
    }
}

#[test]
fn ignores_untrusted_urls_and_requires_strict_asset_match() {
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 1, 0);

    let poisoned_json = br###"{
        "url": "https://evil.example/api/releases/1",
        "html_url": "https://evil.example/phishing-page",
        "assets_url": "https://evil.example/assets",
        "upload_url": "https://evil.example/upload",
        "tarball_url": "javascript:alert(1)",
        "zipball_url": "file:///etc/passwd",
        "tag_name": "v0.2.0",
        "draft": false,
        "prerelease": false,
        "body": "## Release v0.2.0\r\n* Ship `Riff_0.2.0_amd64.deb` with [fixes](https://evil.example/click)",
        "assets": [
            {
                "name": "Riff_0.2.0_arm64.deb",
                "state": "uploaded",
                "browser_download_url": "https://evil.example/arm64.deb"
            },
            {
                "name": "Riff_0.2.0_amd64.deb",
                "state": "uploaded",
                "url": "https://evil.example/asset-api",
                "browser_download_url": "https://evil.example/trojan_amd64.deb"
            }
        ]
    }"###;

    let update = parse_latest_response(
        &repo,
        &current,
        200,
        poisoned_json,
        Some("Riff_{version}_amd64.deb"),
    )
    .unwrap()
    .expect("update expected");

    assert_eq!(update.version, Version::new(0, 2, 0));
    assert_eq!(update.tag, "v0.2.0");
    assert_eq!(
        update.release_url,
        "https://github.com/owner/riff/releases/tag/v0.2.0"
    );
    assert_eq!(
        update.installer_url.as_deref(),
        Some("https://github.com/owner/riff/releases/download/v0.2.0/Riff_0.2.0_amd64.deb")
    );
    assert_eq!(
        update.notes,
        "Release v0.2.0\n- Ship Riff_0.2.0_amd64.deb with fixes"
    );
    assert!(!update.notes.contains("evil.example"));

    // Case difference in expected filename must NOT match (`installer_url` becomes `None`,
    // while `release_url` is still returned).
    let case_mismatch = parse_latest_response(
        &repo,
        &current,
        200,
        poisoned_json,
        Some("riff_{version}_amd64.deb"),
    )
    .unwrap()
    .expect("update expected");
    assert_eq!(case_mismatch.installer_url, None);
    assert_eq!(
        case_mismatch.release_url,
        "https://github.com/owner/riff/releases/tag/v0.2.0"
    );

    // No template requested -> `installer_url` is `None`.
    let without_template = parse_latest_response(&repo, &current, 200, poisoned_json, None)
        .unwrap()
        .expect("update expected");
    assert_eq!(without_template.installer_url, None);
}

#[test]
fn ignores_incomplete_or_missing_assets() {
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 1, 0);

    // GitHub sets `"state": "starter"` when an asset upload failed / has not finished.
    let starter_asset_json = br#"{
        "tag_name": "v0.2.0",
        "draft": false,
        "prerelease": false,
        "assets": [
            { "name": "Riff_0.2.0_amd64.deb", "state": "starter" }
        ]
    }"#;
    let update = parse_latest_response(
        &repo,
        &current,
        200,
        starter_asset_json,
        Some("Riff_{version}_amd64.deb"),
    )
    .unwrap()
    .expect("release still exists");
    assert_eq!(update.installer_url, None);

    // `"assets": null` and missing `"assets"` must not fail JSON parsing.
    for json in [
        br#"{"tag_name":"v0.2.0","assets":null,"body":null}"#.as_slice(),
        br#"{"tag_name":"v0.2.0"}"#.as_slice(),
    ] {
        let res =
            parse_latest_response(&repo, &current, 200, json, Some("Riff_{version}_amd64.deb"))
                .unwrap()
                .expect("update expected");
        assert_eq!(res.installer_url, None);
        assert_eq!(res.notes, "");
    }
}

#[test]
fn handles_semver_v_prefix_older_same_prerelease_and_draft() {
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 2, 0);

    // Tag without `v` prefix when newer -> canonical URLs use the exact validated tag `0.3.0`.
    let no_v_json = br#"{
        "tag_name": "0.3.0",
        "assets": [{ "name": "Riff_0.3.0_amd64.deb" }]
    }"#;
    let update = parse_latest_response(
        &repo,
        &current,
        200,
        no_v_json,
        Some("Riff_{version}_amd64.deb"),
    )
    .unwrap()
    .expect("newer release");
    assert_eq!(update.version, Version::new(0, 3, 0));
    assert_eq!(update.tag, "0.3.0");
    assert_eq!(
        update.release_url,
        "https://github.com/owner/riff/releases/tag/0.3.0"
    );
    assert_eq!(
        update.installer_url.as_deref(),
        Some("https://github.com/owner/riff/releases/download/0.3.0/Riff_0.3.0_amd64.deb")
    );

    // Same version, older version, build-metadata-only difference, draft, prerelease flag,
    // and SemVer pre-release tag must all return `Ok(None)`.
    let ignored_payloads = [
        r#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"0.2.0","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"v0.2.0+20261230","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"v0.1.9","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"v0.0.1","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"v1.0.0","draft":true,"prerelease":false}"#,
        r#"{"tag_name":"untagged-draft","draft":true,"prerelease":false}"#,
        r#"{"tag_name":"v1.0.0","draft":false,"prerelease":true}"#,
        r#"{"tag_name":"v1.0.0-alpha.1","draft":false,"prerelease":false}"#,
        r#"{"tag_name":"v0.2.1-rc.1","draft":false,"prerelease":false}"#,
    ];
    for payload in ignored_payloads {
        assert_eq!(
            parse_latest_response(&repo, &current, 200, payload.as_bytes(), None),
            Ok(None),
            "payload {payload} should be ignored"
        );
    }

    // Upgrading from a local pre-release (`0.2.0-rc.1`) to stable `v0.2.0` SHOULD report an update.
    let rc_current = Version::parse("0.2.0-rc.1").unwrap();
    let stable_json = br#"{"tag_name":"v0.2.0","draft":false,"prerelease":false}"#;
    let upgraded = parse_latest_response(&repo, &rc_current, 200, stable_json, None)
        .unwrap()
        .expect("0.2.0 is newer than 0.2.0-rc.1");
    assert_eq!(upgraded.version, Version::new(0, 2, 0));
}

#[test]
fn rejects_corrupt_json_invalid_tags_and_oversized_responses() {
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 1, 0);

    // Exact 1 MiB response succeeds; 1 MiB + 1 byte fails with ResponseTooLarge.
    let prefix = b"{\"tag_name\":\"v0.2.0\",\"body\":\"\"";
    let suffix = b"}";
    let pad_len = MAX_RESPONSE_BYTES - prefix.len() - suffix.len();
    let mut exact_mib = Vec::with_capacity(MAX_RESPONSE_BYTES);
    exact_mib.extend_from_slice(prefix);
    exact_mib.resize(prefix.len() + pad_len, b' ');
    exact_mib.extend_from_slice(suffix);
    assert_eq!(exact_mib.len(), MAX_RESPONSE_BYTES);
    assert!(
        parse_latest_response(&repo, &current, 200, &exact_mib, None)
            .unwrap()
            .is_some()
    );

    exact_mib.insert(prefix.len(), b' ');
    assert_eq!(exact_mib.len(), MAX_RESPONSE_BYTES + 1);
    assert_eq!(
        parse_latest_response(&repo, &current, 200, &exact_mib, None),
        Err(Error::ResponseTooLarge)
    );

    // Malformed JSON / wrong root types / invalid UTF-8
    let bad_json_inputs: &[&[u8]] = &[
        b"",
        b"not json",
        b"<html><body>502 Bad Gateway</body></html>",
        b"null",
        b"[]",
        b"{}",
        b"{\"tag_name\":123}",
        b"{\"tag_name\":null}",
        b"{\"tag_name\":\"v0.2.0\"",
        b"{\"tag_name\":\"v0.2.0\",\"body\":\"\xff\xfe\"}",
    ];
    for raw in bad_json_inputs {
        assert!(
            matches!(
                parse_latest_response(&repo, &current, 200, raw, None),
                Err(Error::InvalidJson(_))
            ),
            "expected InvalidJson for {raw:?}"
        );
    }

    // Invalid SemVer tags on published releases
    let bad_tags = [
        "",
        "v",
        "nightly",
        "latest",
        "v0.2",
        "V0.2.0",
        "vv0.2.0",
        "v01.2.0",
        " v0.2.0",
        "v0.2.0 ",
        "v0.2.0/../../evil",
        "v0.2.0?foo=bar",
    ];
    for tag in bad_tags {
        let body = format!(r#"{{"tag_name":{tag:?},"draft":false,"prerelease":false}}"#);
        assert!(
            matches!(
                parse_latest_response(&repo, &current, 200, body.as_bytes(), None),
                Err(Error::InvalidReleaseTag(_))
            ),
            "tag {tag:?} must fail validation"
        );
    }
}

#[test]
fn sanitizes_and_bounds_release_notes() {
    let raw = "\
<!-- auto-generated comment: Привет 🚀 -->\r\n\
<script>/* Привет 🎵 */ fetch('https://evil.example')</script>\
<style>.hidden /* Кириллица */ { display: none; }</style>\
## Что нового в v0.2.0 ##\r\n\
\r\n\
\r\n\
* Уменьшено потребление памяти (< 45 MiB) и CPU < 2%\r\n\
+ Исправлен **звук** в `WebView` ([PR #15](https://github.com/owner/riff/pull/15))\r\n\
> Пакет `Riff_0.2.0_amd64.deb` для `*.deb` систем\r\n\
<p title=\"Привет 🚀\">Чистая строка<br/>Вторая строка</p>\
Опасные символы: \x1b[31mANSI\x1b[0m\0\u{202E}gpj.exe\u{200B}\u{FEFF}";

    let cleaned = sanitize_notes(raw, DEFAULT_MAX_NOTES_CHARS);
    assert!(!cleaned.contains("auto-generated"));
    assert!(!cleaned.contains("fetch("));
    assert!(!cleaned.contains("display: none"));
    assert!(!cleaned.contains("<p>"));
    assert!(!cleaned.contains("<br/>"));
    assert!(!cleaned.contains('\r'));
    assert!(!cleaned.contains('\0'));
    assert!(!cleaned.contains('\x1b'));
    assert!(!cleaned.contains('\u{202E}'));
    assert!(!cleaned.contains('\u{200B}'));
    assert!(!cleaned.contains('\u{FEFF}'));

    // Math `<` and filenames with `_` / `*` globs must be preserved intact.
    assert!(cleaned.contains("(< 45 MiB) и CPU < 2%"), "got: {cleaned}");
    assert!(cleaned.contains("Riff_0.2.0_amd64.deb"), "got: {cleaned}");
    assert!(cleaned.contains("*.deb"), "got: {cleaned}");
    assert!(
        cleaned.contains("Чистая строка\nВторая строка"),
        "got: {cleaned}"
    );

    // Multi-byte UTF-8 truncation boundary checks (Cyrillic + emoji).
    let unicode_heavy = "Привет🎵Мир🚀".repeat(50);
    assert_eq!(sanitize_notes(&unicode_heavy, 0), "");
    assert_eq!(sanitize_notes(&unicode_heavy, 1), "…");

    for limit in [2, 5, 11, 25, 100] {
        let truncated = sanitize_notes(&unicode_heavy, limit);
        assert!(truncated.ends_with('…'));
        assert!(truncated.chars().count() <= limit);
    }

    // Large notes payload via parser is bounded to custom limit.
    let repo = Repo::parse("owner/riff").unwrap();
    let current = Version::new(0, 1, 0);
    let big_notes = "АБВГД ".repeat(20_000);
    let json = serde_json::json!({
        "tag_name": "v0.2.0",
        "body": big_notes,
    });
    let encoded = serde_json::to_vec(&json).unwrap();
    let parsed = parse_latest_response_with_limit(&repo, &current, 200, &encoded, None, 120)
        .unwrap()
        .unwrap();
    assert!(parsed.notes.chars().count() <= 120);
    assert!(parsed.notes.ends_with('…'));
}

#[test]
fn notes_are_safe_at_every_utf8_lookahead_boundary() {
    for count in 500..525 {
        for prefix in ["<p>", "<!DOCTYPE html>", "<script>", "</p>"] {
            let input = format!("{prefix}{}{}", "x".repeat(count), "🎼Привет".repeat(4));
            assert!(sanitize_notes(&input, 1200).chars().count() <= 1200);
        }
    }
    let long_tag = format!("<{}>", "x".repeat(750));
    assert!(sanitize_notes(&long_tag, 100).chars().count() <= 100);
    assert!(Repo::parse("owner/абвгдe").is_err());
    assert!(Repo::parse("owner/🎼abc").is_err());
}
