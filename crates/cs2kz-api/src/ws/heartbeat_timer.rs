use std::pin::Pin;

use tokio::time::{Duration, Instant, Sleep, sleep};

#[pin_project]
pub(in crate::ws) struct HeartbeatTimer {
    duration: Duration,

    #[pin]
    sleep: Sleep,
}

impl HeartbeatTimer {
    pub fn new(duration: Duration) -> Self {
        Self { duration, sleep: sleep(duration) }
    }

    pub fn reset(self: Pin<&mut Self>) {
        let me = self.project();
        let new_deadline = Instant::now() + *me.duration;
        me.sleep.reset(new_deadline);
    }

    pub async fn wait(self: Pin<&mut Self>) {
        self.project().sleep.await
    }
}
