use super::*;
use crate::media::{MediaRecord, write_record};
use tokio::net::UnixListener;
use tokio::time::timeout;

#[tokio::test]
async fn early_exit_does_not_latch_shutdown() {
    let stop = MediaEngineStopHandle::default();
    let config = MediaEngineConfig {
        program: "false".into(),
        socket_path: "/dev/null/not-a-socket".into(),
        ..Default::default()
    };
    let Err(error) = MediaEngine::start(config, stop.clone()) else {
        panic!("unexpected connection");
    };
    assert!(error.to_string().contains("exited before opening"));
    assert!(!stop.stopped());
}

#[tokio::test]
async fn media_eof_recovers_on_the_same_control_server_and_shutdown_wakes_read() {
    // The fixture serves the socket; the short-lived child exercises reaping.
    let dir = std::env::temp_dir().join(format!("c220-supervisor-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let socket_path = dir.join("test.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let config = MediaEngineConfig {
        program: "true".into(),
        socket_path,
        ..Default::default()
    };
    let bind = "127.0.0.1:0".parse().unwrap();
    let server = ControlServer::start(
        ControlServerConfig::new(bind),
        MediaEngineSlot::default(),
        None,
    )
    .unwrap();
    let control = server.inner();
    let rtsp = RtspServer::start(RtspServerConfig::new(bind)).unwrap();
    let stop = MediaEngineStopHandle::default();
    let worker_stop = stop.clone();
    let worker = tokio::task::spawn_blocking(move || {
        supervise_media(&rtsp, &config, &control, &worker_stop)
    });
    let observation = timeout(Duration::from_secs(6), async {
        let mut first = listener.accept().await.unwrap().0.into_std().unwrap();
        write_record(
            &MediaRecord {
                kind: RecordKind::VIDEO,
                codec: 1,
                keyframe: true,
                timestamp_us: 1,
                payload: [0, 0, 1, 0x65, 0x88],
            },
            &mut first,
        )
        .unwrap();
        while !control::health_response(&server.inner()).starts_with(b"HTTP/1.1 200") {
            tokio::task::yield_now().await;
        }
        drop(first);
        let second = listener.accept().await.unwrap().0;
        let health = control::health_response(&server.inner());
        let status = control::status_response(&server.inner()).await;
        (second, health, status)
    })
    .await;
    stop.request_shutdown();
    let result = worker.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    result.unwrap();
    let (_second, health, status) = observation.unwrap();
    assert!(health.starts_with(b"HTTP/1.1 503"));
    assert!(
        String::from_utf8(status)
            .unwrap()
            .contains(r#""restarts":1"#)
    );
}
