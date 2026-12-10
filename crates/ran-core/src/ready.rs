//! Readiness probes: wait until a started target is actually ready to serve, not just
//! spawned, before the targets that depend on it start.

use crate::config::ReadyProbe;
use crate::error::{RanError, Result};
use crate::log::{Tone, log_line};
use crate::process::ProcessSupervisor;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;

/// After this long without being ready, the console says what the target waits for.
const SAY_WAITING_AFTER: Duration = Duration::from_secs(2);

/// The most one `http` or `tcp` attempt may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

/// Waits until `probe` passes for the target and returns how long that took.
///
/// Fails when the probe has not passed within its timeout, or as soon as the target's
/// supervised process exits before it passes.
pub async fn wait_until_ready(
    target_id: &str,
    probe: &ReadyProbe,
    supervisor: &ProcessSupervisor,
) -> Result<Duration> {
    let started = Instant::now();
    let deadline = started + Duration::from_millis(probe.timeout_ms);
    let interval = Duration::from_millis(probe.interval_ms.max(10));
    let supervised = supervisor.running_pid(target_id).await.is_some();
    let log_ready = supervisor.log_ready(target_id).await;
    if probe.log.is_some() && log_ready.is_none() {
        return Err(RanError::NotReady(
            "ready.log watches the output of a process ran starts (`run`), and none is running"
                .to_string(),
        ));
    }

    let mut said_waiting = false;
    loop {
        if passes(probe, log_ready.as_ref()).await {
            return Ok(started.elapsed());
        }
        if supervised && supervisor.running_pid(target_id).await.is_none() {
            return Err(RanError::NotReady(format!(
                "the process exited before {} was ready",
                probe.describe()
            )));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(RanError::NotReady(format!(
                "{} not ready after {:.1}s",
                probe.describe(),
                Duration::from_millis(probe.timeout_ms).as_secs_f64()
            )));
        }
        if !said_waiting && now - started >= SAY_WAITING_AFTER {
            log_line(
                target_id,
                Tone::Dim,
                format!("waiting for {}", probe.describe()),
            );
            said_waiting = true;
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
}

async fn passes(probe: &ReadyProbe, log_ready: Option<&watch::Receiver<bool>>) -> bool {
    if let Some(url) = &probe.http {
        return http_ok(url).await;
    }
    if let Some(addr) = &probe.tcp {
        return tcp_open(addr).await;
    }
    log_ready.is_some_and(|ready| *ready.borrow())
}

async fn tcp_open(addr: &str) -> bool {
    matches!(
        timeout(ATTEMPT_TIMEOUT, TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Whether a `GET` of the `http://` URL answers with a 2xx status.
async fn http_ok(url: &str) -> bool {
    let Some((authority, path)) = split_http_url(url) else {
        return false;
    };
    let attempt = async {
        let mut stream = TcpStream::connect(socket_address(authority)).await.ok()?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: ran\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut head = Vec::with_capacity(64);
        let mut buf = [0u8; 256];
        while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 1024 {
            let read = stream.read(&mut buf).await.ok()?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(&buf[..read]);
        }
        status_code(&head)
    };
    matches!(timeout(ATTEMPT_TIMEOUT, attempt).await, Ok(Some(200..=299)))
}

/// `http://host:port/path?q` → (`host:port`, `/path?q`).
fn split_http_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("http://")?;
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    if authority.is_empty() {
        return None;
    }
    Some((authority, if path.is_empty() { "/" } else { path }))
}

/// Adds the default port 80 to an authority that has none (`localhost`, `[::1]`).
fn socket_address(authority: &str) -> String {
    let has_port = match authority.rfind(']') {
        Some(bracket) => authority[bracket..].contains(':'),
        None => authority.contains(':'),
    };
    if has_port {
        authority.to_string()
    } else {
        format!("{authority}:80")
    }
}

/// The status code in an HTTP response's status line (`HTTP/1.1 204 No Content`).
fn status_code(head: &[u8]) -> Option<u16> {
    let line = head.split(|&b| b == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split_whitespace();
    parts
        .next()
        .filter(|version| version.starts_with("HTTP/"))?;
    parts.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn probe(http: Option<String>, tcp: Option<String>, log: Option<&str>) -> ReadyProbe {
        ReadyProbe {
            http,
            tcp,
            log: log.map(str::to_string),
            timeout_ms: 1500,
            interval_ms: 20,
        }
    }

    /// Answers every connection with `status` after `delay`.
    async fn serve(status: &'static str, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        addr
    }

    #[test]
    fn urls_split_into_authority_and_path() {
        assert_eq!(
            split_http_url("http://localhost:8080/actuator/health"),
            Some(("localhost:8080", "/actuator/health"))
        );
        assert_eq!(split_http_url("http://localhost"), Some(("localhost", "/")));
        assert_eq!(split_http_url("http://h:1?x=1"), Some(("h:1", "?x=1")));
        assert_eq!(split_http_url("http:///x"), None);
        assert_eq!(socket_address("localhost"), "localhost:80");
        assert_eq!(socket_address("[::1]"), "[::1]:80");
        assert_eq!(socket_address("[::1]:5173"), "[::1]:5173");
        assert_eq!(status_code(b"HTTP/1.1 204 No Content\r\n"), Some(204));
        assert_eq!(status_code(b"garbage"), None);
    }

    #[tokio::test]
    async fn http_waits_for_a_2xx_answer() {
        let addr = serve("200 OK", Duration::from_millis(200)).await;
        let probe = probe(Some(format!("http://{addr}/health")), None, None);
        let took = wait_until_ready("api", &probe, &ProcessSupervisor::new())
            .await
            .expect("ready");
        assert!(took >= Duration::from_millis(150));
    }

    #[tokio::test]
    async fn http_errors_never_count_as_ready() {
        let addr = serve("503 Service Unavailable", Duration::ZERO).await;
        let probe = probe(Some(format!("http://{addr}/")), None, None);
        let err = wait_until_ready("api", &probe, &ProcessSupervisor::new())
            .await
            .expect_err("503 is not ready");
        assert!(err.to_string().contains("not ready after 1.5s"), "{err}");
    }

    #[tokio::test]
    async fn tcp_waits_for_the_port_to_accept() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        drop(listener);
        let probe = probe(None, Some(addr.clone()), None);
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let listener = TcpListener::bind(&addr).await.expect("rebind");
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(listener);
        });
        wait_until_ready("db", &probe, &ProcessSupervisor::new())
            .await
            .expect("ready");
        late.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_waits_for_the_text_in_the_output() {
        use crate::process::LaunchSpec;
        use std::collections::BTreeMap;

        let supervisor = ProcessSupervisor::new().with_ready_log(BTreeMap::from([(
            "worker".to_string(),
            "startup complete".to_string(),
        )]));
        let spec = LaunchSpec {
            executable: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "echo booting; sleep 0.2; echo 'Application startup complete'; exec sleep 30"
                    .into(),
            ],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            quiet: true,
        };
        supervisor.launch("worker", spec).await.expect("launched");
        let probe = probe(None, None, Some("startup complete"));
        let took = wait_until_ready("worker", &probe, &supervisor)
            .await
            .expect("ready");
        assert!(took >= Duration::from_millis(150));
        supervisor.stop_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_process_that_exits_first_fails_fast() {
        use crate::process::LaunchSpec;
        use std::collections::BTreeMap;

        let supervisor = ProcessSupervisor::new();
        let spec = LaunchSpec {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), "sleep 0.1; exit 1".into()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            quiet: true,
        };
        supervisor.launch("api", spec).await.expect("launched");
        let mut probe = probe(Some("http://127.0.0.1:9/".into()), None, None);
        probe.timeout_ms = 10_000;
        let started = Instant::now();
        let err = wait_until_ready("api", &probe, &supervisor)
            .await
            .expect_err("exited");
        assert!(err.to_string().contains("exited before"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
