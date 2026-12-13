//! Built-in HTTP/1.1 speed test server for self-hosted LAN and VPN testing.
//!
//! Exposes `/__down?bytes=N`, `/__up`, and `/health` using a shared static zeroed buffer
//! (no large per-connection allocations). Supports optional **TLS 1.3** (via `rustls` +
//! `aws-lc-rs`) and constant-time **Bearer token authentication**.

use std::fmt;
use std::io::Read;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustls::ServerConfig as RustlsServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::error::{InstError, Result};
use crate::throttle::ByteLimiter;
use crate::types::{AuthToken, ByteSize, RateLimit};

const MAX_HEADER_LINES: usize = 64;
const MAX_LINE_BYTES: usize = 8 * 1024;
const MAX_PEM_BYTES: usize = 1024 * 1024;
const CHUNK_SIZE: usize = 64 * 1024;
static ZERO_CHUNK: [u8; CHUNK_SIZE] = [0u8; CHUNK_SIZE];

/// PEM-encoded TLS 1.3 certificate chain and private key for [`ServerConfig`].
///
/// Private key bytes are zeroized on drop and scrubbed immediately after the server builds its
/// TLS acceptor.
#[derive(Clone)]
pub struct TlsConfig {
    cert_pem: Vec<u8>,
    key_pem: Zeroizing<Vec<u8>>,
}

impl ZeroizeOnDrop for TlsConfig {}

impl TlsConfig {
    /// Creates a [`TlsConfig`] from in-memory PEM certificate chain and private key bytes.
    pub fn new(cert_pem: impl Into<Vec<u8>>, key_pem: impl Into<Vec<u8>>) -> Self {
        Self {
            cert_pem: cert_pem.into(),
            key_pem: Zeroizing::new(key_pem.into()),
        }
    }

    /// Loads a certificate chain and private key from PEM files on disk.
    pub fn from_pem_files(cert_path: impl AsRef<Path>, key_path: impl AsRef<Path>) -> Result<Self> {
        let mut cert_pem = Vec::new();
        read_pem_bounded(cert_path.as_ref(), &mut cert_pem)?;
        let mut key_pem = Zeroizing::new(Vec::new());
        read_pem_bounded(key_path.as_ref(), &mut key_pem)?;
        Ok(Self { cert_pem, key_pem })
    }

    /// Returns the PEM-encoded X.509 certificate chain.
    pub fn cert_pem(&self) -> &[u8] {
        &self.cert_pem
    }
}

pub(crate) fn read_pem_bounded(path: &Path, buf: &mut Vec<u8>) -> Result<()> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > MAX_PEM_BYTES as u64 {
        return Err(InstError::InvalidConfig(format!(
            "PEM file {} exceeds {MAX_PEM_BYTES} byte limit",
            path.display()
        )));
    }
    // Pre-allocate once so secret reads into Zeroizing<Vec<u8>> avoid unzeroized reallocations.
    buf.reserve_exact(len as usize);
    let mut limited = file.take((MAX_PEM_BYTES + 1) as u64);
    limited.read_to_end(buf)?;
    if buf.len() > MAX_PEM_BYTES {
        return Err(InstError::InvalidConfig(format!(
            "PEM file {} exceeds {MAX_PEM_BYTES} byte limit",
            path.display()
        )));
    }
    Ok(())
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfig")
            .field("cert_pem_len", &self.cert_pem.len())
            .field("key_pem", &"<redacted>")
            .finish()
    }
}

