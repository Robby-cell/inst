use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use inst_core::{
    AuthToken, BitRate, BufferbloatGrade, ByteSize, Config, InstError, IpVersion, Phase, PingCount,
    ProgressEvent, RateLimit, ServerConfig, ServerUrl, StreamCount, TlsConfig, run, serve_listener,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

async fn spawn_real_server(config: ServerConfig) -> (ServerUrl, CancellationToken) {
    let scheme = if config.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = serve_listener(listener, config, token).await;
    });
    (
        ServerUrl::parse(format!("{scheme}://{addr}")).unwrap(),
        shutdown,
    )
}

fn generate_test_tls() -> TlsConfig {
    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
            .unwrap();
    TlsConfig::new(
        cert.cert.pem().into_bytes(),
        cert.signing_key.serialize_pem().into_bytes(),
    )
}

/// Minimal fault-injecting server: fails all requests if `fail_all`, or drops every 2nd ping after warmup.
async fn spawn_faulty_server(fail_all: bool) -> (ServerUrl, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    let counter = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = token.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((stream, _)) = accepted else { break };
            let hits = Arc::clone(&counter);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    loop {
                        let mut hdr = String::new();
                        match reader.read_line(&mut hdr).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                            Ok(_) => {}
                        }
                    }

                    let n = hits.fetch_add(1, Ordering::Relaxed);
                    // Request 0 is warmup; when !fail_all, fail odd-numbered ping probes (n = 1, 3, ...).
                    let should_fail = fail_all || (n > 0 && n % 2 == 1);
                    let resp = if should_fail {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n"
                    };
                    if w.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    (
        ServerUrl::parse(format!("http://{addr}")).unwrap(),
        shutdown,
    )
}

#[tokio::test]
async fn full_speed_test_against_builtin_server() {
    let (base_url, shutdown) = spawn_real_server(ServerConfig {
        label: "Office-LAN".into(),
        ..ServerConfig::default()
    })
    .await;

    let config = Config {
        base_url,
        streams: StreamCount::new(2).unwrap(),
        duration: Duration::from_millis(800),
        warmup: Duration::from_millis(200),
        ping_samples: PingCount::new(4).unwrap(),
        loaded_ping_interval: Duration::from_millis(100),
        request_timeout: Duration::from_secs(5),
        ..Config::default()
    };

    let (tx, mut rx) = mpsc::channel(256);
    let result = run(&config, Some(tx), CancellationToken::new())
        .await
        .unwrap();
    shutdown.cancel();

    let server = result.server.expect("server info should be parsed");
    assert_eq!(server.provider.as_deref(), Some("inst-server"));
    assert_eq!(server.colo.as_deref(), Some("Office-LAN"));
    assert_eq!(server.client_ip.as_deref(), Some("127.0.0.1"));
    assert!(server.display_name().contains("inst-server (Office-LAN)"));

    let latency = result.latency.expect("unloaded latency should exist");
    assert_eq!(latency.sent, 4);
    assert_eq!(latency.lost, 0);
    assert_eq!(latency.loss_pct, 0.0);

    let download = result.download.expect("download stats should exist");
    assert!(download.bytes > ByteSize::ZERO);
    assert!(download.rate > BitRate::ZERO);
    assert!(download.loaded_latency.is_some());

    let upload = result.upload.expect("upload stats should exist");
    assert!(upload.bytes > ByteSize::ZERO);
    assert!(upload.rate > BitRate::ZERO);
    assert!(upload.loaded_latency.is_some());

    let bloat = result
        .bufferbloat
        .expect("bufferbloat grade should be computed");
    assert!(bloat.grade <= BufferbloatGrade::F);
    assert!(bloat.download_delta_ms.is_some());
    assert!(bloat.upload_delta_ms.is_some());

    let mut saw_dl = false;
    let mut saw_ul = false;
    while let Ok(ev) = rx.try_recv() {
        if let ProgressEvent::ThroughputTick { phase, .. } = ev {
            if phase == Phase::Download {
                saw_dl = true;
            } else if phase == Phase::Upload {
                saw_ul = true;
            }
        }
    }
    assert!(saw_dl && saw_ul);
}

