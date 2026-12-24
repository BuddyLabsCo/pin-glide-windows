use std::{
    io,
    sync::{Arc, Mutex},
};

use receiver_core::{
    Command, Core,
    delivery::{Arrival, Inbox, Original, PopupSource},
};

pub fn queue_original(
    core: &Core,
    inbox: &Arc<Mutex<Inbox>>,
    arrival: Arrival,
    pairing_id: &str,
    sender_name: &str,
    body: &str,
) -> io::Result<(u64, PopupSource)> {
    let message = Original {
        arrival,
        source_time: arrival.time.into(),
        pairing_id: pairing_id.into(),
        body: body.into(),
    }
    .from_sender(sender_name.into(), inbox);
    let source = message.source.clone();
    core.commands.submit(Command::Received(message))?;
    Ok((arrival.order, source))
}
