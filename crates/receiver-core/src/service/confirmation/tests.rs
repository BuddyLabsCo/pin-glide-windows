use super::*;
use tokio::sync::oneshot;
#[tokio::test(start_paused = true)]
async fn rejected_receiver_reports_cannot_confirm_in_either_order() {
    let claim = Claim {
        pairing_id: Some("pairing-1".into()),
        sender_id: "sender-1".into(),
    };
    let confirmed = PairingOutcome::KeyConfirmed(SessionState::CredentialReady);
    for (status, code, expected) in [
        (
            StatusCode::UNAUTHORIZED,
            "credential_invalid",
            PairingOutcome::Failed,
        ),
        (
            StatusCode::CONFLICT,
            "operation_superseded",
            PairingOutcome::Superseded,
        ),
        (
            StatusCode::GONE,
            "pairing_session_expired",
            PairingOutcome::Expired,
        ),
        (
            StatusCode::GONE,
            "pairing_session_closed",
            PairingOutcome::Failed,
        ),
    ] {
        for report_first in [false, true] {
            let (send_report, receive_report) = oneshot::channel();
            let (send_state, receive_state) = oneshot::channel();
            let result = wait_for_confirmation(
                async { receive_report.await.unwrap() },
                async { receive_state.await.unwrap() },
                &claim,
                SessionState::CredentialReady,
                Instant::now() + Duration::from_secs(30),
            );
            let mut result = std::pin::pin!(result);
            let rejection = Err(CompletionError::Rejected {
                status,
                code: Some(code.into()),
            });
            let (remaining_report, remaining_state) = if report_first {
                send_report.send(rejection).ok().unwrap();
                (None, Some(send_state))
            } else {
                send_state.send(Some(confirmed)).unwrap();
                (Some((send_report, rejection)), None)
            };
            assert!(
                result
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                    .is_pending()
            );
            if let Some((send, rejection)) = remaining_report {
                send.send(rejection).ok().unwrap();
            }
            if let Some(send) = remaining_state {
                send.send(Some(confirmed)).unwrap();
            }
            assert_eq!(
                result.await,
                expected,
                "{status}, report first: {report_first}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn waits_for_cancellation_after_handling_a_closed_session_response() {
    let claim = Claim {
        pairing_id: Some("pairing-1".into()),
        sender_id: "sender-1".into(),
    };
    let (send_milestone, milestone) = oneshot::channel();
    let report = async {
        Err(CompletionError::Rejected {
            status: StatusCode::GONE,
            code: Some("pairing_session_closed".into()),
        })
    };
    let result = wait_for_confirmation(
        report,
        async { milestone.await.unwrap() },
        &claim,
        super::SessionState::CredentialReady,
        Instant::now() + Duration::from_secs(30),
    );
    let mut result = std::pin::pin!(result);

    assert!(
        result
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(
        result
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    send_milestone.send(Some(PairingOutcome::Canceled)).unwrap();
    assert_eq!(result.await, PairingOutcome::Canceled);
}

#[tokio::test(start_paused = true)]
async fn processed_supersession_waits_for_a_terminal_state() {
    let claim = Claim {
        pairing_id: Some("pairing-1".into()),
        sender_id: "sender-1".into(),
    };
    let (send, receive) = oneshot::channel();
    let received = std::cell::Cell::new(false);
    let report = async {
        received.set(true);
        Err(CompletionError::Rejected {
            status: StatusCode::CONFLICT,
            code: Some("operation_superseded".into()),
        })
    };
    let mut decision = std::pin::pin!(wait_for_confirmation(
        report,
        async { receive.await.unwrap() },
        &claim,
        SessionState::Completed,
        Instant::now() + Duration::from_secs(1),
    ));
    assert!(
        decision
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    assert!(received.get());
    tokio::time::advance(Duration::from_millis(250)).await;
    send.send(Some(PairingOutcome::Canceled)).unwrap();
    assert_eq!(decision.await, PairingOutcome::Canceled);
}
