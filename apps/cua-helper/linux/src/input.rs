//! Session-local inputs. Track a hold before sending down, retire it only after confirmed up.
use crate::window::{Capture, POINT};
use crate::x11::{Display, Frame, Point};
use crate::{text, Failure, Result, INVALID, UNSUPPORTED};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ENTER_NOTIFY_EVENT, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};

const RELEASE: Failure = Failure(
    "native_failure",
    "could not confirm input release at original window",
);

fn modifier(key: &str) -> u16 {
    match key {
        "Shift" => 1,
        "Control" => 4,
        "Alt" => 8,
        "Meta" => 64,
        _ => 0,
    }
}
fn keysym(key: &str) -> Result<u32> {
    Ok(match key {
        "Shift" => 0xffe1,
        "Control" => 0xffe3,
        "Alt" => 0xffe9,
        "Meta" => 0xffeb,
        "Enter" => 0xff0d,
        "Tab" => 0xff09,
        "Space" => 32,
        "Backspace" => 0xff08,
        "Escape" => 0xff1b,
        "Delete" => 0xffff,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "Insert" => 0xff63,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            u32::from(key.as_bytes()[0].to_ascii_lowercase())
        }
        _ if key.starts_with('F') => {
            0xffbd
                + key[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=12).contains(n))
                    .ok_or(UNSUPPORTED)?
        }
        _ => return Err(UNSUPPORTED),
    })
}

struct Hold {
    frame: Frame,
    mouse: bool,
    key: String,
    code: u8,
    app: String,
    wid: String,
}
impl Hold {
    fn mask(&self) -> u16 {
        if !self.mouse {
            modifier(&self.key)
        } else if self.code <= 5 {
            128u16 << self.code
        } else {
            0
        }
    }
}

#[derive(Default)]
pub struct Inputs {
    pub maps: HashMap<String, Capture>,
    held: Vec<Hold>,
    pub point: Point,
}

impl Inputs {
    pub fn is_held(&self) -> bool {
        !self.held.is_empty()
    }
    pub fn rows(&self) -> Value {
        let rows = self
            .held
            .iter()
            .map(|h| {
                json!({"kind":if h.mouse{"mouse"}else{"key"},
            "code":h.key,"appHandle":h.app,"windowId":h.wid})
            })
            .collect::<Vec<_>>();
        json!({"held":rows})
    }

    pub fn check_held(&self, frame: Frame, wid: &str) -> Result<()> {
        if self.held.iter().any(|h| h.frame != frame || h.wid != wid) {
            return Err(Failure(
                "invalid_window",
                "release held inputs before changing windows",
            ));
        }
        Ok(())
    }

    pub fn state(&self) -> u16 {
        self.held.iter().fold(0, |state, h| state | h.mask())
    }

    pub fn release(&mut self, x: Option<&mut Display>) -> Result<Value> {
        self.maps.clear();
        let count = self.held.len();
        if let Some(x) = x {
            x.hide();
            for i in (0..count).rev() {
                let h = &self.held[i];
                let Ok(live) = x.geometry(h.frame.xid, h.frame.pid) else {
                    continue;
                };
                let event = if h.mouse {
                    BUTTON_RELEASE_EVENT
                } else {
                    KEY_RELEASE_EVENT
                };
                if x.send(live, self.point, event, h.code, self.state())
                    .is_ok()
                {
                    self.held.remove(i);
                }
            }
        }
        if self.is_held() {
            return Err(RELEASE);
        }
        Ok(json!({"released":count}))
    }

    fn held_index(&self, mouse: bool, key: &str) -> Option<usize> {
        self.held
            .iter()
            .position(|h| h.mouse == mouse && h.key == key)
    }

    fn down(&mut self, x: &Display, h: Hold, extra: u16) -> Result<()> {
        let event = if h.mouse {
            BUTTON_PRESS_EVENT
        } else {
            KEY_PRESS_EVENT
        };
        let (frame, code, state) = (h.frame, h.code, self.state() | extra);
        self.held.push(h);
        x.send(frame, self.point, event, code, state)
    }

