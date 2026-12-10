//! The demo's images, drawn at start and put where the core keeps the
//! images it downloaded: a screenshot (PNG, larger than it's shown), a
//! photo (JPEG, its size not given in the message) and an animated GIF.

use std::path::Path;

use image::codecs::gif::GifEncoder;
use image::{Delay, Frame, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

/// Draw the images the messages show into `dir`.
pub fn fill(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = |name: &str, extension: &str| {
        let url = crate::chats::image_url(name);
        dir.join(format!(
            "{}.{extension}",
            comrade_core::open::cache_name(&url)
        ))
    };
    screenshot()
        .save_with_format(file("screenshot", "png"), ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    photo()
        .save_with_format(file("photo", "jpg"), ImageFormat::Jpeg)
        .map_err(|e| e.to_string())?;
    let gif = std::fs::File::create(file("dance", "gif")).map_err(|e| e.to_string())?;
    GifEncoder::new_with_speed(gif, 30)
        .encode_frames(dance())
        .map_err(|e| e.to_string())
}

fn rect(image: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, color: [u8; 3]) {
    for py in y..(y + h).min(image.height()) {
        for px in x..(x + w).min(image.width()) {
            image.put_pixel(px, py, Rgb(color));
        }
    }
}

/// A dashboard: title bar, a list on the left, a bar chart and some text.
fn screenshot() -> RgbImage {
    let mut image = RgbImage::from_pixel(1600, 1000, Rgb([30, 31, 36]));
    rect(&mut image, 0, 0, 1600, 48, [44, 46, 56]);
    for (i, color) in [[237, 106, 94], [245, 191, 79], [98, 197, 84]]
        .iter()
        .enumerate()
    {
        rect(&mut image, 20 + i as u32 * 26, 17, 14, 14, *color);
    }
    rect(&mut image, 0, 48, 400, 952, [37, 38, 46]);
    for row in 0..10 {
        let y = 80 + row * 90;
        rect(
            &mut image,
            32,
            y,
            180 + (row * 37) % 90,
            16,
            [205, 206, 214],
        );
        rect(
            &mut image,
            32,
            y + 32,
            260 + (row * 53) % 80,
            12,
            [112, 114, 126],
        );
    }
    rect(&mut image, 460, 90, 420, 26, [225, 226, 232]);
    let heights = [180, 260, 220, 330, 300, 380, 350, 410];
    for (i, h) in heights.iter().enumerate() {
        let color = if i % 2 == 0 {
            [88, 166, 255]
        } else {
            [120, 220, 160]
        };
        rect(&mut image, 480 + i as u32 * 128, 560 - h, 84, *h, color);
    }
    rect(&mut image, 460, 570, 1080, 2, [70, 72, 84]);
    for line in 0..6 {
        rect(
            &mut image,
            460,
            640 + line * 50,
            1000 - (line * 131) % 400,
            14,
            [150, 152, 164],
        );
    }
    image
}

/// Mountains at sunset.
fn photo() -> RgbImage {
    let (width, height) = (1200, 800);
    let mut image = RgbImage::new(width, height);
    let mix = |a: [u8; 3], b: [u8; 3], t: f32| {
        let t = t.clamp(0.0, 1.0);
        Rgb([0, 1, 2].map(|i| (a[i] as f32 + (b[i] as f32 - a[i] as f32) * t) as u8))
    };
    for x in 0..width {
        let fx = x as f32;
        let far = 470.0 + 55.0 * (fx / 140.0).sin() + 25.0 * (fx / 47.0).cos();
        let near = 570.0 + 45.0 * (fx / 95.0 + 1.0).sin() + 15.0 * (fx / 31.0).sin();
        for y in 0..height {
            let fy = y as f32;
            let sun = ((fx - 850.0).powi(2) + (fy - 430.0).powi(2)).sqrt();
            let pixel = if fy > near {
                mix([46, 62, 52], [22, 30, 26], (fy - near) / 200.0)
            } else if fy > far {
                mix([82, 86, 112], [58, 62, 84], (fy - far) / 120.0)
            } else if sun < 70.0 {
                Rgb([255, 232, 170])
            } else {
                let sky = mix([62, 108, 186], [250, 196, 140], fy / 520.0);
                let glow = (1.0 - sun / 400.0).max(0.0) * 0.5;
                mix(sky.0, [255, 220, 160], glow)
            };
            image.put_pixel(x, y, pixel);
        }
    }
    image
}

/// A ball bouncing, 12 frames.
fn dance() -> Vec<Frame> {
    (0..12)
        .map(|i| {
            let mut frame = RgbaImage::from_pixel(240, 240, Rgba([30, 31, 36, 255]));
            let t = i as f32 / 12.0 * std::f32::consts::PI;
            let (cx, cy) = (120.0, 200.0 - t.sin() * 140.0);
            for y in 0..240 {
                for x in 0..240 {
                    let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                    if d < 30.0 {
                        frame.put_pixel(x, y, Rgba([88, 166, 255, 255]));
                    } else if y > 228 {
                        frame.put_pixel(x, y, Rgba([70, 72, 84, 255]));
                    }
                }
            }
            Frame::from_parts(frame, 0, 0, Delay::from_numer_denom_ms(70, 1))
        })
        .collect()
}
