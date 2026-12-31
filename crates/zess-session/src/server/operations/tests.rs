use std::io::{BufRead, BufReader};

use zess_ipc::Readiness;
use zess_protocol::CommandTarget;

use super::super::tests::stream_pair;
use super::*;

#[test]
fn unacknowledged_results_are_replayed_in_completion_order() {
    let mut operations = OperationTable::default();
    let client = operations.clients.entry("client".into()).or_default();
    for request_id in [RequestId(1), RequestId(2)] {
        client.unacknowledged.insert(
            request_id,
            Operation {
                action: CommandAction::Invoke {
                    document: None,
                    target: CommandTarget::View {
                        view_id: 1,
                        buffer_id: 2,
                    },
                    name: "new".into(),
                    argument: serde_json::Value::Null,
                },
                completed: None,
            },
        );
    }
    operations
        .complete("client:2", CommandOutcome::Applied, 1)
        .unwrap();
    operations
        .complete("client:1", CommandOutcome::Applied, 1)
        .unwrap();

    let (server, peer) = stream_pair();
    let mut connection = Connection::new(server, &Readiness::default()).unwrap();
    operations
        .resend(
            "client",
            &ServerInstanceId("instance".into()),
            &mut connection,
        )
        .unwrap();
    connection.flush().unwrap();
    let mut reader = BufReader::new(peer);
    for expected in [RequestId(2), RequestId(1)] {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        assert!(
            matches!(serde_json::from_str::<ServerMessage>(&line).unwrap(), ServerMessage::CommandResult {
            request_id, result: OperationResult::Completed { outcome: CommandOutcome::Applied, .. }, ..
        } if request_id == expected)
        );
    }
}
