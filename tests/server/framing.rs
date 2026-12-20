use super::*;

#[test]
fn fragmented_management_requests_wait_for_the_delimiter() {
    let server = Server::new();
    let mut stream = connect(&server.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(b"{\"type\":\"sta").unwrap();
    let expected = server.status();
    stream.write_all(b"tus\"}").unwrap();
    server.status();
    stream.set_nonblocking(true).unwrap();
    assert_eq!(
        std::io::Read::read(&mut stream, &mut [0])
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    stream.set_nonblocking(false).unwrap();
    stream.write_all(b"\n").unwrap();
    let actual = receive(&mut BufReader::new(stream));
    assert_eq!(actual["pid"], expected["pid"]);
    assert_eq!(actual["workspace"], expected["workspace"]);
}

#[test]
fn oversized_requests_only_close_the_offending_connection() {
    use std::io::Read;
    use zess_protocol::MAX_INPUT_BYTES;

    let server = Server::new();
    let prefix = b"{\"type\":\"status\",\"padding\":\"";
    let suffix = b"\"}\n";
    let mut message = prefix.to_vec();
    message.resize(MAX_INPUT_BYTES + 1 - suffix.len(), b'x');
    message.extend_from_slice(suffix);
    let mut stream = connect(&server.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    if let Err(error) = stream.write_all(&message) {
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
        ));
    }
    let mut response = Vec::new();
    if let Err(error) = stream.read_to_end(&mut response) {
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
    }
    assert_eq!(response, Vec::<u8>::new());
    assert_eq!(server.status()["pid"], server.child.id());
}
