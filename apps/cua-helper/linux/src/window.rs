//! Exact window addressing and single-gesture screenshot maps.
use crate::atspi::{Atspi, Mask, Node};
use crate::input::Inputs;
use crate::x11::{Display, Frame, Point};
use crate::{receipt, text, Failure, Result, INVALID, UNSUPPORTED};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::jpeg::JpegEncoder, imageops, Rgb, RgbImage};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const OUTSIDE: Failure = Failure(
    "out_of_bounds",
    "point or region outside the full screenshot",
);
pub const POINT: Failure = Failure("invalid_point", "supply a valid screenshot point");
const RECENT: Failure = Failure(
    "screenshot_required",
    "capture this exact window before using coordinates",
);

pub struct Target<'a> {
    pub api: &'a Atspi,
    pub pid: u32,
    pub windows: &'a [(Node, String)],
    pub node: &'a Node,
    pub title: &'a str,
}

impl Target<'_> {
    async fn resolve(&self, x: &Display) -> Result<Frame> {
        let bounds = self.api.bounds(self.node).await?;
        // A native Wayland surface and an XWayland client can share a process and title.
        for (node, title) in self.windows {
            if node != self.node && title == self.title && self.api.bounds(node).await? == bounds {
                return Err(Failure(
                    "invalid_window",
                    "multiple accessible windows match this title and bounds",
                ));
            }
        }
        x.resolve(self.pid, self.title, bounds)
    }

    async fn scan(&self, frame: Frame) -> Result<Vec<Mask>> {
        Ok(self.api.scan(self.node, frame.bounds, false).await?.0)
    }

    async fn capabilities(&self, x: Option<&Display>) -> Value {
        let probe = async {
            let display = x.ok_or(UNSUPPORTED)?;
            let frame = self.resolve(display).await?;
            self.scan(frame).await
        }
        .await;
        let capture = probe.is_ok();
        let keys = probe.is_ok_and(|m| m.is_empty());
        let limitations = if !capture {
            vec!["Use AT-SPI control actions. Native Wayland or unverified X11 windows cannot receive keyboard, pointer or screenshot requests."]
        } else if keys {
            vec![
                "X11 applications may ignore synthetic events. Verify the resulting state.",
                "Use a full screenshot within 30 seconds for each coordinate gesture.",
            ]
        } else {
            vec!["Keyboard and pointer input disabled for windows containing password controls."]
        };
        json!({
            "pointer":{"move":keys,"click":keys,"drag":keys,"scroll":keys,"toggle":keys,"doubleClick":keys,
                "buttons":if keys{vec!["left","middle","right"]}else{vec![]}},
            "keyboard":{"text":keys,"press":keys,"hold":keys,
                "modifiers":if keys{vec!["shift","control","alt","meta"]}else{vec![]}},
            "screenshot":capture,"overlay":keys,"coordinateSpace":if capture{"screenshot"}else{"none"},
            "limitations":limitations
        })
    }
}

#[derive(Clone, Copy)]
pub struct Capture {
    pub frame: Frame,
    pub size: (u32, u32),
    pub cursor: Option<Point>,
    created: Instant,
}
impl Capture {
    fn valid(&self, frame: Frame) -> bool {
        self.frame == frame && self.created.elapsed() < Duration::from_secs(30)
    }

    pub fn point(&self, p: &Value, x: &str, y: &str) -> Result<Point> {
        if p.get(x).is_none() && p.get(y).is_none() && x == "x" {
            return self.cursor.ok_or(POINT);
        }
        let convert = |key: &str, extent: u32| -> Result<i16> {
            let v = p[key].as_f64().ok_or(POINT)?;
            if p["relative"] == true {
                if !(0.0..=999.0).contains(&v) || v.fract() != 0.0 {
                    return Err(OUTSIDE);
                }
                Ok((v * f64::from(extent - 1) / 999.0).round() as i16)
            } else if (0.0..f64::from(extent)).contains(&v) {
                Ok(v as i16)
            } else {
                Err(OUTSIDE)
            }
        };
        Ok((convert(x, self.size.0)?, convert(y, self.size.1)?))
    }

