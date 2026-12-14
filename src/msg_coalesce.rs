use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 隨連發文字一起搬運的入站附件（檔名與本機路徑）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoalescedAttachment {
    pub filename: String,
    pub local_path: String,
}

pub const DEBOUNCE_WINDOW: Duration = Duration::from_millis(350);
pub const MAX_WAIT: Duration = Duration::from_millis(1000);

/// 某個 key（頻道＋發送者）目前累積中的待送訊息。
struct Pending {
    parts: Vec<String>,
    attachments: Vec<CoalescedAttachment>,
    first_at: Instant,
    last_at: Instant,
}

/// `poll_flush` 到期後取出的合併結果：換行串接的文字與依到達順序串接的所有附件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlushedMessage {
    pub text: String,
    pub attachments: Vec<CoalescedAttachment>,
}

/// 連發合併器：按 key 緩衝待送文字並做 debounce 計時。
pub struct MsgCoalescer {
    pending: Mutex<HashMap<String, Pending>>,
    window: Duration,
    cap: Duration,
}

impl Default for MsgCoalescer {
    fn default() -> Self {
        Self::new(DEBOUNCE_WINDOW, MAX_WAIT)
    }
}

impl MsgCoalescer {
    pub fn new(window: Duration, cap: Duration) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            window,
            cap,
        }
    }

    /// 提交一則訊息與其附件。回 `true` 表示此 key 先前沒有緩衝（呼叫端成為 owner，負責輪詢 `poll_flush`）；
    /// 回 `false` 表示已併入既有緩衝。
    pub fn submit(
        &self,
        key: String,
        text: String,
        attachments: Vec<CoalescedAttachment>,
        now: Instant,
    ) -> bool {
        let mut map = self.lock();
        match map.get_mut(&key) {
            Some(pending) => {
                pending.parts.push(text);
                pending.attachments.extend(attachments);
                pending.last_at = now;
                false
            }
            None => {
                map.insert(
                    key,
                    Pending {
                        parts: vec![text],
                        attachments,
                        first_at: now,
                        last_at: now,
                    },
                );
                true
            }
        }
    }

    /// 輪詢是否該送出。到期（min(最後一則 + 窗口, 第一則 + 硬上限)）則原子地取出合併結果並移除緩衝；
    /// 未到期回 `Err(剩餘等待時間)`。
    pub fn poll_flush(&self, key: &str, now: Instant) -> Result<FlushedMessage, Duration> {
        let mut map = self.lock();
        let Some(pending) = map.get(key) else {
            return Ok(FlushedMessage {
                text: String::new(),
                attachments: Vec::new(),
            });
        };
        let deadline = (pending.last_at + self.window).min(pending.first_at + self.cap);
        if now >= deadline {
            let pending = map.remove(key).expect("entry present under same lock");
            Ok(FlushedMessage {
                text: pending.parts.join("\n"),
                attachments: pending.attachments,
            })
        } else {
            Err(deadline - now)
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn submit_text(c: &MsgCoalescer, key: &str, text: &str, now: Instant) -> bool {
        c.submit(key.into(), text.into(), Vec::new(), now)
    }

    #[test]
    fn merges_multiple_messages_in_order() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        assert!(submit_text(&c, "k", "a", t0), "first = owner");
        assert!(!submit_text(&c, "k", "b", t0 + ms(30)), "second buffered");
        assert!(!submit_text(&c, "k", "c", t0 + ms(60)), "third buffered");
        assert!(c.poll_flush("k", t0 + ms(80)).is_err());
        assert_eq!(c.poll_flush("k", t0 + ms(160)).unwrap().text, "a\nb\nc");
    }

    #[test]
    fn debounce_window_resets_on_each_message() {
        let c = MsgCoalescer::new(ms(100), ms(10_000));
        let t0 = Instant::now();
        submit_text(&c, "k", "a", t0);
        submit_text(&c, "k", "b", t0 + ms(50));
        submit_text(&c, "k", "c", t0 + ms(100));
        assert!(c.poll_flush("k", t0 + ms(150)).is_err());
        assert!(c.poll_flush("k", t0 + ms(199)).is_err());
        assert_eq!(c.poll_flush("k", t0 + ms(200)).unwrap().text, "a\nb\nc");
    }

    #[test]
    fn hard_cap_forces_flush_despite_continuous_typing() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        submit_text(&c, "k", "a", t0);
        let mut t = 50;
        while t <= 950 {
            submit_text(&c, "k", &format!("m{t}"), t0 + ms(t));
            t += 50;
        }
        assert!(c.poll_flush("k", t0 + ms(999)).is_err());
        assert!(c.poll_flush("k", t0 + ms(1000)).is_ok());
    }

    #[test]
    fn different_senders_do_not_merge() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        assert!(submit_text(&c, "chan\u{0}userA", "a", t0));
        assert!(submit_text(&c, "chan\u{0}userB", "b", t0));
        assert_eq!(
            c.poll_flush("chan\u{0}userA", t0 + ms(200)).unwrap().text,
            "a"
        );
        assert_eq!(
            c.poll_flush("chan\u{0}userB", t0 + ms(200)).unwrap().text,
            "b"
        );
    }

    #[test]
    fn flush_clears_entry_so_next_message_is_a_fresh_owner() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        submit_text(&c, "k", "a", t0);
        assert_eq!(c.poll_flush("k", t0 + ms(100)).unwrap().text, "a");
        assert!(submit_text(&c, "k", "b", t0 + ms(500)));
    }

    #[test]
    fn flush_carries_attachments_from_every_merged_message_in_order() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        let first_attachment = CoalescedAttachment {
            filename: String::from("first.png"),
            local_path: String::from("D:/tmp/first.png"),
        };
        let second_attachment = CoalescedAttachment {
            filename: String::from("second.pdf"),
            local_path: String::from("D:/tmp/second.pdf"),
        };

        assert!(c.submit(
            "k".into(),
            "看這張".into(),
            vec![first_attachment.clone()],
            t0
        ));
        assert!(!c.submit(
            "k".into(),
            "還有這份".into(),
            vec![second_attachment.clone()],
            t0 + ms(30)
        ));

        let flushed = c.poll_flush("k", t0 + ms(130)).expect("flush ready");
        assert_eq!(flushed.text, "看這張\n還有這份");
        assert_eq!(
            flushed.attachments,
            vec![first_attachment, second_attachment]
        );
    }

    #[test]
    fn flush_with_no_attachments_yields_empty_attachment_list() {
        let c = MsgCoalescer::new(ms(100), ms(1000));
        let t0 = Instant::now();
        submit_text(&c, "k", "a", t0);
        let flushed = c.poll_flush("k", t0 + ms(100)).unwrap();
        assert!(flushed.attachments.is_empty());
    }
}
