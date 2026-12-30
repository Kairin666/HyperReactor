//! Kernel-owned cache for immutable program pins shared across Managed workers.
use super::*;
use crate::media::frame::StoredFrame;
use std::{collections::VecDeque, sync::Weak};

#[derive(Default)]
pub(crate) struct ProgramMappings {
    entries: VecDeque<(Weak<StoredFrame>, Frame)>,
}

impl ProgramMappings {
    pub(super) fn get(&mut self, source: &Arc<StoredFrame>, bounds: Roi, reserve: Option<&RoiReserve>) -> io::Result<Frame> {
        let source_ptr = Arc::as_ptr(source);
        self.entries.retain(|(origin, frame)| {
            origin.strong_count() != 0 && !frame.slot.retired.load(Ordering::Acquire)
        });
        if let Some((_, frame)) = self
            .entries
            .iter()
            .find(|(origin, frame)| std::ptr::eq(origin.as_ptr(), source_ptr) && frame.bounds == bounds)
        {
            return Ok(frame.clone());
        }
        let invalid = io::ErrorKind::InvalidInput;
        if source.encoded
            || !source.geometry.contains(bounds)
            || source.geometry.dimensions() != (source.width, source.height)
        {
            return Err(invalid.into());
        }
        let stride = (source.width as usize).checked_mul(4).ok_or(invalid)?;
        if stride.checked_mul(source.height as usize) != Some(source.pixels.len()) {
            return Err(invalid.into());
        }
        let (x, y) = bounds.desktop(0, 0).ok_or(invalid)?;
        let (left, top) = source.geometry.desktop(0, 0).ok_or(invalid)?;
        let (w, h) = bounds.dimensions();
        let row = w as usize * 4;
        let len = row * h as usize;
        let offset = y.abs_diff(top) as usize * stride + x.abs_diff(left) as usize * 4;
        // Only pristine mappings from the allocator, never a previous reader's pages.
        let mut pixels = match reserve.and_then(|pool| pool.take(len)) {
            Some(pages) => pages,
            None => Pixels::new(len)?,
        };
        for (i, dst) in pixels.write().chunks_exact_mut(row).enumerate() {
            let start = offset + i * stride;
            let src = source.pixels.get(start..start + row).ok_or(invalid)?;
            for (rgba, bgra) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
                *bgra = [rgba[2], rgba[1], rgba[0], rgba[3]];
            }
        }
        let frame = Frame {
            pool_id: 0, // detached mapping, never a capture pool
            slot: Arc::new(Slot {
                pixels,
                retired: AtomicBool::new(false),
                crops: None,
            }),
            bounds,
            reserve: None,
            sequence: source.sequence,
            captured_us: source.captured_us,
        };
        if len <= ROI_CACHE_BYTES {
            let mut bytes = self
                .entries
                .iter()
                .map(|(_, f)| f.bytes().len())
                .sum::<usize>();
            while self.entries.len() >= 16 || bytes > ROI_CACHE_BYTES - len {
                if let Some((_, evicted)) = self.entries.pop_front() {
                    bytes -= evicted.bytes().len();
                } else {
                    break;
                }
            }
            self.entries.push_back((Arc::downgrade(source), frame.clone()));
        }
        Ok(frame)
    }
}

#[test]
fn cache_uses_pin_identity_and_exact_bounds() {
    let mut cache = ProgramMappings::default();
    let source = Arc::new(StoredFrame {
        id: 1,
        width: 3,
        height: 2,
        pixels: (0..24).collect(),
        encoded: false,
        captured_us: 2,
        sequence: 3,
        scene: 4,
        geometry: Roi::new(-2, 4, 3, 2).unwrap(),
    });
    let bounds = Roi::new(-1, 4, 1, 2).unwrap();
    let a = cache.get(&source, bounds, None).unwrap();
    assert_eq!(a.bytes(), &[6, 5, 4, 7, 18, 17, 16, 19]);
    assert!(Arc::ptr_eq(
        &a.slot,
        &cache.get(&source, bounds, None).unwrap().slot
    ));
    let other = Arc::new((*source).clone());
    assert!(!Arc::ptr_eq(
        &a.slot,
        &cache.get(&other, bounds, None).unwrap().slot
    ));
    assert!(!Arc::ptr_eq(
        &a.slot,
        &cache.get(&source, source.geometry, None).unwrap().slot
    ));
    assert!(cache.get(&source, Roi::new(-1, 4, 3, 2).unwrap(), None).is_err());
    a.slot.retired.store(true, Ordering::Release);
    assert!(!Arc::ptr_eq(
        &a.slot,
        &cache.get(&source, bounds, None).unwrap().slot
    ));
}