    fn up(&mut self, x: &Display, index: usize, extra: u16) -> Result<()> {
        let h = &self.held[index];
        let event = if h.mouse {
            BUTTON_RELEASE_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        x.send(h.frame, self.point, event, h.code, self.state() | extra)?;
        self.held.remove(index);
        Ok(())
    }

    fn hold(frame: Frame, p: &Value, key: &str, code: u8, mouse: bool) -> Result<Hold> {
        Ok(Hold {
            frame,
            mouse,
            key: key.to_owned(),
            code,
            app: text(p, "appHandle")?.into(),
            wid: text(p, "windowId")?.into(),
        })
    }

    fn toggle(&mut self, x: &Display, p: &Value, h: Hold) -> Result<()> {
        let idx = self.held_index(h.mouse, &h.key);
        match (text(p, "direction")?, idx) {
            ("down", None) => self.down(x, h, 0),
            ("up", Some(i)) => self.up(x, i, 0),
            _ => Err(INVALID),
        }
    }

    fn modifiers(&self, p: &Value) -> Result<Vec<&'static str>> {
        let mut seen = HashSet::new();
        let mut names = vec![];
        if let Some(modifiers) = p.get("modifiers") {
            for m in modifiers.as_array().ok_or(INVALID)? {
                let key = match m.as_str() {
                    Some("shift") => "Shift",
                    Some("control") => "Control",
                    Some("alt") => "Alt",
                    Some("meta") => "Meta",
                    _ => return Err(INVALID),
                };
                if !seen.insert(key) {
                    return Err(INVALID);
                }
                if self.held_index(false, key).is_none() {
                    names.push(key);
                }
            }
        }
        Ok(names)
    }

    pub fn key(&mut self, x: &Display, frame: Frame, method: &str, p: &Value) -> Result<()> {
        let key = text(p, "key")?;
        let map = x.keymap()?;
        let code = map.code(keysym(key)?)?.0;
        let h = Self::hold(frame, p, key, code, false)?;
        if method == "sendKeyEvent" {
            return self.toggle(x, p, h);
        }
        let modifiers = self.modifiers(p)?;
        if modifiers.contains(&key) || self.held_index(false, key).is_some() {
            return Err(INVALID);
        }
        let mut sequence = modifiers
            .iter()
            .map(|m| Self::hold(frame, p, m, map.code(keysym(m)?)?.0, false))
            .collect::<Result<Vec<_>>>()?;
        sequence.push(h);
        let initial = self.held.len();
        let down = sequence
            .into_iter()
            .try_for_each(|hold| self.down(x, hold, 0));
        let mut released = true;
        for i in (initial..self.held.len()).rev() {
            released &= self.up(x, i, 0).is_ok();
        }
        if !released {
            return Err(RELEASE);
        }
        down
    }

    pub fn type_ascii(&mut self, x: &Display, frame: Frame, p: &Value, s: &str) -> Result<()> {
        if s.len() > 256 || !s.bytes().all(|c| (32..127).contains(&c)) {
            return Err(UNSUPPORTED);
        }
        let map = x.keymap()?;
        let sequence = s
            .chars()
            .map(|c| {
                let (code, level) = map.code(c.into())?;
                Ok((Self::hold(frame, p, &c.to_string(), code, false)?, level))
            })
            .collect::<Result<Vec<_>>>()?;
        for (h, state) in sequence {
            let result = self.down(x, h, state);
            self.up(x, 0, state)?;
            result?;
        }
        Ok(())
    }