#[tokio::test]
async fn builtin_server_enforces_health_and_size_limits() {
    let (base_url, shutdown) = spawn_real_server(ServerConfig {
        max_bytes_per_request: ByteSize::from_bytes(1024),
        ..ServerConfig::default()
    })
    .await;

    let client = reqwest::Client::builder().http1_only().build().unwrap();

    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");

    let oversized_dl = client
        .get(format!("{base_url}/__down?bytes=2048"))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized_dl.status(), 400);

    let oversized_ul = client
        .post(format!("{base_url}/__up"))
        .body(vec![0u8; 2048])
        .send()
        .await
        .unwrap();
    assert_eq!(oversized_ul.status(), 413);

    shutdown.cancel();
}

#[tokio::test]
async fn partial_ping_loss_is_tracked_without_aborting() {
    let (base_url, shutdown) = spawn_faulty_server(false).await;
    let config = Config {
        base_url,
        ping_samples: PingCount::new(4).unwrap(),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };

    let (tx, mut rx) = mpsc::channel(64);
    let result = run(&config, Some(tx), CancellationToken::new())
        .await
        .unwrap();
    shutdown.cancel();

    let latency = result.latency.unwrap();
    assert_eq!(latency.sent, 4);
    assert_eq!(latency.lost, 2);
    assert!((latency.loss_pct - 50.0).abs() < 1e-9);
    assert_eq!(latency.samples_ms.len(), 2);

    let mut lost_events = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            ProgressEvent::PingLost {
                phase: Phase::Latency,
                ..
            }
        ) {
            lost_events += 1;
        }
    }
    assert_eq!(lost_events, 2);
}

#[tokio::test]
async fn cancellation_aborts_cleanly() {
    let (base_url, shutdown) = spawn_real_server(ServerConfig::default()).await;
    let config = Config {
        base_url,
        duration: Duration::from_secs(5),
        ..Config::default()
    };
    let cancel = CancellationToken::new();
    cancel.cancel();

    let err = run(&config, None, cancel).await.unwrap_err();
    shutdown.cancel();
    assert!(matches!(err, InstError::Cancelled));
}

#[tokio::test]
async fn server_500_returns_http_status_error() {
    let (base_url, shutdown) = spawn_faulty_server(true).await;
    let config = Config {
        base_url,
        ..Config::default()
    };

    let err = run(&config, None, CancellationToken::new())
        .await
        .unwrap_err();
    shutdown.cancel();
    assert!(matches!(err, InstError::HttpStatus { status: 500, .. }));
}

