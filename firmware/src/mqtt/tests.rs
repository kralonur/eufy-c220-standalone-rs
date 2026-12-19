use super::*;

#[test]
fn topic_prefixes_are_plain_topic_levels() {
    // SAFETY: test-only environment mutation, serialised by the lock that every
    // test changing this crate's environment takes.
    let _guard = crate::security::ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let check = |value: &str| {
        // SAFETY: as above; the lock is held for the whole closure's use.
        unsafe { std::env::set_var("C220_TEST_PREFIX", value) };
        topic_prefix("C220_TEST_PREFIX", "default")
    };
    for good in ["eufy_c220", "home/cams/front-door", "a.b", "  padded  "] {
        assert!(check(good).is_ok(), "rejected {good:?}");
    }
    for bad in [
        "a/+/b", "cams/#", "/lead", "trail/", "a//b", "quo\"te", "sp ace", "ü",
    ] {
        assert!(check(bad).is_err(), "accepted {bad:?}");
    }
    assert_eq!(check("  padded  ").unwrap(), "padded");
    // SAFETY: as above.
    unsafe { std::env::remove_var("C220_TEST_PREFIX") };
    assert_eq!(
        topic_prefix("C220_TEST_PREFIX", "default").unwrap(),
        "default"
    );
}

// Missing CA configuration must fail before credentials or commands can be
// transmitted; it must never select the old plaintext transport.
#[test]
fn broker_configuration_requires_an_absolute_ca_path() {
    assert_eq!(
        require_ca_file(None).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        require_ca_file(Some("relative.pem".into()))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let path = PathBuf::from("/tmp/c220-public-ca.pem");
    assert_eq!(require_ca_file(Some(path.clone())).unwrap(), path);
}

/// Needs a TLS broker; run with C220_TEST_BROKER_CA=<ca.pem> and a broker on
/// 127.0.0.1:18883. A burst of commands must not wedge the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a local TLS MQTT broker"]
async fn a_burst_of_commands_does_not_wedge_the_session() {
    let ca = PathBuf::from(std::env::var("C220_TEST_BROKER_CA").expect("broker CA"));
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let prefix = format!("c220test/{run}");
    let config = MqttConfig {
        host: "localhost".into(),
        port: 18883,
        username: None,
        password: None,
        ca_file: ca.clone(),
        topic_prefix: prefix.clone(),
        discovery_prefix: "homeassistant".into(),
        discovery_enabled: false,
        client_id: format!("c220-burst-{run}"),
    };
    let (mut engine, daemon) = UnixStream::pair().unwrap();
    engine
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let media = crate::control::MediaEngineSlot::default();
    media
        .set(crate::media_engine::MediaEngineHandle::from_socket_for_test(daemon))
        .unwrap();
    let server = crate::control::ControlServer::start(
        crate::control::ControlServerConfig::new("127.0.0.1:0".parse().unwrap()),
        media,
        None,
    )
    .unwrap();
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let task = MqttTask::new(config, server.inner());
    tokio::spawn(task.run());
    let client = |program: &str, topic: &str| {
        let mut cmd = Command::new("timeout");
        cmd.args(["15", program, "--cafile"]).arg(&ca).args([
            "-h",
            "localhost",
            "-p",
            "18883",
            "-t",
            &format!("{prefix}/night_mode/{topic}"),
        ]);
        cmd
    };
    let state = || {
        let result = client("mosquitto_sub", "state")
            .args(["-C", "1"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "no MQTT state: {:?}",
            result.stderr
        );
        String::from_utf8(result.stdout).unwrap()
    };
    // The initial state is queued after the subscriptions. A unique topic
    // keeps another run's retained telemetry from satisfying this check.
    assert_eq!(state().trim(), "auto");
    let count = std::env::var("C220_TEST_BURST")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(60);
    let mut publisher = client("mosquitto_pub", "set")
        .args(["-l", "-q", "1"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = publisher.stdin.take().unwrap();
    for _ in 0..count {
        writeln!(input, "auto").unwrap();
    }
    writeln!(input, "night").unwrap();
    drop(input);
    assert!(publisher.wait().unwrap().success());

    // Verify actual command delivery, not just the periodic status ticker.
    for expected in std::iter::repeat_n(0, count).chain([1]) {
        let record = crate::media::read_record(&mut engine).unwrap().unwrap();
        assert_eq!(record.kind, crate::media::RecordKind::NIGHT_MODE);
        assert_eq!(record.payload, [expected]);
    }
    tokio::time::timeout(Duration::from_secs(25), async {
        while state().trim() != "night" {
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("no post-burst night state");
}