    pub fn pointer(
        &mut self,
        x: &Display,
        map: &mut Capture,
        method: &str,
        p: &Value,
    ) -> Result<()> {
        let button = match p.get("mouseButton") {
            Some(v) => v.as_str().ok_or(INVALID)?,
            None => "left",
        };
        let code = match button {
            "left" => 1,
            "middle" => 2,
            "right" => 3,
            _ => return Err(INVALID),
        };
        let frame = map.frame;
        if method == "toggleMouse" {
            if p.get("x").is_some() || p.get("y").is_some() {
                return Err(POINT);
            }
            self.point = map.native(map.cursor.ok_or(POINT)?);
            return self.toggle(x, p, Self::hold(frame, p, button, code, true)?);
        }
        let (start, end) = if method == "drag" {
            (map.point(p, "fromX", "fromY")?, map.point(p, "toX", "toY")?)
        } else {
            let point = map.point(p, "x", "y")?;
            (point, point)
        };
        let extra = self
            .modifiers(p)?
            .into_iter()
            .fold(0, |v, k| v | modifier(k));
        let hold = integer(p, "holdMs", 0)?;
        if !(0..=5000).contains(&hold) {
            return Err(INVALID);
        }
        let mut steps = vec![];
        if method == "scroll" {
            for (axis, positive, negative) in [("deltaLinesX", 7, 6), ("deltaLinesY", 5, 4)] {
                let n = integer(p, axis, 0)?;
                if !(-40..=40).contains(&n) {
                    return Err(INVALID);
                }
                steps.extend(std::iter::repeat_n(
                    if n > 0 { positive } else { negative },
                    n.unsigned_abs() as usize,
                ));
            }
            if steps.is_empty() || hold != 0 {
                return Err(INVALID);
            }
        }
        if matches!(method, "click" | "drag") {
            let count = integer(p, "clickCount", 1)?;
            if !(1..=2).contains(&count)
                || count == 2 && code != 1
                || self.held.iter().any(|h| h.mouse)
            {
                return Err(INVALID);
            }
            steps = vec![code; count as usize];
        }
        self.point = map.native(start);
        if map.cursor.is_none() {
            x.send(
                frame,
                self.point,
                ENTER_NOTIFY_EVENT,
                0,
                self.state() | extra,
            )?;
        }
        x.send(
            frame,
            self.point,
            MOTION_NOTIFY_EVENT,
            0,
            self.state() | extra,
        )?;
        for number in steps {
            let i = self.held.len();
            let down = self.down(x, Self::hold(frame, p, button, number, true)?, extra);
            let action = down.and_then(|()| {
                if method == "drag" {
                    let origin = self.point;
                    let target = map.native(end);
                    for step in 1..=12 {
                        let interpolate =
                            |a: i16, b: i16| a + ((i32::from(b - a) * step) / 12) as i16;
                        self.point = (
                            interpolate(origin.0, target.0),
                            interpolate(origin.1, target.1),
                        );
                        x.send(
                            frame,
                            self.point,
                            MOTION_NOTIFY_EVENT,
                            0,
                            self.state() | extra,
                        )?;
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
                if hold > 0 {
                    std::thread::sleep(Duration::from_millis(hold as u64));
                }
                Ok(())
            });
            self.up(x, i, extra)?;
            action?;
        }
        map.cursor = Some(end);
        Ok(())
    }
}

fn integer(p: &Value, key: &str, default: i64) -> Result<i64> {
    match p.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|v| v.fract() == 0.0)
            .map(|v| v as i64)
            .ok_or(INVALID),
    }
}

#[test]
fn failed_release_retains_ownership() {
    let mut inputs = Inputs::default();
    let frame = Frame {
        xid: 1,
        pid: 2,
        bounds: (0, 0, 100, 100),
    };
    inputs.held.push(
        Inputs::hold(
            frame,
            &json!({"appHandle":"a","windowId":"b"}),
            "Shift",
            50,
            false,
        )
        .unwrap(),
    );
    assert!(inputs.release(None).is_err());
    assert_eq!(inputs.state(), 1);
    assert!(inputs.check_held(frame, "c").is_err());
    assert_eq!(inputs.rows()["held"][0]["code"], "Shift");
}