#[test]
fn config_validation_rejects_bad_inputs() {
    assert!(matches!(
        StreamCount::new(0),
        Err(InstError::InvalidConfig(_))
    ));
    assert!(matches!(
        ServerUrl::parse("ftp://example.com"),
        Err(InstError::InvalidConfig(_))
    ));

    let nothing_enabled = Config {
        run_ping: false,
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    assert!(matches!(
        nothing_enabled.validate(),
        Err(InstError::InvalidConfig(_))
    ));
}

#[tokio::test]
async fn tls13_and_bearer_auth_end_to_end() {
    let tls = generate_test_tls();
    let ca_pem = tls.cert_pem().to_vec();
    let secret = AuthToken::new("s3cr3t-lan-token").unwrap();

    let (base_url, shutdown) = spawn_real_server(ServerConfig {
        label: "Secure-LAN".into(),
        auth_token: Some(secret.clone()),
        tls: Some(tls),
        ..ServerConfig::default()
    })
    .await;

    // 1. Valid CA cert + valid Bearer token succeeds end-to-end.
    let ok_cfg = Config {
        base_url: base_url.clone(),
        streams: StreamCount::new(2).unwrap(),
        duration: Duration::from_millis(600),
        warmup: Duration::from_millis(150),
        ping_samples: PingCount::new(3).unwrap(),
        loaded_ping_interval: Duration::from_millis(100),
        auth_token: Some(secret.clone()),
        ca_cert_pem: Some(ca_pem.clone()),
        ..Config::default()
    };
    let result = run(&ok_cfg, None, CancellationToken::new()).await.unwrap();
    assert_eq!(
        result.server.as_ref().and_then(|s| s.colo.as_deref()),
        Some("Secure-LAN")
    );
    assert!(result.download.unwrap().bytes > ByteSize::ZERO);
    assert!(result.upload.unwrap().bytes > ByteSize::ZERO);

    // 2. Missing Bearer token is rejected with 401.
    let no_auth_cfg = Config {
        base_url: base_url.clone(),
        ca_cert_pem: Some(ca_pem.clone()),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    let err = run(&no_auth_cfg, None, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, InstError::HttpStatus { status: 401, .. }));

    // 3. Wrong Bearer token is rejected with 401.
    let bad_auth_cfg = Config {
        base_url: base_url.clone(),
        auth_token: Some(AuthToken::new("wrong-token").unwrap()),
        ca_cert_pem: Some(ca_pem.clone()),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    let err = run(&bad_auth_cfg, None, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, InstError::HttpStatus { status: 401, .. }));

    // 4. Untrusted self-signed cert without --ca-cert or --insecure fails TLS verification.
    let untrusted_cfg = Config {
        base_url: base_url.clone(),
        auth_token: Some(secret.clone()),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    let err = run(&untrusted_cfg, None, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(err, InstError::Http(_)));

    // 5. --insecure allows connecting without --ca-cert when auth matches.
    let insecure_cfg = Config {
        base_url: base_url.clone(),
        auth_token: Some(secret),
        danger_accept_invalid_certs: true,
        ping_samples: PingCount::new(2).unwrap(),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    assert!(
        run(&insecure_cfg, None, CancellationToken::new())
            .await
            .is_ok()
    );

    // 6. /health remains accessible over TLS without auth.
    let cert = reqwest::Certificate::from_pem(&ca_pem).unwrap();
    let client = reqwest::Client::builder()
        .add_root_certificate(cert)
        .http1_only()
        .build()
        .unwrap();
    let health = client
        .get(format!("{base_url}/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");

    shutdown.cancel();
}

#[test]
fn server_config_rejects_bad_tls_and_auth() {
    let bad_tls = ServerConfig {
        tls: Some(TlsConfig::new(b"not a cert", b"not a key")),
        ..ServerConfig::default()
    };
    assert!(matches!(
        bad_tls.validate(),
        Err(InstError::InvalidConfig(_))
    ));
    assert!(matches!(
        AuthToken::new("has space"),
        Err(InstError::InvalidConfig(_))
    ));
}

#[tokio::test]
async fn rate_limit_429_fails_fast_with_retry_after() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();

    // Respond 200 to warmup/pings (bytes=0), and 429 with Retry-After to bulk downloads.
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = token.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((stream, _)) = accepted else { break };
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    loop {
                        let mut hdr = String::new();
                        match reader.read_line(&mut hdr).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) if hdr == "\r\n" || hdr == "\n" => break,
                            Ok(_) => {}
                        }
                    }
                    let resp = if line.contains("bytes=0") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n"
                    } else {
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    if w.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                    if !line.contains("bytes=0") {
                        break;
                    }
                }
            });
        }
    });

    let config = Config {
        base_url: ServerUrl::parse(format!("http://{addr}")).unwrap(),
        duration: Duration::from_secs(5),
        ping_samples: PingCount::new(2).unwrap(),
        run_upload: false,
        ..Config::default()
    };

    let start = std::time::Instant::now();
    let err = run(&config, None, CancellationToken::new())
        .await
        .unwrap_err();
    shutdown.cancel();

    assert!(
        start.elapsed() < Duration::from_secs(2),
        "should abort immediately on 429 instead of waiting for full duration"
    );
    match err {
        InstError::RateLimited { retry_after, .. } => {
            assert_eq!(retry_after, Some(Duration::from_secs(120)));
            assert!(err.to_string().contains("2m 0s"));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn ipv6_loopback_end_to_end() {
    let Ok(listener) = TcpListener::bind("[::1]:0").await else {
        return; // Host kernel has IPv6 completely disabled.
    };
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = serve_listener(listener, ServerConfig::default(), token).await;
    });

    let config = Config {
        base_url: ServerUrl::parse(format!("http://[::1]:{}", addr.port())).unwrap(),
        streams: StreamCount::new(2).unwrap(),
        duration: Duration::from_millis(600),
        warmup: Duration::from_millis(150),
        ping_samples: PingCount::new(3).unwrap(),
        ip_version: IpVersion::V6,
        ..Config::default()
    };

    let result = run(&config, None, CancellationToken::new()).await.unwrap();
    shutdown.cancel();

    assert_eq!(
        result.server.as_ref().and_then(|s| s.client_ip.as_deref()),
        Some("::1")
    );
    assert!(result.download.unwrap().bytes > ByteSize::ZERO);
    assert!(result.upload.unwrap().bytes > ByteSize::ZERO);
}

