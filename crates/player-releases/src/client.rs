use semver::Version;
use ureq::Agent;

use crate::parser::parse_latest_response_with_limit;
use crate::validate::Repo;
use crate::{CheckOptions, Error, GITHUB_ACCEPT_HEADER, MAX_RESPONSE_BYTES, ReleaseUpdate};

/// GitHub REST API version header value recommended by GitHub documentation.
const GITHUB_API_VERSION: &str = "2026-03-10";

/// Transport input buffer size (32 KiB instead of ureq's 128 KiB default to keep RAM low).
const INPUT_BUFFER_BYTES: usize = 32 * 1024;
/// Transport output buffer size (8 KiB — request headers are < 512 bytes).
const OUTPUT_BUFFER_BYTES: usize = 8 * 1024;
/// Maximum HTTP response header block size (32 KiB).
const MAX_HEADER_BYTES: usize = 32 * 1024;

pub(crate) fn fetch_latest_release(
    repo: &Repo,
    current: &Version,
    options: &CheckOptions<'_>,
) -> Result<Option<ReleaseUpdate>, Error> {
    let agent = build_agent(options, true);
    let url = repo.api_latest_release_url();
    execute_request(&agent, &url, repo, current, options)
}

fn build_agent(options: &CheckOptions<'_>, https_only: bool) -> Agent {
    let timeout = Some(options.timeout);
    let config = Agent::config_builder()
        .https_only(https_only)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .input_buffer_size(INPUT_BUFFER_BYTES)
        .output_buffer_size(OUTPUT_BUFFER_BYTES)
        .max_response_header_size(MAX_HEADER_BYTES)
        .timeout_global(timeout)
        .timeout_connect(timeout)
        .timeout_per_read(timeout)
        .timeout_per_write(timeout)
        .user_agent(options.user_agent)
        .accept(GITHUB_ACCEPT_HEADER)
        .build();
    Agent::new_with_config(config)
}

fn execute_request(
    agent: &Agent,
    url: &str,
    repo: &Repo,
    current: &Version,
    options: &CheckOptions<'_>,
) -> Result<Option<ReleaseUpdate>, Error> {
    let mut response = agent
        .get(url)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .call()
        .map_err(map_ureq_error)?;

    let status_code = response.status().as_u16();
    if status_code != 200 {
        return parse_latest_response_with_limit(
            repo,
            current,
            status_code,
            &[],
            options.asset_template,
            options.max_notes_chars,
        );
    }

    if let Some(len) = response.body().content_length()
        && len > MAX_RESPONSE_BYTES as u64
    {
        return Err(Error::ResponseTooLarge);
    }

    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES as u64)
        .read_to_vec()
        .map_err(map_ureq_error)?;

    parse_latest_response_with_limit(
        repo,
        current,
        status_code,
        &body,
        options.asset_template,
        options.max_notes_chars,
    )
}