/// Configuration for the built-in speed test server ([`serve`] / [`serve_listener`]).
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Maximum allowed byte count per `/__down` or `/__up` request (default: `100 MiB`).
    pub max_bytes_per_request: ByteSize,
    /// Maximum concurrent TCP connections allowed (default: `128`).
    pub max_connections: usize,
    /// Per-read/write and TLS handshake idle timeout (default: `30s`).
    pub idle_timeout: Duration,
    /// Label advertised in response headers (default: `"LAN"`).
    pub label: String,
    /// Optional Bearer token required on `/__down` and `/__up` (`/health` stays public).
    pub auth_token: Option<AuthToken>,
    /// Optional TLS 1.3 certificate and key; when `None`, serves plain HTTP.
    pub tls: Option<TlsConfig>,
    /// Optional aggregate server-wide throttle for `/__down` responses.
    pub download_limit: Option<RateLimit>,
    /// Optional aggregate server-wide throttle for `/__up` uploads.
    pub upload_limit: Option<RateLimit>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_bytes_per_request: ByteSize::from_mib(100),
            max_connections: 128,
            idle_timeout: Duration::from_secs(30),
            label: "LAN".into(),
            auth_token: None,
            tls: None,
            download_limit: None,
            upload_limit: None,
        }
    }
}

impl ServerConfig {
    /// Parses and verifies `tls` PEM materials up front.
    pub fn validate(&self) -> Result<()> {
        if let Some(ref tls_cfg) = self.tls {
            let _ = build_tls_acceptor(tls_cfg)?;
        }
        Ok(())
    }
}

/// Bind `addr` and serve `/__down?bytes=N`, `/__up`, and `/health` until `cancel` fires.
pub async fn serve(
    addr: SocketAddr,
    config: ServerConfig,
    cancel: CancellationToken,
) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_listener(listener, config, cancel).await
}

/// Serve speed test endpoints on an already-bound `TcpListener` until `cancel` fires.
pub async fn serve_listener(
    listener: TcpListener,
    config: ServerConfig,
    cancel: CancellationToken,
) -> Result<()> {
    // Move `tls` out so raw PEM private key bytes are dropped and zeroized before serving.
    let tls_acceptor = match config.tls {
        Some(tls_cfg) => Some(build_tls_acceptor(&tls_cfg)?),
        None => None,
    };

    let label = sanitize_header_value(&config.label);
    let shared = Arc::new(SharedState {
        max_bytes: config.max_bytes_per_request.as_usize(),
        idle_timeout: config.idle_timeout,
        label,
        auth_token: config.auth_token,
        download_limiter: config.download_limit.map(ByteLimiter::new),
        upload_limiter: config.upload_limit.map(ByteLimiter::new),
    });
    let permits = Arc::new(Semaphore::new(config.max_connections.max(1)));

    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let (stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(_) => continue,
        };

        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            drop(stream);
            continue;
        };

        let _ = stream.set_nodelay(true);
        let state = Arc::clone(&shared);
        let acceptor = tls_acceptor.clone();
        let conn_cancel = cancel.child_token();

        tokio::spawn(async move {
            let _permit = permit;
            match acceptor {
                Some(acceptor) => {
                    let tls_stream = tokio::select! {
                        _ = conn_cancel.cancelled() => return,
                        res = timeout(state.idle_timeout, acceptor.accept(stream)) => match res {
                            Ok(Ok(s)) => s,
                            _ => return,
                        },
                    };
                    let _ = handle_connection(tls_stream, peer, state, conn_cancel).await;
                }
                None => {
                    let _ = handle_connection(stream, peer, state, conn_cancel).await;
                }
            }
        });
    }

    Ok(())
}

fn build_tls_acceptor(tls: &TlsConfig) -> Result<TlsAcceptor> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&tls.cert_pem)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| InstError::InvalidConfig(format!("invalid TLS certificate PEM: {err}")))?;
    if certs.is_empty() {
        return Err(InstError::InvalidConfig(
            "TLS certificate PEM contains no certificates".into(),
        ));
    }

    let key = PrivateKeyDer::from_pem_slice(&tls.key_pem)
        .map_err(|err| InstError::InvalidConfig(format!("invalid TLS private key PEM: {err}")))?;

    // Enforce TLS 1.3 only using rustls's aws-lc-rs provider (supports hybrid PQ key exchange).
    let mut cfg = RustlsServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|err| InstError::InvalidConfig(format!("failed to configure TLS 1.3: {err}")))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|err| InstError::InvalidConfig(format!("TLS cert/key mismatch: {err}")))?;

    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

struct SharedState {
    max_bytes: usize,
    idle_timeout: Duration,
    label: String,
    auth_token: Option<AuthToken>,
    download_limiter: Option<ByteLimiter>,
    upload_limiter: Option<ByteLimiter>,
}