#[tokio::test]
async fn client_side_throttling_caps_download_and_upload() {
    let (base_url, shutdown) = spawn_real_server(ServerConfig::default()).await;
    let config = Config {
        base_url,
        streams: StreamCount::new(2).unwrap(),
        duration: Duration::from_millis(1200),
        warmup: Duration::from_millis(300),
        ping_samples: PingCount::new(2).unwrap(),
        download_limit: Some(RateLimit::const_mbps(40)),
        upload_limit: Some(RateLimit::const_mbps(24)),
        ..Config::default()
    };

    let result = run(&config, None, CancellationToken::new()).await.unwrap();
    shutdown.cancel();

    let dl_mbps = result.download.unwrap().mbps();
    let ul_mbps = result.upload.unwrap().mbps();
    assert!(
        (15.0..=60.0).contains(&dl_mbps),
        "expected ~40 Mbps client-throttled download, got {dl_mbps:.2} Mbps"
    );
    assert!(
        (8.0..=40.0).contains(&ul_mbps),
        "expected ~24 Mbps client-throttled upload, got {ul_mbps:.2} Mbps"
    );
}

#[tokio::test]
async fn server_side_throttling_caps_download_and_upload() {
    let (base_url, shutdown) = spawn_real_server(ServerConfig {
        download_limit: Some(RateLimit::const_mbps(40)),
        upload_limit: Some(RateLimit::const_mbps(24)),
        ..ServerConfig::default()
    })
    .await;

    let config = Config {
        base_url,
        streams: StreamCount::new(2).unwrap(),
        duration: Duration::from_millis(1200),
        warmup: Duration::from_millis(300),
        ping_samples: PingCount::new(2).unwrap(),
        ..Config::default()
    };

    let result = run(&config, None, CancellationToken::new()).await.unwrap();
    shutdown.cancel();

    let dl_mbps = result.download.unwrap().mbps();
    let ul_mbps = result.upload.unwrap().mbps();
    assert!(
        (15.0..=60.0).contains(&dl_mbps),
        "expected ~40 Mbps server-throttled download, got {dl_mbps:.2} Mbps"
    );
    assert!(
        (8.0..=40.0).contains(&ul_mbps),
        "expected ~24 Mbps server-throttled upload, got {ul_mbps:.2} Mbps"
    );
}

#[tokio::test]
async fn server_rejects_ambiguous_headers_and_non_get_health_without_auth() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = serve_listener(
            listener,
            ServerConfig {
                auth_token: Some(AuthToken::new("tok123").unwrap()),
                ..ServerConfig::default()
            },
            token,
        )
        .await;
    });

    async fn send_raw(addr: std::net::SocketAddr, req: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req).await.unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    // Duplicate Content-Length -> 400
    let r = send_raw(
        addr,
        b"POST /__up HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok123\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\nabcd",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 400"), "got: {r}");

    // Transfer-Encoding + Content-Length -> 400
    let r = send_raw(
        addr,
        b"POST /__up HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok123\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\nabcd",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 400"), "got: {r}");

    // Signed Content-Length (+4) -> 400
    let r = send_raw(
        addr,
        b"POST /__up HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok123\r\nContent-Length: +4\r\n\r\nabcd",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 400"), "got: {r}");

    // Duplicate Authorization -> 400
    let r = send_raw(
        addr,
        b"GET /__down?bytes=0 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer wrong\r\nAuthorization: Bearer tok123\r\n\r\n",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 400"), "got: {r}");

    // Non-GET /health without auth -> 401
    let r = send_raw(
        addr,
        b"POST /health HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 401"), "got: {r}");

    shutdown.cancel();
}

#[tokio::test]
async fn client_refuses_http_redirects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();

    tokio::spawn(async move {
        let accepted = tokio::select! {
            _ = token.cancelled() => return,
            res = listener.accept() => res,
        };
        if let Ok((mut stream, _)) = accepted {
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                if line == "\r\n" || line == "\n" {
                    break;
                }
                line.clear();
            }
            let _ = stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });

    let config = Config {
        base_url: ServerUrl::parse(format!("http://{addr}")).unwrap(),
        auth_token: Some(AuthToken::new("my-secret").unwrap()),
        run_download: false,
        run_upload: false,
        ..Config::default()
    };
    let err = run(&config, None, CancellationToken::new())
        .await
        .unwrap_err();
    shutdown.cancel();
    assert!(matches!(err, InstError::HttpStatus { status: 302, .. }));
}
