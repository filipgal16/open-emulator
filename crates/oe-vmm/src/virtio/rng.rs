//! Random numbers (section 5.4 of the standard), from Windows.

use std::sync::Arc;

use crate::record::{Kept, Record};
use crate::virtio::queue::Queue;
use crate::virtio::{Device, Kind, Settings};

pub struct Random;

/// It remembers nothing.
impl Kept for Random {
    fn keep(&mut self, _: &mut Record) {}
}

impl Device for Random {
    fn kind(&self) -> Kind {
        Kind::Random
    }

    fn features(&self) -> u64 {
        0
    }

    fn queues(&self) -> Vec<u16> {
        vec![8]
    }

    fn settings(&self) -> Arc<dyn Settings> {
        Arc::new(Vec::new())
    }

    fn work(&mut self, queues: &mut [Queue]) {
        while let Some(mut chain) = queues[0].pop() {
            let mut random = [0; 256];
            let size = chain.writable().min(random.len());
            if getrandom::fill(&mut random[..size]).is_ok() {
                let _ = chain.write(&random[..size]);
            }
            queues[0].push(chain);
        }
        queues[0].signal();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio::queue::tests::queue;

    #[test]
    fn numbers_come_and_differ() {
        let (queue, mut driver) = queue(false);
        driver.offer(&[], &[64]);
        let mut queues = [queue];
        Random.work(&mut queues);
        assert_eq!(driver.finished(), Some(64));
        let first = driver.piece(0, 64);
        driver.offer(&[], &[64]);
        Random.work(&mut queues);
        assert_ne!(first, driver.piece(0, 64));
    }
}