async fn handle_connection<S>(
    stream: S,
    peer: SocketAddr,
    state: Arc<SharedState>,
    cancel: CancellationToken,
) -> std::io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // HTTP/1.1 is strictly request -> response, so a single BufReader avoids tokio::io::split's
    // internal BiLock mutex and lets POST /__up drain directly from the read buffer (zero-copy).
    let mut io = BufReader::with_capacity(CHUNK_SIZE, stream);
    let mut req_buf = Vec::with_capacity(128);
    let mut hdr_buf = Zeroizing::new(Vec::with_capacity(128));
    let peer_ip = peer.ip().to_string();

    while !cancel.is_cancelled() {
        if !read_line_bounded(&mut io, &mut req_buf, state.idle_timeout, &cancel).await? {
            break;
        }
        let request_line = String::from_utf8_lossy(&req_buf);
        let request_line = request_line.trim_end_matches(['\r', '\n']);
        if request_line.is_empty() {
            continue;
        }

        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("HTTP/1.1");

        let mut content_length: Option<usize> = None;
        let mut has_transfer_encoding = false;
        let mut auth_seen = false;
        let mut authorized = state.auth_token.is_none();
        let mut close_requested = version.eq_ignore_ascii_case("HTTP/1.0");
        let mut header_count = 0usize;
        let mut bad_headers = false;

        loop {
            if !read_line_bounded(&mut io, &mut hdr_buf, state.idle_timeout, &cancel).await? {
                return Ok(());
            }
            if hdr_buf.as_slice() == b"\r\n" || hdr_buf.as_slice() == b"\n" {
                break;
            }
            header_count += 1;
            if header_count > MAX_HEADER_LINES {
                bad_headers = true;
                break;
            }
            let mut scrub_hdr = false;
            {
                let line = String::from_utf8_lossy(&hdr_buf);
                if let Some((name, value)) = line.split_once(':') {
                    let val = value.trim();
                    if name.eq_ignore_ascii_case("content-length") {
                        if content_length.is_some()
                            || val.is_empty()
                            || !val.bytes().all(|b| b.is_ascii_digit())
                        {
                            bad_headers = true;
                            break;
                        }
                        match val.parse::<usize>() {
                            Ok(n) => content_length = Some(n),
                            Err(_) => {
                                bad_headers = true;
                                break;
                            }
                        }
                    } else if name.eq_ignore_ascii_case("transfer-encoding") {
                        has_transfer_encoding = true;
                    } else if name.eq_ignore_ascii_case("authorization") {
                        scrub_hdr = true;
                        if auth_seen {
                            bad_headers = true;
                        } else {
                            auth_seen = true;
                            if let Some(ref expected) = state.auth_token {
                                authorized = is_authorized(Some(val), expected);
                            }
                        }
                    } else if name.eq_ignore_ascii_case("connection")
                        && val
                            .split(',')
                            .any(|part| part.trim().eq_ignore_ascii_case("close"))
                    {
                        close_requested = true;
                    }
                }
            }
            if scrub_hdr {
                hdr_buf.zeroize();
                if bad_headers {
                    break;
                }
            }
        }

        if has_transfer_encoding && content_length.is_some() {
            bad_headers = true;
        }

        if bad_headers {
            let _ = write_simple(
                io.get_mut(),
                "400 Bad Request",
                "",
                true,
                state.idle_timeout,
                &cancel,
            )
            .await;
            break;
        }

        let (path, query) = target.split_once('?').unwrap_or((target, ""));

        if !(method == "GET" && path == "/health") && !authorized {
            write_unauthorized(io.get_mut(), state.idle_timeout, &cancel).await?;
            break;
        }

        match (method, path) {
            ("GET", "/__down") => {
                let bytes = match parse_down_bytes(query, state.max_bytes) {
                    Ok(n) => n,
                    Err(_) => {
                        write_simple(
                            io.get_mut(),
                            "400 Bad Request",
                            "invalid bytes",
                            true,
                            state.idle_timeout,
                            &cancel,
                        )
                        .await?;
                        break;
                    }
                };

                let conn_hdr = if close_requested {
                    "close"
                } else {
                    "keep-alive"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Server: inst-server\r\n\
                     Content-Type: application/octet-stream\r\n\
                     Content-Length: {bytes}\r\n\
                     Cache-Control: no-store, no-transform\r\n\
                     Connection: {conn_hdr}\r\n\
                     colo: {}\r\n\
                     cf-meta-ip: {peer_ip}\r\n\r\n",
                    state.label
                );
                write_all_timed(io.get_mut(), resp.as_bytes(), state.idle_timeout, &cancel).await?;

                let slice_cap = state
                    .download_limiter
                    .as_ref()
                    .map_or(ZERO_CHUNK.len(), |lim| lim.slice_size(ZERO_CHUNK.len()));
                let mut remaining = bytes;
                while remaining > 0 {
                    let n = remaining.min(slice_cap);
                    if let Some(ref lim) = state.download_limiter
                        && !lim.acquire(n, &cancel).await
                    {
                        return Ok(());
                    }
                    write_all_timed(io.get_mut(), &ZERO_CHUNK[..n], state.idle_timeout, &cancel)
                        .await?;
                    remaining -= n;
                }
            }
            ("POST", "/__up") => {
                if has_transfer_encoding {
                    write_simple(
                        io.get_mut(),
                        "411 Length Required",
                        "Content-Length required",
                        true,
                        state.idle_timeout,
                        &cancel,
                    )
                    .await?;
                    break;
                }
                let len = content_length.unwrap_or(0);
                if len > state.max_bytes {
                    write_simple(
                        io.get_mut(),
                        "413 Payload Too Large",
                        "payload exceeds server limit",
                        true,
                        state.idle_timeout,
                        &cancel,
                    )
                    .await?;
                    break;
                }

                let slice_cap = state
                    .upload_limiter
                    .as_ref()
                    .map_or(CHUNK_SIZE, |lim| lim.slice_size(CHUNK_SIZE));
                let mut remaining = len;
                while remaining > 0 {
                    let avail = tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        res = timeout(state.idle_timeout, io.fill_buf()) => match res {
                            Ok(Ok(buf)) => buf.len(),
                            _ => return Ok(()),
                        },
                    };
                    if avail == 0 {
                        return Ok(());
                    }
                    let n = avail.min(remaining).min(slice_cap);
                    if let Some(ref lim) = state.upload_limiter
                        && !lim.acquire(n, &cancel).await
                    {
                        return Ok(());
                    }
                    io.consume(n);
                    remaining -= n;
                }

                let conn_hdr = if close_requested {
                    "close"
                } else {
                    "keep-alive"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Server: inst-server\r\n\
                     Content-Length: 0\r\n\
                     Connection: {conn_hdr}\r\n\
                     cf-meta-colo: {}\r\n\
                     cf-meta-upload-bytes: {len}\r\n\r\n",
                    state.label
                );
                write_all_timed(io.get_mut(), resp.as_bytes(), state.idle_timeout, &cancel).await?;
            }
            ("GET", "/health") => {
                write_simple(
                    io.get_mut(),
                    "200 OK",
                    "ok",
                    close_requested,
                    state.idle_timeout,
                    &cancel,
                )
                .await?;
            }
            _ => {
                write_simple(
                    io.get_mut(),
                    "404 Not Found",
                    "not found",
                    true,
                    state.idle_timeout,
                    &cancel,
                )
                .await?;
                break;
            }
        }

        if close_requested {
            break;
        }
    }

    Ok(())
}

