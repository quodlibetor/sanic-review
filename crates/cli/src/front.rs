//! Whose Ctrl-C it is: a chat's while one has the terminal, else `serve`'s, for
//! which it means to quit.
//!
//! Both hear every one, in either order. So a chat's end is told to what listens
//! for `serve`, which first drops what came before it: the chat has had that.

use std::{
    future::poll_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use tokio::{
    signal::unix::{Signal, SignalKind, signal},
    sync::{mpsc, oneshot},
};

/// The UI's end.
#[derive(Debug)]
pub struct Front {
    chatting: Arc<AtomicBool>,
    over: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

/// `serve`'s end.
#[derive(Debug)]
pub struct Interrupts {
    chatting: Arc<AtomicBool>,
    over: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
}

pub fn front() -> (Front, Interrupts) {
    let chatting = Arc::new(AtomicBool::new(false));
    let (tell, over) = mpsc::unbounded_channel();
    let front = Front {
        chatting: Arc::clone(&chatting),
        over: tell,
    };
    (front, Interrupts { chatting, over })
}

impl Front {
    /// A chat has the terminal from here on, and Ctrl-C with it.
    pub fn take(&self) {
        self.chatting.store(true, Ordering::SeqCst);
    }

    /// The chat is over, and has heard every Ctrl-C that was its own. Blocks the
    /// thread until `serve` has dropped those, or is quitting.
    pub fn give_back(&self) {
        let (dropped, done) = oneshot::channel();
        if self.over.send(dropped).is_ok() {
            let _ = done.blocking_recv();
        }
    }
}

impl Interrupts {
    /// Resolves at a Ctrl-C that's no chat's.
    pub async fn quit(self) {
        self.quit_at(SignalKind::interrupt()).await;
    }

    async fn quit_at(mut self, kind: SignalKind) {
        let mut heard = signal(kind).ok();
        loop {
            tokio::select! {
                biased;
                () = next(&mut heard) => {
                    if !self.chatting.load(Ordering::SeqCst) {
                        return;
                    }
                }
                Some(dropped) = self.over.recv() => {
                    drop_heard(&mut heard).await;
                    self.chatting.store(false, Ordering::SeqCst);
                    let _ = dropped.send(());
                }
            }
        }
    }
}

/// The next signal; never, if they can't be listened for.
async fn next(heard: &mut Option<Signal>) {
    if let Some(signal) = heard
        && signal.recv().await.is_some()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// Drops what has come so far. Tokio hands a signal to all who listen at once, so
/// one the chat has heard is here too. Unconstrained, or a busy task's budget could
/// have it look as if there were none.
async fn drop_heard(heard: &mut Option<Signal>) {
    let Some(signal) = heard else {
        return;
    };
    tokio::task::unconstrained(poll_fn(|cx| {
        while let Poll::Ready(Some(())) = signal.poll_recv(cx) {}
        Poll::Ready(())
    }))
    .await;
}

#[cfg(test)]
mod tests {
    use std::{process::Command, time::Duration};

    use super::*;

    fn raise(name: &str) {
        let me = std::process::id().to_string();
        let sent = Command::new("kill").args(["-s", name, &me]).status();
        assert!(sent.unwrap().success());
    }

    /// The chat hears it, ends and gives the terminal back before `serve` has
    /// looked at it at all.
    #[tokio::test]
    async fn an_interrupt_a_chat_had_never_quits_serve_and_the_next_one_does() {
        // Not SIGINT, which would end the other tests of this process.
        let kind = SignalKind::user_defined2();
        let (front, interrupts) = front();
        let quit = interrupts.quit_at(kind);
        tokio::pin!(quit);
        let soon = Duration::from_millis(50);
        assert!(tokio::time::timeout(soon, &mut quit).await.is_err());

        front.take();
        let mut chat = signal(kind).unwrap();
        raise("USR2");
        chat.recv().await.unwrap();
        let ui = std::thread::spawn(move || {
            front.give_back();
            front
        });
        // `serve`'s task is busy meanwhile.
        std::thread::sleep(soon);
        assert!(tokio::time::timeout(soon * 4, &mut quit).await.is_err());
        let front = ui.join().unwrap();
        assert!(!front.chatting.load(Ordering::SeqCst));

        raise("USR2");
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, &mut quit).await.unwrap();
    }

    #[test]
    fn giving_back_doesnt_wait_for_a_serve_that_has_quit() {
        let (front, interrupts) = front();
        front.take();
        drop(interrupts);
        front.give_back();
    }
}
