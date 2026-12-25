use super::*;

#[test]
fn an_unavailable_start_cannot_overwrite_a_retry() {
    use crate::{registration_fixture::store_with, service::delivery::Connectivity};
    use std::{fs, net::TcpListener, sync::mpsc, time::Duration};

    const DEADLINE: Duration = Duration::from_secs(5);

    let directory = tempfile::tempdir().unwrap();
    let registration = store_with(&directory, |_| {});
    let saved = fs::read(registration.path()).unwrap();
    let mut core = Core::start_with_registration(registration, true, || {}).unwrap();
    fs::write(core.registration().path(), "{").unwrap();
    let power = ConnectivitySource::new(Connectivity {
        suspended: true,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = Service::new(&format!("https://{}", listener.local_addr().unwrap())).unwrap();
    let (paused, prepared) = mpsc::channel();
    let (publish, released) = mpsc::channel();
    let pause = Mutex::new(Some((paused, released)));
    core.before_startup_status = Some(Box::new(move || {
        let gate = pause.lock().unwrap().take();
        if let Some((paused, released)) = gate {
            paused.send(()).unwrap();
            released.recv_timeout(DEADLINE).unwrap();
        }
    }));
    thread::scope(|scope| {
        let first = scope.spawn(|| core.start_reception(None, &power, || None, || None));
        prepared.recv_timeout(DEADLINE).unwrap();
        fs::write(core.registration().path(), saved).unwrap();
        assert_eq!(
            core.start_reception(Some(service), &power, || None, || None)
                .unwrap(),
            ReceptionStartup::Registered
        );
        core.run(async {
            tokio::time::timeout(DEADLINE, async {
                while core.snapshot().delivery != DeliveryStatus::Suspended {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        });
        publish.send(()).unwrap();
        assert_eq!(
            first.join().unwrap().unwrap(),
            ReceptionStartup::Unavailable
        );
    });
    assert_eq!(core.snapshot().delivery, DeliveryStatus::Suspended);
}
