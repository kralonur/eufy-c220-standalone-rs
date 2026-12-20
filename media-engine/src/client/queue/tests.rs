use super::*;
use std::io::Read;
use std::time::{Duration, Instant};

#[test]
fn terminal_writer_failure_wakes_session_and_rejects_reattachment() {
    let (server, mut client, path) = crate::client::tests::connected_pair("writer-failed");
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let shutdown = Arc::new(Shutdown::new());
    let sink = RecordSink::with_shutdown(Arc::clone(&shutdown)).unwrap();
    sink.attach(&server).unwrap();
    sink.shared.writer_failed();
    assert!(shutdown.requested());
    assert!(!sink.connected());
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
    assert_eq!(sink.attach(&server).unwrap_err().errno(), Some(libc::EPIPE));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn attachment_and_overflow_request_one_keyframe_per_gap() {
    let (server, _client, path) = crate::client::tests::connected_pair("queue-idr");
    let sink = RecordSink::new().unwrap();
    sink.attach(&server).unwrap();
    assert!(sink.take_keyframe_request());
    assert!(!sink.take_keyframe_request());
    // A writer waiting on this lock can take at most one record in flight.
    let connection = sink.shared.connection.lock().unwrap();
    for index in 0..VIDEO_RECORDS + 2 {
        sink.send(RecordKind::VIDEO, 2, index == 0, 0, &[1])
            .unwrap();
    }
    assert!(sink.take_keyframe_request());
    sink.send(RecordKind::VIDEO, 2, false, 0, &[2]).unwrap();
    assert!(!sink.take_keyframe_request());
    assert!(sink.shared.queue.lock().unwrap().video.is_empty());
    drop(connection);
    sink.detach().unwrap();
    sink.attach(&server).unwrap();
    assert!(sink.take_keyframe_request());
    std::fs::remove_file(path).unwrap();
}

// A blocked socket must not block vendor capture, exceed the byte budget, or
// survive its IPC deadline while retaining a frame allocation.
#[test]
fn stalled_daemon_bounds_capture_memory_and_expires_the_writer() {
    let (server, mut client, path) = crate::client::tests::connected_pair("queued-backpressure");
    client
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    let sink = RecordSink::new().unwrap();
    sink.attach(&server).unwrap();
    let payload = vec![0xab; c220_media_protocol::MAX_PAYLOAD_LEN];
    sink.send(RecordKind::VIDEO, 2, true, 0, &payload).unwrap();
    // Receiving the header proves the writer is in this record; stop draining
    // its multi-megabyte body so it cannot finish the send.
    let mut header = [0; FRAME_HEADER_LEN];
    client.read_exact(&mut header).unwrap();
    let began = Instant::now();
    for _ in 0..20 {
        sink.send(RecordKind::VIDEO, 2, true, 0, &payload[..512 * 1024])
            .unwrap();
    }
    assert!(began.elapsed() < Duration::from_secs(1));
    {
        let queue = sink.shared.queue.lock().unwrap();
        assert!(queue.bytes <= QUEUE_BYTES);
        assert!(queue.video.len() <= VIDEO_RECORDS);
        assert!(queue.other.len() <= OTHER_RECORDS);
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    while sink.connected() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!sink.connected(), "stalled IPC writer must disconnect");
    assert_eq!(sink.shared.queue.lock().unwrap().bytes, 0);
    sink.detach().unwrap();
    drop(client);
    std::fs::remove_file(path).unwrap();
}