fn is_authorized(header: Option<&str>, expected: &AuthToken) -> bool {
    let Some(header) = header else {
        return false;
    };
    let Some((scheme, token)) = header.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    expected.ct_eq(token.trim())
}

fn parse_down_bytes(query: &str, max_bytes: usize) -> std::result::Result<usize, ()> {
    if query.is_empty() {
        return Ok(0);
    }
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "bytes"
        {
            let n: usize = v.parse().map_err(|_| ())?;
            return if n <= max_bytes { Ok(n) } else { Err(()) };
        }
    }
    Ok(0)
}

fn sanitize_header_value(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c.is_ascii_graphic() || c == ' ')
        .take(64)
        .collect();
    if cleaned.trim().is_empty() {
        "LAN".into()
    } else {
        cleaned.trim().to_owned()
    }
}

async fn read_line_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    idle: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<bool> {
    buf.clear();
    loop {
        let filled = tokio::select! {
            _ = cancel.cancelled() => return Ok(false),
            res = timeout(idle, reader.fill_buf()) => match res {
                Ok(Ok(slice)) => slice,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(false),
            },
        };
        if filled.is_empty() {
            return Ok(!buf.is_empty());
        }

        let newline_pos = filled.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(filled.len(), |i| i + 1);
        if buf.len() + take > MAX_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP header line exceeded limit",
            ));
        }
        buf.extend_from_slice(&filled[..take]);
        reader.consume(take);

        if newline_pos.is_some() {
            return Ok(true);
        }
    }
}

