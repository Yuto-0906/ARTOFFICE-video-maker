use std::{collections::VecDeque, sync::Arc};

#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub pts_seconds: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

const DEFAULT_CAPACITY: usize = 60;

pub struct FrameRingBuffer {
    capacity: usize,
    frames: VecDeque<Arc<DecodedFrame>>,
}

impl Default for FrameRingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl FrameRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            frames: VecDeque::with_capacity(capacity.max(1)),
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }

    pub fn push(&mut self, frame: Arc<DecodedFrame>) {
        if self.frames.len() >= self.capacity {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    pub fn find_nearest(
        &self,
        target_seconds: f64,
        tolerance_seconds: f64,
    ) -> Option<Arc<DecodedFrame>> {
        self.frames
            .iter()
            .filter(|frame| (frame.pts_seconds - target_seconds).abs() <= tolerance_seconds)
            .min_by(|a, b| {
                let da = (a.pts_seconds - target_seconds).abs();
                let db = (b.pts_seconds - target_seconds).abs();
                da.total_cmp(&db)
            })
            .cloned()
    }
}
