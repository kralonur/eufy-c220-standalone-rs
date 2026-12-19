//! Black-box regressions for idle-client resource exhaustion and lost shutdown.
use super::*;
use tokio::net::TcpStream;

fn server() -> ControlServer {
    // Loopback only; the tests still connect from several 127/8 source addresses.
    ControlServer::start(
        ControlServerConfig::new("127.0.0.1:0".parse().unwrap()),
        MediaEngineSlot::default(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn incomplete_requests_expire_without_holding_a_connection_forever() {
    let server = server();
    let mut client = TcpStream::connect(server.local_addr()).await.unwrap();
    client
        .write_all(b"GET /healthz HTTP/1.1\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 408"));
}

/// A connection to the server from the given loopback source address.
async fn connect_from(server: &ControlServer, source: [u8; 4]) -> TcpStream {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind((source, 0).into()).unwrap();
    socket
        .connect(([127, 0, 0, 1], server.local_addr().port()).into())
        .await
        .unwrap()
}

async fn closed_unread(mut client: TcpStream) -> bool {
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut response))
        .await
        .is_ok_and(|read| read.is_ok() && response.is_empty())
}

#[tokio::test]
async fn one_address_cannot_take_the_whole_budget() {
    let server = server();
    let mut held = Vec::new();
    for _ in 0..security::MAX_CONTROL_CONNECTIONS_PER_ADDRESS {
        held.push(connect_from(&server, [127, 0, 0, 2]).await);
    }
    tokio::task::yield_now().await;
    assert!(
        closed_unread(connect_from(&server, [127, 0, 0, 2]).await).await,
        "one address must not exceed its share"
    );
    // Another client still gets in.
    let mut other = connect_from(&server, [127, 0, 0, 3]).await;
    other
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), other.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 503"));
}

#[tokio::test]
async fn admission_rejects_excess_idle_clients_and_recovers_when_they_leave() {
    let server = server();
    let mut clients = Vec::new();
    // Spread over addresses, so this is the global budget and not the per-address one.
    for index in 0..security::MAX_CONTROL_CONNECTIONS {
        clients.push(connect_from(&server, [127, 0, 1, index as u8 + 1]).await);
    }
    tokio::task::yield_now().await;
    let mut excess = connect_from(&server, [127, 0, 2, 1]).await;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), excess.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        response.is_empty(),
        "excess clients must be closed before parsing input"
    );
    drop(clients);
    // The server releases a slot when its connection task notices the close, which
    // is not promptly ordered with this task; an attempt made before then is
    // refused like any excess one. Recovery is what is under test, so retry for a
    // bounded time instead of assuming one yield is enough.
    let response = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut client = TcpStream::connect(server.local_addr()).await.unwrap();
            let mut response = Vec::new();
            if client
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .is_ok()
                && client.read_to_end(&mut response).await.is_ok()
                && !response.is_empty()
            {
                return response;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("admission should recover once the idle clients leave");
    // A missing media engine is legitimate; accepting and dispatching the
    // request, rather than retaining the spent permits, is the regression.
    assert!(response.starts_with(b"HTTP/1.1 503"));
}

#[tokio::test]
async fn dropping_before_first_poll_releases_the_listener_and_speaker_worker() {
    let server = server();
    let address = server.local_addr();
    let inner = Arc::downgrade(&server.inner);
    drop(server);
    tokio::time::timeout(Duration::from_secs(1), async {
        while inner.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(StdTcpListener::bind(address).is_ok());
}