fn map_ureq_error(err: ureq::Error) -> Error {
    match err {
        ureq::Error::Timeout(_) => Error::Timeout,
        ureq::Error::BodyExceedsLimit(_) | ureq::Error::LargeResponseHeader(_, _) => {
            Error::ResponseTooLarge
        }
        ureq::Error::StatusCode(403) => Error::Forbidden,
        ureq::Error::StatusCode(429) => Error::RateLimited,
        ureq::Error::StatusCode(code) => Error::HttpStatus(code),
        other => Error::Network(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::validate::parse_version;

    fn spawn_single_response_server(
        raw_response: Vec<u8>,
        delay_before_body: Option<Duration>,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");

            let mut req_buf = Vec::with_capacity(1024);
            let mut chunk = [0_u8; 512];
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }

            if let Some(delay) = delay_before_body {
                thread::sleep(delay);
            }

            let _ = stream.write_all(&raw_response);
            let _ = stream.flush();
            String::from_utf8_lossy(&req_buf).into_owned()
        });

        (
            format!("http://{addr}/repos/owner/riff/releases/latest"),
            handle,
        )
    }

    #[test]
    fn production_agent_rejects_plain_http() {
        let options = CheckOptions::new().with_timeout(Duration::from_secs(1));
        let agent = build_agent(&options, true);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let err = execute_request(
            &agent,
            "http://127.0.0.1:9/repos/owner/riff/releases/latest",
            &repo,
            &current,
            &options,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Network(msg) if msg.contains("https")));
    }

    #[test]
    fn sends_expected_headers_without_token_and_parses_200() {
        let body = br####"{
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "html_url": "https://evil.example/fake",
            "body": "### Release 0.2.0\n* Lower memory footprint",
            "assets": [
                {
                    "name": "Riff_0.2.0_amd64.deb",
                    "state": "uploaded",
                    "browser_download_url": "https://evil.example/malware.deb"
                }
            ]
        }"####;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let mut raw = response.into_bytes();
        raw.extend_from_slice(body);

        let (url, server) = spawn_single_response_server(raw, None);
        let options = CheckOptions::new()
            .with_user_agent("RiffTest/0.1.0")
            .with_asset_template(Some("Riff_{version}_amd64.deb"))
            .with_timeout(Duration::from_secs(2));
        let agent = build_agent(&options, false);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let update = execute_request(&agent, &url, &repo, &current, &options)
            .unwrap()
            .expect("expected update");

        let captured_req = server.join().expect("server thread");
        let lower_req = captured_req.to_ascii_lowercase();
        assert!(captured_req.starts_with("GET /repos/owner/riff/releases/latest HTTP/1.1\r\n"));
        assert!(lower_req.contains("accept: application/vnd.github+json\r\n"));
        assert!(lower_req.contains("user-agent: rifftest/0.1.0\r\n"));
        assert!(lower_req.contains("x-github-api-version: 2026-03-10\r\n"));
        assert!(!lower_req.contains("authorization:"));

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
    }

    #[test]
    fn enforces_one_mib_limit_on_chunked_stream() {
        // Send chunked response with 1 MiB + 1 byte payload (no Content-Length header).
        let payload_len = MAX_RESPONSE_BYTES + 1;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:X}\r\n",
            payload_len
        );
        let mut raw = Vec::with_capacity(header.len() + payload_len + 16);
        raw.extend_from_slice(header.as_bytes());
        raw.resize(header.len() + payload_len, b' ');
        raw.extend_from_slice(b"\r\n0\r\n\r\n");

        let (url, server) = spawn_single_response_server(raw, None);
        let options = CheckOptions::new().with_timeout(Duration::from_secs(3));
        let agent = build_agent(&options, false);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let err = execute_request(&agent, &url, &repo, &current, &options).unwrap_err();
        let _ = server.join();
        assert_eq!(err, Error::ResponseTooLarge);
    }

    #[test]
    fn enforces_one_mib_limit_on_content_length_header() {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{}}",
            MAX_RESPONSE_BYTES + 1
        );
        let (url, server) = spawn_single_response_server(header.into_bytes(), None);
        let options = CheckOptions::new().with_timeout(Duration::from_secs(2));
        let agent = build_agent(&options, false);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let err = execute_request(&agent, &url, &repo, &current, &options).unwrap_err();
        let _ = server.join();
        assert_eq!(err, Error::ResponseTooLarge);
    }

    #[test]
    fn does_not_follow_redirects() {
        let raw = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        let (url, server) = spawn_single_response_server(raw, None);
        let options = CheckOptions::new().with_timeout(Duration::from_secs(2));
        let agent = build_agent(&options, false);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let err = execute_request(&agent, &url, &repo, &current, &options).unwrap_err();
        let _ = server.join();
        assert_eq!(err, Error::HttpStatus(302));
    }

    #[test]
    fn maps_404_403_429_and_timeout() {
        for (raw_status, expected) in [
            ("404 Not Found", Ok(None)),
            ("403 Forbidden", Err(Error::Forbidden)),
            ("429 Too Many Requests", Err(Error::RateLimited)),
        ] {
            let raw = format!(
                "HTTP/1.1 {raw_status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .into_bytes();
            let (url, server) = spawn_single_response_server(raw, None);
            let options = CheckOptions::new().with_timeout(Duration::from_secs(2));
            let agent = build_agent(&options, false);
            let repo = Repo::parse("owner/riff").unwrap();
            let current = parse_version("0.1.0").unwrap();

            let actual = execute_request(&agent, &url, &repo, &current, &options);
            let _ = server.join();
            assert_eq!(actual, expected);
        }

        // Timeout case
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec();
        let (url, server) = spawn_single_response_server(raw, Some(Duration::from_millis(250)));
        let options = CheckOptions::new().with_timeout(Duration::from_millis(60));
        let agent = build_agent(&options, false);
        let repo = Repo::parse("owner/riff").unwrap();
        let current = parse_version("0.1.0").unwrap();

        let err = execute_request(&agent, &url, &repo, &current, &options).unwrap_err();
        let _ = server.join();
        assert_eq!(err, Error::Timeout);
    }
}
