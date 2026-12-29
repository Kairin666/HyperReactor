//! A 200 by 150 view with a red 9 by 9 icon on a patterned background.
use hyperreactor_kernel::adapter::{CaptureReply, Frame, ImageGeometry, Rect, Scale};

pub fn tracking_frame(center: Option<(i32, i32)>, dpr: f64) -> CaptureReply {
    let (w, h) = (200u32, 150u32);
    let mut rgb = vec![0u8; (w * h * 3) as usize];
    for (i, px) in rgb.chunks_exact_mut(3).enumerate() {
        let x = (i as u32) % w;
        let y = (i as u32) / w;
        px[0] = 8 + (x % 8) as u8;
        px[1] = 16 + (y % 8) as u8;
        px[2] = 24;
    }
    if let Some((cx, cy)) = center {
        for y in (cy - 4)..=(cy + 4) {
            for x in (cx - 4)..=(cx + 4) {
                let at = ((y * w as i32 + x) * 3) as usize;
                rgb[at..at + 3].copy_from_slice(&[240, 30, 30]);
            }
        }
    }
    #[cfg(feature = "browser-host")]
    let frame = {
        use jpeg_encoder::{ColorType, Encoder};
        let mut bytes = Vec::new();
        Encoder::new(&mut bytes, 98)
            .encode(&rgb, w as u16, h as u16, ColorType::Rgb)
            .unwrap();
        Frame {
            w,
            h,
            format: "jpeg".to_owned(),
            bytes,
        }
    };
    #[cfg(not(feature = "browser-host"))]
    let frame = {
        let bytes = rgb
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect();
        Frame {
            w,
            h,
            format: "raw".to_owned(),
            bytes,
        }
    };
    let roi = Rect { x: 0, y: 0, width: w, height: h };
    CaptureReply {
        frame,
        geometry: Some(ImageGeometry::new(roi, 0, 0, Scale::Css, dpr, w, h, 800, 600).unwrap()),
        started_us: 0,
        finished_us: 0,
    }
}
