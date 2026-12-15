//! Model-coordinate mapping (T2.4). Every image or video part is sent with a
//! text part naming monitor id, origin and scale; the model answers with
//! `{monitor, x, y}` in IMAGE pixels; [`to_screen`] maps that back to
//! virtual-desktop pixels.

use serde_json::Value;

use crate::monitors::Monitor;

/// Map a point given in IMAGE pixels (the dimensions of the image we sent for
/// `monitor`) to virtual-desktop pixels. Out-of-image coordinates are an
/// error: a click outside what the model saw must not fire.
pub fn to_screen(monitor: &Monitor, image_w: u32, image_h: u32, x: i32, y: i32) -> Result<(i32, i32), String> {
    if image_w == 0 || image_h == 0 {
        return Err("zero-sized image".to_string());
    }
    if x < 0 || y < 0 || x >= image_w as i32 || y >= image_h as i32 {
        return Err(format!("({x},{y}) outside image {image_w}x{image_h}"));
    }
    let sx = monitor.width as f64 / image_w as f64;
    let sy = monitor.height as f64 / image_h as f64;
    let px = monitor.left + (x as f64 * sx).round() as i32;
    let py = monitor.top + (y as f64 * sy).round() as i32;
    Ok((px, py))
}

/// The text part that accompanies every image/video: which monitor, where it
/// sits on the virtual desktop, and how image pixels scale to it.
pub fn describe(monitor: &Monitor, image_w: u32, image_h: u32) -> String {
    format!(
        "monitor {id}: virtual-desktop origin ({left},{top}), size {w}x{h} px, sent image {iw}x{ih} px (scale {scale:.4}); answer points as {{\"monitor\": {id}, \"x\": <image px>, \"y\": <image px>}}",
        id = monitor.id,
        left = monitor.left,
        top = monitor.top,
        w = monitor.width,
        h = monitor.height,
        iw = image_w,
        ih = image_h,
        scale = monitor.width as f64 / image_w as f64,
    )
}

/// Pull the model's `{monitor, x, y}` out of a free-text answer. Scans for
/// the first balanced JSON object that carries all three keys; prose around
/// it is ignored.
pub fn parse_model_point(text: &str) -> Result<(u32, i32, i32), String> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut depth = 0i32;
    let mut end = None;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            b'{' if depth == 0 => {
                start = Some(i);
                depth = 1;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let (start, end) = match (start, end) {
        (Some(s), Some(e)) => (s, e),
        _ => return Err("no JSON object in answer".to_string()),
    };
    let v: Value = serde_json::from_str(&text[start..=end]).map_err(|e| format!("bad JSON object: {e}"))?;
    let monitor = v.get("monitor").and_then(Value::as_u64).ok_or("missing monitor id")?;
    let x = v.get("x").and_then(Value::as_i64).ok_or("missing x")?;
    let y = v.get("y").and_then(Value::as_i64).ok_or("missing y")?;
    Ok((monitor as u32, x as i32, y as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::ryan_box_layout;

    #[test]
    fn to_screen_on_the_three_monitor_box() {
        let layout = ryan_box_layout();
        // Left monitor (negative origin): its sent image is 1280x720
        // (long side 1280 downscale of 1920x1080). Centre of the image
        // maps to the centre of the monitor in virtual-desktop px.
        let left = layout.get(0).unwrap();
        let (x, y) = to_screen(left, 1280, 720, 640, 360).unwrap();
        assert_eq!((x, y), (-960, 543));
        // Image corner maps to the monitor origin.
        assert_eq!(to_screen(left, 1280, 720, 0, 0).unwrap(), (-1920, 3));
        // Centre monitor, no downscale.
        let centre = layout.get(1).unwrap();
        assert_eq!(to_screen(centre, 3440, 1440, 100, 200).unwrap(), (100, 200));
        // Right monitor: 1279*1.5 = 1918.5 rounds away from zero to 1919.
        let right = layout.get(2).unwrap();
        assert_eq!(to_screen(right, 1280, 720, 1279, 719).unwrap(), (3440 + 1919, 1079));
        assert_eq!(to_screen(right, 1280, 720, 640, 360).unwrap(), (3440 + 960, 540));
    }

    #[test]
    fn to_screen_rejects_out_of_image_points() {
        let layout = ryan_box_layout();
        let left = layout.get(0).unwrap();
        assert!(to_screen(left, 1280, 720, -1, 0).is_err());
        assert!(to_screen(left, 1280, 720, 1280, 0).is_err());
        assert!(to_screen(left, 0, 0, 0, 0).is_err());
    }

    #[test]
    fn describe_names_monitor_origin_and_scale() {
        let layout = ryan_box_layout();
        let text = describe(layout.get(0).unwrap(), 1280, 720);
        assert!(text.contains("monitor 0"), "{text}");
        assert!(text.contains("(-1920,3)"), "{text}");
        assert!(text.contains("1.5000"), "{text}");
    }

    #[test]
    fn parse_model_point_finds_json_in_prose() {
        let (m, x, y) = parse_model_point("Sure — the error is here: {\"monitor\": 1, \"x\": 512, \"y\": 300} hope that helps").unwrap();
        assert_eq!((m, x, y), (1, 512, 300));
        assert!(parse_model_point("no json here").is_err());
        assert!(parse_model_point("{\"monitor\": 1, \"x\": 5}").is_err(), "missing y");
    }
}