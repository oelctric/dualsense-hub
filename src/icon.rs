// The app icon, drawn in code: a rounded blue square with a controller face.
// The window draws it live, and build.rs bakes it into the program file.

/// `size` x `size` pixels, top row first, as 0xAARRGGBB.
pub fn pixels(size: i32) -> Vec<u32> {
    let inside_round = |x: f32, y: f32| {
        let (dx, dy) = ((x - 32.0).abs() - 18.0, (y - 32.0).abs() - 18.0);
        dx.max(0.0).hypot(dy.max(0.0)) <= 13.0 && dx <= 13.0 && dy <= 13.0
    };
    let white = |x: f32, y: f32| {
        let body = {
            let (dx, dy) = ((x - 32.0).abs() - 13.0, y - 30.0);
            dx.max(0.0).hypot(dy) <= 11.0
        };
        let grips = (x - 17.0).hypot(y - 39.0) <= 8.0 || (x - 47.0).hypot(y - 39.0) <= 8.0;
        let dpad = (x - 21.0).abs() < 6.0 && (y - 30.0).abs() < 2.0 || (x - 21.0).abs() < 2.0 && (y - 30.0).abs() < 6.0;
        let dots = [(43.0, 26.0), (47.0, 30.0), (43.0, 34.0), (39.0, 30.0)];
        (body || grips) && !dpad && !dots.iter().any(|&(a, b): &(f32, f32)| (x - a).hypot(y - b) < 2.3)
    };
    let zoom = 64.0 / size as f32;
    (0..size * size)
        .map(|i| {
            let (px, py) = ((i % size) as f32, (i / size) as f32);
            // 4 x 4 samples per pixel smooth the edges.
            let (mut cover, mut light) = (0.0, 0.0);
            for s in 0..16 {
                let x = (px + (s % 4) as f32 / 4.0 + 0.125) * zoom;
                let y = (py + (s / 4) as f32 / 4.0 + 0.125) * zoom;
                if inside_round(x, y) {
                    cover += 1.0;
                    light += white(x, y) as u8 as f32;
                }
            }
            let t: f32 = if cover > 0.0 { light / cover } else { 0.0 };
            let mix = |base: f32| (base + (255.0 - base) * t) as u32;
            let alpha = (cover / 16.0 * 255.0) as u32;
            alpha << 24 | mix(10.0) << 16 | mix(122.0) << 8 | mix(255.0)
        })
        .collect()
}
