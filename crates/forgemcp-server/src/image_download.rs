//! Download the file object supplied by the host's `openai/fileParams` bridge.
//!
//! This is a Core-owned HTTPS operation, not a Shell operation. Never read
//! Tunnel credentials, log signed URLs or proxy credentials, or turn an
//! attachment ID into a guessed URL. The caller owns the destination path.

use forgemcp_workspace::{ImageFileInput, MAX_IMAGE_BYTES, WorkspaceError, WorkspaceResult};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
use reqwest::{Client, Response, StatusCode, Url};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DOWNLOAD_URL_CHARS: usize = 16_384;
const MAX_RESOLVED_ADDRESSES: usize = 32;

pub(crate) async fn download_image(
    file: &ImageFileInput,
    cancellation: CancellationToken,
) -> WorkspaceResult<Vec<u8>> {
    let url = validate_file_reference(file)?;
    tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            Err(WorkspaceError::denied("Image download was cancelled; no image was written."))
        }
        result = tokio::time::timeout(DOWNLOAD_TIMEOUT, download_validated(url)) => {
            result.map_err(|_| WorkspaceError::denied(
                "Image download exceeded 60 seconds; no image was written. Obtain a fresh file reference before retrying.",
            ))?
        }
    }
}

fn validate_file_reference(file: &ImageFileInput) -> WorkspaceResult<Url> {
    if file.file_id.trim().is_empty()
        || file.file_id.chars().count() > 1_024
        || file.mime_type.chars().count() > 256
        || file.file_name.chars().count() > 1_000
    {
        return Err(WorkspaceError::denied(
            "Image file reference fields are invalid.",
        ));
    }
    let value = &file.download_url;
    if value.is_empty()
        || value.chars().count() > MAX_DOWNLOAD_URL_CHARS
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(WorkspaceError::denied("Image download URL is invalid."));
    }
    let url =
        Url::parse(value).map_err(|_| WorkspaceError::denied("Image download URL is invalid."))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default() != Some(443)
        || !matches!(url.host(), Some(url::Host::Domain(_)))
    {
        return Err(WorkspaceError::denied(
            "Image download requires an HTTPS DNS hostname on port 443, without user credentials or a fragment.",
        ));
    }
    Ok(url)
}

async fn download_validated(url: Url) -> WorkspaceResult<Vec<u8>> {
    let host = url
        .host_str()
        .ok_or_else(|| WorkspaceError::denied("Image download URL has no hostname."))?
        .to_owned();
    let resolved = tokio::net::lookup_host((host.as_str(), 443))
        .await
        .map_err(|_| WorkspaceError::denied("Image download hostname could not be resolved."))?
        .collect::<Vec<_>>();
    let addresses = checked_addresses(resolved)?;

    let client = download_client(&host, &addresses)?;
    let response = client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(download_error)?;
    read_response(response).await
}

fn download_client(host: &str, addresses: &[SocketAddr]) -> WorkspaceResult<Client> {
    // Use reqwest's standard environment/system proxy settings by default.
    // Checked addresses pin direct connections. HTTP CONNECT proxies resolve
    // the original hostname themselves and are trusted egress infrastructure.
    // Keep that hostname in the URL for end-to-end TLS/SNI verification.
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .timeout(DOWNLOAD_TIMEOUT)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .resolve_to_addrs(host, addresses)
        .build()
        .map_err(|_| WorkspaceError::denied("Image HTTPS client could not be initialized."))
}

