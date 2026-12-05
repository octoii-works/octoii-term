use super::{
    Arc, Core, REAP_INTERVAL, Reject, Reply, Request, TermId,
    terminal::{IoProgress, Terminal},
};
use crate::PtySize;
use tokio::time::{self, Instant, MissedTickBehavior};

/// ConPTY's channel ends are synchronous; the host uses independent nonblocking
/// byte pipe ends. Submit writes only under the existing holder authority lock,
/// with no outstanding write to cancel or replay after an epoch changes.
pub(super) async fn service_terminal(core: Arc<Core>, term: TermId) {
    let mut tick = time::interval(REAP_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::task::consume_budget().await;
        let changed = core.activity.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let now = Instant::now();
        let Some((done, progressed, write_at)) = core.step(term, |terminal, controller| {
            let outbox = controller.map(|controller| controller.outbox.as_ref());
            terminal.refresh(outbox);
            let read = terminal.can_read(outbox)
                && matches!(terminal.read_step(outbox), IoProgress::Ready);
            let write = terminal.next_write(now).is_some_and(|due| due <= now)
                && matches!(
                    terminal.write_step(controller.map(|c| c.epoch), outbox),
                    IoProgress::Ready
                );
            (terminal.done(), read || write, terminal.next_write(now))
        }) else {
            return;
        };
        if done {
            return;
        }
        if progressed {
            continue;
        }
        tokio::select! {
            _ = &mut changed => {}
            _ = tick.tick() => {}
            _ = time::sleep_until(write_at.unwrap_or(now)), if write_at.is_some_and(|due| due > now) => {}
        }
    }
}

pub(super) fn resize(
    core: Arc<Core>,
    term: TermId,
    terminal: &mut Terminal,
    request: Request,
    owner_epoch: u64,
    size: PtySize,
) {
    let job = match terminal.begin_resize(owner_epoch, size) {
        Ok(Some(job)) => job,
        Ok(None) => return request.reply(Ok(Reply::Ack)),
        Err(error) => return request.reply(Err(error)),
    };
    tokio::spawn(async move {
        let worker = Arc::clone(&core);
        let epoch = request.epoch;
        let result = tokio::task::spawn_blocking(move || {
            worker
                .step(term, |terminal, controller| {
                    if controller.is_none_or(|controller| controller.epoch != epoch) {
                        return Err(Reject::StaleControl);
                    }
                    if terminal.info.owner_epoch != owner_epoch {
                        return Err(Reject::StaleOwner);
                    }
                    Ok(())
                })
                .unwrap_or(Err(Reject::UnknownTerm))?;
            job()
        })
        .await
        .map_err(|error| Reject::Process(error.to_string()))
        .and_then(|result| result);
        let reply = core
            .step(term, |terminal, controller| {
                terminal.finish_resize(
                    size,
                    result,
                    controller.map(|controller| controller.outbox.as_ref()),
                )
            })
            .unwrap_or(Err(Reject::UnknownTerm));
        request.reply(reply);
    });
}
