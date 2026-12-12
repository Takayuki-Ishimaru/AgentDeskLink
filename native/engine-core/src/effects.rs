use std::collections::{HashMap, HashSet, VecDeque};

const MAX_QUEUED: usize = 64;

#[derive(Default)]
pub struct Effects {
    lanes: HashMap<u64, VecDeque<u64>>,
    queued: usize,
    running: HashSet<u64>,
}

impl Effects {
    pub fn enqueue(&mut self, lane: u64, ticket: u64) -> Option<bool> {
        if self.queued >= MAX_QUEUED || ticket == 0 {
            return None;
        }
        let queue = self.lanes.entry(lane).or_default();
        let ready = queue.is_empty();
        queue.push_back(ticket);
        self.queued += 1;
        Some(ready)
    }

    pub fn complete(&mut self, lane: u64, ticket: u64) -> Option<Option<u64>> {
        let queue = self.lanes.get_mut(&lane)?;
        if queue.front().copied() != Some(ticket) {
            return None;
        }
        queue.pop_front();
        self.queued -= 1;
        let next = queue.front().copied();
        if next.is_none() {
            self.lanes.remove(&lane);
        }
        Some(next)
    }

    pub fn start(&mut self, ticket: u64) -> bool {
        ticket != 0 && self.running.insert(ticket)
    }

    pub fn settle(&mut self, ticket: u64) -> bool {
        self.running.remove(&ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lanes_run_independently_in_order_and_share_one_limit() {
        let mut effects = Effects::default();
        assert_eq!(effects.enqueue(1, 1), Some(true));
        assert_eq!(effects.enqueue(2, 2), Some(true));
        for ticket in 3..=64 {
            assert_eq!(effects.enqueue(1, ticket), Some(false));
        }
        assert_eq!(effects.enqueue(3, 65), None);
        assert_eq!(effects.complete(1, 3), None);
        assert_eq!(effects.complete(1, 1), Some(Some(3)));
        assert_eq!(effects.enqueue(3, 65), Some(true));
        assert_eq!(effects.complete(2, 2), Some(None));
        assert_eq!(effects.enqueue(2, 66), Some(true));
    }

    #[test]
    fn an_interruption_or_adapter_completion_can_settle_a_ticket_once() {
        let mut effects = Effects::default();
        assert!(effects.start(1));
        assert!(effects.start(2));
        assert!(!effects.start(1));
        assert!(effects.settle(1));
        assert!(!effects.settle(1));
        assert!(effects.settle(2));
    }
}