async fn write_all_timed<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    data: &[u8],
    idle: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<()> {
    let res = tokio::select! {
        _ = cancel.cancelled() => return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled")),
        r = timeout(idle, writer.write_all(data)) => r,
    };
    match res {
        Ok(inner) => inner,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "write timed out",
        )),
    }
}

async fn write_unauthorized<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    idle: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<()> {
    let body = "unauthorized";
    let resp = format!(
        "HTTP/1.1 401 Unauthorized\r\n\
         Server: inst-server\r\n\
         WWW-Authenticate: Bearer realm=\"inst\"\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    write_all_timed(writer, resp.as_bytes(), idle, cancel).await
}

async fn write_simple<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: &str,
    body: &str,
    close: bool,
    idle: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<()> {
    let conn = if close { "close" } else { "keep-alive" };
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Server: inst-server\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: {conn}\r\n\r\n\
         {body}",
        body.len()
    );
    write_all_timed(writer, resp.as_bytes(), idle, cancel).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_down_bytes_with_bounds() {
        assert_eq!(parse_down_bytes("", 1024), Ok(0));
        assert_eq!(parse_down_bytes("bytes=512", 1024), Ok(512));
        assert_eq!(parse_down_bytes("foo=1&bytes=1024", 1024), Ok(1024));
        assert_eq!(parse_down_bytes("bytes=1025", 1024), Err(()));
        assert_eq!(parse_down_bytes("bytes=abc", 1024), Err(()));
    }

    #[test]
    fn sanitizes_header_label() {
        assert_eq!(sanitize_header_value("Office\r\nEvil: 1"), "OfficeEvil: 1");
        assert_eq!(sanitize_header_value("   "), "LAN");
    }

    #[test]
    fn bearer_auth_checks_scheme_and_token() {
        let expected = AuthToken::new("secret123").unwrap();
        assert!(is_authorized(Some("Bearer secret123"), &expected));
        assert!(is_authorized(Some("bearer secret123"), &expected));
        assert!(!is_authorized(Some("Basic secret123"), &expected));
        assert!(!is_authorized(Some("Bearer wrong"), &expected));
        assert!(!is_authorized(None, &expected));
    }

    #[test]
    fn tls_config_redacts_key_implements_zeroize_and_caps_pem_size() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<TlsConfig>();

        let cfg = TlsConfig::new(b"CERT-DATA", b"SUPER-SECRET-PRIVATE-KEY");
        assert_eq!(cfg.cert_pem(), b"CERT-DATA");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SUPER-SECRET-PRIVATE-KEY"));
        assert!(dbg.contains("<redacted>"));

        let oversized =
            std::env::temp_dir().join(format!("inst_oversized_pem_{}.pem", std::process::id()));
        std::fs::write(&oversized, vec![b'A'; MAX_PEM_BYTES + 1]).unwrap();
        let err = TlsConfig::from_pem_files(&oversized, &oversized).unwrap_err();
        let _ = std::fs::remove_file(&oversized);
        assert!(matches!(err, InstError::InvalidConfig(_)));
    }
}
