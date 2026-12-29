//! Between windows there is no view to redraw. Keep only the last hour of device samples (48).

use std::sync::Arc;

use futures::channel::mpsc;
use futures::stream::{FusedStream, StreamExt};

use crate::history::Histories;
use crate::snapshot::Snapshot;
use crate::win::tray::{self, Action};

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Open,
    Quit,
    Unavailable,
}

pub async fn while_closed(histories: &mut Histories, shows: &mut (impl FusedStream<Item = ()> + Unpin)) -> Next {
    let Ok((_tray, mut actions)) = tray::start() else { return Next::Unavailable };
    futures::select_biased! {
        _ = shows.next() => return Next::Open,
        action = actions.next() => match action {
            Some(Action::Ready) => {}
            Some(Action::Open) => return Next::Open,
            Some(Action::Quit) => return Next::Quit,
            None => return Next::Unavailable,
        }
    }
    let mut samples = crate::collector::record_history();
    let next = record(histories, shows, &mut actions, &mut samples).await;
    log::debug!("recording ended with {} retained CPU samples: {next:?}", histories.cpu.iter().count());
    next
}

// A second launch is the same as Open. Losing either worker reopens the window instead of leaving
// a hidden process without a working icon, or an icon that says it is recording when it isn't.
async fn record(
    histories: &mut Histories,
    shows: &mut (impl FusedStream<Item = ()> + Unpin),
    actions: &mut mpsc::UnboundedReceiver<Action>,
    samples: &mut mpsc::Receiver<Arc<Snapshot>>,
) -> Next {
    loop {
        futures::select_biased! {
            action = actions.next() => match action {
                Some(Action::Open) => return Next::Open,
                Some(Action::Quit) => return Next::Quit,
                Some(Action::Ready) => {}
                None => return Next::Unavailable,
            },
            _ = shows.next() => return Next::Open,
            sample = samples.next() => match sample {
                Some(snap) => histories.push(&snap),
                None => return Next::Unavailable,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use futures::stream;

    #[test]
    fn the_tray_and_a_second_launch_can_both_end_recording() {
        let mut h = Histories::default();
        let (tray, mut actions) = mpsc::unbounded();
        let (_sender, mut samples) = mpsc::channel(1);
        h.cpu.push(41.0);
        let mut shows = stream::pending();
        for (action, expected) in [(Action::Open, Next::Open), (Action::Quit, Next::Quit)] {
            tray.unbounded_send(action).unwrap();
            assert_eq!(block_on(record(&mut h, &mut shows, &mut actions, &mut samples)), expected);
        }
        assert_eq!(block_on(record(&mut h, &mut stream::iter([()]).fuse(), &mut actions, &mut samples)), Next::Open);
        assert_eq!(h.cpu.last(), Some(41.0));
    }

    #[test]
    fn losing_the_tray_or_the_sampler_does_not_leave_a_hidden_process() {
        for lose_tray in [true, false] {
            let (tray, mut actions) = mpsc::unbounded();
            let (sender, mut samples) = mpsc::channel(1);
            if lose_tray { drop(tray) } else { drop(sender) }
            let result = block_on(record(&mut Histories::default(), &mut stream::pending(), &mut actions, &mut samples));
            assert_eq!(result, Next::Unavailable);
        }
    }
}
