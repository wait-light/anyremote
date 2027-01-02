//! Bounded stereo-aligned PCM16 queue backed by `anyremote-audio-pipeline::PcmQueue`.
use anyhow::Result;
use anyremote_audio_pipeline::PcmQueue;

pub(super) use anyremote_audio_pipeline::{CAPACITY_FRAMES, FRAME_BYTES};

#[derive(Default)]
pub(super) struct Queue {
    inner: PcmQueue,
}

impl Queue {
    pub fn push(&mut self, pcm: &[u8]) -> Result<()> {
        self.inner.push_le_bytes(pcm)
    }

    pub fn frames(&self) -> usize {
        self.inner.frames()
    }

    pub fn inner_mut(&mut self) -> &mut PcmQueue {
        &mut self.inner
    }

    pub fn fill(&mut self, buffer: &mut [u8]) {
        self.inner.pop_into_le_bytes(buffer);
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CAPACITY: usize = CAPACITY_FRAMES * FRAME_BYTES;

    #[test]
    fn stall_keeps_latest_complete_stereo_frames_and_partial_reads_keep_order() {
        let mut queue = Queue::default();
        queue.push(&vec![1; CAPACITY - 4]).unwrap();
        queue.push(&[2; 12]).unwrap();
        assert_eq!(queue.frames() * 4, CAPACITY);
        let mut old = vec![0; CAPACITY - 12];
        queue.fill(&mut old);
        assert!(old.iter().all(|b| *b == 1));
        queue.push(&[3; 8]).unwrap();
        let mut rest = [0; 20];
        queue.fill(&mut rest);
        assert_eq!(&rest[..12], &[2; 12]);
        assert_eq!(&rest[12..], &[3; 8]);
        assert!(queue.push(&[1; 7]).is_err());
        queue.push(&vec![6; CAPACITY + 8]).unwrap();
        assert_eq!(queue.frames() * 4, CAPACITY);
        queue.clear();
        assert_eq!(queue.frames(), 0);
    }
}
