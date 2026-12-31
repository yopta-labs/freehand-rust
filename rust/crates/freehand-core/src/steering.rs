//! Mid-turn input belongs to the turn, not to an individual transport attempt.
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Waiting,
    Sending,
    Accepted,
    Deferred,
    Applied,
}

pub(crate) struct Steer {
    pub id: String,
    pub text: String,
    pub images: Vec<String>,
    pub sent_at: f64,
    delivery: Delivery,
}

#[derive(Default)]
struct Inbox {
    messages: VecDeque<Steer>,
    closed: bool,
}

#[derive(Default)]
pub struct Steering {
    inbox: Mutex<Inbox>,
    ready: Notify,
}

impl Steering {
    pub fn send(&self, text: String) -> Result<(), String> {
        self.enqueue(uuid::Uuid::new_v4().simple().to_string(), text, vec![])
    }

    pub fn enqueue(&self, id: String, text: String, images: Vec<String>) -> Result<(), String> {
        self.enqueue_at(id, text, images, crate::session::now_unix())
    }

    pub fn enqueue_at(
        &self,
        id: String,
        text: String,
        images: Vec<String>,
        sent_at: f64,
    ) -> Result<(), String> {
        let mut inbox = self.inbox.lock().unwrap();
        if inbox.closed {
            return Err(text);
        }
        inbox.messages.push_back(Steer {
            id,
            text,
            images,
            sent_at,
            delivery: Delivery::Waiting,
        });
        self.ready.notify_one();
        Ok(())
    }

    pub fn delivery(&self, id: &str) -> Option<Delivery> {
        let inbox = self.inbox.lock().unwrap();
        inbox
            .messages
            .iter()
            .find(|msg| msg.id == id)
            .map(|msg| msg.delivery)
    }

    pub fn withdraw(&self, id: &str) -> bool {
        let mut inbox = self.inbox.lock().unwrap();
        let Some(index) = inbox.messages.iter().position(|msg| {
            msg.id == id && matches!(msg.delivery, Delivery::Waiting | Delivery::Deferred)
        }) else {
            return false;
        };
        inbox.messages.remove(index);
        self.ready.notify_one();
        true
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.inbox.lock().unwrap().messages.is_empty()
    }

    // Acknowledgements have no client id. Keep a single frame in flight, and never let a
    // later text jump ahead of an image or retry an ambiguous write on another socket.
    pub(crate) async fn claim_live(&self) -> String {
        loop {
            {
                let mut inbox = self.inbox.lock().unwrap();
                if let Some(msg) = inbox.messages.front_mut() {
                    if msg.images.is_empty() && msg.delivery == Delivery::Waiting {
                        msg.delivery = Delivery::Sending;
                        return msg.text.clone();
                    }
                }
            }
            self.ready.notified().await;
        }
    }

    pub(crate) fn mark_live(&self, state: Delivery) {
        let mut inbox = self.inbox.lock().unwrap();
        if let Some(msg) = inbox.messages.front_mut() {
            if matches!(msg.delivery, Delivery::Sending | Delivery::Accepted) {
                msg.delivery = state;
            }
        }
    }

    pub(crate) fn take_applied(&self) -> Option<Steer> {
        let mut inbox = self.inbox.lock().unwrap();
        if inbox.messages.front()?.delivery == Delivery::Applied {
            inbox.messages.pop_front()
        } else {
            None
        }
    }

    pub(crate) fn drain(&self, close: bool) -> VecDeque<Steer> {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.closed |= close;
        std::mem::take(&mut inbox.messages)
    }
}