fn checked_addresses(mut addresses: Vec<SocketAddr>) -> WorkspaceResult<Vec<SocketAddr>> {
    if addresses.is_empty()
        || addresses.len() > MAX_RESOLVED_ADDRESSES
        || addresses
            .iter()
            .any(|address| !public_address(address.ip()))
    {
        return Err(WorkspaceError::denied(
            "Image download hostname must resolve exclusively to public Internet addresses.",
        ));
    }
    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_broadcast()
                || address.is_multicast()
                || address.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(address) => {
            let [a, b, ..] = address.segments();
            // Only public global-unicast space. Exclude mapped IPv4, NAT64,
            // link-local/ULA, special-use 2001::/23, 6to4 and documentation.
            (a & 0xe000) == 0x2000
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x2002
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

async fn read_response(mut response: Response) -> WorkspaceResult<Vec<u8>> {
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(WorkspaceError::denied(
                "Image download authorization was denied or expired; obtain a fresh file reference.",
            ));
        }
        status if status.is_redirection() => {
            return Err(WorkspaceError::denied(
                "Image download redirects are not followed; provide a direct HTTPS file download URL.",
            ));
        }
        status => {
            return Err(WorkspaceError::denied(format!(
                "Image download failed with HTTP status {}.",
                status.as_u16()
            )));
        }
    }
    if let Some(encoding) = response.headers().get(CONTENT_ENCODING)
        && encoding.to_str().ok() != Some("identity")
    {
        return Err(WorkspaceError::denied(
            "Image download must return the original unencoded file bytes.",
        ));
    }
    let declared = response.content_length();
    if declared.is_some_and(|length| length == 0 || length > MAX_IMAGE_BYTES as u64) {
        return Err(WorkspaceError::denied(
            "Image download must contain 1 through 10485760 bytes.",
        ));
    }
    let mut data = Vec::with_capacity(declared.unwrap_or(32_768) as usize);
    while let Some(chunk) = response.chunk().await.map_err(download_error)? {
        append_bounded(&mut data, &chunk)?;
    }
    if data.is_empty() || declared.is_some_and(|length| length != data.len() as u64) {
        return Err(WorkspaceError::denied(
            "Image download was empty or incomplete.",
        ));
    }
    Ok(data)
}

fn append_bounded(data: &mut Vec<u8>, chunk: &[u8]) -> WorkspaceResult<()> {
    if chunk.len() > MAX_IMAGE_BYTES.saturating_sub(data.len()) {
        return Err(WorkspaceError::denied(
            "Image download exceeds the 10485760-byte limit.",
        ));
    }
    data.extend_from_slice(chunk);
    Ok(())
}

