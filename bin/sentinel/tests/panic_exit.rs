use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    time::timeout,
};

struct TestConfig(PathBuf);

impl Drop for TestConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn read_webhook(listener: &TcpListener, response_status: &str) -> (String, String) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut request_line = String::new();
    stream.read_line(&mut request_line).await.unwrap();

    let mut content_length = None;
    loop {
        let mut line = String::new();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = Some(length.trim().parse().unwrap());
        }
    }

    let mut body = vec![0; content_length.unwrap()];
    stream.read_exact(&mut body).await.unwrap();
    stream
        .write_all(
            format!("HTTP/1.1 {response_status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    (request_line, String::from_utf8(body).unwrap())
}

fn spawn_panic_probe(listener: &TcpListener, case: &str, with_slack: bool) -> (TestConfig, Child) {
    let addr = listener.local_addr().unwrap();
    let slack = if with_slack {
        format!(r#"slack_webhook = "http://{addr}/slack""#)
    } else {
        String::new()
    };
    let scratch = PathBuf::from("_local/tmp");
    std::fs::create_dir_all(&scratch).unwrap();
    let config =
        TestConfig(scratch.join(format!("sentinel-panic-{case}-{}.toml", std::process::id())));
    std::fs::write(
        &config.0,
        format!(
            r#"
[alerting]
feishu_webhook = "http://{addr}/normal"

[alerting.priorities.p0]
feishu_webhook = "http://{addr}/p0"
{slack}

[[probes]]
url = "http://{addr}"
check_interval_seconds = 0
"#
        ),
    )
    .unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_sentinel"))
        .arg(&config.0)
        .env("NO_PROXY", "127.0.0.1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    (config, child)
}

async fn verify_startup_webhooks(listener: &TcpListener, count: usize) {
    for _ in 0..count {
        let (_, body) = read_webhook(listener, "200 OK").await;
        assert!(body.contains("Sentinel started"), "{body}");
    }
}

#[tokio::test]
async fn background_panic_attempts_both_p0_webhooks_and_exits_on_rejection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_config, child) = spawn_panic_probe(&listener, "rejected", true);

    timeout(Duration::from_secs(15), async {
        verify_startup_webhooks(&listener, 3).await;
        let mut paths = Vec::new();
        for _ in 0..2 {
            let (request, body) = read_webhook(&listener, "503 Service Unavailable").await;
            paths.push(request.split_whitespace().nth(1).unwrap().to_owned());
            assert!(body.contains("[P0]"), "{body}");
            assert!(body.contains("PANIC"), "{body}");
        }
        paths.sort_unstable();
        assert_eq!(paths, ["/p0", "/slack"]);

        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("503 Service Unavailable"), "{stderr}");
    })
    .await
    .expect("Sentinel should send a panic P0 and exit");
}

#[tokio::test]
async fn panic_exits_when_the_webhook_does_not_respond() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_config, child) = spawn_panic_probe(&listener, "timeout", false);

    timeout(Duration::from_secs(15), async {
        verify_startup_webhooks(&listener, 2).await;
        let (_socket, _) = listener.accept().await.unwrap();

        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Panic P0 webhook timed out"), "{stderr}");
    })
    .await
    .expect("A stalled webhook must not prevent Sentinel from exiting");
}
