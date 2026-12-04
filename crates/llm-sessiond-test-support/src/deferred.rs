use tokio::sync::watch;

/// A test latch standing in for a TS promise the test resolves later: `resolve` works before or
/// after waiting and is ignored once set; any number of awaiters may wait for the same value.
#[derive(Clone, Debug)]
pub struct Deferred<T> {
    sender: watch::Sender<Option<T>>,
    receiver: watch::Receiver<Option<T>>,
}

pub fn deferred<T>() -> Deferred<T> {
    let (sender, receiver) = watch::channel(None);
    Deferred { sender, receiver }
}

impl<T: Clone> Deferred<T> {
    pub fn resolve(&self, value: T) {
        self.sender.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(value);
            true
        });
    }

    pub async fn wait(&self) -> T {
        let mut receiver = self.receiver.clone();
        receiver
            .wait_for(|slot| slot.is_some())
            .await
            .expect("deferred sender dropped")
            .clone()
            .expect("resolved value")
    }
}