fn download_error(error: reqwest::Error) -> WorkspaceError {
    // Do not return error Display/Debug: those can contain the signed URL.
    WorkspaceError::denied(if error.is_timeout() {
        "Image HTTPS transfer timed out; obtain a fresh file reference before retrying."
    } else {
        "Image HTTPS transfer failed; check Core network access and the file reference."
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;
    use std::time::Instant;

    fn file(url: &str) -> ImageFileInput {
        ImageFileInput {
            download_url: url.to_owned(),
            file_id: "file-test".to_owned(),
            mime_type: String::new(),
            file_name: String::new(),
        }
    }

    #[test]
    fn accepts_a_native_file_reference_without_optional_metadata() {
        assert!(
            validate_file_reference(&file("https://files.example.com/image?signature=test"))
                .is_ok()
        );
        let mut missing_id = file("https://files.example.com/image");
        missing_id.file_id.clear();
        assert!(validate_file_reference(&missing_id).is_err());
    }

    #[test]
    fn rejects_local_references_credentials_and_non_https_sources() {
        for url in [
            "sandbox:/mnt/data/image.png",
            "/mnt/data/image.png",
            "file:///image.png",
            "data:image/png,anything",
            "http://files.example.com/image",
            "https://user:password@files.example.com/image",
            "https://files.example.com:8443/image",
            "https://files.example.com/image#fragment",
            "https://127.0.0.1/image",
            "https://[::1]/image",
            "https://8.8.8.8/image",
            " https://files.example.com/image",
            "https://files.example.com/\nimage",
        ] {
            assert!(
                validate_file_reference(&file(url)).is_err(),
                "unexpectedly accepted source"
            );
        }
    }

    #[test]
    fn rejects_private_special_use_and_mixed_dns_answers() {
        for address in [
            "0.0.0.0",
            "10.1.2.3",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.0.1",
            "100.64.0.1",
            "192.0.0.1",
            "192.88.99.1",
            "198.18.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "64:ff9b::7f00:1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::1",
        ] {
            assert!(!public_address(address.parse().unwrap()), "{address}");
        }
        for address in [
            "1.1.1.1",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(public_address(address.parse().unwrap()), "{address}");
        }
        assert!(checked_addresses(Vec::new()).is_err());
        assert!(
            checked_addresses(vec![
                "8.8.8.8:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap()
            ])
            .is_err()
        );
    }

    #[test]
    fn enforces_streamed_size_without_trusting_content_length() {
        let mut data = vec![0; MAX_IMAGE_BYTES - 1];
        append_bounded(&mut data, &[1]).unwrap();
        assert!(append_bounded(&mut data, &[2]).is_err());
        assert_eq!(data.len(), MAX_IMAGE_BYTES);
    }

    // Loopback is used only by response/proxy fixtures. Production validates
    // public DNS answers and pins them for direct connections.
    fn response_server(wire: Vec<u8>) -> (String, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let task = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "fixture was not contacted");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
                assert!(request.len() < 16_384);
            }
            // Early rejection is expected for oversize/invalid responses.
            let _ = stream.write_all(&wire);
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}/image"), task)
    }

    async fn read_fixture(wire: Vec<u8>) -> WorkspaceResult<Vec<u8>> {
        let (url, task) = response_server(wire);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = client.get(url).send().await.unwrap();
        let result = read_response(response).await;
        task.join().unwrap();
        result
    }

    #[test]
    fn default_download_client_uses_https_proxy_and_preserves_the_tls_hostname() {
        let (proxy, task) = response_server(
            b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        );
        // Set proxy variables only in a child process. Rust 2024 environment
        // mutation in the concurrent test process would require unsafe code.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "image_download::tests::https_proxy_fixture_child",
                "--nocapture",
            ])
            .env("FORGEMCP_IMAGE_PROXY_TEST", "1")
            .env("HTTPS_PROXY", &proxy)
            .env("https_proxy", &proxy)
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .unwrap();
        let request = task.join().unwrap();
        assert!(output.status.success(), "proxy fixture child failed");
        assert!(request.starts_with("CONNECT image.example.invalid:443 HTTP/1.1\r\n"));
    }

    #[tokio::test]
    async fn https_proxy_fixture_child() {
        if std::env::var("FORGEMCP_IMAGE_PROXY_TEST").as_deref() != Ok("1") {
            return;
        }
        let addresses = checked_addresses(vec!["1.1.1.1:443".parse().unwrap()]).unwrap();
        let client = download_client("image.example.invalid", &addresses).unwrap();
        let error = client
            .get("https://image.example.invalid/image")
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .expect_err("proxy fixture must reject the CONNECT request");
        assert!(error.is_connect());
    }

    #[tokio::test]
    async fn transfers_multi_megabyte_payload_without_changing_bytes() {
        let body = vec![0xa7; 3 * 1024 * 1024];
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        wire.extend_from_slice(&body);
        assert_eq!(read_fixture(wire).await.unwrap(), body);
    }

    #[tokio::test]
    async fn handles_chunked_transfer_and_rejects_redirect_empty_and_expired_responses() {
        let body = read_fixture(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec()).await.unwrap();
        assert_eq!(body, b"abcde");
        for wire in [
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/private\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10485761\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\n\r\nabc",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabc",
        ] {
            assert!(read_fixture(wire.as_bytes().to_vec()).await.is_err());
        }
    }

    #[tokio::test]
    async fn cancelled_download_does_not_resolve_or_connect() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result =
            download_image(&file("https://never-resolve.invalid/image"), cancellation).await;
        assert!(result.unwrap_err().message().contains("cancelled"));
    }
}