    pub fn native(&self, (x, y): Point) -> Point {
        let scale = |n: i16, extent: i32, size: u32| {
            ((f64::from(n) + 0.5) * f64::from(extent) / f64::from(size)) as i16
        };
        (
            scale(x, self.frame.bounds.2, self.size.0),
            scale(y, self.frame.bounds.3, self.size.1),
        )
    }
}

fn encode(image: &RgbImage, region: Option<&Value>) -> Result<Value> {
    let cropped;
    let image = if let Some(r) = region {
        if r.as_object().is_none_or(|r| r.len() != 4) {
            return Err(POINT);
        }
        let read = |key: &str| {
            r[key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(OUTSIDE)
        };
        let (x, y, w, h) = (read("x")?, read("y")?, read("width")?, read("height")?);
        if w == 0
            || h == 0
            || x.saturating_add(w) > image.width()
            || y.saturating_add(h) > image.height()
        {
            return Err(OUTSIDE);
        }
        cropped = imageops::crop_imm(image, x, y, w, h).to_image();
        &cropped
    } else {
        image
    };
    for quality in [82, 56, 32, 16] {
        let mut data = vec![];
        JpegEncoder::new_with_quality(&mut data, quality)
            .encode_image(image)
            .map_err(|_| UNSUPPORTED)?;
        if data.len() <= 45 * 1024 {
            return Ok(
                json!({"width":image.width(),"height":image.height(),"mimeType":"image/jpeg",
                "dataUrl":format!("data:image/jpeg;base64,{}",STANDARD.encode(data))}),
            );
        }
    }
    Err(Failure(
        "screenshot_too_large",
        "image exceeds the inline output limit",
    ))
}

fn redact(mut image: RgbImage, masks: Vec<Mask>) -> RgbImage {
    for (left, top, right, bottom) in masks {
        for y in top..bottom {
            for x in left..right {
                image.put_pixel(x, y, Rgb([0; 3]));
            }
        }
    }
    let max = image.width().max(image.height());
    if max <= 1024 {
        return image;
    }
    let scale = |n: u32| ((n * 1024 + max / 2) / max).max(1);
    imageops::thumbnail(&image, scale(image.width()), scale(image.height()))
}

impl Inputs {
    pub async fn dispatch(
        &mut self,
        x: Option<&mut Display>,
        target: Target<'_>,
        method: &str,
        p: &Value,
        element: Option<&Node>,
    ) -> Result<Value> {
        if method == "getInputCapabilities" {
            return Ok(target.capabilities(x.as_deref()).await);
        }
        let x = x.ok_or(UNSUPPORTED)?;
        let wid = text(p, "windowId")?;
        let mapping = if matches!(
            method,
            "mouseMove" | "click" | "drag" | "scroll" | "toggleMouse" | "screenshot"
        ) {
            self.maps.remove(wid)
        } else {
            None
        };
        let frame = target.resolve(x).await?;
        let mut masks = target.scan(frame).await?;
        if method == "screenshot" {
            let image = x.capture(frame)?;
            masks.extend(target.scan(frame).await?);
            if target.resolve(x).await? != frame {
                return Err(Failure("stale_window", "window moved during capture"));
            }
            let image = redact(image, masks);
            let result = encode(&image, p.get("region"))?;
            if p.get("region").is_none() {
                self.maps.retain(|_, m| m.valid(m.frame));
                if self.maps.len() >= 128 {
                    if let Some(first) = self.maps.keys().next().cloned() {
                        self.maps.remove(&first);
                    }
                }
                self.maps.insert(
                    wid.into(),
                    Capture {
                        frame,
                        size: image.dimensions(),
                        cursor: None,
                        created: Instant::now(),
                    },
                );
            }
            return Ok(result);
        }
        if !masks.is_empty() {
            return Err(Failure(
                "unsupported",
                "window contains a protected control",
            ));
        }
        self.check_held(frame, wid)?;
        if target.resolve(x).await? != frame {
            return Err(Failure("stale_window", "window moved before input"));
        }
        if matches!(method, "sendKeyEvent" | "pressKey" | "typeText") {
            if method != "sendKeyEvent"
                || !matches!(text(p, "key")?, "Shift" | "Control" | "Alt" | "Meta")
            {
                self.maps.remove(wid);
            }
            if method == "typeText" {
                let s = text(p, "text")?;
                if self.is_held() || s.is_empty() || s.chars().count() > 4096 || s.contains('\0') {
                    return Err(INVALID);
                }
                if let Some(effect) = target.api.insert(target.node, frame.bounds, s).await? {
                    return Ok(receipt(effect));
                }
                self.type_ascii(x, frame, p, s)?;
            } else {
                self.key(x, frame, method, p)?;
            }
            return Ok(receipt("unverified"));
        }
        let mut mapping = mapping.filter(|m| m.valid(frame)).ok_or(RECENT)?;
        let mut options = p.clone();
        if let Some(el) = element {
            let (left, top, w, h) = target.api.bounds(el).await?;
            let (fx, fy, fw, fh) = frame.bounds;
            let center = |pos: i32, origin: i32, n: i32, dim: u32, extent: i32| {
                (f64::from(pos) - f64::from(origin) + f64::from(n) / 2.0) * f64::from(dim)
                    / f64::from(extent)
            };
            options["x"] = json!(center(left, fx, w, mapping.size.0, fw));
            options["y"] = json!(center(top, fy, h, mapping.size.1, fh));
        }
        self.pointer(x, &mut mapping, method, &options)?;
        if method == "mouseMove" || method == "toggleMouse" && p["direction"] == "down" {
            self.maps.insert(wid.into(), mapping);
        } else {
            x.send(frame, self.point, 8, 0, self.state())?;
        }
        let (px, py) = mapping.cursor.ok_or(POINT)?;
        let mut result = receipt("unverified");
        result["virtualCursor"] =
            json!({"x":px,"y":py,"width":mapping.size.0,"height":mapping.size.1});
        result["overlayVisible"] = json!(x.show(frame, self.point));
        Ok(result)
    }
}

#[test]
fn point_validation_and_expiry() {
    let frame = Frame {
        xid: 1,
        pid: 7,
        bounds: (3, 5, 2048, 1200),
    };
    let mut map = Capture {
        frame,
        size: (1024, 600),
        cursor: None,
        created: Instant::now(),
    };
    let p = map
        .point(&json!({"x":999,"y":999,"relative":true}), "x", "y")
        .unwrap();
    assert_eq!(p, (1023, 599));
    assert_eq!(map.native(p), (2047, 1199));
    assert!(map.point(&json!({"x":1024,"y":0}), "x", "y").is_err());
    assert!(!map.valid(Frame {
        bounds: (4, 5, 2048, 1200),
        ..frame
    }));
    map.created -= Duration::from_secs(31);
    assert!(!map.valid(frame));
}

#[test]
fn password_pixels_are_removed_before_resize_and_crop() {
    let image = RgbImage::from_pixel(2048, 128, Rgb([130, 90, 50]));
    let protected = redact(image, vec![(0, 0, 2048, 128)]);
    assert_eq!(protected.dimensions(), (1024, 64));
    assert!(protected.pixels().all(|p| p.0 == [0, 0, 0]));
    let region = json!({"x":3,"y":2,"width":105,"height":20});
    assert_eq!(encode(&protected, Some(&region)).unwrap()["width"], 105);
    assert!(encode(
        &protected,
        Some(&json!({"x":1,"y":1,"width":u32::MAX,"height":12}))
    )
    .is_err());
}
